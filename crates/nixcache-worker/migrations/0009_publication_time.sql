-- 保留期仍按秒计算。可读延迟取索引生效毫秒，来源尝试使用 OIDC 已核实的原发布者。
DROP TRIGGER complete_wait;
CREATE TRIGGER complete_wait INSTEAD OF INSERT ON ready_publications
BEGIN
    INSERT INTO production_index (run_id, run_attempt, store_hash, entry, fingerprint, manifest_digest)
    SELECT NEW.run_id, NEW.run_attempt, NEW.store_hash,
           json_set(NEW.entry, '$.added', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     '$.origin.run_id', CAST(NEW.run_id AS INTEGER),
                     '$.origin.run_attempt', CAST(NEW.run_attempt AS INTEGER)),
           NEW.fingerprint, NEW.manifest_digest
    WHERE NEW.manifest_digest IS NOT NULL;
    INSERT INTO official_substitutes (store_hash, entry, fingerprint)
    SELECT NEW.store_hash, NEW.entry, NEW.fingerprint WHERE NEW.manifest_digest IS NULL;
    DELETE FROM pending_publications
    WHERE run_id = NEW.run_id AND run_attempt = NEW.run_attempt AND store_hash = NEW.store_hash;
END;
