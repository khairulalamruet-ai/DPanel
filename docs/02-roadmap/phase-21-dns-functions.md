# Phase 21 — DNS Functions (admin)

Admin-দের জন্য সার্ভার জুড়ে DNS ব্যবস্থাপনা: সব zone এক জায়গায়, সব zone-এর TTL একসাথে বদলানো, অপ্রয়োজনীয় zone মুছে ফেলা, hostname-এর record, ডোমেইন blacklist, DNS cluster আর DNSSEC।

**কেন:** এখন DNS-এর কাজ শুধু ডোমেইন ধরে ধরে করা যায়: zone template (T05.08), record editor (T05.10, T05.11), nameserver (T05.12) আর PowerDNS sync (T05.09)। সার্ভারের সব zone একসাথে দেখার বা একসাথে কোনো কাজ করার উপায় নেই। DNS cluster-এর পাতা (T16.04) web-এ আছে, কিন্তু চলে MSW mock-এ, backend নেই। DNSSEC একেবারেই নেই, যদিও web type-এ `dnssec_enabled` ঘরটা রাখা আছে।

**তুলনার উৎস:** Webuzo admin-এর "DNS Functions" menu-তে কোন কোন পাতা আছে, শুধু সেটা দেখা হয়েছে (২০২৬-১২-০৫, dc2)। পাতাগুলো হলো: DNS Zones, Add DNS Zone, Set DNS Zones TTL, Cleanup DNS, Add A Record for Hostname, Blacklist Domains, Add DNS Cluster Server, DNS Cluster, Cluster DNS Zones আর Manage DNSSEC। ২০২৬-১২-০৫ তারিখে প্রতিটা পাতা শুধু GET দিয়ে খুলে কোন কোন ঘর আছে, সেটাও দেখা হয়েছে। কোনো ফর্ম জমা দেওয়া হয়নি। তাদের লেখা, নকশা বা code নেওয়া হবে না। নকশা আমাদের নিজের।

**নিয়ম (সব task-এ প্রযোজ্য):**
- Panel-এর টেবিলই আসল তথ্য (`dns_zones`, `dns_records`)। DNS server-এ যা যায়, তা যায় শুধু provider adapter (`crates/dns`) দিয়ে, যেভাবে এখন sync চলে।
- লেখার প্রতিটা কাজে audit log লেখা হবে। একসাথে অনেক zone বদলায় এমন কাজে (TTL, cleanup, cluster, DNSSEC বন্ধ) সাম্প্রতিক password নিশ্চিতকরণ (sudo) লাগবে, আর আগে একটা preview দেখাতে হবে।
- Record বদলালে SOA serial বাড়বে আর zone `pending` হবে, যাতে sync সেটা server-এ পাঠায়।
- PowerDNS-এর API key আর DNSSEC-এর private key কখনো log-এ, API-এর উত্তরে বা plaintext column-এ রাখা যাবে না।

## কাজ ভাগ

Backend task-গুলো Claude করবে, web task-গুলো Antigravity। দুজন একসাথে শুরু করতে পারে: endpoint তৈরি না হওয়া পর্যন্ত web MSW mock ব্যবহার করবে, সাথে `TODO(api:T21.xx)` চিহ্ন। Endpoint-এর আকার ঠিক হয় Claude-এর PR-এ `openapi.json` তৈরি হওয়ার পর। Antigravity `main`-এর `openapi.json` পড়ে mock বদলাবে।

| Task | বিষয় | কে করবে | নির্ভরতা |
|---|---|---|---|
| T21.01 | সব zone-এর তালিকা, zone যোগ, আবার sync | Claude | T05.08, T05.09 |
| T21.02 | সব zone-এর TTL একসাথে বদলানো | Claude | T21.01 |
| T21.03 | DNS cleanup (ঝুলে থাকা zone) | Claude | T21.01 |
| T21.04 | Hostname-এর A/AAAA record | Claude | T20.07 |
| T21.05 | ডোমেইন blacklist | Claude | T05.02 |
| T21.06 | DNS cluster server (backend) | Claude | T05.09 |
| T21.07 | Cluster-এ zone-এর অবস্থা | Claude | T21.06 |
| T21.08 | DNSSEC (backend) | Claude | T05.09 |
| T21.09 | Web: Zones, Add Zone, TTL, Cleanup | Antigravity | T21.01–T21.03 (mock দিয়ে আগেই) |
| T21.10 | Web: Hostname record, Blacklist | Antigravity | T21.04, T21.05 (mock দিয়ে আগেই) |
| T21.11 | Web: DNS cluster পাতাকে আসল API-তে জোড়া, Cluster zones | Antigravity | T21.06, T21.07 |
| T21.12 | Web: DNSSEC (admin আর client) | Antigravity | T21.08 (mock দিয়ে আগেই) |

পরামর্শ দেওয়া ক্রম: Claude আগে T21.01 → T21.05 → T21.02 → T21.03 → T21.08 → T21.04 → T21.06 → T21.07। Antigravity আগে T21.09 আর T21.10, তারপর T21.12, সবশেষে T21.11।

---

## Backend (Claude)

### T21.01 — সব zone-এর তালিকা, zone যোগ, আবার sync
- **কী করতে হবে:**
  - সার্ভারের সব zone-এর তালিকা: zone-এর নাম, account, node, record-এর সংখ্যা, SOA serial, sync-এর অবস্থা (`pending`/`active`/`error`, `last_error` সহ), DNSSEC চালু কি না। নাম বা account দিয়ে খোঁজা যায়, অবস্থা দিয়ে ছাঁকা যায়, page-এ ভাগ করা।
  - Admin zone যোগ করতে পারবেন একটা account-এর এমন ডোমেইনের জন্য, যার zone নেই (যেমন zone আগে মোছা হয়েছিল)। Zone তৈরি হবে default বা বেছে নেওয়া template থেকে, ডোমেইনের নিজের IP দিয়ে (T20.04)।
  - শুধু-DNS zone: panel-এ ডোমেইন হিসেবে নেই এমন একটা নামের জন্যও admin zone বানাতে পারবেন। দিতে হবে নাম, IPv4 (চাইলে IPv6) আর কোন account-এর অধীনে থাকবে। এমন zone-এ web বা মেইল কিছু তৈরি হবে না, শুধু DNS।
  - একটা বা অনেকগুলো zone আবার sync করা: zone `pending` হয় আর sync worker সেটা আবার পাঠায়।
  - Zone মোছা: zone আর তার record মুছে যায়, `dns_zone_removals`-এ যোগ হয়। ডোমেইন থেকে যায়।
- **ফলাফল:** `GET /api/v1/admin/dns/zones`, `POST /api/v1/admin/dns/zones`, `DELETE /api/v1/admin/dns/zones` (একসাথে অনেকগুলো), `POST /api/v1/admin/dns/zones/resync`
- **DoD:** ৩টা account-এর zone তালিকায় আসে, খোঁজা আর ছাঁকা কাজ করে। মোছা zone আবার যোগ করলে template থেকে তৈরি হয়ে PowerDNS-এ পৌঁছায় (live test)। যে ডোমেইনের zone আগে থেকেই আছে, তার জন্য যোগ করতে গেলে 409 আসে।
- **নির্ভরতা:** T05.08, T05.09

### T21.02 — সব zone-এর TTL একসাথে বদলানো
- **কী করতে হবে:**
  - Zone-এর তালিকায় প্রতিটা zone-এর এখনকার TTL (SOA-এর) দেখা যাবে। এক zone-এর TTL সেখানেই বদলানো যাবে।
  - নতুন TTL (৬০ থেকে ৮৬৪০০ সেকেন্ড) সব zone-এ বা বেছে নেওয়া zone-এ। চাইলে শুধু নির্দিষ্ট ধরনের record-এ (যেমন A/AAAA), অথবা শুধু যেসব record-এর TTL এখন একটা নির্দিষ্ট মানের।
  - চাইলে SOA-এর TTL আর default template-এর TTL-ও বদলানো যায়, যাতে নতুন zone-ও একই TTL পায়।
  - Preview: কতগুলো zone আর record বদলাবে। তারপর এক transaction-এ প্রয়োগ, SOA serial বাড়ে, zone `pending` হয়।
- **ফলাফল:** `POST /api/v1/admin/dns/ttl/preview`, `POST /api/v1/admin/dns/ttl`
- **DoD:** Test-এ শুধু ছাঁকনির সাথে মেলা record বদলায়। Preview-এর সংখ্যা আর আসল ফল একই। সীমার বাইরের TTL দিলে 422 আসে।
- **নির্ভরতা:** T21.01

### T21.03 — DNS cleanup (ঝুলে থাকা zone)
- **কী করতে হবে:**
  - তিন রকম অমিল খুঁজে বের করা:
    1. DNS server-এ আছে, কিন্তু panel-এ নেই।
    2. Panel-এর এমন zone, যার ডোমেইন আর নেই।
    3. Panel-এর zone, যা server-এ নেই।
  - এর জন্য provider trait-এ নতুন method `list_zones`, PowerDNS আর mock দুটোতেই।
  - প্রথমে শুধু তালিকা আসবে, কিছু মোছা হবে না। তারপর admin বেছে নেবেন: প্রথম দুই ধরনের zone মুছবেন, তৃতীয় ধরনের zone আবার পাঠাবেন।
  - Panel যে zone কখনো বানায়নি, সেটা কখনো নিজে থেকে মুছবে না। যেমন অন্য কেউ হাতে বানানো zone: শুধু admin বেছে নিলেই মুছবে।
- **ফলাফল:** `DnsProvider::list_zones`, `GET /api/v1/admin/dns/cleanup`, `POST /api/v1/admin/dns/cleanup`
- **DoD:** Live test-এ PowerDNS-এ হাতে বানানো একটা zone প্রথম ধরনে আসে, আর বেছে নিলে মুছে যায়। না বাছলে কিছু বদলায় না।
- **নির্ভরতা:** T21.01

### T21.04 — Hostname-এর A/AAAA record
- **কী করতে হবে:**
  - Node-এর hostname (যেমন `server1.example.com`) যে zone-এর ভেতরে পড়ে, panel-এ সেই zone থাকলে তাতে hostname-এর A আর AAAA record যোগ করা বা ঠিক করা হবে, node-এর main IP দিয়ে (T20.01)।
  - Zone panel-এ না থাকলে কিছু লেখা হবে না। তার বদলে দেখানো হবে registrar বা বাইরের DNS-এ কোন record দিতে হবে, আর এখন সেটা resolve হয় কি না।
  - Hostname বদলালে (T20.07) record-ও সাথে সাথে বদলাবে, যদি admin সেটা চালু রাখেন।
- **ফলাফল:** `GET /api/v1/admin/nodes/{id}/hostname-record` (অবস্থা আর পরামর্শ), `POST /api/v1/admin/nodes/{id}/hostname-record`
- **DoD:** Test-এ panel-এর zone-এর ভেতরের hostname-এর record যোগ হয় আর serial বাড়ে। বাইরের zone-এর hostname-এ কিছুই লেখা হয় না, শুধু পরামর্শ আসে।
- **নির্ভরতা:** T20.07, T21.01

### T21.05 — ডোমেইন blacklist
- **কী করতে হবে:**
  - একবারে অনেকগুলো নাম যোগ করা যাবে (কমা বা নতুন লাইন দিয়ে আলাদা করে)। একসাথে অনেকগুলো মোছাও যাবে।
  - নতুন টেবিল `domain_blacklist`: নিয়ম (`exact` বা `suffix`, যেমন `bank.com` আর `*.gov.bd`), কারণ, কে কখন যোগ করেছেন।
  - Blacklist-এ থাকা নাম কোনো account যোগ করতে পারবে না: main, addon, alias, subdomain, account তৈরি আর import (T15) সব জায়গায় একই যাচাই। উত্তর আসবে 422 আর `domain_blacklisted`। Account-এর দিকে কারণ দেখানো হবে না।
  - যোগ করার সময় জানানো হবে, এখনকার কোন কোন ডোমেইন এই নিয়মে পড়ে। সেগুলো মোছা হবে না।
  - Panel-এর নিজের hostname আর nameserver-এর নাম সবসময় সংরক্ষিত থাকবে, আলাদা করে blacklist করার দরকার নেই।
- **ফলাফল:** migration, `GET/POST /api/v1/admin/dns/blacklist`, `DELETE /api/v1/admin/dns/blacklist/{id}`, domain তৈরির যাচাইয়ে hook
- **DoD:** `*.example.org` নিয়ম থাকলে `shop.example.org` যোগ করতে গেলে 422 আসে, কিন্তু `example.org.bd` যোগ করা যায়। Import-এর test-এও একই ফল।
- **নির্ভরতা:** T05.02

### T21.06 — DNS cluster server (backend)
- **কী করতে হবে:**
  - নতুন টেবিল `dns_servers`: নাম, PowerDNS API-এর ঠিকানা, API key (encrypted, T01-এর secret store দিয়ে), ভূমিকা (`primary` বা `secondary`), চালু কি না, শেষ health check।
  - যোগ করার আগে সংযোগ যাচাই করা হবে (API-এর version পড়ে)। না মিললে 422 আসবে, কারণসহ।
  - Sync worker প্রতিটা zone সব চালু server-এ পাঠাবে। প্রতিটা server-এর জন্য আলাদা অবস্থা রাখা হবে, যাতে একটা server বন্ধ থাকলে অন্যগুলোতে কাজ চলে।
  - ব্যর্থতার সীমা: পরপর কতবার পাঠানো ব্যর্থ হলে একটা server নিজে থেকে বন্ধ (disabled) হবে। Default ১০, admin নিজের সংখ্যা দিতে পারবেন, অথবা "কখনো বন্ধ করবে না"। বন্ধ হলে notification যাবে। আবার চালু করলে বাকি zone-গুলো পাঠানো হবে।
  - Cluster পুরোটা চালু বা বন্ধ করার একটা switch। বন্ধ থাকলে শুধু node-এর নিজের PowerDNS-এ zone যায়, যেমন এখন যায়।
  - Health check: প্রতি মিনিটে প্রতিটা server-কে SOA জিজ্ঞেস করা হবে। ফল দেখা যাবে admin-এর তালিকায়, আর server বন্ধ হলে notification যাবে (T18)।
  - এখনকার MSW mock (`web/packages/api/src/mocks/handlers.ts`-এর DNS cluster অংশ) পড়ে দেখতে হবে, তারপর API-এর আকার যতটা পারা যায় সেরকম রাখতে হবে। আকার বদলালে `API-CHANGE` চিহ্ন দিতে হবে।
- **ফলাফল:** migration, `GET/POST /api/v1/admin/dns/servers`, `PATCH/DELETE /api/v1/admin/dns/servers/{id}`, `POST /api/v1/admin/dns/servers/{id}/test`
- **DoD:** দুটো PowerDNS container নিয়ে live test: zone দুটোতেই পৌঁছায়। একটা বন্ধ করলে অন্যটা থেকে resolve হয়। চালু হলে বাকি zone-গুলো সেখানে পৌঁছে যায়। API key কোনো উত্তরে বা log-এ আসে না।
- **সিদ্ধান্ত (২০২৬-১২-০৫, মানুষ):** zone ছড়াবে (ক) পদ্ধতিতে: panel নিজে প্রতিটা চালু server-এর PowerDNS API-তে পাঠাবে। AXFR/NOTIFY বা TSIG লাগবে না। সব server সমান, তাই `primary`/`secondary` ভূমিকা শুধু তালিকায় দেখানোর জন্য।
- **নির্ভরতা:** T05.09

### T21.07 — Cluster-এ zone-এর অবস্থা
- **কী করতে হবে:**
  - প্রতিটা zone প্রতিটা server-এ আছে কি না, আর থাকলে serial মেলে কি না। অমিল হলে এক বোতামে সেই server-এ আবার পাঠানো যাবে।
  - "শুধু অমিল দেখাও" ছাঁকনি থাকবে।
- **ফলাফল:** `GET /api/v1/admin/dns/cluster/zones`, `POST /api/v1/admin/dns/cluster/zones/resync`
- **DoD:** Live test-এ একটা server-এ হাতে serial বদলালে সেটা অমিল হিসেবে আসে, আর resync-এর পর মিলে যায়।
- **নির্ভরতা:** T21.06

### T21.08 — DNSSEC (backend)
- **কী করতে হবে:**
  - Zone-প্রতি DNSSEC চালু বা বন্ধ করা যাবে, PowerDNS-এর cryptokeys API দিয়ে।
  - Key তৈরি: ধরন CSK (একটা key দুই কাজেই) অথবা KSK+ZSK জোড়া। Algorithm: ECDSAP256SHA256 (13, default), ECDSAP384SHA384 (14), RSASHA256 (8), RSASHA512 (10)। তৈরির সময় key চালু (active) বা বন্ধ (inactive) রাখা যায়।
  - একটা zone-এর সব key-এর তালিকা: key tag, ধরন, algorithm, অবস্থা, কবে তৈরি। key চালু বা বন্ধ করা আর এক বা একাধিক key মোছা যাবে। এতে key বদলানো (rollover) হাতে করা যায়।
  - Registrar-এ দেওয়ার জন্য DS record (আর DNSKEY) দেখানো হবে। Parent zone-এ DS আছে কি না, সেটাও যাচাই করা হবে (hickory resolver দিয়ে)।
  - Admin সব zone বা বেছে নেওয়া zone-এ একসাথে চালু করতে পারবেন। Plan feature `dnssec` থাকলে account নিজেও নিজের zone-এ চালু করতে পারবে।
  - বন্ধ করার আগে সতর্কবার্তা দিতে হবে: parent-এ DS থেকে গেলে ডোমেইন resolve হবে না। তাই DS আগে সরাতে হবে।
  - Cluster (T21.06) থাকলে প্রতিটা server-এ একই key যাবে। Private key panel-এ encrypted থাকবে, কখনো API-এর উত্তরে আসবে না।
- **ফলাফল:** `GET/POST/DELETE /api/v1/admin/domains/{id}/dns/dnssec`, `POST/PATCH/DELETE .../dnssec/keys[/{key_id}]`, client-এর একই path, `POST /api/v1/admin/dns/dnssec` (একসাথে অনেকগুলো)
- **DoD:** Live test-এ চালু করার পর `dig +dnssec`-এ RRSIG আসে, আর DS record API-তে পাওয়া যায়। বন্ধ করলে RRSIG চলে যায়। Plan feature না থাকলে client-এর দিক থেকে 403 আসে।
- **নির্ভরতা:** T05.09 (cluster থাকলে T21.06)

---

## Web (Antigravity)

সব পাতা যাবে admin-এর নতুন **DNS Functions** menu-তে (`web/packages/modules/src/dns/`)। English আর বাংলা text, প্রতিটা পাতার vitest test থাকবে। ঝুঁকির কাজে `sudo.run` দিয়ে password নিশ্চিতকরণ নিতে হবে, যেমন SSL পাতায় করা হয়েছে।

### T21.09 — Zones, Add Zone, TTL, Cleanup
- **কী করতে হবে:**
  - **Zones:** তালিকা, খোঁজা, অবস্থার ছাঁকনি। প্রতিটা সারি থেকে record editor-এ যাওয়া যায় (এখনকার T05.11 পাতা)। একসাথে অনেকগুলো বেছে resync বা মোছা যায়।
  - **Add Zone:** account বেছে নেওয়া, তারপর সেই account-এর zone-ছাড়া ডোমেইন বেছে নেওয়া, তারপর template বেছে নেওয়া। অথবা শুধু-DNS zone: নাম, IPv4 (চাইলে IPv6) আর account।
  - **TTL:** zone-এর তালিকায় প্রতিটা zone-এর TTL, সেখানেই বদলানো যায়। বেছে নেওয়া zone-গুলোর জন্য ফর্ম, তারপর preview (কত zone আর record বদলাবে), তারপর নিশ্চিত করা।
  - **Cleanup:** তিন ধরনের অমিল আলাদা ভাগে দেখানো, বেছে নিয়ে মোছা বা আবার পাঠানো। কিছু না পেলে "সব ঠিক আছে" দেখাবে।
- **ফলাফল:** `AdminDnsZonesPage`, `AdminDnsTtlPage`, `AdminDnsCleanupPage`, router, i18n
- **DoD:** `web check` pass। প্রতিটা পাতার test আছে। মোছা আর TTL পাতায় preview দেখার আগে প্রয়োগ করার বোতাম বন্ধ থাকে।
- **নির্ভরতা:** T21.01–T21.03 (না থাকলে MSW mock আর `TODO(api:T21.0x)`)

### T21.10 — Hostname record, Blacklist
- **কী করতে হবে:**
  - **Hostname record:** node বেছে নেওয়া হবে। তারপর দেখাবে hostname, record এখন কোথায় যায় আর panel সেটা লিখতে পারে কি না। লেখা গেলে একটা বোতাম, না গেলে registrar-এ কোন record দিতে হবে তার নির্দেশনা আর copy বোতাম।
  - **Blacklist:** নিয়মের তালিকা, যোগ করা (একবারে অনেকগুলো, exact বা suffix, কারণসহ) আর বেছে নিয়ে মোছা। যোগ করার সময় এখনকার কোন ডোমেইন নিয়মে পড়ে, সেটা সতর্কবার্তায় দেখাবে।
  - Client-এর ডোমেইন যোগের ফর্মে `domain_blacklisted` ভুলটার জন্য পরিষ্কার বার্তা দেখাতে হবে।
- **ফলাফল:** `AdminHostnameRecordPage`, `AdminDomainBlacklistPage`, i18n
- **DoD:** `web check` pass, test আছে।
- **নির্ভরতা:** T21.04, T21.05 (না থাকলে mock)

### T21.11 — DNS cluster পাতাকে আসল API-তে জোড়া, Cluster zones
- **কী করতে হবে:**
  - এখনকার `AdminDnsClusterPage`, `AddDnsServerDialog` আর `DnsResolutionTestDialog` থেকে mock সরিয়ে T21.06-এর আসল endpoint-এ জুড়তে হবে, `openapi.json`-এর type দিয়ে।
  - API key ঘর শুধু লেখার জন্য থাকবে। সম্পাদনার সময় key খালি দেখাবে, আর "বদলাতে হলে নতুন দিন" লেখা থাকবে।
  - Cluster চালু বা বন্ধ করার switch আর ব্যর্থতার সীমার setting (১০, নিজের সংখ্যা, বা কখনো বন্ধ নয়)।
  - নতুন **Cluster zones** পাতা: zone আর server-এর ছক, অমিলগুলো লাল রঙে, resync বোতাম।
- **ফলাফল:** `dns/` module, `handlers.ts` থেকে cluster mock সরানো, নতুন পাতা
- **DoD:** `web check` আর `dns-cluster.spec.ts` e2e pass। T16.04-এর mock আর ব্যবহার হয় না।
- **নির্ভরতা:** T21.06, T21.07

### T21.12 — DNSSEC (admin আর client)
- **কী করতে হবে:**
  - **Admin-এর Manage DNSSEC পাতা:** zone-এর তালিকা, DNSSEC চালু কি না আর DS parent-এ আছে কি না। একসাথে চালু করা যাবে। একটা zone খুললে তার key-এর তালিকা (key tag, ধরন, algorithm, অবস্থা, তারিখ), "Key তৈরি" dialog (CSK বা KSK+ZSK, algorithm, চালু বা বন্ধ), key চালু বা বন্ধ করা আর বেছে নিয়ে মোছা।
  - **ডোমেইনের DNS editor-এ (admin আর client) DNSSEC ভাগ:** চালু বা বন্ধ করা, DS record copy করা, registrar-এ দেওয়ার নির্দেশনা আর parent-এ DS আছে কি না।
  - বন্ধ করার dialog-এ পরিষ্কার সতর্কবার্তা থাকবে (DS আগে সরাতে হবে)।
- **ফলাফল:** `AdminDnssecPage`, DNS editor-এ নতুন ভাগ, i18n
- **DoD:** `web check` pass, test আছে। Plan feature না থাকলে client-এর দিকে ভাগটা দেখা যায় না।
- **নির্ভরতা:** T21.08 (না থাকলে mock)

## যা আগে থেকে আছে (আবার বানাতে হবে না)
- Zone template, record API আর editor, BIND import/export, nameserver settings আর delegation check (T05.08–T05.12)।
- PowerDNS adapter আর sync worker (T05.09)। T21.03 আর T21.06 এগুলোকেই বড় করবে।
- DNS cluster-এর web পাতা, mock সহ (T16.04)। T21.11 এগুলো আসল API-তে জুড়বে। `T16.04`-এর backend অংশ এখন T21.06 আর T21.07।
- ডোমেইন-প্রতি IP (T20.04) আর hostname বদল (T20.07)।
