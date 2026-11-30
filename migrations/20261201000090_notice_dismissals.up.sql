-- Server utilities, Notices: an administrator hides a notice for a while. The notices themselves
-- are worked out when they are asked for (from the nodes, their readings and the settings); only
-- which one each administrator has put away is kept.
CREATE TABLE notice_dismissals (
    account_id uuid        NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    key        text        NOT NULL CHECK (length(key) BETWEEN 1 AND 200),
    until      timestamptz NOT NULL,
    PRIMARY KEY (account_id, key)
);
