use error2::prelude::*;
use nixcache_core::{json::json_error, public_notice, public_warning};

// 独立核对 已验签的生产快照与 Packages 可读版本，始终通过 HEAD 核实归档，不下载 NAR。
use crate::error::builder_error;
mod diagnostic;

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    fmt::Debug,
    num::NonZeroUsize,
    path::Path,
};

use diagnostic::{Failure, Operation, Reason};
use futures_util::{StreamExt, stream::FuturesUnordered};
use nixcache_core::{SystemArch, json::from_slice, timestamp, widen};
use nixcache_ghcr::{
    ContentDigest, DescriptorMediaType as Media, INDEX_TAG, OciClient, OciDescriptor as Descriptor,
    ReqwestTransport, error::oci_error, reader,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::to_vec_pretty;
use time::UtcDateTime;
use tokio::fs;

use crate::{
    BuilderError,
    artifact::{Purpose, Run, deliver_as},
    cli::ReadArgs,
    error::Failures,
    gc_report::format_size,
    init::check_private_package,
    inputs::Inputs,
    options::DEFAULT_BASELINE_TAG as TAG,
    production::Production,
    receipt::check_entry,
    server::read_index,
    stage::append,
};

// 每页 100 项，沿用历史枚举和同时在途的请求上限。
const PAGE_LIMIT: usize = 200;
const CONCURRENCY: usize = 8;
type Client = OciClient<ReqwestTransport>;

pub async fn probe(
    args: ReadArgs,
    system: SystemArch,
    suffix: &str,
    max_bytes: u64,
    ctx: &Inputs,
) -> Result<(), BuilderError> {
    let (repo, registry, credentials) = args
        .oci
        .authenticated(&args.auth)
        .context(builder_error::Cli2)?;
    let oci =
        reader(&registry, &repo, credentials, ctx.transport()).context(builder_error::Oci2)?;
    let key = ctx.public_key().context(builder_error::Cli2)?.to_owned();
    let entries = read_index(&oci, key.clone()).await.attach()?;
    let entry = entries
        .values()
        .filter(|e| {
            if e.system != Some(system) {
                return false;
            }
            let m = &e.narinfo_meta;
            !suffix.is_empty()
                && m.store_path.ends_with(suffix)
                && m.references.is_empty()
                && e.nar_size.get() <= max_bytes
                && m.file_size.is_some_and(|n| n.get() <= max_bytes)
        })
        .max_by_key(|e| &e.added)
        .context(inventory_error::ProbeMissing2 { system, max_bytes })
        .context(builder_error::Inventory2)?;
    let content = entry.fingerprint();
    let signed = check_entry(entry, &content, &key, system).attach()?;
    fs::write(
        args.output,
        to_vec_pretty(signed.entry())
            .context(json_error::Encode2)
            .context(builder_error::Json2)?,
    )
    .await
    .context(builder_error::Io2)?;
    Ok(())
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum InventoryError {
    #[error2(display("存储盘点的累计数量超出范围"))]
    Overflow { backtrace: Backtrace },
    #[error2(display("剩余请求数超过盘点预算"))]
    Budget { backtrace: Backtrace },
    #[error2(display("未找到符合条件的 {system} 探针，字节上限 {max_bytes}"))]
    ProbeMissing {
        system: SystemArch,
        max_bytes: u64,
        backtrace: Backtrace,
    },
    #[error2(display("缺少路径清单，路径 {value}"))]
    ManifestMissing { value: String, backtrace: Backtrace },
    #[error2(display("缺少压缩大小，路径 {value}"))]
    SizeMissing { value: String, backtrace: Backtrace },
    #[error2(display("缓存包不存在"))]
    PackageMissing { backtrace: Backtrace },
    #[error2(display("无效的 OCI 清单"))]
    InvalidManifest { backtrace: Backtrace },
    #[error2(display("存储盘点不完整，已保存部分报告{value}"))]
    Incomplete {
        value: Failures<Failure>,
        backtrace: Backtrace,
    },
}

#[derive(Deserialize)]
#[serde(try_from = "ManifestFields")]
enum Manifest {
    Index(Vec<Descriptor>),
    Image(Vec<Descriptor>),
}

#[derive(Deserialize)]
struct ManifestFields {
    #[serde(default, deserialize_with = "present")]
    manifests: Option<Vec<Descriptor>>,
    #[serde(default, deserialize_with = "present")]
    config: Option<Descriptor>,
    #[serde(default, deserialize_with = "present")]
    layers: Option<Vec<Descriptor>>,
}

fn present<'de, D, T>(decoder: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(decoder).map(Some)
}

impl TryFrom<ManifestFields> for Manifest {
    type Error = InventoryError;

    fn try_from(fields: ManifestFields) -> Result<Self, Self::Error> {
        match (fields.manifests, fields.layers, fields.config) {
            (Some(manifests), None, None) => Ok(Self::Index(manifests)),
            (None, Some(mut layers), Some(config)) => {
                layers.push(config);
                Ok(Self::Image(layers))
            }
            (Some(_), Some(_), _)
            | (Some(_), None, Some(_))
            | (None, None, _)
            | (None, Some(_), None) => inventory_error::InvalidManifest2.fail(),
        }
    }
}

enum Read {
    Head(ContentDigest, Result<Option<u64>, BuilderError>),
    Manifest(ContentDigest, Result<Option<(u64, Manifest)>, BuilderError>),
}

#[derive(Serialize)]
struct Category {
    id: char,
    label: &'static str,
    bytes: u128,
    objects: usize,
}

impl Category {
    fn empty(id: char, label: &'static str) -> Self {
        Self {
            id,
            label,
            bytes: 0,
            objects: 0,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Inventory<'a> {
    total_bytes: u128,
    categories: [Category; 4],
    complete: bool,
    issues: &'a BTreeSet<Reason>,
    failures: &'a [Failure],
    versions: usize,
    requests: Option<usize>,
    request_budget: Option<NonZeroUsize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report<'a> {
    repository: &'a str,
    started_at: String,
    measured_at: String,
    inventory: Inventory<'a>,
}

impl Report<'_> {
    // 只使用内部分类名、固定原因和规则化时刻。对象身份和错误详情只进密文。
    fn summary(&self) -> String {
        let inventory = &self.inventory;
        let mut text = format!(
            "## GHCR 存储占用\n\n|GHCR 可核算占用<sup>1, 2</sup>{}|\n|---:|\n|**{}**|\n\n采集时间：{} 至 {}。\n\n",
            if inventory.complete {
                ""
            } else {
                "（不完整）"
            },
            format_size(inventory.total_bytes),
            self.started_at,
            self.measured_at
        );
        if !inventory.complete {
            let issues = inventory
                .issues
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("、");
            text.push_str(&format!("> ⚠️ **统计不完整** {issues}。\n\n"));
        }
        text.push_str("|存储内容²|实际占用|\n|---|---:|\n");
        for part in &inventory.categories {
            text.push_str(&format!("|{}|{}|\n", part.label, format_size(part.bytes)));
        }
        text.push_str("\n<sub>¹ 存在不可观测占用。无可读取记录引用的孤立 blob、删除后的后台保留及中断上传临时数据无法完整核算，未计入上述占用，也不视为零。<br>² 所有对象按内容摘要在整个包内去重，按 GHCR 实际保存格式计量。KB、MB、GB 按 1024 进位。</sub>\n");
        text
    }
}

#[derive(Clone, Copy, Default)]
enum Size {
    #[default]
    Unknown,
    Declared(u64),
    Confirmed(u64),
}

impl Size {
    /// `None` 表示未取得可用的大小，盘点仍保留该项的未知状态。
    fn bytes(self) -> Option<u64> {
        match self {
            Self::Unknown => None,
            Self::Declared(size) | Self::Confirmed(size) => Some(size),
        }
    }
}

#[derive(Default)]
struct Object {
    size: Size,
    current: bool,
    nar: bool,
    active: bool,
    checked: bool,
}
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
enum Kind {
    Manifest,
    Head,
}
type Task = (Kind, ContentDigest);
#[derive(Default)]
struct Scan {
    objects: HashMap<ContentDigest, Object>,
    queued: HashSet<Task>,
    pending: VecDeque<Task>,
    required: HashSet<ContentDigest>,
    missing: HashSet<ContentDigest>,
    issues: BTreeSet<Reason>,
    failures: Vec<Failure>,
    current_incomplete: bool,
    processed: usize,
    versions: usize,
}

impl Scan {
    fn check_snapshot<T: Eq + Debug>(
        &mut self,
        initial: &T,
        result: Result<Option<T>, BuilderError>,
        reference: &str,
    ) {
        match result {
            Ok(Some(value)) if &value == initial => {}
            Ok(Some(value)) => self.record(
                Failure::new(
                    Reason::Changed,
                    Operation::Consistency,
                    reference,
                    false,
                    None,
                )
                .difference(format!("{initial:?}"), format!("{value:?}")),
            ),
            Ok(None) => self.failure(Reason::Recheck, Operation::Consistency, reference, false),
            Err(error) => self.log_failure(
                Reason::Recheck,
                Operation::Consistency,
                reference,
                false,
                error,
            ),
        }
    }

    fn record(&mut self, failure: Failure) {
        if self.issues.insert(failure.reason) {
            public_warning!("[GHCR 统计失败] {}", failure.reason);
        }
        self.failures.push(failure);
    }

    fn failure(&mut self, reason: Reason, operation: Operation, id: &str, current: bool) {
        self.current_incomplete |= current;
        self.record(Failure::new(reason, operation, id, current, None));
    }

    fn log_failure(
        &mut self,
        reason: Reason,
        operation: Operation,
        id: &str,
        current: bool,
        error: BuilderError,
    ) {
        self.current_incomplete |= current;
        self.record(Failure::new(reason, operation, id, current, Some(error)));
    }

    fn remember(&mut self, id: &ContentDigest, size: u64, current: bool, nar: bool, exact: bool) {
        let object = self.objects.entry(id.clone()).or_default();
        let conflict = object.size.bytes().filter(|s| *s != size);
        if exact {
            object.size = Size::Confirmed(size);
        } else if !matches!(object.size, Size::Confirmed(_)) {
            object.size = Size::Declared(size);
        }
        object.current |= current;
        object.nar |= nar;
        if let Some(previous) = conflict {
            self.current_incomplete |= current;
            self.record(
                Failure::new(
                    Reason::Conflict,
                    Operation::Size,
                    id.as_str(),
                    current,
                    None,
                )
                .difference(previous.to_string(), size.to_string()),
            );
        }
    }

    fn enqueue(&mut self, kind: Kind, id: &ContentDigest, required: bool) {
        if required && kind == Kind::Manifest {
            self.required.insert(id.clone());
        }
        let task = (kind, id.to_owned());
        if self.queued.insert(task.clone()) {
            self.pending.push_back(task);
        }
    }

    fn manifest(&mut self, data: Manifest, current: bool) {
        match data {
            Manifest::Index(manifests) => {
                for item in manifests {
                    self.enqueue(Kind::Manifest, &item.digest, true);
                }
            }
            Manifest::Image(layers) => {
                for layer in layers {
                    self.remember(
                        &layer.digest,
                        layer.size,
                        current,
                        layer.media_type == Media::Nar,
                        false,
                    );
                }
            }
        }
    }

    fn production(&mut self, snapshot: &Production) -> Result<(), BuilderError> {
        self.enqueue(Kind::Manifest, snapshot.digest(), true);
        for entry in snapshot.entries.values() {
            // 快照加载已复算签名、唯一归档层和清单摘要。读取实物时按该摘要核对全部字节。
            let manifest = entry
                .manifest
                .as_ref()
                .ok_or_else(|| {
                    inventory_error::ManifestMissing2 {
                        value: entry.narinfo_meta.store_path.to_string(),
                    }
                    .build()
                })
                .context(builder_error::Inventory2)?;
            let size = entry
                .narinfo_meta
                .file_size
                .ok_or_else(|| {
                    inventory_error::SizeMissing2 {
                        value: entry.narinfo_meta.store_path.to_string(),
                    }
                    .build()
                })
                .context(builder_error::Inventory2)?;
            self.archive(
                &ContentDigest::from(&entry.nar_digest),
                size.get(),
                &ContentDigest::from(&manifest.digest),
            );
        }
        Ok(())
    }

    fn archive(&mut self, digest: &ContentDigest, size: u64, manifest: &ContentDigest) {
        self.remember(digest, size, true, true, false);
        self.objects.get_mut(digest).expect("已登记归档").active = true;
        self.enqueue(Kind::Manifest, manifest, true);
    }

    fn accept(&mut self, record: Read, current: bool) {
        match record {
            Read::Head(id, result) => {
                let obj = self.objects.get_mut(&id).expect("只对已登记对象执行 HEAD");
                obj.checked = true;
                let required = !obj.nar || obj.active;
                let active = obj.active || (!obj.nar && obj.current);
                match result {
                    Ok(Some(size)) => self.remember(&id, size, active, false, true),
                    Ok(None) if !required => {}
                    Err(error) => self.log_failure(
                        Reason::Unverified,
                        Operation::Head,
                        id.as_str(),
                        active,
                        error,
                    ),
                    Ok(None) => self.failure(Reason::Absent, Operation::Head, id.as_str(), active),
                }
            }
            Read::Manifest(id, result) => match result {
                Ok(Some((size, data))) => {
                    self.remember(&id, size, current, false, true);
                    self.manifest(data, current);
                }
                Ok(None) => {
                    self.missing.insert(id);
                }
                Err(error) => self.log_failure(
                    Reason::Invalid,
                    Operation::Manifest,
                    id.as_str(),
                    current,
                    error,
                ),
            },
        }
    }

    async fn drain(&mut self, oci: &Client, current: bool) {
        for head in [false, true] {
            if head {
                let ids = self
                    .objects
                    .iter()
                    .filter(|(_, o)| !matches!(o.size, Size::Confirmed(_)) && !o.checked)
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>();
                for id in ids {
                    self.enqueue(Kind::Head, &id, true)
                }
            }
            let mut running = FuturesUnordered::new();
            loop {
                let remaining = oci.remaining_requests().unwrap_or(CONCURRENCY);
                while running.len() < CONCURRENCY.min(remaining) {
                    let Some(task) = self.pending.pop_front() else {
                        break;
                    };
                    running.push(read(oci, task));
                }
                let Some(result) = running.next().await else {
                    if !self.pending.is_empty() {
                        self.failure(Reason::Budget, Operation::Budget, "", current);
                        self.pending.clear();
                        return;
                    }
                    break;
                };
                self.processed = self.processed.saturating_add(1);
                if self.processed.is_multiple_of(1000) {
                    public_notice!("已处理 {} 个对象", self.processed);
                }
                self.accept(result, current);
            }
        }
    }

    fn report(&self) -> Result<Inventory<'_>, InventoryError> {
        let mut categories = [
            Category::empty('A', "当前生产索引引用的 NAR"),
            Category::empty('B', "其他可读取 NAR（历史、待删除或尚未发布）"),
            Category::empty('C', "生产快照、受控清单与配置"),
            Category::empty('D', "历史及其他可枚举内容与元数据"),
        ];
        for obj in self.objects.values() {
            let Size::Confirmed(bytes) = obj.size else {
                continue;
            };
            let index = match obj {
                Object { active: true, .. } => 0,
                Object { nar: true, .. } if !self.current_incomplete => 1,
                Object {
                    current: true,
                    nar: false,
                    ..
                } => 2,
                _ => 3,
            };
            let category = &mut categories[index];
            category.bytes = category
                .bytes
                .checked_add(u128::from(bytes))
                .context(inventory_error::Overflow2)?;
            category.objects = category
                .objects
                .checked_add(1)
                .context(inventory_error::Overflow2)?;
        }
        Ok(Inventory {
            total_bytes: categories
                .iter()
                .map(|c| c.bytes)
                .try_fold(0u128, u128::checked_add)
                .context(inventory_error::Overflow2)?,
            categories,
            complete: self.issues.is_empty(),
            issues: &self.issues,
            failures: &self.failures,
            versions: self.versions,
            requests: None,
            request_budget: None,
        })
    }
}

async fn read(oci: &Client, (kind, id): Task) -> Read {
    match kind {
        Kind::Manifest => {
            let result = async {
                oci.manifests()
                    .get_with_digest(&id)
                    .await
                    .context(builder_error::Oci2)?
                    .map(|raw| {
                        Ok((
                            widen(raw.body().len()),
                            from_slice(raw.body().as_bytes()).context(builder_error::Json2)?,
                        ))
                    })
                    .transpose()
            }
            .await
            .attach();
            Read::Manifest(id, result)
        }
        Kind::Head => {
            let result = oci
                .blobs()
                .head_size(&id)
                .await
                .context(builder_error::Oci2);
            Read::Head(id, result)
        }
    }
}

pub async fn run(
    args: ReadArgs,
    request_budget: NonZeroUsize,
    ctx: &Inputs,
    sealed_summary: Option<&Path>,
) -> Result<(), BuilderError> {
    let (repo, registry, credentials) = args
        .oci
        .authenticated(&args.auth)
        .context(builder_error::Cli2)?;
    let transport = ReqwestTransport::inventory(request_budget.get())
        .context(oci_error::Transport2)
        .context(builder_error::Oci2)?;
    let oci =
        OciClient::read_with_reqwest(&registry, &repo, credentials, transport, ctx.transport())
            .context(builder_error::Oci2)?;
    check_private_package(&oci).await.attach()?;
    let started = timestamp::precise_z(UtcDateTime::now());
    let api = oci.github().context(builder_error::Oci2)?;
    let mut scan = Scan::default();
    let key = ctx.public_key().context(builder_error::Cli2)?.to_owned();
    let initial = match Production::load(&oci, &key, None).await.attach() {
        Ok(snapshot) => {
            scan.production(&snapshot).attach()?;
            scan.drain(&oci, true).await;
            Some(snapshot.digest().to_owned())
        }
        Err(error) => {
            scan.log_failure(Reason::Snapshot, Operation::Inventory, TAG, true, error);
            None
        }
    };
    let current_manifests = scan.required.clone();
    let page = async |number| -> Result<Vec<ContentDigest>, BuilderError> {
        api.version_page(number)
            .await
            .context(builder_error::Oci2)?
            .ok_or_else(|| {
                inventory_error::PackageMissing2
                    .build()
                    .context(builder_error::Inventory2)
            })
    };
    let mut first = None;
    for number in 1..=PAGE_LIMIT {
        let items = match page(number).await.attach() {
            Ok(items) => items,
            Err(error) => {
                scan.log_failure(
                    Reason::Enumeration,
                    Operation::Versions,
                    &number.to_string(),
                    false,
                    error,
                );
                break;
            }
        };
        if number == 1 {
            first = Some(items.clone())
        }
        scan.versions = scan
            .versions
            .checked_add(items.len())
            .context(inventory_error::Overflow2)
            .context(builder_error::Inventory2)?;
        for id in &items {
            scan.enqueue(Kind::Manifest, id, true);
        }
        if items.len() < 100 {
            break;
        }
        if number == PAGE_LIMIT {
            scan.failure(Reason::Limit, Operation::Versions, "", false)
        }
    }
    scan.drain(&oci, false).await;
    for id in scan
        .required
        .intersection(&scan.missing)
        .cloned()
        .collect::<Vec<_>>()
    {
        scan.failure(
            Reason::Unreadable,
            Operation::Manifest,
            id.as_str(),
            current_manifests.contains(&id),
        )
    }
    if let Some(digest) = initial {
        let latest = oci
            .manifests()
            .get_with_digest(&INDEX_TAG)
            .await
            .attach()
            .map(|response| response.map(|raw| raw.into_digest()))
            .context(builder_error::Oci2);
        scan.check_snapshot(&digest, latest, TAG);
    }
    if let Some(items) = first {
        scan.check_snapshot(&items, page(1).await.attach().map(Some), "1");
    }
    let mut inventory = scan.report().context(builder_error::Inventory2)?;
    if let Some(remaining) = oci.remaining_requests() {
        inventory.request_budget = Some(request_budget);
        inventory.requests = Some(
            request_budget
                .get()
                .checked_sub(remaining)
                .context(inventory_error::Budget2)
                .context(builder_error::Inventory2)?,
        );
    }
    let report = Report {
        repository: &repo,
        started_at: started,
        measured_at: timestamp::precise_z(UtcDateTime::now()),
        inventory,
    };
    let bytes = to_vec_pretty(&report)
        .context(json_error::Encode2)
        .context(builder_error::Json2)?;
    if let Some(summary) = sealed_summary {
        let run = Run::new(ctx, Some(repo.clone()), None).context(builder_error::Artifact2)?;
        deliver_as(&run, Purpose::Inventory, &args.output, &bytes)
            .context(builder_error::Artifact2)?;
        append(summary, &report.summary()).attach()?;
    } else {
        fs::write(args.output, bytes)
            .await
            .context(builder_error::Io2)?;
    }
    if let Some(failures) = Failures::from_vec(scan.failures) {
        return Err(inventory_error::Incomplete2 { value: failures }
            .build()
            .context(builder_error::Inventory2));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use nixcache_core::json::from_str;
    use nixcache_ghcr::{RegistryCredentials, manifest::INITIAL_MARKER};
    use serde_json::to_string;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::*;
    use crate::cli::{Cli, Commands};

    #[test]
    fn public_inventory_summary_contains_only_observed_totals_and_fixed_reasons() {
        let mut scan = Scan::default();
        for incomplete in [false, true] {
            if incomplete {
                scan.issues.insert(Reason::Invalid);
            }
            let report = Report {
                repository: "private-repository",
                started_at: "2026-12-02T23:59:00Z".into(),
                measured_at: "2026-12-03T00:00:00Z".into(),
                inventory: scan.report().unwrap(),
            };
            let text = report.summary();
            assert!(text.contains("GHCR 可核算占用<sup>1, 2</sup>"));
            assert!(text.contains("**0 KB**") && text.contains("当前生产索引引用的 NAR|0 KB"));
            assert!(text.contains("2026-12-02T23:59:00Z 至 2026-12-03T00:00:00Z"));
            assert!(!text.contains(report.repository));
            assert_eq!(text.contains("统计不完整"), incomplete);
            assert_eq!(text.contains("元数据读取或校验失败"), incomplete);
            assert_eq!(text.matches("<br>").count(), 1);
            assert!(text.ends_with("</sub>\n"));
        }
    }

    #[tokio::test]
    async fn history_heads_and_final_check_share_the_configured_budget() {
        // 复现生产上同一批 HEAD 只有前三次请求能发出的情形，服务端索引始终不变。
        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(200).insert_header("Content-Length", "1"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"layers":[]}"#))
            .mount(&server)
            .await;
        // 九个对象跨两批。仅当足够再读一次清单时，报告才完整。
        for limit in [3, 9, 10] {
            let cli = Cli::try_parse_from([
                "builder",
                "inventory",
                "--repo",
                "owner/repo",
                "--output",
                "unused",
                "--request-budget",
                &limit.to_string(),
            ])
            .unwrap();
            let Commands::Inventory { request_budget, .. } = cli.command else {
                unreachable!()
            };
            let transport = ReqwestTransport::inventory(request_budget.get()).unwrap();
            let client = Client::read_with_transport(
                &server.address().to_string(),
                &"test/cache".parse().unwrap(),
                RegistryCredentials::anonymous(),
                transport,
                Default::default(),
            )
            .unwrap();
            let mut scan = Scan {
                // 按实际 HTTP 请求扣减预算，逻辑对象数不占用请求额度。
                processed: 30_000,
                ..Default::default()
            };
            for i in 0..9 {
                scan.objects.insert(
                    ContentDigest::parse(&format!("sha256:{i:064x}")).unwrap(),
                    Object {
                        nar: true,
                        ..Default::default()
                    },
                );
            }
            scan.drain(&client, false).await;
            let result = client
                .manifests()
                .get_with_digest(&INITIAL_MARKER)
                .await
                .map(|v| v.map(|raw| raw.into_body()))
                .context(builder_error::Oci2);
            scan.check_snapshot(
                &r#"{"layers":[]}"#.to_owned(),
                result,
                "nixcache-initialized",
            );
            let report = scan.report().unwrap();
            assert_eq!(report.complete, limit == 10);
            assert_eq!(report.categories[1].objects, limit.min(9));
            if limit < 10 {
                assert_eq!(*report.issues, BTreeSet::from([Reason::Budget]));
            }
        }
    }

    #[test]
    fn snapshot_change_is_distinct_from_a_failed_read() {
        let mut scan = Scan::default();
        scan.check_snapshot(&"initial", Ok(Some("changed")), "nixcache-initialized");
        scan.check_snapshot(
            &"initial",
            Err(inventory_error::PackageMissing2
                .build()
                .context(builder_error::Inventory2)),
            "1",
        );
        let report = scan.report().unwrap();
        assert!(!report.complete);
        assert_eq!(report.failures[0].reason, Reason::Changed);
        assert_eq!(report.failures[1].reason, Reason::Recheck);
    }

    #[test]
    fn production_wins_and_history_cannot_resurrect_deleted_blobs() {
        let id = ContentDigest::from_bytes(b"nar");
        let old = ContentDigest::from_bytes(b"old");
        let mut scan = Scan::default();
        scan.archive(&id, 20, &old);
        scan.accept(Read::Head(id.clone(), Ok(Some(20))), true);
        scan.remember(&old, 100, false, true, false);
        scan.accept(Read::Head(old, Ok(None)), false);
        scan.remember(&id, 20, false, true, false);
        let report = scan.report().unwrap();
        assert_eq!(report.total_bytes, 20);
        assert_eq!(report.categories[0].objects, 1);
        assert!(report.complete);
        scan.remember(&id, 21, false, true, false);
        assert!(!scan.report().unwrap().complete);
        assert_eq!(scan.report().unwrap().total_bytes, 20);
    }

    #[test]
    fn inventory_distinguishes_index_and_manifest_before_scanning() {
        let descriptor = format!(
            r#"{{"mediaType":"application/vnd.oci.image.config.v1+json","size":2,"digest":"{}"}}"#,
            ContentDigest::from_bytes(b"{}")
        );
        let valid = format!(r#"{{"layers":[],"config":{descriptor}}}"#);
        assert!(matches!(
            from_str::<Manifest>(&valid),
            Ok(Manifest::Image(_))
        ));
        for raw in [
            r#"{"layers":[]}"#,
            r#"{"manifests":[],"config":null}"#,
            r#"{"manifests":[],"layers":[]}"#,
            r#"{"manifests":[],"manifests":[]}"#,
        ] {
            assert!(from_str::<Manifest>(raw).is_err());
        }
    }

    #[test]
    fn distinct_conflicts_keep_each_digest_and_both_sizes() {
        let mut scan = Scan::default();
        let a = ContentDigest::from_bytes(b"a");
        let b = ContentDigest::from_bytes(b"b");
        for (digest, expected, actual) in [(&a, 22, 23), (&b, 30, 34)] {
            scan.remember(digest, expected, true, true, false);
            scan.remember(digest, actual, true, true, true);
        }
        let report = scan.report().unwrap();
        assert_eq!(report.issues.len(), 1);
        assert_eq!(report.failures.len(), 2);
        #[derive(Deserialize)]
        struct Difference {
            reference: ContentDigest,
            expected: String,
            actual: String,
        }
        let records: Vec<Difference> = from_str(&to_string(report.failures).unwrap()).unwrap();
        for (record, digest, expected, actual) in
            [(&records[0], a, "22", "23"), (&records[1], b, "30", "34")]
        {
            assert_eq!(record.reference, digest);
            assert_eq!(record.expected, expected);
            assert_eq!(record.actual, actual);
        }
    }
}
