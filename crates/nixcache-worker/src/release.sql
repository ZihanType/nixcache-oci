-- 从本轮新到达的产物出发，只检查可能被它唤醒的待发布产物。
-- CROSS JOIN 保证先取当前节点，再按反向索引查它的等待方。UNION 去重保证遇环结束。
WITH RECURSIVE
affected(store_hash) AS (
    SELECT ?3 FROM ci_rounds WHERE ?3 IS NOT NULL AND run_id = ?1 AND run_attempt = ?2 AND closed_at IS NULL
    UNION
    -- 补传可能同时恢复共用归档的路径、官方证明和引用环。它们原来已有索引记录，
    -- 不一定在缺依赖队列中。只在实际解除或换版的事务内重新核对同轮未发布产物。
    SELECT p.store_hash FROM pending_publications p JOIN ci_rounds r USING(run_id, run_attempt)
    WHERE ?3 IS NULL AND changes() > 0 AND p.run_id = ?1 AND p.run_attempt = ?2 AND r.closed_at IS NULL
    UNION
    SELECT w.store_hash FROM affected a CROSS JOIN waiting_references w
      ON w.run_id = ?1 AND w.run_attempt = ?2 AND w.dependency = a.store_hash
),
candidates AS MATERIALIZED (
    SELECT p.* FROM affected a CROSS JOIN pending_publications p
    WHERE p.run_id = ?1 AND p.run_attempt = ?2 AND p.store_hash = a.store_hash
      AND p.expires_at > unixepoch()
      AND NOT EXISTS (SELECT 1 FROM production_index WHERE store_hash = p.store_hash)
      AND NOT EXISTS (SELECT 1 FROM official_substitutes WHERE store_hash = p.store_hash)
),
-- 先找缺失外部依赖的节点，沿反向引用标出受影响的整组产物。
-- 关联查询分别走私有与官方主键，避免 SQLite 为联合视图扫描两张完整表。
blocked(store_hash) AS (
    SELECT c.store_hash FROM candidates c JOIN archive_faults f ON f.digest = c.entry ->> '$.nar_digest'
    UNION
    SELECT c.store_hash FROM candidates c, json_each(c.entry, '$.narinfo_meta.references') ref
    WHERE NOT EXISTS (
        SELECT 1 FROM visible_index
        WHERE store_hash = substr(ref.value, 1, 32)
          AND entry ->> '$.narinfo_meta.store_path' = '/nix/store/' || ref.value
    ) AND NOT EXISTS (
        SELECT 1 FROM visible_official
        WHERE store_hash = substr(ref.value, 1, 32)
          AND entry ->> '$.narinfo_meta.store_path' = '/nix/store/' || ref.value
    ) AND NOT EXISTS (
        SELECT 1 FROM candidates
        WHERE store_hash = substr(ref.value, 1, 32)
          AND entry ->> '$.narinfo_meta.store_path' = '/nix/store/' || ref.value
    )
    UNION
    SELECT w.store_hash FROM blocked b CROSS JOIN waiting_references w
      ON w.run_id = ?1 AND w.run_attempt = ?2 AND w.dependency = b.store_hash
)
INSERT INTO ready_publications (store_hash, entry, fingerprint, run_id, run_attempt, manifest_digest)
SELECT store_hash, entry, fingerprint, run_id, run_attempt, manifest_digest
FROM candidates WHERE store_hash NOT IN (SELECT store_hash FROM blocked)
