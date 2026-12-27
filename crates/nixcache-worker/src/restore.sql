-- 已重验原归档。只解除它自己的故障，其他缺口由独立隔离记录继续阻挡。
DELETE FROM archive_faults
WHERE digest = ?1 AND manifest_digest = ?2 AND compressed_size = ?3 ->> '$.narinfo_meta.file_size'
  AND blob_missing AND EXISTS (
      SELECT 1 FROM production_index p JOIN upload_ledger l USING(store_hash)
      JOIN index_changes c USING(store_hash)
      WHERE p.store_hash = ?4 AND p.fingerprint = ?5 AND c.version = ?6
        AND p.manifest_digest = ?2 AND l.digest = ?1
  )
  AND EXISTS (SELECT 1 FROM ci_rounds WHERE run_id = ?7 AND run_attempt = ?8 AND closed_at IS NULL)
