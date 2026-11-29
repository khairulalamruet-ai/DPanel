# Domains and applications: what is still missing

Done on `main` (by Claude, on the human's request): the admin Domains area with tabs (Domains,
DNS zone editor, Rate limiting, Zone templates, Domain templates, VirtualHost templates), the
customer Applications page (Node.js, Python, Rust), marketplace logos, apps as plan features, the
update banner, and the T10.15 test.

Not done, because the backend does not have it yet (each needs a backend task first):

- Domains list columns PHP version, web server, SSL state and WAF state: the admin domain list
  (`DomainView`) does not carry them; per-domain calls would be one request per row.
- Rate limiting usage (requests, peaks, 429 counts) and a server-wide default: only the
  per-domain limit (`rate_limit_per_second` of the domain policy) exists.
- Suspension reasons with their own pages (DMCA, billing, phishing) and an editable default page
  for new domains: the page templates are `suspended_domain`, `suspended_account`, `not_found` and
  `bad_gateway`.
