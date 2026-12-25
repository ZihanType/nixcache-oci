use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

use nixcache_core::validate_store_path;
use reqwest::Url;
use serde::Deserialize;
use serde_json::from_slice;
use tokio::{fs, process::Command};

use crate::{
    BuilderError, NixExecError,
    env::Env,
    nix::{
        CaptureMode, ClosureEngine, NixCli, STORE_PATH_BATCH_SIZE, closure::ClosureCandidateResult,
        driver::parse_path_info_items_typed,
    },
    receipt::{Capture, PartialBuild, Submission, content, trust},
    retention::invalid,
};

#[derive(Deserialize)]
struct BuildOutput {
    #[serde(rename = "drvPath")]
    drv: Option<String>,
    outputs: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum BuildReport {
    Complete(Vec<BuildOutput>),
    Failed {
        #[serde(rename = "failedBuild")]
        derivations: Vec<String>,
    },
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

async fn query_paths(inputs: &[String], flags: &[&str]) -> Result<BTreeSet<String>, BuilderError> {
    let mut found = BTreeSet::new();
    // 分批限制命令行长度。只遍历本机已经实现的输出，不触发构建或代换。
    for chunk in inputs.chunks(STORE_PATH_BATCH_SIZE) {
        let result = run(Command::new("nix-store")
            .arg("--query")
            .args(flags)
            .args(chunk))
        .await?;
        for path in result.lines().filter(|p| !p.ends_with(".drv")) {
            validate_store_path(path).map_err(|_| invalid("invalid requisite"))?;
            found.insert(path.to_owned());
        }
    }
    Ok(found)
}

async fn requisites(inputs: &[String]) -> Result<BTreeSet<String>, BuilderError> {
    query_paths(inputs, &["--requisites", "--include-outputs"]).await
}

/// 失败的 nix build 可能没有任何 JSON 输出。只从本轮目标图内找已实现的产物，
/// 不重跑构建，不扫描整个 Store，也不把编译工具变成需要下载验收的系统根。
async fn partial_inputs(
    derivations: Vec<String>,
    capture: &mut Capture,
) -> Result<Vec<String>, BuilderError> {
    if capture.build_json_mode != Some(CaptureMode::BuildClosure)
        || capture.probe.is_none()
        || derivations.is_empty()
        || derivations
            .iter()
            .any(|p| !p.ends_with(".drv") || validate_store_path(p).is_err())
    {
        return Err(invalid(
            "partial capture requires build-closure, derivations and an independent probe",
        ));
    }
    let paths = requisites(&derivations).await?;
    let outputs = query_paths(&derivations, &["--outputs"]).await?;
    if outputs.is_empty() {
        return Err(invalid("missing target outputs"));
    }
    capture.roots = outputs.intersection(&paths).cloned().collect();
    // 单纯的源码输入在构建开始前就存在，不能只靠这些文件和探针发布空结果。
    if capture.roots.is_empty()
        && paths.is_subset(&query_paths(&derivations, &["--requisites"]).await?)
    {
        return Ok(Vec::new());
    }
    capture.partial = Some(PartialBuild {
        derivations,
        outputs: outputs.into_iter().collect(),
    });
    Ok(paths.into_iter().collect())
}

/// 构建结果只提供输入。仅构建闭包需要能定位 derivation。
fn build_inputs(
    outputs: Vec<BuildOutput>,
    mode: CaptureMode,
) -> Result<(Vec<String>, Vec<String>), BuilderError> {
    if outputs.is_empty() {
        return Err(invalid("empty build"));
    }
    let mut roots = BTreeSet::new();
    let mut derivations = BTreeSet::new();
    for item in outputs {
        if item.outputs.is_empty() {
            return Err(invalid("build result contains no outputs"));
        }
        for root in item.outputs.into_values() {
            validate_store_path(&root).map_err(|_| invalid("invalid build output"))?;
            roots.insert(root);
        }
        if mode == CaptureMode::BuildClosure {
            let drv = item
                .drv
                .filter(|s| s.ends_with(".drv") && validate_store_path(s).is_ok())
                .ok_or_else(|| invalid("build-closure requires a valid drvPath"))?;
            derivations.insert(drv);
        }
    }
    Ok((
        roots.into_iter().collect(),
        derivations.into_iter().collect(),
    ))
}

pub(crate) async fn capture_inputs(
    file: Option<&Path>,
    paths: &[String],
    mode: CaptureMode,
    capture: &mut Capture,
) -> Result<Option<ClosureCandidateResult>, BuilderError> {
    let mut gc_roots = match (file, paths.is_empty()) {
        (Some(file), true) => {
            capture.build_json_mode = Some(mode);
            match from_slice(&fs::read(file).await?)? {
                BuildReport::Complete(outputs) => {
                    let (roots, mut derivations) = build_inputs(outputs, mode)?;
                    capture.roots = roots;
                    if mode == CaptureMode::BuildClosure {
                        derivations.extend(capture.roots.iter().cloned());
                        requisites(&derivations).await?.into_iter().collect()
                    } else {
                        capture.roots.clone()
                    }
                }
                BuildReport::Failed { derivations } => {
                    let paths = partial_inputs(derivations, capture).await?;
                    if paths.is_empty() {
                        return Ok(None);
                    }
                    paths
                }
            }
        }
        (None, false) if mode == CaptureMode::RuntimeClosure => {
            let mut roots = BTreeSet::new();
            for path in paths {
                validate_store_path(path)?;
                roots.insert(path.clone());
            }
            capture.roots = roots.into_iter().collect();
            capture.roots.clone()
        }
        _ => {
            return Err(invalid(
                "use --path for runtime dependencies or --build-json for build dependencies",
            ));
        }
    };
    if let Some(probe) = &capture.probe {
        validate_store_path(probe).map_err(|_| invalid("invalid probe"))?;
    }

    // 探针独立捕获，不能把它或构建工具混入待验收的运行时闭包。
    let mut items = if mode == CaptureMode::RootsOnly || capture.roots.is_empty() {
        Vec::new()
    } else {
        NixCli.get_recursive_path_infos(&capture.roots).await?
    };
    capture.runtime = items.iter().map(|i| i.path.clone()).collect();
    if mode == CaptureMode::BuildClosure {
        // 枚举构建工具时排除的 .drv 也可能是实际运行时依赖。
        gc_roots.extend(
            capture
                .runtime
                .iter()
                .filter(|p| p.ends_with(".drv"))
                .cloned(),
        );
    }
    if let Some(probe) = &capture.probe {
        if gc_roots.contains(probe) {
            return Err(invalid(
                "probe must be independent of captured outputs and build inputs",
            ));
        }
        gc_roots.push(probe.clone());
    }

    // 复用运行时查询得到的元数据。普通运行时捕获无需再遍历 derivation。
    gc_roots.sort_unstable();
    gc_roots.dedup();
    let additional = gc_roots
        .iter()
        .filter(|p| capture.runtime.binary_search(p).is_err())
        .cloned()
        .collect::<Vec<_>>();
    let extra = NixCli.get_path_infos_typed(&additional).await?;
    if extra.iter().map(|i| &i.path).ne(additional.iter())
        || (mode != CaptureMode::RootsOnly
            && capture
                .roots
                .iter()
                .any(|p| capture.runtime.binary_search(p).is_err()))
        || (mode == CaptureMode::BuildClosure
            && capture
                .runtime
                .iter()
                .any(|p| gc_roots.binary_search(p).is_err()))
    {
        return Err(invalid("build closure is incomplete"));
    }
    items.extend(extra);
    items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(Some(ClosureCandidateResult {
        items,
        active_gc_roots: ClosureEngine::extract_gc_roots(&gc_roots),
    }))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_build_closure_needs_derivations() {
        let root = "/nix/store/00000000000000000000000000000000-root";
        let drv = "/nix/store/11111111111111111111111111111111-root.drv";
        let output = |drv: Option<&str>| BuildOutput {
            drv: drv.map(str::to_owned),
            outputs: HashMap::from([("out".into(), root.to_owned())]),
        };
        for mode in [CaptureMode::RuntimeClosure, CaptureMode::RootsOnly] {
            let (roots, inputs) =
                build_inputs(vec![output(None), output(Some(drv))], mode).unwrap();
            assert_eq!(roots, [root]);
            assert!(inputs.is_empty());
        }
        assert!(build_inputs(vec![output(None)], CaptureMode::BuildClosure).is_err());
        assert!(build_inputs(vec![output(Some(root))], CaptureMode::BuildClosure).is_err());
        let (roots, inputs) = build_inputs(
            vec![output(Some(drv)), output(Some(drv))],
            CaptureMode::BuildClosure,
        )
        .unwrap();
        assert_eq!(roots, [root]);
        assert_eq!(inputs, [drv]);
        let mut multi = output(Some(drv));
        multi.outputs.insert(
            "dev".into(),
            "/nix/store/22222222222222222222222222222222-dev".into(),
        );
        assert_eq!(
            build_inputs(vec![multi], CaptureMode::RuntimeClosure)
                .unwrap()
                .0
                .len(),
            2
        );
        assert!(build_inputs(Vec::new(), CaptureMode::RuntimeClosure).is_err());
    }
}
