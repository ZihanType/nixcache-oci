-- 归档身份仍由 archives 唯一保存。移除路径和登记待回收记录在一个事务中生效。
CREATE TABLE pending_reclaims (
    digest TEXT PRIMARY KEY REFERENCES archives(digest) ON DELETE CASCADE,
    store_paths TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(store_paths))
) STRICT;

CREATE TRIGGER stage_reclaim BEFORE DELETE ON production_index
BEGIN
    INSERT INTO pending_reclaims(digest, store_paths)
    VALUES (OLD.entry ->> '$.nar_digest', json_array(OLD.entry ->> '$.narinfo_meta.store_path'))
    ON CONFLICT(digest) DO UPDATE SET
        store_paths = json_insert(store_paths, '$[#]', OLD.entry ->> '$.narinfo_meta.store_path');
END;

-- 上轮中断后同一归档可能再次被发布。取消旧记录，避免重放旧删除任务。
CREATE TRIGGER cancel_reclaim AFTER INSERT ON upload_ledger
BEGIN
    DELETE FROM pending_reclaims WHERE digest = NEW.digest;
END;

-- 同一份待发布归档可以属于多个轮次。按摘要和过期时间核对所有未关闭授权。
CREATE INDEX pending_archive ON pending_publications(entry ->> '$.nar_digest', expires_at)
    WHERE manifest_digest IS NOT NULL;
