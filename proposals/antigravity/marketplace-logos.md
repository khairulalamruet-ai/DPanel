# Task for Antigravity: show the marketplace logos from the API

Branch: `ag/T12-marketplace-logos`. Owner: `web/`. Backend is on `main` (Claude: "marketplace: logos,
and software that ran as root now runs as its own user", API-CHANGE).

## What changed in the API

- `GET /api/v1/admin/marketplace` (`AdminSoftwareView`) and `GET /api/v1/client/marketplace`
  (`SoftwareView`) have a new field **`logo_url`**: a path such as
  `/api/v1/public/marketplace/logos/cassandra`, or `null` when the entry has no logo.
- `GET /api/v1/public/marketplace/logos/{slug}` serves the image (GIF, PNG, JPEG or SVG), no session
  needed, cached for a day. 121 of the 122 entries have one.
- 11 entries are now `kind = "container"` (installable once the administrator offers them):
  Valkey, Apache ZooKeeper, Neo4j, RabbitMQ, MySQL, Percona Server, Elasticsearch 9 and 8,
  Apache Cassandra, GlassFish, Sphinx (Manticore Search). Other `unavailable` entries got clearer
  `reason` texts. No frontend change is needed for these beyond showing the data as today.

## What to do

1. `web/packages/modules/src/app-installer/SoftwareIcon.tsx`: take a `logoUrl` prop and use it
   first; keep `LOGO_MAP` only as a fallback for pages that have no API entry (or remove it), and
   keep the initials tile when there is no logo or the image fails to load.
2. `AppInstallerPage.tsx` (both places that render `SoftwareIcon`) and the client marketplace page:
   pass `logoUrl={app.logo_url ?? undefined}`.
3. Types: regenerate `web/packages/api/src/schema.d.ts` from `openapi.json` on `main`; add
   `logo_url` to the MSW mock data of the marketplace.
4. Logos are a mix of square and wide images: render with `object-contain` on a light tile in both
   themes (as `SoftwareIcon` does now).

## Definition of done

- Every card and the "Featured software" row show the logo; the initials tile only for entries
  without one (`jailshell` today).
- Test in `AppInstallerPage.test.tsx`: an entry with `logo_url` renders an `<img>` with that `src`;
  one without renders the initials.
- `pnpm lint`, `pnpm typecheck`, `pnpm test`, `pnpm build` output in the PR.

## Also: apps as features of plans, and Rust (later backend changes)

- **Install app (admin)**: each `AdminSoftwareView` has `feature_key` (`app_<slug>` or `null`).
  Add an action "Add to features" on installable (`kind = "container"`) cards:
  `POST /api/v1/admin/marketplace/{slug}/feature`; "Remove from features":
  `DELETE` on the same path. Show a "Feature: app_<slug>" badge when set.
- **Feature manager**: `GET /api/v1/admin/features` now also lists those apps, with
  `module = "marketplace"`, `category = "apps"` and `title` = the software's name (use `title` as
  the row name when present; group them under "Apps"). Ticking one puts `app_<slug>` in the
  feature set like any other feature; plans using that set then offer the app.
- Customers no longer see, and cannot install (403 `feature_disabled`), an app that is a feature
  their plan does not include.
- **Applications**: `GET /api/v1/client/runtime-apps/runtimes` has `rust` (versions); the create
  form offers kind `rust`. Hint for the start command: `./target/release/<name>`; the install
  step runs `cargo build --release`.
