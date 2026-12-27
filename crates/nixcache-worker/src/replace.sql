-- 同一事务只允许更新预检的原条目。旧签名指纹固定全部引用，新归档由发布端独立验证。
UPDATE production_index
SET run_id = ?7, run_attempt = ?8, manifest_digest = ?2,
    entry = json_set(?3, '$.added', entry ->> '$.added',
                     '$.origin.run_id', CAST(?7 AS INTEGER),
                     '$.origin.run_attempt', CAST(?8 AS INTEGER))
WHERE store_hash = ?4 AND fingerprint = ?5 AND entry ->> '$.nar_digest' = ?1
  AND EXISTS (
      SELECT 1 FROM upload_ledger l JOIN index_changes c USING(store_hash)
      JOIN archive_faults f ON f.digest = l.digest
      WHERE l.store_hash = ?4 AND l.digest = ?1 AND c.version = ?6 AND f.blob_missing
        AND f.manifest_digest = production_index.manifest_digest
        AND f.compressed_size = production_index.entry ->> '$.narinfo_meta.file_size'
  )
  AND NOT EXISTS (SELECT 1 FROM archive_faults WHERE digest = ?3 ->> '$.nar_digest')
  AND EXISTS (SELECT 1 FROM ci_rounds WHERE run_id = ?7 AND run_attempt = ?8 AND closed_at IS NULL)
