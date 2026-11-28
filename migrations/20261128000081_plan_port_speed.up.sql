-- Port speed of a plan: the most a hosting account's containers may send and receive at once, in
-- megabits a second. NULL means unlimited (bounded by the node's own link).
ALTER TABLE plans
    ADD COLUMN port_speed_mbit integer
        CONSTRAINT plans_port_speed_range CHECK (port_speed_mbit BETWEEN 1 AND 1000000);
