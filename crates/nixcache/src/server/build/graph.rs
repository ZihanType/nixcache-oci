//! 从明确登记的派生沿输入边追溯到构建工具、源码和中间产物。
//! 其他分支和未被选中的兄弟输出即使已经实现也不授权。
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use nixcache_core::{metadata::BuildIdentity, validate_store_path};
use serde::Deserialize;
use serde_json::from_slice;
use tokio::{fs::read, process::Command};

use super::{BuildSession, ProxyError};
use crate::env::Env;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    drv_path: String,
    outputs: HashMap<String, Option<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Plan {
    repo: String,
    system: String,
    run_id: String,
    run_attempt: String,
    input_id: String,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Derivations {
    derivations: HashMap<String, Derivation>,
}

#[derive(Deserialize)]
struct Output {
    path: Option<String>,
}

#[derive(Deserialize)]
struct Input {
    outputs: Vec<String>,
}

#[derive(Deserialize)]
struct Inputs {
    drvs: HashMap<String, Input>,
    srcs: Vec<String>,
}

#[derive(Deserialize)]
struct Derivation {
    outputs: HashMap<String, Output>,
    inputs: Inputs,
}

#[derive(Default)]
struct Selected {
    outputs: HashSet<String>,
    sources: HashSet<String>,
}

pub(super) struct Graph(HashMap<String, Selected>);

fn full_path(path: &str) -> Result<String, ProxyError> {
    let path = format!("/nix/store/{path}");
    validate_store_path(&path).map_err(|_| BuildSession)?;
    Ok(path)
}

impl Graph {
    pub(super) async fn load(targets: &Path, identity: &BuildIdentity) -> Result<Self, ProxyError> {
        let plan: Plan = from_slice(&read(targets).await.map_err(|_| BuildSession)?)
            .map_err(|_| BuildSession)?;
        if Env::get("GITHUB_ACTIONS").as_deref() != Some("true")
            || identity.repo != plan.repo
            || BuildIdentity::input_hash(plan.input_id.as_bytes()) != identity.input_hash
            || Env::get("NIXCACHE_SYSTEM").as_deref() != Some(&plan.system)
            || Env::get("NIXCACHE_INPUT_ID").as_deref() != Some(&plan.input_id)
            || identity.run_id != plan.run_id
            || identity.run_attempt != plan.run_attempt
            || plan.run_id.parse::<u64>().unwrap_or_default() == 0
            || plan.run_attempt.parse::<u64>().unwrap_or_default() == 0
        {
            return Err(BuildSession);
        }
        let targets = plan.targets;
        if targets.is_empty()
            || targets.iter().any(|t| {
                !t.drv_path.ends_with(".drv")
                    || validate_store_path(&t.drv_path).is_err()
                    || t.outputs.is_empty()
            })
        {
            return Err(BuildSession);
        }
        let result = Command::new("nix")
            .args(["derivation", "show", "--offline", "--recursive"])
            .args(targets.iter().map(|target| &target.drv_path))
            .output()
            .await
            .map_err(|_| BuildSession)?;
        if !result.status.success() {
            return Err(BuildSession);
        }
        let Derivations { derivations } = from_slice(&result.stdout).map_err(|_| BuildSession)?;
        drop(result);
        // 只查询登记图中已有的路径。旧输出允许本机复用，但不能靠重放通知变成本轮新构建。
        let before = Command::new("nix-store")
            .args(["--query", "--requisites", "--include-outputs"])
            .args(targets.iter().map(|target| &target.drv_path))
            .output()
            .await
            .map_err(|_| BuildSession)?;
        if !before.status.success() {
            return Err(BuildSession);
        }
        let existing: HashSet<_> = str::from_utf8(&before.stdout)
            .map_err(|_| BuildSession)?
            .lines()
            .collect();
        let mut graph: HashMap<String, Selected> = HashMap::new();
        let mut pending = targets;
        while let Some(target) = pending.pop() {
            let drv = derivations
                .get(target.drv_path.trim_start_matches("/nix/store/"))
                .ok_or(BuildSession)?;
            if !graph.contains_key(&target.drv_path) {
                for (name, input) in &drv.inputs.drvs {
                    pending.push(Target {
                        drv_path: full_path(name)?,
                        outputs: input.outputs.iter().map(|o| (o.clone(), None)).collect(),
                    });
                }
                let selected = graph.entry(target.drv_path.clone()).or_default();
                for src in &drv.inputs.srcs {
                    if !src.ends_with(".drv") {
                        selected.sources.insert(full_path(src)?);
                    }
                }
            }
            for (name, declared) in target.outputs {
                let path = drv
                    .outputs
                    .get(&name)
                    .ok_or(BuildSession)?
                    .path
                    .as_deref()
                    .map(full_path)
                    .transpose()?;
                if declared.is_some() && declared != path {
                    return Err(BuildSession);
                }
                // 内容寻址输出或动态输出没有可核对的固定路径，推迟至收尾。
                if let Some(path) = path
                    && !existing.contains(path.as_str())
                {
                    graph
                        .entry(target.drv_path.clone())
                        .or_default()
                        .outputs
                        .insert(path);
                }
            }
        }
        Ok(Self(graph))
    }

    pub(super) fn sources_for(&self, drv: &str, output: &str) -> Option<&HashSet<String>> {
        let selected = self.0.get(drv)?;
        selected
            .outputs
            .contains(output)
            .then_some(&selected.sources)
    }
}
