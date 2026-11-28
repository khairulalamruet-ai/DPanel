# Marketplace logos

One file per marketplace entry, named after its slug (`redis.gif`, `dotnet.svg`, ...). They are
compiled into the control plane and served at `/api/v1/public/marketplace/logos/{slug}`; the
marketplace API gives each entry's `logo_url`. An entry without a file shows the initials of its
name instead.

Formats: GIF, PNG, JPEG or SVG, at most 256 KiB each. Each logo is the trademark of its project
and is shown only to name that project.

Where they came from (2026-11-28):

- Most: the Webuzo application images of the reference server (dc2), from its image mirror
  (`images.softaculous.com/webuzo/softimages/<id>__logo.gif`) or its local copies
  (`/usr/local/webuzo/web/enduser/softimages/apps/`), matched by the entry's `covers` names.
- Versions without their own image reuse the image of the same software (`java-17`, `java-20`
  from `java-21`; `nodejs-24` from `nodejs-22`; `elasticsearch-8` from `elasticsearch`;
  `tomcat-10` from `tomcat-11`; `python-3-12`, `python-3-13` from `python-3-14`).
- `valkey`, `rspamd`, `openresty`, `pgadmin`: the avatar of the project's GitHub organisation.
- `dotnet`, `rust`: Simple Icons 16.38.1 (CC0-1.0).
