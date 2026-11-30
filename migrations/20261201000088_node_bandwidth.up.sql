-- Server utilities, Bandwidth: a node's monthly traffic allowance and the level at which the
-- administrators are told. Both are in GB (10^9 bytes); NULL is "no limit" and "no alert". The
-- traffic itself is what the node's accounts sent and received (usage_hour / usage_minute).
CREATE TABLE node_bandwidth (
    node_id       uuid    PRIMARY KEY REFERENCES nodes (id) ON DELETE CASCADE,
    total_gb      integer CHECK (total_gb IS NULL OR total_gb BETWEEN 1 AND 100000000),
    alert_gb      integer CHECK (alert_gb IS NULL OR alert_gb BETWEEN 1 AND 100000000),
    -- The first day (UTC) of the month the administrators were last told about, so it is said once.
    alerted_month date
);
