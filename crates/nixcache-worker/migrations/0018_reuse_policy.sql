-- 每个缓存库独立切换。重复迁移保留管理员已选择的模式。
CREATE TABLE IF NOT EXISTS reuse_policy (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    mode TEXT NOT NULL CHECK (mode IN ('batch', 'single'))
) STRICT;

INSERT INTO reuse_policy (singleton, mode) VALUES (1, 'batch')
ON CONFLICT DO NOTHING;

-- 关闭批量期间，仅为分流保存轮次和请求摘要。它不证明任何路径可用，不参与续期。
-- 恢复批量后重放该次请求仍逐项处理，由原逐项登记去重。
CREATE TABLE IF NOT EXISTS reuse_redirects (
    run_id TEXT NOT NULL,
    run_attempt TEXT NOT NULL,
    batch_id TEXT NOT NULL CHECK (length(batch_id) = 64),
    PRIMARY KEY (run_id, run_attempt, batch_id),
    FOREIGN KEY (run_id, run_attempt) REFERENCES ci_rounds
) STRICT, WITHOUT ROWID;

CREATE TRIGGER IF NOT EXISTS prune_redirects AFTER UPDATE OF operations_since ON ci_rounds
WHEN NEW.operations_since IS NULL AND OLD.operations_since IS NOT NULL
BEGIN
    DELETE FROM reuse_redirects WHERE run_id = NEW.run_id AND run_attempt = NEW.run_attempt;
END;
