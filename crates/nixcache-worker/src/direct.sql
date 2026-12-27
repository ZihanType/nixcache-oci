-- 无缺失依赖的常见情况直接发布，免去暂存与清除两次写入。
INSERT INTO ready_publications (run_id, run_attempt, store_hash, entry, fingerprint, manifest_digest)
SELECT ?1, ?2, ?3, ?4, ?5, ?6
WHERE EXISTS (SELECT 1 FROM ci_rounds WHERE run_id = ?1 AND run_attempt = ?2 AND closed_at IS NULL)
  AND NOT EXISTS (SELECT 1 FROM archive_faults WHERE digest = ?4 ->> '$.nar_digest')
  AND NOT EXISTS (SELECT 1 FROM ready_publications WHERE store_hash = ?3)
  AND NOT EXISTS (
      SELECT 1 FROM pending_publications WHERE run_id = ?1 AND run_attempt = ?2 AND store_hash = ?3
  ) AND NOT EXISTS (
      SELECT 1 FROM publication_operations
      WHERE run_id = ?1 AND run_attempt = ?2 AND store_hash = ?3 AND content_id = ?7
  ) AND NOT EXISTS (
      SELECT 1 FROM json_each(?4, '$.narinfo_meta.references') AS ref
      WHERE '/nix/store/' || ref.value != ?4 ->> '$.narinfo_meta.store_path'
        AND NOT EXISTS (
            SELECT 1 FROM visible_index
            WHERE store_hash = substr(ref.value, 1, 32)
              AND entry ->> '$.narinfo_meta.store_path' = '/nix/store/' || ref.value
        ) AND NOT EXISTS (
            SELECT 1 FROM visible_official
            WHERE store_hash = substr(ref.value, 1, 32)
              AND entry ->> '$.narinfo_meta.store_path' = '/nix/store/' || ref.value
        )
  )
