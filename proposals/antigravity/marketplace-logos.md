# Frontend work left after the marketplace and update changes

Done on `main` (by Claude, on the human's request): marketplace logos from `logo_url`, "Add to
plan features" on the admin Install App cards with the `app_<slug>` badge, marketplace apps as an
"Apps" group in the feature set editor (from `GET /api/v1/admin/features`), and the update banner
above every admin page (`UpdateBanner`, through the new `banner` slot of `AppShell`).

Left for Antigravity:

1. **Applications page for customers (Node.js, Python, Rust).** The backend has had
   `/api/v1/client/runtime-apps` (list, create, update, redeploy, delete) and
   `/api/v1/client/runtime-apps/runtimes` (`node`, `python`, `rust` versions) for a while, but
   the client app has no page for it. The create form: name, kind, version, folder, start command
   (hint for Rust: `./target/release/<name>`; the install step runs `cargo build --release`),
   port, memory, environment.
2. **`ServerToolsPages.test.tsx` fails on `main`**: it renders `AdminSystemPage` without a
   `SessionProvider` (mock `useSession` with `hasPermission`), and after that it still looks for
   `server-tools-title`, which the T10.15 redesign removed. Update the test to the new page.
