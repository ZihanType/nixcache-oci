use crate::BuilderError;
use nixcache_core::SystemArch;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProductionError {
    #[error("冻结生产清单、基线或账本更新时间不匹配")]
    PlanManifest,
    #[error("冻结清单与选定的私有归档或变化范围不符")]
    PlanSelection,
    #[error("缺少指定生产快照，请核实访问权限和包状态")]
    MissingSnapshot,
    #[error("续期批次与生产清单不符")]
    RenewalMismatch,
    #[error("上传范围、清单或压缩大小不符")]
    UploadMismatch,
    #[error("修复候选与原始签名内容或引用冲突")]
    RepairConflict,
    #[error("同一路径的原始内容或引用冲突")]
    ContentConflict,
    #[error("原清单缺失")]
    MissingManifest,
    #[error("共享归档身份冲突")]
    SharedArchiveConflict,
    #[error("官方签名失效")]
    OfficialSignature,
    #[error("私有清单未核实，不接受同路径的官方免传证明")]
    UnverifiedPrivate,
    #[error("官方路径原始内容或引用冲突")]
    OfficialConflict,
    #[error("私有与官方路径的原始内容或引用冲突")]
    PrivateConflict,
    #[error("不能发布或续期仍隔离的路径")]
    Quarantined,
    #[error("续期路径缺少已选归档")]
    MissingSelection,
    #[error("解除隔离前路径清单未核实")]
    UnverifiedManifest,
    #[error("生产快照已改变，拒绝覆盖")]
    ConcurrentCommit,
    #[error("核实现有生产索引需要 --public-key")]
    MissingKey,
    #[error("生产索引签名公钥不符")]
    WrongKey,
    #[error("缺少上传时间账本")]
    MissingLedger,
    #[error("核实缺失正文需要 --public-key")]
    MissingArchiveKey,
    #[error("缺失正文的原始签名不符")]
    ArchiveSignature,
    #[error("核实分片需要 --public-key")]
    MissingShardKey,
    #[error("缺少路径清单身份")]
    ManifestIdentity,
    #[error("生产条目的签名、路径或压缩身份不符")]
    EntryIdentity,
    #[error("生产索引与上传时间账本范围不符")]
    LedgerScope,
    #[error("缺少受控路径清单")]
    MissingPathManifest,
    #[error("共享归档的原始内容或压缩大小冲突")]
    SharedContentConflict,
    #[error("生产条目缺少对应的上传时间或受控归档")]
    MissingArchive,
    #[error("生产快照含有不可达的官方证明")]
    UnreachableEvidence,
    #[error("私有依赖完整路径不符")]
    PrivatePath,
    #[error("生产索引缺少完整的依赖路径")]
    MissingDependency,
    #[error("官方依赖完整路径不符")]
    OfficialPath,
    #[error("官方依赖签名不符")]
    DependencySignature,
    #[error("签名私钥与独立指定的可信公钥不匹配")]
    SigningKey,
    #[error("缺少测试路径")]
    MissingFixture,
    #[error("复用内容不符")]
    FixtureConflict,
}

#[derive(Debug, Error)]
pub enum ReceiptError {
    #[error("回执私有归档计数溢出")]
    CountOverflow,
    #[error("content conflict for {system} {path}, expected {expected}, actual {actual}")]
    Conflict {
        system: SystemArch,
        path: String,
        expected: String,
        actual: String,
    },
    #[error("invalid SHA256 in captured metadata")]
    CapturedDigest,
    #[error("invalid path, references or raw NAR size")]
    Metadata,
    #[error("invalid Nix signature for raw NAR and references")]
    Signature,
    #[error("compressed file metadata disagrees with OCI descriptor")]
    Compression,
    #[error("capture outcome count mismatch")]
    OutcomeCount,
    #[error("untrusted public key or changed build input; rerun all jobs")]
    Identity,
    #[error("捕获集合缺少依赖或引用了独立探针")]
    Dependency,
    #[error("缺少私有归档身份")]
    MissingArchive,
    #[error("私有归档、签名或清单身份不符")]
    ArchiveIdentity,
    #[error("missing official evidence")]
    MissingProof,
    #[error("unexpected source platform")]
    Source,
    #[error("missing capture outcome")]
    MissingOutcome,
    #[error("duplicate captured hash")]
    Duplicate,
    #[error("回执包含范围外的私有归档")]
    ExtraPrivate,
    #[error("探针必须是本轮独立的私有候选")]
    ProbeCandidate,
    #[error("probe must be independent and have no references")]
    ProbeReferences,
    #[error("invalid partial build evidence")]
    Partial,
    #[error("invalid capture scope or missing roots")]
    Scope,
    #[error("missing runtime dependency")]
    MissingDependency,
    #[error("runtime closure incomplete")]
    IncompleteClosure,
    #[error("capture roots incomplete")]
    MissingRoots,
    #[error("conflicting receipts for the same store hash")]
    ConflictAcrossReceipts,
}

#[derive(Debug, Error)]
pub enum InitializationError {
    #[error("无法核实缓存包初始化标记，请核对目标并运行 nixcache init")]
    MissingMarker,
    #[error("索引重建尚未验收，构建、发布、修复和回收已暂停")]
    Paused,
    #[error("缺少生产清单")]
    MissingProduction,
    #[error("缺少生产账本")]
    MissingLedger,
    #[error("无法确认 GHCR 已拒绝匿名拉取，停止访问")]
    AnonymousAccess,
    #[error("已有版本且缺少初始化标记，请核对缓存包和切换步骤")]
    Nonempty,
    #[error("无法核实新写入的缓存包初始化标记")]
    MarkerWrite,
    #[error("无法核实空缓存包")]
    EmptyUnverified,
    #[error("缓存包中已有其他版本，不能重置生产索引")]
    OtherVersions,
    #[error("无法核实初始化标记版本")]
    MarkerVersion,
    #[error("生产入口已被其他任务初始化")]
    Concurrent,
}

#[derive(Debug, Error)]
pub enum RebuildError {
    #[error("重建的归档或清单计数溢出")]
    CountOverflow,
    #[error("重建未通过，请核实包版本、归档及探针")]
    Failed(#[source] Box<BuilderError>),
    #[error("注册表标签与枚举结果不符")]
    TagMismatch,
    #[error("枚举版本已不可读")]
    Unreadable,
    #[error("缺少清单")]
    MissingManifest,
    #[error("缺少压缩大小")]
    MissingSize,
    #[error("没有可用探针")]
    MissingProbe,
    #[error("无法回读探针")]
    ReadProbe,
    #[error("枚举期间包版本发生变化")]
    InventoryChanged,
    #[error("生产入口已由其他任务创建")]
    Concurrent,
    #[error("回读的生产入口已变更")]
    PublishedChanged,
    #[error("探针校验期间生产入口已改变")]
    ProbeChanged,
}

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("解压归档失败，{0}")]
    Decode(#[source] std::io::Error),
    #[error("缺少压缩大小")]
    MissingSize,
    #[error("归档解压后超长")]
    Overflow,
    #[error("归档原始内容与签名元数据不符")]
    ContentConflict,
    #[error("共享归档的内容元数据不一致")]
    SharedMetadata,
    #[error("运行时闭包过大")]
    ClosureTooLarge,
    #[error("原快照缺少验收探针")]
    MissingProbe,
    #[error("跨平台共享归档过大")]
    SharedTooLarge,
    #[error("归档响应不完整")]
    Truncated,
    #[error("归档压缩大小不匹配")]
    SizeConflict,
    #[error("下载计量溢出")]
    DownloadOverflow,
}

#[derive(Debug, Error)]
pub enum VerificationError {
    #[error("验收路径反向引用超过依赖数")]
    DependencyCount,
    #[error("缺少运行依赖")]
    MissingDependency,
    #[error("验收路径不符")]
    Path,
    #[error("恢复归档大小不符")]
    RestoredSize,
    #[error("恢复内容不符")]
    Content,
    #[error("缺少独立探针")]
    MissingProbe,
    #[error("没有可验收的根产物")]
    MissingRoots,
    #[error("closure size mismatch")]
    ClosureSize,
    #[error("missing path")]
    MissingPath,
    #[error("downloaded NAR hash, size or references differ")]
    NarMismatch,
}

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("归档上传字节总量溢出")]
    UploadedBytesOverflow,
    #[error("压缩归档不能为空")]
    EmptyArchive,
    #[error("本轮上传尝试次数已耗尽")]
    Exhausted,
    #[error("路径清单需要签名密钥")]
    MissingKey,
    #[error("缺少清单摘要")]
    MissingDigest,
    #[error("缺少有效的压缩大小")]
    MissingSize,
    #[error("路径查询批量必须大于零")]
    BatchSize,
    #[error("Nix 私钥格式错误")]
    PrivateKeyFormat,
    #[error("Nix 私钥长度错误")]
    PrivateKeyLength,
    #[error("Nix 签名密钥不匹配")]
    KeyMismatch,
    #[error("无法初始化官方缓存请求")]
    OfficialClient,
    #[error("缺少官方缓存来源")]
    MissingSource,
    #[error("无法核实官方缓存状态")]
    OfficialStatus,
    #[error("官方缓存请求未完成")]
    OfficialTransport,
    #[error("list --flake-path requires explicit --attributes")]
    MissingAttributes,
}
