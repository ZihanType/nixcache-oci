use std::{collections::HashMap, path::Path};

use reqwest::Url;
use serde_json::from_slice;
use tokio::{fs, process::Command};

use crate::{
    BuilderError, NixExecError,
    env::Env,
    nix::driver::parse_path_info_items_typed,
    receipt::{Submission, content, trust},
    retention::invalid,
};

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
    let submission: Submission = from_slice(&fs::read(file).await?)?;
    let key = trust(Env::get("NIXCACHE_SIGNING_KEY_FILE").as_deref()).await?;
    submission.validate(&key)?;
    let capture = submission.capture;
    if !probe_only && capture.runtime.is_empty() {
        return Err(invalid("no runtime closure in receipt"));
    }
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
    copy.args(["--extra-trusted-public-keys", &key]);
    verify.args(["--sigs-needed", "1", "--extra-trusted-public-keys", &key]);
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
