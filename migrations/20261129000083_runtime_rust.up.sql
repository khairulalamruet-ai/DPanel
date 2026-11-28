-- A tenant's own Rust application (built with Cargo), next to Node.js and Python.
ALTER TABLE runtime_apps DROP CONSTRAINT runtime_apps_kind_check;
ALTER TABLE runtime_apps ADD CONSTRAINT runtime_apps_kind_check
    CHECK (kind IN ('node', 'python', 'rust', 'container'));
