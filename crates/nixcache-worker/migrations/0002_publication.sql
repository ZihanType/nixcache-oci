-- 新服务的 0001 只提供空索引读取。由生产索引的主键串行裁定并发发布。
ALTER TABLE production_index ADD COLUMN fingerprint TEXT;
ALTER TABLE production_index ADD COLUMN run_id TEXT;
ALTER TABLE production_index ADD COLUMN run_attempt TEXT;
ALTER TABLE production_index ADD COLUMN manifest_digest TEXT;

CREATE TABLE archives (
    digest TEXT PRIMARY KEY NOT NULL,
    compressed_size INTEGER NOT NULL CHECK (compressed_size > 0),
    manifest_digest TEXT NOT NULL
) STRICT;

CREATE TABLE upload_ledger (
    store_hash TEXT PRIMARY KEY REFERENCES production_index(store_hash) ON DELETE CASCADE,
    digest TEXT NOT NULL REFERENCES archives(digest),
    retained_at INTEGER NOT NULL,
    -- Q8 从首次发布或统一续期起计算三天，以 UTC 秒为单位。
    retain_until INTEGER GENERATED ALWAYS AS (retained_at + 3 * 86400) VIRTUAL
) STRICT;

CREATE INDEX ledger_by_archive ON upload_ledger(digest);

CREATE TABLE store_references (
    store_hash TEXT NOT NULL REFERENCES production_index(store_hash) ON DELETE CASCADE,
    reference TEXT NOT NULL,
    PRIMARY KEY (store_hash, reference)
) STRICT, WITHOUT ROWID;

-- 每次真正新增条目才写入相应的账本和引用。失败回滚整条语句，不会暴露半份产物。
CREATE TRIGGER publish_entry AFTER INSERT ON production_index
BEGIN
    SELECT CASE WHEN EXISTS (
        SELECT 1 FROM archives WHERE digest = NEW.entry ->> '$.nar_digest'
          AND (compressed_size != NEW.entry ->> '$.narinfo_meta.file_size'
               OR manifest_digest != NEW.manifest_digest)
    ) THEN RAISE(ABORT, 'archive conflict') END;
    INSERT INTO archives (digest, compressed_size, manifest_digest)
    VALUES (NEW.entry ->> '$.nar_digest', NEW.entry ->> '$.narinfo_meta.file_size', NEW.manifest_digest)
    ON CONFLICT(digest) DO NOTHING;
    INSERT INTO upload_ledger (store_hash, digest, retained_at)
    VALUES (NEW.store_hash, NEW.entry ->> '$.nar_digest', unixepoch());
    INSERT INTO store_references (store_hash, reference)
    SELECT DISTINCT NEW.store_hash, substr(value, 1, 32)
    FROM json_each(NEW.entry, '$.narinfo_meta.references');
END;

-- 同轮各平台对同一内容的重复交付属于一次操作。仅冲突时保存双方完整的 Nix 指纹。
CREATE TABLE publication_operations (
    run_id TEXT NOT NULL,
    run_attempt TEXT NOT NULL,
    store_hash TEXT NOT NULL,
    content_id TEXT NOT NULL,
    accepted TEXT,
    submitted TEXT,
    PRIMARY KEY (run_id, run_attempt, store_hash, content_id),
    CHECK ((accepted IS NULL) = (submitted IS NULL))
) STRICT, WITHOUT ROWID;

CREATE INDEX round_conflicts ON publication_operations(run_id, run_attempt) WHERE accepted IS NOT NULL;
