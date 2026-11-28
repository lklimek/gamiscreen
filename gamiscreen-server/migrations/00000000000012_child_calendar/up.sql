CREATE TABLE calendar_versions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    child_id TEXT NOT NULL REFERENCES children(id),
    effective_minute BIGINT NOT NULL,
    timezone TEXT NOT NULL,
    windows TEXT NOT NULL
);
CREATE INDEX calendar_lookup ON calendar_versions(child_id, effective_minute DESC, id DESC);
CREATE TABLE accounted_minutes (
    child_id TEXT NOT NULL REFERENCES children(id),
    minute_ts BIGINT NOT NULL,
    mode TEXT NOT NULL,
    charged INTEGER NOT NULL,
    PRIMARY KEY (child_id, minute_ts)
);
INSERT INTO accounted_minutes SELECT DISTINCT child_id, minute_ts, 'legacy', 0 FROM usage_minutes;
