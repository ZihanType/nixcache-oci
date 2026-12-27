-- 仅在确证故障时记下验收尝试。快照主键仍是首次冻结的运行和构建轮次。
ALTER TABLE verification_snapshots ADD COLUMN retry_source TEXT;
ALTER TABLE verification_snapshots ADD COLUMN retry_claimed_at INTEGER;
CREATE TRIGGER remember_retry AFTER INSERT ON archive_faults
BEGIN
    UPDATE verification_snapshots SET retry_source = NEW.source_attempt
    WHERE run_id = NEW.source_run AND run_attempt = NEW.snapshot_round
      AND digest = NEW.snapshot_digest AND frozen_at = NEW.frozen_at
      AND retry_source IS NULL AND status = 'frozen';
END;

-- 只遍历窗口内待处理的快照。补传和清单修复都通过解除隔离通知，保留时间不变。
CREATE INDEX pending_retry ON verification_snapshots(frozen_at)
WHERE retry_source IS NOT NULL AND retry_claimed_at IS NULL;
