-- 正常关闭后可统一续期，取消后永久拒绝续期。保留原尝试授权及发布记录用于核实旧回执。
ALTER TABLE ci_rounds ADD COLUMN cancelled INTEGER NOT NULL DEFAULT 0 CHECK (cancelled IN (0, 1));

-- 逐项复用保存核实时的私有版本。待发布记录尚无版本，只按原轮次实际完成的发布认定。
ALTER TABLE publication_operations ADD COLUMN private_version INTEGER;
