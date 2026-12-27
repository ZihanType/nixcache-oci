-- 固定本轮截止时刻，含边界。引用环以 UNION 去重。两类边都按起点主键查找。
WITH RECURSIVE protected(store_hash) AS (
    SELECT store_hash FROM upload_ledger WHERE retain_until >= ?1
    UNION
    SELECT r.reference FROM protected p CROSS JOIN store_references r
    WHERE r.store_hash = p.store_hash
    UNION
    SELECT r.reference FROM protected p CROSS JOIN official_references r
    WHERE r.store_hash = p.store_hash
),
expired AS (
    SELECT store_hash, digest FROM upload_ledger
    WHERE retain_until < ?1 AND store_hash NOT IN (SELECT store_hash FROM protected)
)
