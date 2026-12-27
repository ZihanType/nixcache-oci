-- 核对旧回执时 ?4 为空，只检查给定的旧尝试。续期时同时选入本轮缺回执平台的成功项。
WITH RECURSIVE
attempts(run_attempt, paths) AS MATERIALIZED (
    SELECT ?2, NULL WHERE ?4 IS NOT NULL
    UNION ALL
    SELECT old.run_attempt, source.value FROM json_each(?3) AS source
    JOIN ci_rounds old ON old.run_id = ?1 AND old.run_attempt = source.key
    JOIN ci_rounds current ON current.run_id = ?1 AND current.run_attempt = ?2
    WHERE old.closed_at IS NOT NULL AND old.operations_since IS NOT NULL
      AND old.input_hash = current.input_hash AND old.source_ref = current.source_ref
),
carried(run_attempt, store_hash) AS MATERIALIZED (
    SELECT a.run_attempt, path.value FROM attempts a CROSS JOIN json_each(a.paths) AS path
),
registered(store_hash) AS (
    -- 直接发布和逐项复用。待发布只有在原轮实际生效才计入，冲突和已隔离的条目均排除。
    SELECT op.store_hash FROM attempts a CROSS JOIN publication_operations op
    CROSS JOIN visible_index p CROSS JOIN index_changes idx
    WHERE op.run_id = ?1 AND op.run_attempt = a.run_attempt AND op.accepted IS NULL
      AND p.store_hash = op.store_hash AND idx.store_hash = op.store_hash
      AND ((p.run_id = ?1 AND p.run_attempt = a.run_attempt) OR op.private_version = idx.version)
      AND (a.run_attempt = ?2 OR (a.run_attempt, op.store_hash) IN (SELECT * FROM carried))
    UNION
    -- 按批次展开已核实的私有版本，官方签名证明本身不作为私有续期根。
    SELECT path.key FROM attempts a CROSS JOIN reuse_batches b
    CROSS JOIN json_each(b.entries) path CROSS JOIN index_changes idx
    WHERE b.run_id = ?1 AND b.run_attempt = a.run_attempt
      AND path.type = 'integer' AND idx.store_hash = path.key AND idx.version = path.value
      AND (a.run_attempt = ?2 OR (a.run_attempt, path.key) IN (SELECT * FROM carried))
)
