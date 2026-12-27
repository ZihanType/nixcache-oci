-- 灾备导入的故障保留原快照和首次确认时间。新修复作业的资格只取自维护中重新核实的故障。
ALTER TABLE archive_faults ADD COLUMN recovered INTEGER NOT NULL DEFAULT 0 CHECK (recovered IN (0, 1));
-- 升级前已恢复并使用专用来源的记录，同样允许按当前实物重新复核。
UPDATE archive_faults SET recovered = 1 WHERE source_run = 'recovery';
