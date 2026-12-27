-- 仅供受信构建预检。使用路径主键查隔离和原指纹，不能把依赖缺失作为重发当前归档的授权。
CREATE VIEW publication_isolation AS
SELECT p.store_hash, json_object(
    'fingerprint', p.fingerprint, 'version', c.version,
    'archive', CASE WHEN f.blob_missing THEN
        json_object('entry', json(p.entry), 'manifest_digest', p.manifest_digest)
    END
) AS evidence
FROM ready_publications p
LEFT JOIN index_changes c USING(store_hash)
LEFT JOIN archive_faults f ON f.digest = p.entry ->> '$.nar_digest'
WHERE EXISTS (SELECT 1 FROM isolated_paths i WHERE i.store_hash = p.store_hash);

-- 同指纹换压缩版本时，引用边和条目添加时间不变。新归档独立建账，旧归档留给正常回收。
CREATE TRIGGER switch_archive AFTER UPDATE OF entry ON production_index
WHEN NEW.entry ->> '$.nar_digest' != OLD.entry ->> '$.nar_digest'
BEGIN
    SELECT CASE WHEN NEW.fingerprint != OLD.fingerprint OR EXISTS (
        SELECT 1 FROM archives WHERE digest = NEW.entry ->> '$.nar_digest'
          AND (compressed_size != NEW.entry ->> '$.narinfo_meta.file_size'
               OR manifest_digest != NEW.manifest_digest)
    ) THEN RAISE(ABORT, 'archive conflict') END;
    INSERT INTO archives (digest, compressed_size, manifest_digest)
    VALUES (NEW.entry ->> '$.nar_digest', NEW.entry ->> '$.narinfo_meta.file_size', NEW.manifest_digest)
    ON CONFLICT(digest) DO NOTHING;
    DELETE FROM pending_reclaims WHERE digest = NEW.entry ->> '$.nar_digest';
    UPDATE upload_ledger SET digest = NEW.entry ->> '$.nar_digest', retained_at = unixepoch()
    WHERE store_hash = NEW.store_hash;
    INSERT INTO pending_reclaims(digest, store_paths)
    VALUES (OLD.entry ->> '$.nar_digest', json_array(OLD.entry ->> '$.narinfo_meta.store_path'))
    ON CONFLICT(digest) DO UPDATE SET
        store_paths = json_insert(store_paths, '$[#]', OLD.entry ->> '$.narinfo_meta.store_path');
    -- 共用旧归档的其他路径仍须隔离。从剩余引用重算影响范围，只撤掉不再可达的这一项故障。
    DELETE FROM isolated_paths WHERE digest = OLD.entry ->> '$.nar_digest'
      AND store_hash NOT IN (
          SELECT store_hash FROM fault_dependents WHERE digest = OLD.entry ->> '$.nar_digest'
      );
END;
