-- 封存记录保留轮次和输入，操作明细在回执和重试窗口结束后回收。旧库从迁移之日开始计时。
ALTER TABLE ci_rounds ADD COLUMN operations_since INTEGER;
UPDATE ci_rounds SET operations_since = unixepoch();

CREATE TRIGGER track_operations AFTER INSERT ON ci_rounds
BEGIN
    UPDATE ci_rounds SET operations_since = unixepoch()
    WHERE run_id = NEW.run_id AND run_attempt = NEW.run_attempt;
END;

CREATE INDEX operation_expiry ON ci_rounds(max(operations_since, coalesce(closed_at, 0)))
    WHERE operations_since IS NOT NULL;

CREATE TRIGGER prune_operations AFTER UPDATE OF operations_since ON ci_rounds
WHEN NEW.operations_since IS NULL AND OLD.operations_since IS NOT NULL
BEGIN
    DELETE FROM publication_operations
    WHERE run_id = NEW.run_id AND run_attempt = NEW.run_attempt;
END;
