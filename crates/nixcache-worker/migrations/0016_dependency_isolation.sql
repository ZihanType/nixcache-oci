-- 隔离时才沿引用反向遍历，平时读取和复用只查主键。每个路径可同时受多个缺失归档影响。
DROP TRIGGER isolate_archive;
DROP VIEW visible_index;

CREATE TABLE isolated_paths (
    store_hash TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES archive_faults(digest) ON DELETE CASCADE,
    PRIMARY KEY (store_hash, digest)
) STRICT, WITHOUT ROWID;

-- 解除单个故障或回收归档时只查对应的隔离记录。
CREATE INDEX isolated_by_archive ON isolated_paths(digest);

-- 只有首次隔离和最后一次解除才改变可见性。沿用原有索引游标，时间账本不变。
CREATE TRIGGER hide_path AFTER INSERT ON isolated_paths
WHEN NOT EXISTS (SELECT 1 FROM isolated_paths WHERE store_hash = NEW.store_hash AND digest != NEW.digest)
 AND EXISTS (SELECT 1 FROM production_index WHERE store_hash = NEW.store_hash)
BEGIN
    INSERT INTO index_changes(store_hash) VALUES(NEW.store_hash)
    ON CONFLICT(store_hash) DO UPDATE SET version = excluded.version;
END;

CREATE VIEW visible_index AS
SELECT p.* FROM production_index p
WHERE NOT EXISTS (SELECT 1 FROM isolated_paths i WHERE i.store_hash = p.store_hash);

-- 借助 SQLite 临时索引查私有反向引用，不为每次正常发布增加持久索引写入。
-- UNION 按归档和路径去重，跨平台共享引用和混合引用环都会结束。
CREATE VIEW fault_dependents AS
WITH RECURSIVE affected(store_hash, digest) AS (
    SELECT l.store_hash, f.digest FROM archive_faults f CROSS JOIN upload_ledger l
    WHERE l.digest = f.digest
    UNION
    SELECT r.store_hash, a.digest FROM affected a CROSS JOIN store_references r
    WHERE r.reference = a.store_hash
    UNION
    SELECT r.store_hash, a.digest FROM affected a CROSS JOIN official_references r
    WHERE r.reference = a.store_hash
)
SELECT store_hash, digest FROM affected;

-- 从已部署的直接隔离升级时，同步撤下已知失效的间接引用方。
INSERT INTO isolated_paths SELECT * FROM fault_dependents;
CREATE TRIGGER isolate_archive AFTER INSERT ON archive_faults
BEGIN
    INSERT INTO isolated_paths SELECT * FROM fault_dependents WHERE digest = NEW.digest;
END;

CREATE VIEW visible_official AS
SELECT o.* FROM official_substitutes o
WHERE NOT EXISTS (SELECT 1 FROM isolated_paths i WHERE i.store_hash = o.store_hash);

-- 已复核的归档只解除自己造成的隔离。其他缺失仍然影响同一路径时不提前通知读者。
CREATE TRIGGER reveal_path AFTER DELETE ON isolated_paths
WHEN NOT EXISTS (SELECT 1 FROM isolated_paths WHERE store_hash = OLD.store_hash)
 AND EXISTS (SELECT 1 FROM production_index WHERE store_hash = OLD.store_hash)
BEGIN
    INSERT INTO index_changes(store_hash) VALUES(OLD.store_hash)
    ON CONFLICT(store_hash) DO UPDATE SET version = excluded.version;
END;

-- 引用方可能先于故障归档被回收。同步清理它的各项隔离，避免后来同一哈希沿用旧状态。
CREATE TRIGGER retire_private_path AFTER DELETE ON production_index
BEGIN
    DELETE FROM isolated_paths WHERE store_hash = OLD.store_hash;
END;
CREATE TRIGGER retire_official_path AFTER DELETE ON official_substitutes
BEGIN
    DELETE FROM isolated_paths WHERE store_hash = OLD.store_hash;
END;
