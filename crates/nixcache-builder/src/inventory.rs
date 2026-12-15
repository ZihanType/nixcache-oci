// 统计路径独立于索引写入。兼容历史元数据，始终通过 HEAD 核实归档，不下载 NAR。
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    num::NonZeroUsize,
};

use chrono::Utc;
use futures_util::{StreamExt, stream};
use nixcache_cli::DEFAULT_NIXCACHE_REPO;
use nixcache_core::SystemArch;
use nixcache_oci::{
    ContentDigest, GitHubPackagesClient, OciClient, OciError, RegistryKind, TransportError,
    UPLOAD_LEDGER_ANNOTATION,
};
use nixcache_oci_backend::{ReqwestTransport, create_tokio_reqwest_client};
use nixcache_utils::ZstdCodec;
use serde_json::{Value, from_slice, json, to_vec_pretty};
use tokio::fs;

use crate::{
    BuilderError,
    cli::ReadArgs,
    nix::filter::NixPathInfoItem,
    progress::Progress,
    receipt::{check_entry, content, trust},
    retention::{Snapshot, invalid},
};

// 每页 100 项，沿用历史枚举和同时在途的请求上限。
const PAGE_LIMIT: usize = 200;
const CONCURRENCY: usize = 8;
type Client = OciClient<ReqwestTransport>;

pub async fn probe(
    args: ReadArgs,
    system: &str,
    suffix: &str,
    max_bytes: u64,
) -> Result<(), BuilderError> {
    let (repo, registry) = args.oci.resolve(DEFAULT_NIXCACHE_REPO);
    let oci = create_tokio_reqwest_client(
        &registry,
        &repo,
        args.auth.resolve_credentials().await,
        false,
        Default::default(),
    )?;
    let key = trust(None).await?;
    let system = SystemArch::from(system);
    let snapshot = Snapshot::load(&oci, "cache-index", &Progress::default()).await?;
    let entry = snapshot
        .arches
        .get(&system)
        .and_then(|arch| {
            arch.entries
                .values()
                .filter(|e| {
                    let m = &e.narinfo_meta;
                    !suffix.is_empty()
                        && m.store_path.ends_with(suffix)
                        && m.references.is_empty()
                        && e.nar_size <= max_bytes
                        && m.file_size.is_some_and(|n| n > 0 && n <= max_bytes)
                })
                .max_by_key(|e| &e.added)
        })
        .ok_or_else(|| invalid("no matching probe"))?;
    let m = &entry.narinfo_meta;
    let item = NixPathInfoItem {
        path: m.store_path.clone(),
        nar_hash: m.nar_hash.clone(),
        nar_size: entry.nar_size,
        ..Default::default()
    };
    check_entry(entry, &content(&item)?, key.as_deref(), system)?;
    fs::write(args.output, to_vec_pretty(entry)?).await?;
    Ok(())
}

#[derive(Default)]
struct Object {
    size: Option<u64>,
    exact: bool,
    current: bool,
    nar: bool,
    active: bool,
    checked: bool,
}
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
enum Kind {
    Manifest,
    Metadata,
    Head,
}
type Task = (Kind, String);
#[derive(Default)]
struct Scan {
    objects: HashMap<String, Object>,
    queued: HashSet<Task>,
    pending: VecDeque<Task>,
    required: HashSet<String>,
    missing: HashSet<String>,
    issues: BTreeSet<&'static str>,
    failures: Vec<Value>,
    current_incomplete: bool,
    processed: usize,
    versions: usize,
}

fn digest(value: &Value) -> Result<&str, BuilderError> {
    let text = value.as_str().ok_or_else(|| invalid("missing digest"))?;
    ContentDigest::parse(text)?;
    Ok(text)
}

impl Scan {
    // 只有成功读到的内容不同才能认定发生变化；读不到时保留真正的失败原因。
    fn check_snapshot<T: Eq>(
        &mut self,
        initial: &T,
        result: Result<Option<T>, BuilderError>,
        reference: &str,
    ) {
        match result {
            Ok(Some(value)) if &value == initial => {}
            Ok(Some(_)) => {
                self.failure("扫描期间索引或包版本变化", "consistency", reference, false)
            }
            other => self.log_failure(
                "无法复核生产索引或包版本首页",
                "consistency",
                reference,
                false,
                other.err().as_ref(),
            ),
        }
    }

    fn failure(&mut self, message: &'static str, operation: &str, id: &str, current: bool) {
        self.log_failure(message, operation, id, current, None);
    }

    fn log_failure(
        &mut self,
        message: &'static str,
        operation: &str,
        id: &str,
        current: bool,
        error: Option<&BuilderError>,
    ) {
        // 仅记录固定分类、已校验摘要或页号。包含凭据、签名 URL 和响应体的底层错误不出现在日志中。
        self.current_incomplete |= current;
        let (message, operation) = if matches!(
            error,
            Some(BuilderError::Oci(OciError::Transport(
                TransportError::RequestBudgetExhausted
            )))
        ) {
            ("已达到统计读取预算", "budget")
        } else {
            (message, operation)
        };
        if !self.issues.insert(message) && operation == "budget" {
            return;
        }
        let (stage, status, attempts) = match error {
            Some(BuilderError::Oci(OciError::Transport(TransportError::HttpStatus {
                status,
                ..
            }))) => ("response", Some(status.as_u16()), Some(3)),
            Some(BuilderError::Oci(OciError::Transport(TransportError::InvalidUri { .. }))) => {
                ("redirect", None, None)
            }
            Some(BuilderError::Oci(OciError::Transport(_))) => ("transport", None, None),
            Some(BuilderError::Oci(
                OciError::BlobCheckFailed(s)
                | OciError::BlobDownloadFailed(s)
                | OciError::ManifestFetchFailed(s)
                | OciError::DeletionFailed { status: s, .. },
            )) => ("response", Some(s.as_u16()), Some(1)),
            Some(BuilderError::Oci(OciError::BlobNotFound { .. })) => {
                ("response", Some(404), Some(1))
            }
            Some(BuilderError::Oci(
                OciError::DigestMismatch { .. } | OciError::HeaderDigestMismatch { .. },
            )) => ("digest", None, None),
            Some(BuilderError::Oci(OciError::Compression(_))) => ("decompression", None, None),
            Some(BuilderError::Oci(OciError::SizeLimitExceeded { .. })) => {
                ("size-limit", None, None)
            }
            _ => ("validation", None, None),
        };
        let phase = if current { "production" } else { "history" };
        let failure = json!({"phase":phase,"reason":message,"operation":operation,"reference":id,"current":current,"stage":stage,"status":status,"attempts":attempts});
        if self.failures.len() < 10 {
            eprintln!("[GHCR 统计失败] {failure}");
        }
        self.failures.push(failure);
    }

    fn remember(&mut self, id: &str, size: u64, current: bool, nar: bool, exact: bool) {
        let object = self.objects.entry(id.into()).or_default();
        let conflict = object.size.is_some_and(|s| s != size);
        if exact || !object.exact {
            object.size = Some(size);
        }
        object.exact |= exact;
        object.current |= current;
        object.nar |= nar;
        if conflict {
            self.failure("同一摘要的大小声明不一致", "size", id, current)
        }
    }

    fn enqueue(&mut self, kind: Kind, id: &str, required: bool) {
        if required && kind == Kind::Manifest {
            self.required.insert(id.into());
        }
        let task = (kind, id.to_owned());
        if self.queued.insert(task.clone()) {
            self.pending.push_back(task);
        }
    }

    fn manifest(&mut self, data: &Value, current: bool) -> Result<(), BuilderError> {
        if let Some(items) = data["manifests"].as_array() {
            for item in items {
                self.enqueue(Kind::Manifest, digest(&item["digest"])?, true);
            }
        } else if !data["layers"].is_array() {
            return Err(invalid("invalid OCI manifest"));
        }
        for layer in data
            .get("config")
            .into_iter()
            .chain(data["layers"].as_array().into_iter().flatten())
        {
            let id = digest(&layer["digest"])?;
            let size = layer["size"]
                .as_u64()
                .ok_or_else(|| invalid("missing size"))?;
            let media = layer["mediaType"].as_str().unwrap_or_default();
            self.remember(
                id,
                size,
                current,
                media == "application/vnd.nixcache.nar.v1",
                false,
            );
            match media {
                "application/vnd.nix.cache.root.v7+zstd"
                | "application/vnd.nix.cache.root.v8+zstd"
                | "application/vnd.nix.cache.shard.v7+zstd"
                | "application/vnd.nix.cache.shard.v8+zstd"
                | "application/vnd.nixcache.upload-ledger.v1+json+zstd" => {
                    self.enqueue(Kind::Metadata, id, true)
                }
                _ if media.contains("nix")
                    && ["root", "shard", "index", "ledger"]
                        .iter()
                        .any(|s| media.contains(s)) =>
                {
                    return Err(invalid("unsupported cache metadata"));
                }
                _ => {}
            }
        }
        if let Some(ledger) = data["annotations"].get(UPLOAD_LEDGER_ANNOTATION) {
            self.enqueue(Kind::Manifest, digest(ledger)?, true);
        }
        Ok(())
    }

    fn metadata(&mut self, data: &Value, current: bool) -> Result<(), BuilderError> {
        if let Some(items) = data["shards"].as_array() {
            for item in items {
                if item["entry_count"]
                    .as_u64()
                    .ok_or_else(|| invalid("invalid shard"))?
                    > 0
                {
                    self.enqueue(Kind::Metadata, digest(&item["blob_digest"])?, true)
                }
            }
        } else if let Some(entries) = data["entries"].as_object() {
            for entry in entries.values() {
                let id = digest(&entry["nar_digest"])?;
                let obj = self.objects.entry(id.to_owned()).or_default();
                obj.nar = true;
                obj.active |= current;
            }
        } else if let Some(nars) = data["nars"].as_object()
            && data["uploads"].is_object()
        {
            for (id, entry) in nars {
                ContentDigest::parse(id)?;
                self.objects.entry(id.clone()).or_default().nar = true;
                // GC 后历史账本仍然可以指向已回收的受控清单。
                self.enqueue(Kind::Manifest, digest(&entry["manifest_digest"])?, current);
            }
        } else {
            return Err(invalid("unknown cache metadata"));
        }
        Ok(())
    }

    fn accept(
        &mut self,
        (kind, id): Task,
        record: Result<Option<(u64, Value)>, BuilderError>,
        current: bool,
    ) {
        if kind == Kind::Head {
            let obj = self
                .objects
                .get_mut(&id)
                .expect("HEAD is only queued for known objects");
            obj.checked = true;
            let required = !obj.nar || obj.active;
            let active = obj.active || (!obj.nar && obj.current);
            match record {
                Ok(Some((size, _))) => self.remember(&id, size, false, false, true),
                Ok(None) if !required => {}
                Err(error) => {
                    self.log_failure("对象保存大小无法核实", "HEAD", &id, active, Some(&error))
                }
                Ok(None) => self.failure("对象不存在", "HEAD", &id, active),
            }
            return;
        }
        let outcome = match record {
            Ok(Some((size, data))) => {
                self.remember(&id, size, current, false, true);
                if kind == Kind::Manifest {
                    self.manifest(&data, current)
                } else {
                    self.metadata(&data, current)
                }
            }
            Ok(None) => {
                self.missing.insert(id.clone());
                return;
            }
            Err(error) => Err(error),
        };
        if let Err(error) = outcome {
            self.log_failure(
                "元数据读取或校验失败",
                &format!("{kind:?}"),
                &id,
                current,
                Some(&error),
            )
        }
    }

    async fn drain(&mut self, oci: &Client, current: bool) {
        for head in [false, true] {
            if head {
                let ids = self
                    .objects
                    .iter()
                    .filter(|(_, o)| !o.exact && !o.checked)
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>();
                for id in ids {
                    self.enqueue(Kind::Head, &id, true)
                }
            }
            while !self.pending.is_empty() {
                // 一个对象可能多次访问 HTTP。仅按传输层共享的剩余额度调度。
                let remaining = oci.transport().remaining_requests().unwrap_or(CONCURRENCY);
                if remaining == 0 {
                    self.failure("已达到统计读取预算", "budget", "", current);
                    self.pending.clear();
                    return;
                }
                let n = self.pending.len().min(CONCURRENCY).min(remaining);
                self.processed += n;
                if self.processed % 1000 < n {
                    println!("已处理 {} 个对象", self.processed)
                }
                let batch = self.pending.drain(..n).collect::<Vec<_>>();
                let mut results = stream::iter(batch)
                    .map(|task| async move {
                        let record = read(oci, &task).await;
                        (task, record)
                    })
                    .buffer_unordered(CONCURRENCY);
                while let Some((task, result)) = results.next().await {
                    self.accept(task, result, current);
                }
            }
        }
    }

    fn report(&self) -> Value {
        let mut categories = [
            ("A", "当前生产索引引用的 NAR", 0u64, 0usize),
            ("B", "其他可读取 NAR（历史、待删除或尚未发布）", 0, 0),
            ("C", "当前索引、账本及其清单与配置", 0, 0),
            ("D", "历史及其他可枚举内容与元数据", 0, 0),
        ];
        for obj in self.objects.values().filter(|o| o.exact) {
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
            categories[index].2 += obj.size.unwrap_or_default();
            categories[index].3 += 1;
        }
        let total = categories.iter().map(|c| c.2).sum::<u64>();
        let categories=categories.map(|(id,label,bytes,objects)|json!({"id":id,"label":label,"bytes":bytes,"objects":objects}));
        json!({"totalBytes":total,"categories":categories,"complete":self.issues.is_empty(),"issues":self.issues,"failures":self.failures,"versions":self.versions})
    }
}

async fn read(oci: &Client, (kind, id): &Task) -> Result<Option<(u64, Value)>, BuilderError> {
    match kind {
        Kind::Manifest => oci
            .manifests()
            .get_with_digest(id)
            .await?
            .map(|(text, _)| Ok((text.len() as u64, from_slice(text.as_bytes())?)))
            .transpose(),
        Kind::Metadata => {
            let bytes = oci.blobs().get(id).await?;
            let decoded =
                ZstdCodec::decompress_limited(&bytes, oci.limits().max_index_uncompressed_bytes())
                    .map_err(OciError::from)?;
            Ok(Some((bytes.len() as u64, from_slice(&decoded)?)))
        }
        Kind::Head => Ok(oci
            .blobs()
            .head_size(id)
            .await?
            .map(|size| (size, Value::Null))),
    }
}

pub async fn run(args: ReadArgs, request_budget: NonZeroUsize) -> Result<(), BuilderError> {
    let (repo, registry) = args.oci.resolve(DEFAULT_NIXCACHE_REPO);
    let token = args.auth.resolve_token().await;
    let transport = ReqwestTransport::inventory(request_budget.get()).map_err(OciError::from)?;
    let oci = OciClient::with_transport(
        &registry,
        &repo,
        args.auth.credentials_from_token(token.clone()),
        false,
        transport,
        Default::default(),
    )?;
    if oci.kind() != RegistryKind::Ghcr {
        return Err(invalid(
            "inventory requires GHCR package version enumeration",
        ));
    }
    let started = Utc::now();
    let api = GitHubPackagesClient::new(oci.transport().clone(), &token, oci.repo());
    let mut scan = Scan::default();
    let baseline = async || oci.manifests().get_with_digest("cache-index").await;
    let mut initial = None;
    if let Ok(Some((text, id))) = baseline().await {
        scan.queued.insert((Kind::Manifest, id.clone()));
        let value = from_slice(text.as_bytes())
            .map(|v| Some((text.len() as u64, v)))
            .map_err(BuilderError::from);
        scan.accept((Kind::Manifest, id.clone()), value, true);
        initial = Some(id);
        scan.drain(&oci, true).await;
    } else {
        scan.failure("生产索引不可读", "manifest", "cache-index", true)
    }
    let current_manifests = scan.required.clone();
    let page = async |number| -> Result<Vec<String>, BuilderError> {
        let items = api
            .version_page(number)
            .await?
            .ok_or_else(|| invalid("missing package"))?;
        items
            .into_iter()
            .map(|v| {
                ContentDigest::parse(&v.name)?;
                Ok(v.name)
            })
            .collect()
    };
    let mut first = None;
    for number in 1..=PAGE_LIMIT {
        let items = match page(number).await {
            Ok(items) => items,
            Err(error) => {
                scan.log_failure(
                    "包版本未完整枚举",
                    "versions",
                    &number.to_string(),
                    false,
                    Some(&error),
                );
                break;
            }
        };
        if number == 1 {
            first = Some(items.clone())
        }
        scan.versions += items.len();
        for id in &items {
            scan.enqueue(Kind::Manifest, id, true);
        }
        if items.len() < 100 {
            break;
        }
        if number == PAGE_LIMIT {
            scan.failure("达到包版本统计上限", "versions", "", false)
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
            "清单不可读",
            "manifest",
            &id,
            current_manifests.contains(&id),
        )
    }
    if let Some(id) = initial {
        let end = baseline()
            .await
            .map(|v| v.map(|(_, id)| id))
            .map_err(BuilderError::from);
        scan.check_snapshot(&id, end, "cache-index");
    }
    if let Some(items) = first {
        scan.check_snapshot(&items, page(1).await.map(Some), "1");
    }
    let mut inventory = scan.report();
    if let Some(remaining) = oci.transport().remaining_requests() {
        inventory["requestBudget"] = json!(request_budget);
        inventory["requests"] = json!(request_budget.get() - remaining);
    }
    let report = json!({"repository":repo,"startedAt":started,"measuredAt":Utc::now(),"inventory":inventory});
    fs::write(args.output, to_vec_pretty(&report)?).await?;
    if !scan.issues.is_empty() {
        return Err(invalid("incomplete inventory; partial report saved"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::*;
    use crate::cli::{Cli, Commands};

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
        // 九个对象跨两批。仅当足够再读一次索引时，报告才完整。
        for limit in [3, 9, 10] {
            let cli = Cli::try_parse_from([
                "builder",
                "inventory",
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
            let client = Client::with_transport(
                &server.address().to_string(),
                "test/cache",
                "",
                false,
                transport,
                Default::default(),
            )
            .unwrap();
            let mut scan = Scan {
                // 逻辑对象数不能触发旧版三万次上限。
                processed: 30_000,
                ..Default::default()
            };
            for i in 0..9 {
                scan.objects.insert(
                    format!("sha256:{i:064x}"),
                    Object {
                        nar: true,
                        ..Default::default()
                    },
                );
            }
            scan.drain(&client, false).await;
            let result = client
                .manifests()
                .get_with_digest("cache-index")
                .await
                .map(|v| v.map(|(text, _)| text))
                .map_err(BuilderError::from);
            scan.check_snapshot(&r#"{"layers":[]}"#.to_owned(), result, "cache-index");
            let report = scan.report();
            assert_eq!(report["complete"], limit == 10);
            assert_eq!(report["categories"][1]["objects"], limit.min(9));
            if limit < 10 {
                assert_eq!(report["issues"], json!(["已达到统计读取预算"]));
            }
        }
    }

    #[test]
    fn snapshot_change_is_distinct_from_a_failed_read() {
        let mut scan = Scan::default();
        scan.check_snapshot(&"initial", Ok(Some("changed")), "cache-index");
        scan.check_snapshot(&"initial", Err(invalid("unavailable")), "1");
        let report = scan.report();
        assert_eq!(report["complete"], false);
        assert_eq!(report["failures"][0]["reason"], "扫描期间索引或包版本变化");
        assert_eq!(
            report["failures"][1]["reason"],
            "无法复核生产索引或包版本首页"
        );
    }

    #[test]
    fn production_wins_and_history_cannot_resurrect_deleted_blobs() {
        let id = format!("sha256:{}", "a".repeat(64));
        let old = format!("sha256:{}", "b".repeat(64));
        let mut scan = Scan::default();
        scan.metadata(
            &json!({"entries":{"x":{"nar_digest":id},"y":{"nar_digest":id}}}),
            true,
        )
        .unwrap();
        scan.accept((Kind::Head, id.clone()), Ok(Some((20, Value::Null))), true);
        scan.metadata(
            &json!({"uploads":{},"nars":{&old:{"manifest_digest":old}}}),
            false,
        )
        .unwrap();
        assert!(!scan.required.contains(&old));
        scan.accept((Kind::Head, old.clone()), Ok(None), false);
        scan.remember(&old, 100, false, true, false);
        scan.remember(&id, 20, false, true, false);
        let report = scan.report();
        assert_eq!(report["totalBytes"], 20);
        assert_eq!(report["categories"][0]["objects"], 1);
        assert_eq!(report["complete"], true);
        scan.remember(&id, 21, false, true, false);
        assert_eq!(scan.report()["complete"], false);
        assert_eq!(scan.report()["totalBytes"], 20);
    }
    #[test]
    fn old_and_current_shards_are_scanned_and_missing_current_nar_is_an_error() {
        let mut scan = Scan::default();
        for version in [7, 8] {
            let id = format!("sha256:{}", version.to_string().repeat(64));
            scan.manifest(&json!({"layers":[{"mediaType":format!("application/vnd.nix.cache.shard.v{version}+zstd"),"digest":id,"size":10}]}),true).unwrap();
            assert!(scan.queued.contains(&(Kind::Metadata, id)));
        }
        let id = format!("sha256:{}", "a".repeat(64));
        scan.metadata(&json!({"entries":{"x":{"nar_digest":id}}}), true)
            .unwrap();
        scan.accept((Kind::Head, id), Ok(None), true);
        assert_eq!(scan.report()["complete"], false);
    }
}
