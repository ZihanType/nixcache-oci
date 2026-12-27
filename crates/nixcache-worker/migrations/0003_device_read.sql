-- 各库仅服务一个缓存包。设备授权不参与备份，恢复前清空本表。
CREATE TABLE read_devices (
    name TEXT PRIMARY KEY NOT NULL,
    verifier TEXT NOT NULL UNIQUE,
    registered_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

-- 每条路径只保留最后一次变更的游标。左联生产索引取得当前条目，缺行即移除。
-- AUTOINCREMENT 在删除最后一条路径甚至重建生产索引后也保证游标不会复用。
CREATE TABLE index_changes (
    version INTEGER PRIMARY KEY AUTOINCREMENT,
    store_hash TEXT NOT NULL UNIQUE
) STRICT;
INSERT INTO index_changes(store_hash) SELECT store_hash FROM production_index;

CREATE TRIGGER index_created AFTER INSERT ON production_index
BEGIN
    INSERT INTO index_changes(store_hash) VALUES (NEW.store_hash)
    ON CONFLICT(store_hash) DO UPDATE SET version = excluded.version;
END;

CREATE TRIGGER index_changed AFTER UPDATE OF entry ON production_index
WHEN NEW.entry != OLD.entry
BEGIN
    INSERT INTO index_changes(store_hash) VALUES (NEW.store_hash)
    ON CONFLICT(store_hash) DO UPDATE SET version = excluded.version;
END;

CREATE TRIGGER index_removed AFTER DELETE ON production_index
BEGIN
    INSERT INTO index_changes(store_hash) VALUES (OLD.store_hash)
    ON CONFLICT(store_hash) DO UPDATE SET version = excluded.version;
END;
