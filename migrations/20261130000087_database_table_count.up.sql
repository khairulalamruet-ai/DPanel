-- How many tables a database has, as its node last counted them (with its size).
ALTER TABLE databases ADD COLUMN table_count integer CHECK (table_count >= 0);
