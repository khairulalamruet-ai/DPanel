-- Software an administrator installed (offered) is a feature of plans from now on, as installing
-- makes it one: a customer gets it when the feature set of their plan includes `app_<slug>`.
INSERT INTO marketplace_features (slug, name)
SELECT DISTINCT split_part(note, ':', 2), initcap(replace(split_part(note, ':', 2), '-', ' '))
FROM container_images
WHERE enabled
  AND starts_with(note, 'marketplace:')
  AND split_part(note, ':', 2) ~ '^[a-z][a-z0-9-]{0,30}[a-z0-9]$'
ON CONFLICT (slug) DO NOTHING;
