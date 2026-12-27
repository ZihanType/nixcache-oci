-- 一次实际构建只有一个验收快照。重试只读这一行，完整回执、输入及验收范围留在加密附件。
CREATE TABLE verification_snapshots (
    run_id TEXT NOT NULL,
    run_attempt TEXT NOT NULL,
    digest TEXT NOT NULL CHECK (length(digest) = 64),
    frozen_at INTEGER NOT NULL DEFAULT (unixepoch()),
    status TEXT NOT NULL DEFAULT 'frozen' CHECK (status IN ('frozen', 'revoked')),
    PRIMARY KEY (run_id, run_attempt),
    FOREIGN KEY (run_id, run_attempt) REFERENCES ci_rounds
) STRICT, WITHOUT ROWID;
