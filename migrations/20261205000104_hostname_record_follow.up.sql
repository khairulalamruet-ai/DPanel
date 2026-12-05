-- T21.04: whether a node's host name record in a panel zone follows a new host name.
ALTER TABLE nodes ADD COLUMN hostname_record_follow boolean NOT NULL DEFAULT false;
