-- 外层维护状态保存在 Worker 绑定。这里的随机标识只用于核对 D1 目标、拒绝回退旧会话和部署误开放。
CREATE TABLE recovery (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    session TEXT,
    opened_at INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO recovery (singleton) VALUES (1);
