-- 仅按本批哈希查主键。保留未命中位置，按输入顺序返回每项的全部生产依据和同轮待发布状态。
SELECT path.key AS position, p.entry, p.manifest_digest, c.version, l.retained_at, l.retain_until,
       o.entry AS official, w.fingerprint AS pending,
       CASE WHEN w.manifest_digest IS NULL THEN w.entry END AS pending_official,
       CASE WHEN p.entry IS NULL AND o.entry IS NULL THEN
           -- 仅关联 path.value 时，SQLite 无法把外层值下推到隔离视图的两个 UNION ALL 分支。
           -- 同时显式限定本批哈希，按两份索引的主键取证，避免每份新路径触发整库扫描。
           (SELECT evidence FROM publication_isolation
            WHERE store_hash = path.value AND store_hash IN (SELECT value FROM json_each(?3)))
       END AS isolation
FROM ci_rounds r CROSS JOIN json_each(?3) AS path
LEFT JOIN visible_index p ON p.store_hash = path.value
LEFT JOIN index_changes c ON c.store_hash = p.store_hash
LEFT JOIN upload_ledger l ON l.store_hash = p.store_hash
LEFT JOIN visible_official o ON o.store_hash = path.value
LEFT JOIN pending_publications w ON w.run_id = ?1 AND w.run_attempt = ?2
    AND w.store_hash = path.value AND w.expires_at > unixepoch()
WHERE r.run_id = ?1 AND r.run_attempt = ?2 AND r.closed_at IS NULL
