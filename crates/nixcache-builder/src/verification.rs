use crate::{
    BuilderError, NixExecError,
    nix::{
        ClosureEngine, NixCli, closure::ClosureCandidateResult, driver::parse_path_info_items_typed,
    },
    receipt::{Capture, Submission, content, trust},
    retention::invalid,
};
use nixcache_core::validate_store_path;
use nixcache_utils::Env;
use reqwest::Url;
use serde::Deserialize;
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};
use tokio::{fs, process::Command};

#[derive(Deserialize)]
struct BuildOutput {
    #[serde(rename = "drvPath")]
    drv: String,
    outputs: HashMap<String, String>,
}

async fn run(cmd: &mut Command) -> Result<String, BuilderError> {
    let out = cmd.output().await?;
    if !out.status.success() {
        return Err(NixExecError::ExitFailure {
            command: cmd.as_std().get_program().to_string_lossy().into(),
            status: out.status,
            stderr: String::from_utf8_lossy(&out.stderr).into(),
        }
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into())
}

pub(crate) async fn requisites(inputs: &[String]) -> Result<BTreeSet<String>, BuilderError> {
    let mut found = BTreeSet::new();
    // 分批限制命令行长度。只遍历本机已经实现的输出，不触发构建或代换。
    for chunk in inputs.chunks(128) {
        let result = run(Command::new("nix-store")
            .args(["--query", "--requisites", "--include-outputs"])
            .args(chunk))
        .await?;
        for path in result.lines().filter(|p| !p.ends_with(".drv")) {
            validate_store_path(path).map_err(|_| invalid("invalid requisite"))?;
            found.insert(path.to_owned());
        }
    }
    Ok(found)
}

pub(crate) async fn from_build(
    file: &Path,
    capture: &mut Capture,
) -> Result<ClosureCandidateResult, BuilderError> {
    let outputs: Vec<BuildOutput> = serde_json::from_slice(&fs::read(file).await?)?;
    if outputs.is_empty() {
        return Err(invalid("empty build"));
    }
    let mut inputs = Vec::new();
    for item in outputs {
        let root = item
            .outputs
            .get("out")
            .ok_or_else(|| invalid("missing out"))?;
        if !item.drv.ends_with(".drv")
            || validate_store_path(&item.drv).is_err()
            || validate_store_path(root).is_err()
        {
            return Err(invalid("invalid derivation or output"));
        }
        inputs.push(item.drv);
        capture.roots.push(root.clone());
    }
    capture.roots.sort_unstable();
    capture.roots.dedup();
    inputs.extend(capture.roots.iter().cloned());
    if let Some(probe) = &capture.probe {
        validate_store_path(probe).map_err(|_| invalid("invalid probe"))?;
        inputs.push(probe.clone());
    }
    let runtime = NixCli.get_recursive_path_infos(&capture.roots).await?;
    capture.runtime = runtime.iter().map(|i| i.path.clone()).collect();
    let paths = requisites(&inputs).await?.into_iter().collect::<Vec<_>>();
    let items = NixCli.get_path_infos_typed(&paths).await?;
    if items.iter().map(|i| &i.path).ne(paths.iter())
        || capture
            .roots
            .iter()
            .any(|root| !capture.runtime.contains(root))
        || capture
            .runtime
            .iter()
            .chain(&capture.probe)
            .any(|p| paths.binary_search(p).is_err())
    {
        return Err(invalid("build closure is incomplete"));
    }
    Ok(ClosureCandidateResult {
        items,
        active_gc_roots: ClosureEngine::extract_gc_roots(&paths),
    })
}

pub async fn verify(
    file: &Path,
    from: &str,
    to: &str,
    probe_only: bool,
) -> Result<(), BuilderError> {
    let source = Url::parse(from).map_err(|_| invalid("invalid local proxy"))?;
    if source.scheme() != "http"
        || source.host_str() != Some("127.0.0.1")
        || !to.starts_with("file:///")
    {
        return Err(invalid(
            "verification requires a loopback proxy and a fresh file store",
        ));
    }
    let dest = Path::new(
        to.trim_start_matches("file://")
            .split('?')
            .next()
            .unwrap_or(""),
    );
    if dest.exists() && fs::read_dir(dest).await?.next_entry().await?.is_some() {
        return Err(invalid("destination is not empty"));
    }
    let submission: Submission = serde_json::from_slice(&fs::read(file).await?)?;
    let key = trust(Env::get("NIXCACHE_SIGNING_KEY_FILE").as_deref()).await?;
    submission.validate(key.as_deref())?;
    let capture = submission.capture;
    let roots = if probe_only {
        vec![capture.probe.ok_or_else(|| invalid("missing probe"))?]
    } else {
        capture.roots
    };
    if roots.is_empty() {
        return Err(invalid("missing runtime roots"));
    }
    let mut copy = Command::new("nix");
    copy.args([
        "copy",
        "--from",
        from,
        "--to",
        to,
        "--option",
        "narinfo-cache-negative-ttl",
        "0",
    ]);
    let mut verify = Command::new("nix");
    verify.args(["store", "verify", "--store", to, "--recursive"]);
    if let Some(key) = key {
        copy.args(["--extra-trusted-public-keys", &key]);
        verify.args(["--sigs-needed", "1", "--extra-trusted-public-keys", &key]);
    } else {
        copy.arg("--no-check-sigs");
        verify.arg("--no-trust");
    }
    run(copy.args(&roots)).await?;
    run(verify.args(&roots)).await?;
    let json = run(Command::new("nix")
        .args(["path-info", "--store", to, "--recursive", "--json"])
        .args(&roots))
    .await?;
    let actual = parse_path_info_items_typed(&json)?;
    let paths = if probe_only { roots } else { capture.runtime };
    let expected = capture
        .paths
        .iter()
        .map(|item| (&item.path, item))
        .collect::<HashMap<_, _>>();
    let found = actual
        .iter()
        .map(|item| (&item.path, item))
        .collect::<HashMap<_, _>>();
    if found.len() != paths.len() {
        return Err(invalid("closure size mismatch"));
    }
    for name in &paths {
        let (Some(a), Some(b)) = (expected.get(name), found.get(name)) else {
            return Err(invalid("missing path"));
        };
        if content(a)? != content(b)? {
            return Err(invalid("downloaded NAR hash, size or references differ"));
        }
    }
    println!(
        "{} 已验证 {} 个路径",
        submission.receipt.system,
        paths.len()
    );
    Ok(())
}
