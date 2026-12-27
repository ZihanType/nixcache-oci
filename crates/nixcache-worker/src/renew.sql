-- 失败平台也可能已有有效发布。续期整轮成功交付或复用的私有条目，并沿混合引用去重。
WITH RECURSIVE selected(store_hash) AS (
    SELECT store_hash FROM publication_operations
    WHERE run_id = ?1 AND run_attempt = ?2 AND accepted IS NULL
    UNION
    -- 旧尝试必须属于相同运行、相同输入的已关闭轮次，且仅取已核验回执中的路径。
    SELECT op.store_hash
    FROM json_each(?3) AS source
    JOIN ci_rounds old ON old.run_id = ?1 AND old.run_attempt = source.key
    JOIN ci_rounds current ON current.run_id = ?1 AND current.run_attempt = ?2
    CROSS JOIN json_each(source.value) AS path
    JOIN publication_operations op ON op.run_id = ?1 AND op.run_attempt = source.key
         AND op.store_hash = path.value AND op.accepted IS NULL
    WHERE old.closed_at IS NOT NULL AND old.input_hash = current.input_hash
      AND old.source_ref = current.source_ref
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
