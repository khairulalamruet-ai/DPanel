# Task for Antigravity: Hosting plans page (table + modern form)

Branch: `ag/T04-hosting-plans-ui`. Owner of the code: `web/` (frontend). The backend part is done
by Claude (see "Backend contract"). Do not copy anything from OpenPanel (text, layout code,
images); the screenshots only show which fields an admin needs.

Existing code to rework: `web/packages/modules/src/plans/` (`PlansPage.tsx`,
`PlanEditorDialog.tsx`, `types.ts`) and its mocks in `web/packages/api/src/mocks/handlers.ts`.

## 1. Table (admin, `/plans`)

One row per plan, sortable columns, a search box ("Search by plan name"), a "Show columns" menu
(column visibility is a per-browser choice; keep it in memory or a cookie-free store, never
tokens in browser storage), a "Create plan" button, row actions (edit, make default, delete).

| Column | API field | Unit / display |
|---|---|---|
| Name | `name` | with a "default" badge when `is_default` |
| Memory | `resources.memory_mb` | GB (`-1` shows the infinity sign) |
| CPU | `resources.cpu_millis` | cores (`1000` = 1 core) |
| Disk | `resources.disk_mb` | GB |
| Inodes | `resources.inodes` | 1M, 500K, ... |
| Port speed | `resources.port_speed_mbit` **new** | `100 mbit`; `-1` = infinity |
| Domains | `limits.max_domains` | number or infinity (`-1`) |
| Websites | `limits.max_websites` **new** | |
| Databases | `limits.max_databases` | |
| Email accounts | `limits.max_email_accounts` | |
| Mailbox quota | `limits.max_mailbox_quota_mb` **new** | MB or GB |
| Max hourly emails | `limits.mail_per_hour` | |
| FTP accounts | `limits.max_ftp_accounts` | |
| Feature set | `feature_set_name` | link/badge |
| Used by | `users_count` | number of accounts; link to the users list filtered by plan if that page exists, else plain text |

Built-in plans (`built_in`) cannot be renamed or deleted; show the delete action disabled with a
reason. A plan with `users_count > 0` cannot be deleted (the API answers 409); show the message.

## 2. Form ("New plan" / "Edit plan")

A full page or a wide drawer (not a cramped dialog), modern and original: sections in cards with
a short title and one-line help on the left, fields on the right on wide screens, one column on
phones; sticky footer with Cancel / Create plan; inline validation from the API's field errors
(`errors[].field` such as `resources.disk_mb`, `limits.max_domains`); unlimited toggles ("Unlimited"
switch next to a number input that sends `-1`); unit-aware inputs (GB in the UI, MB on the wire);
a live summary card ("This plan: 2 cores, 2 GB RAM, 5 GB disk ...") is welcome. Light and dark.
English and Bangla strings (`web/packages/i18n`). Accessible: labels, `aria-describedby` for help,
focus order, keyboard use.

Sections and fields:

1. **Plan**: Name* (`name`: 2-32 chars, `a-z 0-9 _`, starts with a letter), Description
   (`description`, max 255), Isolation (`isolation`: `standard` / `strict`), "Make default"
   (`is_default`).
2. **Resources** (hard limits for the account's containers): Disk GB* (`resources.disk_mb`),
   Inodes* (`resources.inodes`, 1000 to 1000000000), CPU cores* (`resources.cpu_millis`, 0.01 to
   256 cores), Memory GB* (`resources.memory_mb`), Port speed Mbit/s* (`resources.port_speed_mbit`,
   1 to 1000000), Processes (`resources.pids`, 1 to 32768), Monthly transfer
   (`resources.bandwidth_mb`).
3. **Account limits**: Domains, Websites, Databases, Email accounts, Mailbox quota, Max hourly
   emails, FTP accounts (keys in the table above), and **Feature set*** (select, from
   `GET /api/v1/admin/feature-sets`).
   Render the numeric limits from `GET /api/v1/admin/plan-limits` (it lists every limit the
   installed modules declare, with `key`, `default` and `unlimited_allowed`), so a new module's
   limit shows up without a frontend change. Group the well-known keys above in the order shown,
   put the rest under "More limits".

Reference: the node limits (`against_nodes`) can answer 422 `resources.*` when a plan asks for more
than the biggest node has; show that under the field.

## 3. Backend contract

All on `main` after the Claude PR "plans: port speed, websites and mailbox quota" (API-CHANGE),
see `openapi.json`:

- `GET /api/v1/admin/plans` -> `PlanList`; `POST` create; `PUT/GET/DELETE /api/v1/admin/plans/{id}`.
- `PlanView` / `PlanInput`: `name, description, feature_set_id, isolation, is_default,
  resources{cpu_millis, memory_mb, disk_mb, inodes, bandwidth_mb, port_speed_mbit, pids},
  limits{key: int}`. `-1` means unlimited for every number that allows it.
- New: `resources.port_speed_mbit` (1 to 1000000 or `-1`), limit keys `max_websites` (default 10),
  `max_mailbox_quota_mb` (default 1024). `mail_per_hour` is the "Max hourly emails" limit.
- Port speed is stored and shown now; the node does not enforce it yet (separate backend task).
  Show it without a promise of enforcement in the help text ("planned limit").

Until the PR is merged, mock the new fields in MSW and tag them `TODO(api:T04.plans-port-speed)`.

## 4. Definition of done

- Table and form as above; empty, loading and error states; mobile layout.
- Tests for the table (sort, search, column menu) and the form (validation, unlimited toggles,
  API field errors) in `PlansPage.test.tsx`; `pnpm lint`, `pnpm typecheck`, `pnpm test`,
  `pnpm build` output shown in the PR.
- No tokens in browser storage; CSRF header on writes (use the existing `apiFetch`).
