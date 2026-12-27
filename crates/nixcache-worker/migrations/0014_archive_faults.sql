-- 同一归档只保留首份确证依据。隔离不修改生产条目、引用和上传时间，到期随归档回收。
CREATE TABLE archive_faults (
    digest TEXT PRIMARY KEY REFERENCES archives(digest) ON DELETE CASCADE,
    manifest_digest TEXT NOT NULL,
    compressed_size INTEGER NOT NULL,
    blob_missing INTEGER NOT NULL,
    manifest_missing INTEGER NOT NULL,
    source_run TEXT NOT NULL,
    source_attempt TEXT NOT NULL,
    snapshot_round TEXT NOT NULL,
    snapshot_digest TEXT NOT NULL,
    frozen_at INTEGER NOT NULL,
    confirmed_at INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK (blob_missing OR manifest_missing)
) STRICT, WITHOUT ROWID;

-- 用账本的归档索引定位全部跨平台共享路径，沿用原有增量游标通知读者。
CREATE TRIGGER isolate_archive AFTER INSERT ON archive_faults
BEGIN
    INSERT INTO index_changes(store_hash)
    SELECT store_hash FROM upload_ledger WHERE digest = NEW.digest
    ON CONFLICT(store_hash) DO UPDATE SET version = excluded.version;
END;

CREATE VIEW visible_index AS
SELECT p.* FROM production_index p
WHERE NOT EXISTS (
    SELECT 1 FROM archive_faults f WHERE f.digest = p.entry ->> '$.nar_digest'
);
