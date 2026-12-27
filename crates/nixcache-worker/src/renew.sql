, selected(store_hash) AS (
    SELECT store_hash FROM registered
    UNION
    SELECT refs.reference FROM selected s CROSS JOIN store_references refs USING (store_hash)
    UNION
    SELECT refs.reference FROM selected s CROSS JOIN official_references refs USING (store_hash)
), renewal AS (
    SELECT renewed_at FROM ci_rounds
    WHERE run_id = ?1 AND run_attempt = ?2 AND renewal_hash = ?4
)
UPDATE upload_ledger SET retained_at = (SELECT renewed_at FROM renewal)
-- 同一事务中仅首次写入续期时刻才展开登记，重放只读取该时刻，不追认后来的条目。
WHERE changes() = 1 AND store_hash IN (SELECT store_hash FROM selected)
  AND retained_at < (SELECT renewed_at FROM renewal)
