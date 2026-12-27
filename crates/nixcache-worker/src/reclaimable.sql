-- 一元 + 去掉列亲和性，SQLite 才会用 pending_archive 按摘要查找，而非逐行扫描全部未过期授权。
-- 登记和物理删除前复用同一查询。仅匹配原始受控版本，所有平台及待发布内容均需解除引用。
WITH eligible AS (
    SELECT a.digest FROM json_each(?1) v CROSS JOIN archives a
    WHERE a.digest = v.value ->> '$.digest'
      AND a.manifest_digest = v.value ->> '$.manifest_digest'
      AND a.compressed_size = v.value ->> '$.compressed_size'
      AND EXISTS (SELECT 1 FROM pending_reclaims q WHERE q.digest = a.digest)
      AND NOT EXISTS (SELECT 1 FROM upload_ledger l WHERE l.digest = a.digest)
      AND NOT EXISTS (
          SELECT 1 FROM pending_publications p WHERE p.manifest_digest IS NOT NULL
            AND p.entry ->> '$.nar_digest' = +a.digest AND p.expires_at > ?2
      )
)
