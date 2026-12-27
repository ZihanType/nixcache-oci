-- 失败平台也可能已有有效发布。续期整轮成功交付或复用的私有条目，并沿混合引用去重。
WITH RECURSIVE
-- 旧尝试只取同一输入且已关闭的回执明细。先按轮次过滤，再逐批展开，避免每条路径扫描全部批次。
attempts(run_attempt, paths) AS MATERIALIZED (
    SELECT ?2, NULL
    UNION ALL
    SELECT old.run_attempt, source.value FROM json_each(?3) AS source
    JOIN ci_rounds old ON old.run_id = ?1 AND old.run_attempt = source.key
    JOIN ci_rounds current ON current.run_id = ?1 AND current.run_attempt = ?2
    WHERE old.closed_at IS NOT NULL AND old.input_hash = current.input_hash
      AND old.source_ref = current.source_ref
),
carried(run_attempt, store_hash) AS MATERIALIZED (
    SELECT a.run_attempt, path.value FROM attempts a CROSS JOIN json_each(a.paths) AS path
),
selected(store_hash) AS (
    SELECT store_hash FROM publication_operations
    WHERE run_id = ?1 AND run_attempt = ?2 AND accepted IS NULL
    UNION
    SELECT op.store_hash FROM carried c CROSS JOIN publication_operations op
    WHERE op.run_id = ?1 AND op.run_attempt = c.run_attempt AND op.store_hash = c.store_hash
      AND op.accepted IS NULL
    UNION
    -- 官方证明本身没有保留账本。按索引版本排除已撤下或已换内容的私有路径。
    SELECT path.key FROM attempts a CROSS JOIN reuse_batches b
    CROSS JOIN json_each(b.entries) path CROSS JOIN index_changes idx
    WHERE b.run_id = ?1 AND b.run_attempt = a.run_attempt
      AND path.type = 'integer' AND idx.store_hash = path.key AND idx.version = path.value
      AND (a.run_attempt = ?2 OR (a.run_attempt, path.key) IN (SELECT * FROM carried))
    UNION
    SELECT refs.reference FROM selected s CROSS JOIN store_references refs USING (store_hash)
    UNION
    SELECT refs.reference FROM selected s CROSS JOIN official_references refs USING (store_hash)
), renewal AS (
    SELECT renewed_at FROM ci_rounds
    WHERE run_id = ?1 AND run_attempt = ?2 AND renewal_hash = ?4
)
UPDATE upload_ledger SET retained_at = (SELECT renewed_at FROM renewal)
WHERE store_hash IN (SELECT store_hash FROM selected)
  AND retained_at < (SELECT renewed_at FROM renewal)
