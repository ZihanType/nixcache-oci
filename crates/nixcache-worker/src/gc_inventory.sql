-- 一元 + 去掉列亲和性，SQLite 才会用 pending_archive 按摘要查找，而非逐行扫描全部未过期授权。
-- 分页核对全部平台的归档。等待依赖的归档可能还没有对应的生产条目。
SELECT digest, compressed_size, manifest_digest,
       (SELECT count(*) FROM upload_ledger l WHERE l.digest = a.digest) AS ref_count,
       EXISTS(SELECT 1 FROM pending_publications p WHERE p.manifest_digest IS NOT NULL
              AND p.entry ->> '$.nar_digest' = +a.digest AND p.expires_at > ?1) AS waiting,
       (SELECT store_paths FROM pending_reclaims q WHERE q.digest = a.digest) AS retired
FROM archives a WHERE digest > ?2
UNION ALL
SELECT entry ->> '$.nar_digest' AS digest, entry ->> '$.narinfo_meta.file_size', manifest_digest,
       0, 1, NULL
FROM pending_publications p
WHERE manifest_digest IS NOT NULL AND expires_at > ?1 AND entry ->> '$.nar_digest' > ?2
  AND NOT EXISTS (SELECT 1 FROM archives WHERE digest = p.entry ->> '$.nar_digest')
GROUP BY entry ->> '$.nar_digest'
ORDER BY digest LIMIT 512
