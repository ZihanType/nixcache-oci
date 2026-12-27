-- 官方路径也可能引用先前按私有路径上传的归档。存储出边，反向索引用于回收失效证明。
CREATE TABLE official_references (
    store_hash TEXT NOT NULL REFERENCES official_substitutes(store_hash) ON DELETE CASCADE,
    reference TEXT NOT NULL,
    PRIMARY KEY (store_hash, reference)
) STRICT, WITHOUT ROWID;

CREATE INDEX official_dependents ON official_references(reference);

INSERT INTO official_references
SELECT DISTINCT o.store_hash, substr(ref.value, 1, 32)
FROM official_substitutes o, json_each(o.entry, '$.narinfo_meta.references') ref;

CREATE TRIGGER register_official_references AFTER INSERT ON official_substitutes
BEGIN
    INSERT INTO official_references
    SELECT DISTINCT NEW.store_hash, substr(ref.value, 1, 32)
    FROM json_each(NEW.entry, '$.narinfo_meta.references') ref;
END;
