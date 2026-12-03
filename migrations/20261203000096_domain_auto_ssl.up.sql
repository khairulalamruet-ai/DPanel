-- T05.22: an administrator may turn the automatic certificate of a domain off (the name then
-- answers over plain HTTP only, and forced HTTPS is not applied). On by default. A change goes
-- to the node with the routes (the domains trigger raises the tenant's routes_version).
ALTER TABLE domains ADD COLUMN auto_ssl boolean NOT NULL DEFAULT true;
