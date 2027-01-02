//! 从明确登记的派生沿输入边追溯到构建工具、源码和中间产物。
//! 同派生的其他静态输出仅保留为收尾候选，不参与后台授权或决定捕获起点。
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::{self, Formatter},
    path::Path,
};

use error2::prelude::*;
use futures_util::future::join_all;
use nixcache_core::{
    DerivationPath, InputId, Repository, RunAttempt, RunId, StoreBasename, StorePath, SystemArch,
    diagnostic, json::from_slice, metadata::BuildIdentity,
};
use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, Visitor},
};
use tokio::{fs::read, process::Command};

use super::{Failures, ProxyError, checked};
use crate::{
    nix::STORE_PATH_BATCH_SIZE,
    receipt::PartialBuild,
    server::error::{build_error, proxy_error},
};

// 登记方把 nix build --dry-run --json 的数组直接嵌入计划。预演和实际构建
// 都只投影 Nix 返回的派生及输出，时间等扩展字段不参与授权。
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    drv_path: DerivationPath,
    outputs: HashMap<String, Option<StorePath>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawPlan {
    repo: Repository,
    system: SystemArch,
    #[serde(deserialize_with = "run_id")]
    run_id: RunId,
    #[serde(deserialize_with = "run_attempt")]
    run_attempt: RunAttempt,
    input_id: InputId,
    targets: Vec<Target>,
}

// 工作流以十进制文本传递编号，避免 JavaScript 丢失整数精度。
fn run_id<'de, D: Deserializer<'de>>(de: D) -> Result<RunId, D::Error> {
    String::deserialize(de)?.parse().map_err(D::Error::custom)
}
fn run_attempt<'de, D: Deserializer<'de>>(de: D) -> Result<RunAttempt, D::Error> {
    String::deserialize(de)?.parse().map_err(D::Error::custom)
}

#[derive(Deserialize)]
struct Derivations {
    version: Option<u32>,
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
    version: Option<u32>,
    outputs: HashMap<String, Output>,
    inputs: Inputs,
}

#[derive(Default)]
struct Selected {
    dynamic: HashSet<String>,
    outputs: HashSet<StorePath>,
    sources: HashSet<StorePath>,
    siblings: HashSet<StorePath>,
}

pub(super) struct Graph {
    graph: HashMap<DerivationPath, Selected>,
    existing: HashSet<StorePath>,
    authorized: HashSet<StorePath>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Report {
    Complete(Vec<Target>),
    Failed {
        #[serde(rename = "failedBuild")]
        derivations: Vec<DerivationPath>,
    },
}

pub(super) struct Scope {
    pub(super) roots: Vec<StorePath>,
    pub(super) selection: Selection,
    pub(super) partial: Option<PartialBuild>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Selected,
    Sibling,
    Outside,
}

#[derive(Default)]
pub(super) struct Selection {
    pub(super) paths: HashSet<StorePath>,
    // 每个完整候选路径只关联同一派生的已选且已实现的输出，不包含源码。
    siblings: HashMap<StorePath, HashSet<StorePath>>,
}

impl Selection {
    pub(super) fn role(&self, path: &StorePath, reaches: impl Fn(&StorePath) -> bool) -> Role {
        if self.paths.contains(path) {
            Role::Selected
        } else if self
            .siblings
            .get(path)
            .is_some_and(|outputs| outputs.iter().any(reaches))
        {
            Role::Sibling
        } else {
            Role::Outside
        }
    }
}

// 常规图用一次查询。Nix 不能拓扑排序引用环时，只核实已选定的候选路径。
async fn realised<'a>(
    targets: &[Target],
    candidates: impl IntoIterator<Item = &'a StorePath>,
) -> Result<HashSet<StorePath>, ProxyError> {
    if let Ok(result) = checked(
        Command::new("nix-store")
            .args(["--query", "--requisites", "--include-outputs"])
            .args(targets.iter().map(|target| &target.drv_path)),
    )
    .await
    .attach()
    .inspect_err(|error| {
        diagnostic!(
            "依赖图查询失败，改为核实候选路径\n{}",
            error.backtrace().error_message()
        )
    }) {
        return str::from_utf8(&result.stdout)
            .context(proxy_error::Encoding2)?
            .lines()
            .map(StorePath::parse)
            .collect::<Result<_, _>>()
            .context(proxy_error::Input2);
    }
    let mut known: HashSet<_> = candidates.into_iter().collect();
    let paths = known.iter().copied().collect::<Vec<_>>();
    for batch in paths.chunks(STORE_PATH_BATCH_SIZE) {
        let result = checked(
            Command::new("nix-store")
                .args(["--check-validity", "--print-invalid"])
                .args(batch),
        )
        .await
        .attach()?;
        for path in str::from_utf8(&result.stdout)
            .context(proxy_error::Encoding2)?
            .lines()
        {
            if !known.remove(&StorePath::parse(path).context(proxy_error::Input2)?) {
                return Err(build_error::UnknownPath2
                    .build()
                    .context(proxy_error::Build2));
            }
        }
    }
    Ok(known.into_iter().cloned().collect())
}

fn full_path(path: &str) -> Result<StorePath, ProxyError> {
    Ok(StoreBasename::parse(path)
        .context(proxy_error::Input2)?
        .to_path())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Preview {
    drv_path: DerivationPath,
    #[serde(deserialize_with = "single_output")]
    outputs: (String, Option<StorePath>),
}

// HashMap 会用后一个同名键覆盖前一个。逐项选择的预演只能包含一个输出，连重复键也要拒绝。
fn single_output<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<(String, Option<StorePath>), D::Error> {
    struct Single;
    impl<'de> Visitor<'de> for Single {
        type Value = (String, Option<StorePath>);

        fn expecting(&self, formatter: &mut Formatter) -> fmt::Result {
            formatter.write_str("单个选定输出")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let output = map
                .next_entry()?
                .ok_or_else(|| A::Error::custom("缺少输出"))?;
            if map.next_key::<String>()?.is_some() {
                return Err(A::Error::custom("多余输出"));
            }
            Ok(output)
        }
    }
    deserializer.deserialize_map(Single)
}

type Selector<'a> = (&'a DerivationPath, &'a str);

// 每个参数包含 '^' 和结尾的 NUL。另为命令行固定参数和继承的环境留足空间。
const PREVIEW_BYTES: usize = 64 << 10;
const PREVIEW_ITEMS: usize = 512;

fn preview_batches<'a>(
    mut remaining: &'a [Selector<'a>],
) -> Result<Vec<&'a [Selector<'a>]>, ProxyError> {
    let mut batches = Vec::new();
    while !remaining.is_empty() {
        let mut bytes = 0usize;
        let mut count = 0usize;
        for (drv, name) in remaining.iter().take(PREVIEW_ITEMS) {
            bytes = bytes
                .checked_add(drv.len())
                .and_then(|n| n.checked_add(name.len()))
                .and_then(|n| n.checked_add(2))
                .context(build_error::PreviewLimit2)
                .context(proxy_error::Build2)?;
            if bytes > PREVIEW_BYTES {
                break;
            }
            count = count
                .checked_add(1)
                .context(build_error::PreviewLimit2)
                .context(proxy_error::Build2)?;
        }
        if count == 0 {
            return Err(build_error::PreviewLimit2
                .build()
                .context(proxy_error::Build2));
        }
        let (batch, rest) = remaining.split_at(count);
        batches.push(batch);
        remaining = rest;
    }
    Ok(batches)
}

async fn preview(
    batch: &[Selector<'_>],
) -> Result<HashMap<(DerivationPath, String), StorePath>, ProxyError> {
    let result = checked(
        Command::new("nix")
            .args(["build", "--offline", "--dry-run", "--json", "--no-link"])
            .args(batch.iter().map(|(drv, name)| format!("{drv}^{name}"))),
    )
    .await
    .attach()?;
    let items: Vec<Preview> = from_slice(&result.stdout).context(proxy_error::Json2)?;
    let mut resolved = HashMap::new();
    let mut pending: HashSet<_> = batch
        .iter()
        .map(|(drv, name)| ((*drv).clone(), name.to_string()))
        .collect();
    for item in items {
        let (name, path) = item.outputs;
        let key = (item.drv_path, name);
        if !pending.remove(&key) {
            return Err(build_error::UnexpectedPreview2
                .build()
                .context(proxy_error::Build2));
        }
        if let Some(path) = path {
            resolved.insert(key, path);
        }
    }
    if !pending.is_empty() {
        return Err(build_error::MissingPreview2
            .build()
            .context(proxy_error::Build2));
    }
    Ok(resolved)
}

// 每个选择器仍单独指定派生及输出名，避免合并为整项派生时扩大授权。
async fn resolve(
    selectors: &[Selector<'_>],
) -> Result<HashMap<(DerivationPath, String), StorePath>, ProxyError> {
    let mut resolved = HashMap::new();
    // 两个独立进程并行，同组全部退出且逐批验完后才准许发起下一组。
    for pair in preview_batches(selectors).attach()?.chunks(2) {
        let mut errors = Vec::new();
        for result in join_all(pair.iter().map(|batch| preview(batch))).await {
            match result {
                Ok(batch) => resolved.extend(batch),
                Err(error) => errors.push(error),
            }
        }
        Failures::check(errors).attach()?;
    }
    Ok(resolved)
}

#[must_use]
pub(super) struct Plan {
    targets: Vec<Target>,
}

impl Plan {
    pub(super) async fn read(
        targets: &Path,
        identity: &BuildIdentity,
        system: SystemArch,
        input: &InputId,
        checksum: Option<&Path>,
    ) -> Result<Self, ProxyError> {
        let bytes = read(targets).await.context(proxy_error::Io2)?;
        // 公共 CI 将平台求值产出的清单摘要独立交付。校验后直接解析同一份字节。
        if let Some(file) = checksum
            && read(file).await.context(proxy_error::Io2)?
                != BuildIdentity::input_hash(&bytes).as_bytes()
        {
            return Err(build_error::PlanDigest2
                .build()
                .context(proxy_error::Build2));
        }
        let plan: RawPlan = from_slice(&bytes).context(proxy_error::Json2)?;
        if identity.repo != plan.repo
            || BuildIdentity::input_hash(plan.input_id.as_str().as_bytes()) != identity.input_hash
            || system != plan.system
            || input != &plan.input_id
            || identity.run_id != plan.run_id
            || identity.run_attempt != plan.run_attempt
        {
            return Err(build_error::PlanIdentity2
                .build()
                .context(proxy_error::Build2));
        }
        let targets = &plan.targets;
        if targets.is_empty()
            || targets.iter().any(|t| {
                t.outputs.is_empty()
                    || t.outputs.keys().any(|name| {
                        name.is_empty()
                            || !name
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"+._-".contains(&c))
                    })
            })
        {
            return Err(build_error::PlanTargets2
                .build()
                .context(proxy_error::Build2));
        }
        Ok(Self {
            targets: plan.targets,
        })
    }

    pub(super) fn selectors(&self) -> Vec<String> {
        self.targets
            .iter()
            .map(|target| {
                let mut names = target
                    .outputs
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                names.sort_unstable();
                format!("{}^{}", target.drv_path, names.join(","))
            })
            .collect()
    }

    pub(super) fn failed_report(&self) -> Result<Vec<u8>, ProxyError> {
        #[derive(serde::Serialize)]
        struct Failed<'a> {
            #[serde(rename = "failedBuild")]
            derivations: BTreeSet<&'a DerivationPath>,
        }
        use serde_json::to_vec;
        to_vec(&Failed {
            derivations: self.targets.iter().map(|t| &t.drv_path).collect(),
        })
        .context(proxy_error::Encode2)
    }
}

impl Graph {
    pub(super) async fn load(
        targets: &Path,
        identity: &BuildIdentity,
        system: SystemArch,
        input: &InputId,
        checksum: Option<&Path>,
    ) -> Result<Self, ProxyError> {
        let mut targets = Plan::read(targets, identity, system, input, checksum)
            .await
            .attach()?
            .targets;
        let result = checked(
            Command::new("nix")
                .args(["derivation", "show", "--offline", "--recursive"])
                .args(targets.iter().map(|target| &target.drv_path)),
        )
        .await
        .attach()?;
        let Derivations {
            version,
            derivations,
        } = from_slice(&result.stdout).context(proxy_error::Json2)?;
        drop(result);
        let mut selectors = HashSet::new();
        for target in &mut targets {
            let drv = derivations
                .get(target.drv_path.basename().as_str())
                .context(build_error::MissingDerivation2)
                .context(proxy_error::Build2)?;
            for (name, path) in &mut target.outputs {
                let output = drv
                    .outputs
                    .get(name)
                    .context(build_error::MissingOutput2)
                    .context(proxy_error::Build2)?;
                if path.is_none() {
                    *path = output.path.as_deref().map(full_path).transpose()?;
                } else if output.path.is_none() {
                    // 固定输出在派生详情中可能只有哈希。用精确选择器独立预演，不能直接采信登记路径。
                    selectors.insert((&target.drv_path, name.as_str()));
                }
            }
        }
        let verified = resolve(&selectors.into_iter().collect::<Vec<_>>())
            .await
            .attach()?;
        // 只查询登记图中已有的路径。旧输出允许本机复用，但不能靠重放通知变成本轮新构建。
        let mut graph: HashMap<DerivationPath, Selected> = HashMap::new();
        let mut pending = targets.clone();
        while let Some(target) = pending.pop() {
            let drv = derivations
                .get(target.drv_path.basename().as_str())
                .context(build_error::MissingDerivation2)
                .context(proxy_error::Build2)?;
            if !graph.contains_key(&target.drv_path) {
                for (name, input) in &drv.inputs.drvs {
                    pending.push(Target {
                        drv_path: DerivationPath::try_from(full_path(name).attach()?)
                            .context(proxy_error::Input2)?,
                        outputs: input.outputs.iter().map(|o| (o.clone(), None)).collect(),
                    });
                }
                let selected = graph.entry(target.drv_path.clone()).or_default();
                // 只有 Nix v4 图中静态声明的路径可供收尾比对。未选择的动态输出不预演。
                if version == Some(4) && drv.version == Some(4) {
                    for output in drv.outputs.values() {
                        if let Some(path) = &output.path
                            && let Ok(path) = full_path(path)
                        {
                            selected.siblings.insert(path);
                        }
                    }
                }
                for src in &drv.inputs.srcs {
                    if !src.ends_with(".drv") {
                        selected.sources.insert(full_path(src).attach()?);
                    }
                }
            }
            for (name, declared) in target.outputs {
                let path = drv
                    .outputs
                    .get(&name)
                    .context(build_error::MissingOutput2)
                    .context(proxy_error::Build2)?
                    .path
                    .as_deref()
                    .map(full_path)
                    .transpose()?
                    .or_else(|| {
                        verified
                            .get(&(target.drv_path.clone(), name.clone()))
                            .cloned()
                    });
                if declared.is_some() && declared != path {
                    return Err(build_error::OutputConflict2
                        .build()
                        .context(proxy_error::Build2));
                }
                // 登记时仍未知的输出推迟至收尾核实。
                let selected = graph.entry(target.drv_path.clone()).or_default();
                if let Some(path) = path {
                    selected.siblings.remove(&path);
                    selected.outputs.insert(path);
                } else {
                    selected.dynamic.insert(name);
                }
            }
        }
        let authorized = graph
            .values()
            .flat_map(|selection| selection.outputs.iter().chain(&selection.sources).cloned())
            .collect();
        let existing = realised(&targets, &authorized).await.attach()?;
        Ok(Self {
            authorized,
            graph,
            existing,
            targets,
        })
    }

    pub(super) async fn scope(&self, report: &[u8]) -> Result<Scope, ProxyError> {
        let mut selectors = Vec::new();
        for (drv, selected) in &self.graph {
            selectors.extend(selected.dynamic.iter().map(|name| (drv, name.as_str())));
        }
        // 只有收尾时才把精确预演的路径加入回退候选。未实现的固定输出也有预演路径。
        let dynamic = resolve(&selectors).await.attach()?;
        let candidates = self.authorized.iter().chain(dynamic.values());
        let known = realised(&self.targets, candidates).await.attach()?;
        let mut selection = Selection::default();
        for (drv, selected) in &self.graph {
            selection.paths.extend(selected.sources.iter().cloned());
            let resolved = selected
                .dynamic
                .iter()
                .filter_map(|name| dynamic.get(&(drv.clone(), name.clone())));
            let outputs = selected
                .outputs
                .iter()
                .chain(resolved)
                .filter(|path| known.contains(*path));
            for output in outputs {
                selection.paths.insert(output.clone());
                for candidate in &selected.siblings {
                    selection
                        .siblings
                        .entry(candidate.clone())
                        .or_default()
                        .insert(output.clone());
                }
            }
        }
        // 预演得到的未实现根仍是失败目标的证据，只有已实现路径可进入捕获集合。
        let mut expected = HashMap::new();
        let mut targets = BTreeSet::new();
        let mut outputs = BTreeSet::new();
        let mut unresolved = false;
        for target in &self.targets {
            targets.insert(target.drv_path.clone());
            for (name, path) in &target.outputs {
                let Some(path) = path
                    .as_ref()
                    .or_else(|| dynamic.get(&(target.drv_path.clone(), name.clone())))
                else {
                    unresolved = true;
                    continue;
                };
                outputs.insert(path.clone());
                expected.insert((target.drv_path.clone(), name.clone()), Some(path.clone()));
            }
        }
        let partial = match from_slice(report).context(proxy_error::Json2)? {
            Report::Failed { derivations }
                if derivations.len() == targets.len()
                    && derivations
                        .iter()
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .eq(targets.iter()) =>
            {
                Some(
                    PartialBuild::new(
                        targets.into_iter().collect(),
                        outputs.iter().cloned().collect(),
                    )
                    .context(proxy_error::Project2)?,
                )
            }
            Report::Complete(results) => {
                let mut actual = HashMap::new();
                for target in results {
                    if target.outputs.is_empty() {
                        return Err(build_error::EmptyOutputs2
                            .build()
                            .context(proxy_error::Build2));
                    }
                    for (name, path) in target.outputs {
                        let key = (target.drv_path.clone(), name);
                        if expected.get(&key) != Some(&path) {
                            return Err(build_error::ReportMismatch2
                                .build()
                                .context(proxy_error::Build2));
                        }
                        if actual.insert(key, path).is_some() {
                            return Err(build_error::ReportMismatch2
                                .build()
                                .context(proxy_error::Build2));
                        }
                    }
                }
                if unresolved || actual != expected || !outputs.iter().all(|p| known.contains(p)) {
                    return Err(build_error::Unresolved2
                        .build()
                        .context(proxy_error::Build2));
                }
                None
            }
            Report::Failed { .. } => {
                return Err(build_error::PartialMismatch2
                    .build()
                    .context(proxy_error::Build2));
            }
        };
        Ok(Scope {
            roots: outputs.into_iter().filter(|p| known.contains(p)).collect(),
            selection,
            partial,
        })
    }

    pub(super) fn authorizes(&self, path: &StorePath) -> bool {
        self.authorized.contains(path)
    }

    pub(super) fn existing(&self) -> &HashSet<StorePath> {
        &self.existing
    }

    pub(super) fn present(&self) -> Vec<StorePath> {
        self.authorized
            .intersection(&self.existing)
            .cloned()
            .collect()
    }

    /// `None` 表示通知不对应新建的登记输出，不允许由此扩展捕获范围。
    pub(super) fn sources_for(
        &self,
        drv: &DerivationPath,
        output: &StorePath,
    ) -> Option<&HashSet<StorePath>> {
        if self.existing.contains(output) {
            return None;
        }
        let selected = self.graph.get(drv)?;
        selected
            .outputs
            .contains(output)
            .then_some(&selected.sources)
    }
}

#[cfg(test)]
mod tests {
    use super::{PREVIEW_BYTES, preview_batches};

    #[test]
    fn constrain_preview_arguments_by_count_and_encoded_size() {
        assert!(preview_batches(&[]).unwrap().is_empty());
        let drv = "/nix/store/00000000000000000000000000000000-example.drv"
            .parse()
            .unwrap();
        let short = [(&drv, "out"); 513];
        let batches = preview_batches(&short).unwrap();
        assert_eq!(batches, [&short[..512], &short[512..]]);

        let exact = format!(
            "输出{}",
            "d".repeat(
                PREVIEW_BYTES
                    .checked_sub(drv.len())
                    .unwrap()
                    .checked_sub("输出".len())
                    .unwrap()
                    .checked_sub(2)
                    .unwrap()
            )
        );
        let mixed = [(&drv, "b"), (&drv, exact.as_str()), (&drv, "d")];
        let groups = preview_batches(&mixed).unwrap();
        assert_eq!(groups, [&mixed[..1], &mixed[1..2], &mixed[2..]]);
        assert!(preview_batches(&[(&drv, &format!("{exact}x"))]).is_err());
    }

    #[test]
    fn plans_reject_extra_fields_and_external_reports_still_check_full_paths() {
        use nixcache_core::json::from_str;

        use super::{RawPlan, Report, Target};
        let target = r#"{"drvPath":"/nix/store/00000000000000000000000000000000-example.drv","outputs":{"out":"/nix/store/11111111111111111111111111111111-example"}}"#;
        let parsed = from_str::<Target>(target).unwrap();
        assert_eq!(parsed.drv_path.name(), "example.drv");
        assert_eq!(parsed.outputs["out"].as_ref().unwrap().name(), "example");
        let extension = target.replacen('{', r#"{"startTime":7,"#, 1);
        let plan = format!(
            r#"{{"repo":"owner/cache","system":"x86_64-linux","runId":"1","runAttempt":"1","inputId":"sample","targets":[{extension}]}}"#
        );
        let parsed_plan: RawPlan = from_str(&plan).unwrap();
        assert_eq!(parsed_plan.targets[0].drv_path, parsed.drv_path);
        assert_eq!(parsed_plan.targets[0].outputs, parsed.outputs);
        assert!(from_str::<RawPlan>(&plan.replacen('{', r#"{"startTime":7,"#, 1)).is_err());
        assert!(from_str::<Report>(&format!("[{extension}]")).is_ok());
        let invalid = target.replace("11111111-example", "11111111-example;bad");
        assert!(from_str::<Target>(&invalid).is_err());
        assert!(from_str::<Report>(&format!("[{invalid}]")).is_err());
    }
}
