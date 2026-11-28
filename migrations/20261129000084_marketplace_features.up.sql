-- Marketplace software the administrator made into a feature (`app_<slug>`): a customer then
-- sees and installs it only when the feature set of their plan includes that feature. Software
-- that is not listed here is governed by the offer alone.
CREATE TABLE marketplace_features (
    slug       text        PRIMARY KEY
        CONSTRAINT marketplace_features_slug_format CHECK (slug ~ '^[a-z][a-z0-9-]{0,30}[a-z0-9]$'),
    -- The software's name when it was added, for the feature list.
    name       text        NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
    created_at timestamptz NOT NULL DEFAULT now()
);
