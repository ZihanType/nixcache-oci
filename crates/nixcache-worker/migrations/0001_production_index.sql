-- 每行保存一份已发布的签名元数据。按 Store 哈希查找，各平台共用生产索引。
CREATE TABLE production_index (
    store_hash TEXT PRIMARY KEY NOT NULL,
    entry TEXT NOT NULL CHECK (json_valid(entry))
) STRICT;

-- GitHub 只证明工作流和轮次。可信作业首次读取时固定输入与来源，其他平台必须相同。
CREATE TABLE ci_rounds (
    run_id TEXT NOT NULL,
    run_attempt TEXT NOT NULL,
    input_hash TEXT NOT NULL,
    source_ref TEXT NOT NULL,
    PRIMARY KEY (run_id, run_attempt)
) STRICT;
