use crate::{BuilderError, nix::official::LookupError};
use error2::prelude::*;
use nixcache_core::{NixHash, SystemArch};
use nixcache_ghcr::OciError;

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ProductionError {
    #[error2(display("冻结生产清单、基线或账本更新时间不匹配"))]
    PlanManifest { backtrace: Backtrace },
    #[error2(display("冻结清单与选定的私有归档或变化范围不符"))]
    PlanSelection { backtrace: Backtrace },
    #[error2(display("缺少指定生产快照，请核实访问权限和包状态"))]
    MissingSnapshot { backtrace: Backtrace },
    #[error2(display("续期批次与生产清单不符"))]
    RenewalMismatch { backtrace: Backtrace },
    #[error2(display("上传范围、清单或压缩大小不符"))]
    UploadMismatch { backtrace: Backtrace },
    #[error2(display("修复候选与原始签名内容或引用冲突"))]
    RepairConflict { backtrace: Backtrace },
    #[error2(display("同一路径的原始内容或引用冲突"))]
    ContentConflict { backtrace: Backtrace },
    #[error2(display("原清单缺失"))]
    MissingManifest { backtrace: Backtrace },
    #[error2(display("共享归档身份冲突"))]
    SharedArchiveConflict { backtrace: Backtrace },
    #[error2(display("官方签名失效"))]
    OfficialSignature { backtrace: Backtrace },
    #[error2(display("私有清单未核实，不接受同路径的官方免传证明"))]
    UnverifiedPrivate { backtrace: Backtrace },
    #[error2(display("官方路径原始内容或引用冲突"))]
    OfficialConflict { backtrace: Backtrace },
    #[error2(display("私有与官方路径的原始内容或引用冲突"))]
    PrivateConflict { backtrace: Backtrace },
    #[error2(display("不能发布或续期仍隔离的路径"))]
    Quarantined { backtrace: Backtrace },
    #[error2(display("续期路径缺少已选归档"))]
    MissingSelection { backtrace: Backtrace },
    #[error2(display("解除隔离前路径清单未核实"))]
    UnverifiedManifest { backtrace: Backtrace },
    #[error2(display("生产快照已改变，拒绝覆盖"))]
    ConcurrentCommit { backtrace: Backtrace },
    #[error2(display("核实现有生产索引需要 --public-key"))]
    MissingKey { backtrace: Backtrace },
    #[error2(display("生产索引签名公钥不符"))]
    WrongKey { backtrace: Backtrace },
    #[error2(display("缺少上传时间账本"))]
    MissingLedger { backtrace: Backtrace },
    #[error2(display("缺失正文的原始签名不符"))]
    ArchiveSignature { backtrace: Backtrace },
    #[error2(display("缺少路径清单身份"))]
    ManifestIdentity { backtrace: Backtrace },
    #[error2(display("生产条目的签名、路径或压缩身份不符"))]
    EntryIdentity { backtrace: Backtrace },
    #[error2(display("生产索引与上传时间账本范围不符"))]
    LedgerScope { backtrace: Backtrace },
    #[error2(display("缺少受控路径清单"))]
    MissingPathManifest { backtrace: Backtrace },
    #[error2(display("共享归档的原始内容或压缩大小冲突"))]
    SharedContentConflict { backtrace: Backtrace },
    #[error2(display("生产条目缺少对应的上传时间或受控归档"))]
    MissingArchive { backtrace: Backtrace },
    #[error2(display("生产快照含有不可达的官方证明"))]
    UnreachableEvidence { backtrace: Backtrace },
    #[error2(display("私有依赖完整路径不符"))]
    PrivatePath { backtrace: Backtrace },
    #[error2(display("生产索引缺少完整的依赖路径"))]
    MissingDependency { backtrace: Backtrace },
    #[error2(display("官方依赖完整路径不符"))]
    OfficialPath { backtrace: Backtrace },
    #[error2(display("官方依赖签名不符"))]
    DependencySignature { backtrace: Backtrace },
    #[error2(display("签名私钥与独立指定的可信公钥不匹配"))]
    SigningKey { backtrace: Backtrace },
    #[error2(display("缺少测试路径"))]
    MissingFixture { backtrace: Backtrace },
    #[error2(display("复用内容不符"))]
    FixtureConflict { backtrace: Backtrace },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ReceiptError {
    #[error2(display("回执私有归档计数溢出"))]
    CountOverflow { backtrace: Backtrace },
    #[error2(display(
        "content conflict for {system} {path}, expected {expected}, actual {actual}"
    ))]
    Conflict {
        system: SystemArch,
        path: String,
        expected: String,
        actual: String,
        backtrace: Backtrace,
    },
    #[error2(display("invalid path, references or raw NAR size"))]
    Metadata { backtrace: Backtrace },
    #[error2(display("invalid Nix signature for raw NAR and references"))]
    Signature { backtrace: Backtrace },
    #[error2(display("compressed file metadata disagrees with OCI descriptor"))]
    Compression { backtrace: Backtrace },
    #[error2(display("capture outcome count mismatch"))]
    OutcomeCount { backtrace: Backtrace },
    #[error2(display("untrusted public key or changed build input; rerun all jobs"))]
    Identity { backtrace: Backtrace },
    #[error2(display("捕获集合缺少依赖或引用了独立探针"))]
    Dependency { backtrace: Backtrace },
    #[error2(display("缺少私有归档身份"))]
    MissingArchive { backtrace: Backtrace },
    #[error2(display("私有归档、签名或清单身份不符"))]
    ArchiveIdentity { backtrace: Backtrace },
    #[error2(display("missing official evidence"))]
    MissingProof { backtrace: Backtrace },
    #[error2(display("unexpected source platform"))]
    Source { backtrace: Backtrace },
    #[error2(display("missing capture outcome"))]
    MissingOutcome { backtrace: Backtrace },
    #[error2(display("duplicate captured hash"))]
    Duplicate { backtrace: Backtrace },
    #[error2(display("回执包含范围外的私有归档"))]
    ExtraPrivate { backtrace: Backtrace },
    #[error2(display("探针必须是本轮独立的私有候选"))]
    ProbeCandidate { backtrace: Backtrace },
    #[error2(display("probe must be independent and have no references"))]
    ProbeReferences { backtrace: Backtrace },
    #[error2(display("invalid partial build evidence"))]
    Partial { backtrace: Backtrace },
    #[error2(display("invalid capture scope or missing roots"))]
    Scope { backtrace: Backtrace },
    #[error2(display("missing runtime dependency"))]
    MissingDependency { backtrace: Backtrace },
    #[error2(display("runtime closure incomplete"))]
    IncompleteClosure { backtrace: Backtrace },
    #[error2(display("capture roots incomplete"))]
    MissingRoots { backtrace: Backtrace },
    #[error2(display("conflicting receipts for the same store hash"))]
    ConflictAcrossReceipts { backtrace: Backtrace },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum InitializationError {
    #[error2(display("无法核实缓存包初始化标记，请核对目标并运行 nixcache init"))]
    MissingMarker { backtrace: Backtrace },
    #[error2(display("索引重建尚未验收，构建、发布、修复和回收已暂停"))]
    Paused { backtrace: Backtrace },
    #[error2(display("缺少生产清单"))]
    MissingProduction { backtrace: Backtrace },
    #[error2(display("缺少生产账本"))]
    MissingLedger { backtrace: Backtrace },
    #[error2(display("无法确认 GHCR 已拒绝匿名拉取，停止访问"))]
    AnonymousAccess { backtrace: Backtrace },
    #[error2(display("已有版本且缺少初始化标记，请核对缓存包和切换步骤"))]
    Nonempty { backtrace: Backtrace },
    #[error2(display("无法核实新写入的缓存包初始化标记"))]
    MarkerWrite { backtrace: Backtrace },
    #[error2(display("缓存包中已有其他版本，不能重置生产索引"))]
    OtherVersions { backtrace: Backtrace },
    #[error2(display("无法核实初始化标记版本"))]
    MarkerVersion { backtrace: Backtrace },
    #[error2(display("生产入口已被其他任务初始化"))]
    Concurrent { backtrace: Backtrace },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum RebuildError {
    #[error2(display("重建提交与回查均失败，{source}"))]
    CommitAndRead {
        commit: Box<OciError>,
        source: Box<BuilderError>,
    },
    #[error2(display("重建的归档或清单计数溢出"))]
    CountOverflow { backtrace: Backtrace },
    #[error2(display("重建未通过，请核实包版本、归档及探针"))]
    Failed { source: Box<BuilderError> },
    #[error2(display("注册表标签与枚举结果不符"))]
    TagMismatch { backtrace: Backtrace },
    #[error2(display("枚举版本已不可读"))]
    Unreadable { backtrace: Backtrace },
    #[error2(display("缺少清单"))]
    MissingManifest { backtrace: Backtrace },
    #[error2(display("缺少压缩大小"))]
    MissingSize { backtrace: Backtrace },
    #[error2(display("没有可用探针"))]
    MissingProbe { backtrace: Backtrace },
    #[error2(display("无法回读探针"))]
    ReadProbe { backtrace: Backtrace },
    #[error2(display("枚举期间包版本发生变化"))]
    InventoryChanged { backtrace: Backtrace },
    #[error2(display("生产入口已由其他任务创建"))]
    Concurrent { backtrace: Backtrace },
    #[error2(display("回读的生产入口已变更"))]
    PublishedChanged { backtrace: Backtrace },
    #[error2(display("探针校验期间生产入口已改变"))]
    ProbeChanged { backtrace: Backtrace },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ArchiveError {
    #[error2(display(
        "归档原始内容与签名元数据不符，预期 {expected_size} 字节 {expected_hash}，实测 {actual_size} 字节 {actual_hash}"
    ))]
    NarMismatch {
        expected_size: u64,
        expected_hash: Box<NixHash>,
        actual_size: u64,
        actual_hash: Box<NixHash>,
        backtrace: Backtrace,
    },
    #[error2(display("归档解压后超长，预期 {expected} 字节，至少已读取 {actual} 字节"))]
    Oversized {
        expected: u64,
        actual: u64,
        backtrace: Backtrace,
    },
    #[error2(display("解压归档失败，{source}"))]
    Decode {
        source: std::io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("缺少压缩大小"))]
    MissingSize { backtrace: Backtrace },
    #[error2(display("归档解压后超长"))]
    Overflow { backtrace: Backtrace },
    #[error2(display("归档原始内容与签名元数据不符"))]
    ContentConflict { backtrace: Backtrace },
    #[error2(display("共享归档的内容元数据不一致"))]
    SharedMetadata { backtrace: Backtrace },
    #[error2(display("运行时闭包过大"))]
    ClosureTooLarge { backtrace: Backtrace },
    #[error2(display("原快照缺少验收探针"))]
    MissingProbe { backtrace: Backtrace },
    #[error2(display("跨平台共享归档过大"))]
    SharedTooLarge { backtrace: Backtrace },
    #[error2(display("归档响应不完整"))]
    Truncated { backtrace: Backtrace },
    #[error2(display("归档压缩大小不匹配，预期 {expected} 字节，实测 {actual} 字节"))]
    SizeConflict {
        expected: u64,
        actual: u64,
        backtrace: Backtrace,
    },
    #[error2(display("下载计量溢出"))]
    DownloadOverflow { backtrace: Backtrace },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum VerificationError {
    #[error2(display("验收路径反向引用超过依赖数"))]
    DependencyCount { backtrace: Backtrace },
    #[error2(display("缺少运行依赖"))]
    MissingDependency { backtrace: Backtrace },
    #[error2(display("验收路径不符"))]
    Path { backtrace: Backtrace },
    #[error2(display("恢复归档大小不符"))]
    RestoredSize { backtrace: Backtrace },
    #[error2(display("恢复内容不符"))]
    Content { backtrace: Backtrace },
    #[error2(display("缺少独立探针"))]
    MissingProbe { backtrace: Backtrace },
    #[error2(display("没有可验收的根产物"))]
    MissingRoots { backtrace: Backtrace },
    #[error2(display("closure size mismatch"))]
    ClosureSize { backtrace: Backtrace },
    #[error2(display("missing path"))]
    MissingPath { backtrace: Backtrace },
    #[error2(display("downloaded NAR hash, size or references differ"))]
    NarMismatch { backtrace: Backtrace },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ExportError {
    #[error2(display("归档上传字节总量溢出"))]
    UploadedBytesOverflow { backtrace: Backtrace },
    #[error2(display("压缩归档不能为空"))]
    EmptyArchive { backtrace: Backtrace },
    #[error2(display("本轮上传尝试次数已耗尽"))]
    Exhausted { backtrace: Backtrace },
    #[error2(display("路径清单需要签名密钥"))]
    MissingKey { backtrace: Backtrace },
    #[error2(display("缺少清单摘要"))]
    MissingDigest { backtrace: Backtrace },
    #[error2(display("缺少有效的压缩大小"))]
    MissingSize { backtrace: Backtrace },
    #[error2(display("路径查询批量必须大于零"))]
    BatchSize { backtrace: Backtrace },
    #[error2(display("Nix 私钥格式错误"))]
    PrivateKeyFormat { backtrace: Backtrace },
    #[error2(display("Nix 私钥长度错误"))]
    PrivateKeyLength { backtrace: Backtrace },
    #[error2(display("Nix 签名密钥不匹配"))]
    KeyMismatch { backtrace: Backtrace },
    #[error2(display("无法核实官方缓存，{source}"))]
    Official { source: LookupError },
    #[error2(display("list --flake-path requires explicit --attributes"))]
    MissingAttributes { backtrace: Backtrace },
}
