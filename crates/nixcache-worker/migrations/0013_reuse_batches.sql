-- 只新增操作明细。既有生产索引、归档、保留账本和设备授权不参与迁移。
CREATE TABLE IF NOT EXISTS reuse_batches (
    run_id TEXT NOT NULL,
    run_attempt TEXT NOT NULL,
    batch_id TEXT NOT NULL CHECK (length(batch_id) = 64),
    -- 每条成功路径对应已验签私有版本或官方签名。未命中、待发布、冲突均不在其中。
    entries TEXT NOT NULL CHECK (json_type(entries) = 'object' AND entries != '{}'),
    PRIMARY KEY (run_id, run_attempt, batch_id),
    FOREIGN KEY (run_id, run_attempt) REFERENCES ci_rounds
) STRICT, WITHOUT ROWID;

-- 按 0012 的同一重试窗口清理，保留输入绑定与关轮依据。
CREATE TRIGGER IF NOT EXISTS prune_reuse AFTER UPDATE OF operations_since ON ci_rounds
WHEN NEW.operations_since IS NULL AND OLD.operations_since IS NOT NULL
BEGIN
    DELETE FROM reuse_batches
    WHERE run_id = NEW.run_id AND run_attempt = NEW.run_attempt;
END;
