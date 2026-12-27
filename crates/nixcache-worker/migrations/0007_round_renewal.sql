-- 收尾前先封存本轮。续期时刻和沿用回执集合只固定一次，重交不得刷新期限。
ALTER TABLE ci_rounds ADD COLUMN renewed_at INTEGER;
ALTER TABLE ci_rounds ADD COLUMN renewal_hash TEXT;
