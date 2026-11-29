-- The applications of these kinds that exist are kept (NOT VALID); new ones are refused.
ALTER TABLE runtime_apps DROP CONSTRAINT runtime_apps_kind_check;
ALTER TABLE runtime_apps ADD CONSTRAINT runtime_apps_kind_check
    CHECK (kind IN ('node', 'python', 'rust', 'container')) NOT VALID;
