-- A tenant's own Go, Java, Ruby, Perl, .NET and Erlang applications, next to Node.js, Python and Rust.
ALTER TABLE runtime_apps DROP CONSTRAINT runtime_apps_kind_check;
ALTER TABLE runtime_apps ADD CONSTRAINT runtime_apps_kind_check
    CHECK (kind IN ('node', 'python', 'rust', 'go', 'java', 'ruby', 'perl', 'dotnet', 'erlang', 'container'));
