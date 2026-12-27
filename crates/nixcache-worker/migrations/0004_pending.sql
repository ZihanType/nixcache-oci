-- 关闭授权必须与依赖生效串行裁定，避免已完成身份核对的迟到请求在收尾后重新发布。
ALTER TABLE ci_rounds ADD COLUMN closed_at INTEGER;

-- 只登记受信发布请求中验签通过、已核实归档的内容。读取接口仍只查生产索引。
CREATE TABLE pending_publications (
    run_id TEXT NOT NULL,
    run_attempt TEXT NOT NULL,
    store_hash TEXT NOT NULL,
    entry TEXT NOT NULL CHECK (json_valid(entry)),
    fingerprint TEXT NOT NULL,
    manifest_digest TEXT,
    -- 强制取消可能跳过收尾。待发布记录的最长等待沿用归档三天保留窗口，不决定发布后的期限。
    expires_at INTEGER NOT NULL DEFAULT (unixepoch() + 3 * 86400),
    PRIMARY KEY (run_id, run_attempt, store_hash),
    FOREIGN KEY (run_id, run_attempt) REFERENCES ci_rounds
) STRICT, WITHOUT ROWID;

-- 官方签名在各轮之间可离线复核。官方凭据不能作为私有条目读取，也不占用归档和保留账本。
CREATE TABLE official_substitutes (
    store_hash TEXT PRIMARY KEY NOT NULL,
    entry TEXT NOT NULL CHECK (json_valid(entry)),
    fingerprint TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE VIEW ready_publications AS
SELECT run_id, run_attempt, store_hash, entry, fingerprint, manifest_digest FROM production_index
UNION ALL
SELECT NULL, NULL, store_hash, entry, fingerprint, NULL FROM official_substitutes;

-- 按刚就绪的依赖定位等待方。只为暂时缺失的路径写反向索引。
CREATE TABLE waiting_references (
    run_id TEXT NOT NULL,
    run_attempt TEXT NOT NULL,
    dependency TEXT NOT NULL,
    store_hash TEXT NOT NULL,
    PRIMARY KEY (run_id, run_attempt, dependency, store_hash)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER register_wait AFTER INSERT ON pending_publications
BEGIN
    INSERT INTO waiting_references
    SELECT DISTINCT NEW.run_id, NEW.run_attempt, substr(ref.value, 1, 32), NEW.store_hash
    FROM json_each(NEW.entry, '$.narinfo_meta.references') ref
    WHERE '/nix/store/' || ref.value != NEW.entry ->> '$.narinfo_meta.store_path'
      AND NOT EXISTS (
          SELECT 1 FROM production_index
          WHERE store_hash = substr(ref.value, 1, 32)
            AND entry ->> '$.narinfo_meta.store_path' = '/nix/store/' || ref.value
      ) AND NOT EXISTS (
          SELECT 1 FROM official_substitutes
          WHERE store_hash = substr(ref.value, 1, 32)
            AND entry ->> '$.narinfo_meta.store_path' = '/nix/store/' || ref.value
      );
END;

CREATE TRIGGER clear_wait AFTER DELETE ON pending_publications
BEGIN
    DELETE FROM waiting_references
    WHERE run_id = OLD.run_id AND run_attempt = OLD.run_attempt AND store_hash = OLD.store_hash
      AND dependency IN (
          SELECT substr(value, 1, 32) FROM json_each(OLD.entry, '$.narinfo_meta.references')
      );
END;

-- 只有受信 Worker 独立验证过的官方证明可以省略归档。两类条目使用同一闭包条件。
CREATE TRIGGER complete_wait INSTEAD OF INSERT ON ready_publications
BEGIN
    INSERT INTO production_index (run_id, run_attempt, store_hash, entry, fingerprint, manifest_digest)
    SELECT NEW.run_id, NEW.run_attempt, NEW.store_hash,
           json_set(NEW.entry, '$.added', strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
           NEW.fingerprint, NEW.manifest_digest
    WHERE NEW.manifest_digest IS NOT NULL;
    INSERT INTO official_substitutes (store_hash, entry, fingerprint)
    SELECT NEW.store_hash, NEW.entry, NEW.fingerprint WHERE NEW.manifest_digest IS NULL;
    DELETE FROM pending_publications
    WHERE run_id = NEW.run_id AND run_attempt = NEW.run_attempt AND store_hash = NEW.store_hash;
END;

CREATE INDEX pending_expiry ON pending_publications(expires_at);

-- 重跑先封存同一次运行的旧尝试。使用复合主键的运行前缀，不扫描所有构建轮次。
CREATE TRIGGER expire_rounds AFTER INSERT ON ci_rounds
BEGIN
    UPDATE ci_rounds SET closed_at = unixepoch()
    WHERE run_id = NEW.run_id AND closed_at IS NULL
      AND CAST(run_attempt AS INTEGER) < (
          SELECT max(CAST(run_attempt AS INTEGER)) FROM ci_rounds WHERE run_id = NEW.run_id
      );
    DELETE FROM pending_publications WHERE expires_at <= unixepoch();
END;

CREATE TRIGGER expire_unpublished AFTER UPDATE OF closed_at ON ci_rounds
WHEN NEW.closed_at IS NOT NULL
BEGIN
    DELETE FROM pending_publications WHERE run_id = NEW.run_id AND run_attempt = NEW.run_attempt;
END;
