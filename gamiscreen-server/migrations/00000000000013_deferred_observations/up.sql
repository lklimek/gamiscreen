CREATE TABLE deferred_observations (
    child_id TEXT NOT NULL REFERENCES children(id),
    minute_ts BIGINT NOT NULL,
    device_id TEXT NOT NULL,
    PRIMARY KEY (child_id, minute_ts, device_id)
);
