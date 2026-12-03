# Phase 20 — Networking (IP, IPv6, hostname, resolver)

Admin-দের জন্য সার্ভারের network ব্যবস্থাপনা: প্রতিটা node-এর IP তালিকা, IP যোগ করা, IPv6, কোন ডোমেইন কোন IP পাবে, IP বদল (migration), hostname আর DNS resolver।

**কেন:** এখন প্রতিটা node-এর একটাই `public_ip` থাকে, যেটা enrollment-এর সময় লেখা হয় (`nodes.public_ip`)। DNS template-এর `{{ipv4}}` আর `{{ipv6}}` দুটোই সেই এক ঠিকানা থেকে আসে (`database::dns::node_addresses`)। ফলে একই node-এ IPv4 আর IPv6 একসাথে রাখা যায় না, কোনো account-কে আলাদা (dedicated) IP দেওয়া যায় না, আর সার্ভারের IP বদলালে zone-গুলো হাতে ঠিক করতে হয়।

**তুলনার উৎস:** Webuzo admin-এর Networking menu-তে কী কী সুবিধা আছে, শুধু সেটা দেখা হয়েছে (২০২৬-১২-০৪, dc2)। তাদের লেখা, নকশা বা code নেওয়া হবে না। নকশা আমাদের নিজের।

**নিয়ম (সব task-এ প্রযোজ্য):**
- Network-এর সব পরিবর্তন node agent-এর typed operation দিয়ে হবে, shell দিয়ে নয়। যেসব কাজে root লাগে (address যোগ করা, hostname, resolver), সেগুলো root helper (priv-helper) করবে, নির্দিষ্ট action হিসেবে।
- Control plane কখনো root হিসেবে চলবে না।
- লেখার প্রতিটা কাজে audit log লেখা হবে। ঝুঁকির কাজে (IP মুছে ফেলা, migration, hostname বদল) সাম্প্রতিক password নিশ্চিতকরণ (sudo) লাগবে।
- `T16.05 — Shared IP pool ও dedicated IP` এই phase-এর T20.01–T20.05-এ ভাগ হয়ে যাচ্ছে।

### T20.01 — Node-এর IP তালিকা (inventory)
- **কী করতে হবে:**
  - Agent-এর নতুন typed operation `ReportAddresses`। এটা netlink দিয়ে interface-এর সব address পড়বে: family, prefix আর interface। Loopback, link-local আর container bridge বাদ যাবে।
  - নতুন টেবিল `node_ips`: node, ip (`inet`), family, prefix, kind (`shared`/`dedicated`), main কি না, locked, enabled, note, উৎস (`detected`/`manual`), কখন দেখা গেছে।
  - Node enrol হলে আর প্রতি ৬ ঘণ্টায় তালিকা মিলিয়ে নেওয়া হবে। নতুন পাওয়া address যোগ হবে। হারিয়ে যাওয়া address মুছবে না, "দেখা যায়নি" হিসেবে চিহ্নিত হবে।
  - "আবার স্ক্যান করুন" বোতাম: interface-এর সব address তালিকায় তোলে (Webuzo-র "Rebuild IP pool"-এর মতো কাজ)।
  - প্রতিটা family-র একটা main IP থাকবে। চালু থাকা `nodes.public_ip` main IPv4 বা IPv6 হয়ে যাবে (migration-এ backfill)।
- **ফলাফল:** migration, `crates/database/src/node_ips.rs`, agent op, `GET /api/v1/admin/nodes/{id}/ips`, `POST /api/v1/admin/nodes/{id}/ips/rescan`
- **DoD:** একাধিক address-ওয়ালা আসল VPS-এ সবগুলো তালিকায় আসে। Docker/Podman bridge-এর address আসে না। পুরনো node-এর `public_ip` main হিসেবে দেখায়।
- **নির্ভরতা:** T02 (agent)

### T20.02 — IP তালিকার Admin পাতা আর সম্পাদনা
- **কী করতে হবে:**
  - সব node-এর IP-এর তালিকা। IP, node বা account দিয়ে খোঁজা যায়। প্রতিটা IP-তে কতগুলো ডোমেইন আর account আছে, তা দেখায়।
  - সম্পাদনা: prefix, shared বা dedicated, lock (lock করা IP কখনো নিজে থেকে বরাদ্দ হয় না), চালু বা বন্ধ, note।
  - এক বা একাধিক IP মুছে ফেলা যায়। Main IP বা ব্যবহারে থাকা IP মোছা যাবে না, কারণ সহ উত্তর আসবে।
- **ফলাফল:** `PATCH /api/v1/admin/ips/{id}`, `DELETE /api/v1/admin/ips` (একসাথে অনেকগুলো), web: Networking → IP তালিকা
- **DoD:** ব্যবহারে থাকা IP মুছতে গেলে 409 আসে, সাথে কোন ডোমেইন সেটা ব্যবহার করছে। Lock করা IP বরাদ্দের তালিকায় আসে না।
- **নির্ভরতা:** T20.01

### T20.03 — IP যোগ করা (IPv4 range, CIDR, IPv6)
- **কী করতে হবে:**
  - একটা IP, IPv4 range (প্রথম থেকে শেষ), CIDR (যেমন `/28`), IPv6 address-এর তালিকা, বা একটা IPv6 prefix-এর ভেতরে Nটা এলোমেলো address তৈরি। একবারে সর্বোচ্চ ২৫৬টা।
  - যাচাই: address-টা public কি না, আগে থেকে আছে কি না, আর node-এর কোনো interface-এর subnet-এর মধ্যে পড়ে কি না।
  - Interface-এ address বসানো: root helper-এর নতুন action (`AddAddress`/`RemoveAddress`, netlink দিয়ে)। Reboot-এর পরও টিকে থাকার জন্য systemd-networkd বা netplan-এর নিজস্ব drop-in file।
- **ফলাফল:** `POST /api/v1/admin/nodes/{id}/ips`, helper action, web: IP যোগ করার ফর্ম
- **DoD:** Test VPS-এ যোগ করা IPv6 address `ip -6 addr`-এ দেখা যায় আর reboot-এর পরেও থাকে। ভুল subnet-এর address প্রত্যাখ্যাত হয়।
- **মানুষের সিদ্ধান্ত লাগবে:** প্যানেল কি সত্যিই interface-এ address বসাবে, নাকি শুধু provider-এর দেওয়া address তালিকায় রাখবে? interface বদলানো ভুল হলে সার্ভারের সংযোগ চলে যেতে পারে।
- **নির্ভরতা:** T20.01

### T20.04 — Account আর ডোমেইনে IP বরাদ্দ (IPv4 + IPv6)
- **কী করতে হবে:**
  - `domains`-এ `ipv4_id` আর `ipv6_id` (null হলে node-এর main IP)। `node_addresses`-এর বদলে ডোমেইনের নিজের IP থেকে `{{ipv4}}` আর `{{ipv6}}`।
  - Plan বা account-এ "dedicated IP" সুবিধা: account তৈরির সময় একটা খালি, unlocked dedicated IP পায়। Account মুছলে IP মুক্ত হয়।
  - ডোমেইনের IP বদল (একটা বা অনেকগুলো একসাথে): A/AAAA record update হয় আর SOA serial বাড়ে।
  - Web server: dedicated IP-ওয়ালা ডোমেইন শুধু সেই IP-তে উত্তর দেবে কি না, সেটা নিয়ে আলাদা setting। ডিফল্ট সব IP-তে, কারণ SNI দিয়েই কাজ চলে।
  - IP-ভিত্তিক ব্যবহার: কোন IP-তে কোন ডোমেইন।
- **ফলাফল:** migration, `PUT /api/v1/admin/domains/ips` (bulk), web: Networking → ডোমেইনের IP
- **DoD:** একটা ডোমেইনকে দ্বিতীয় IP দিলে তার zone-এর A record বদলায় আর live test-এ সেই IP-তে সাইট খোলে। IPv6 থাকলে AAAA যোগ হয়, না থাকলে বাদ যায়।
- **নির্ভরতা:** T20.01, T05 (DNS), T06 (vhost)

### T20.05 — IP migration (সার্ভারের IP বদল)
- **কী করতে হবে:**
  - পুরনো IP থেকে নতুন IP-এর ম্যাপ (একটা বা CIDR ধরে)। আগে preview: কোন ডোমেইন, কোন account আর কোন zone record বদলাবে।
  - প্রয়োগ: `node_ips`, ডোমেইনের বরাদ্দ, সব zone-এর A/AAAA record (যেখানে content পুরনো IP), SPF-এর `ip4:`/`ip6:`, SOA serial, মেইল আর panel service-এর host। সব এক transaction-এ, আর audit-এ পুরো ম্যাপ লেখা হবে।
  - নতুন IP-টা node-এ আছে কি না আগে যাচাই। না থাকলে সতর্কবার্তা দেখাবে, আটকাবে না, কারণ provider-এর পরিবর্তন পরে আসতে পারে।
- **ফলাফল:** `POST /api/v1/admin/ips/migrate/preview`, `POST /api/v1/admin/ips/migrate`, web পাতা
- **DoD:** ৩টা ডোমেইন আর SPF সহ test-এ সব record নতুন IP-তে যায়, অন্য কোনো record বদলায় না। Preview আর আসল ফল একই।
- **নির্ভরতা:** T20.04

### T20.06 — DNS resolver
- **কী করতে হবে:**
  - Node-এর resolver (১–৩টা IP) পড়া আর লেখা। systemd-resolved থাকলে তার drop-in, না থাকলে `/etc/resolv.conf`। root helper-এর নির্দিষ্ট action।
  - সংরক্ষণের আগে প্রতিটা resolver-কে একটা পরীক্ষামূলক প্রশ্ন করা হবে। কেউ উত্তর না দিলে প্রত্যাখ্যাত, পুরনোটা থেকে যায়।
- **ফলাফল:** agent op `ReadResolvers`/`SetResolvers`, `GET/PUT /api/v1/admin/nodes/{id}/resolvers`, web পাতা
- **DoD:** Test VPS-এ বদলানো resolver `resolvectl status` বা `resolv.conf`-এ দেখা যায়। উত্তর না দেওয়া resolver দিলে 422 আসে আর কিছু বদলায় না।
- **নির্ভরতা:** T02

### T20.07 — Hostname বদল
- **কী করতে হবে:**
  - Node-এর hostname বদলানো: root helper-এর action (`/etc/hostname`, `sethostname`, `/etc/hosts`-এর নিজের লাইন)। `nodes.hostname` update হয়।
  - সাথে যা যা বদলায়: panel-এর automatic service certificate-এর host (T05.24), মেইল সার্ভারের hostname আর HELO।
  - আগে পরীক্ষা: নামটা FQDN কি না, আর এর A/AAAA record node-এর IP-তে যায় কি না। না গেলে সতর্কবার্তা। reverse DNS (PTR) মেলে কি না, সেটাও দেখানো।
- **ফলাফল:** agent op `SetHostname`, `PUT /api/v1/admin/nodes/{id}/hostname`, web পাতা
- **DoD:** Test VPS-এ `hostnamectl`-এ নতুন নাম দেখা যায়, panel certificate নতুন নামে আসে, reboot-এর পরও থাকে।
- **নির্ভরতা:** T05.24

### T20.08 — Networking menu (web)
- **কী করতে হবে:** Admin-এর Networking menu, চারটা পাতা: IP তালিকা (যোগ, সম্পাদনা, মোছা, আবার স্ক্যান), ডোমেইনের IP, IP migration, আর হোস্টনেম ও resolver। English ও বাংলা text, vitest।
- **ফলাফল:** `web/packages/modules/src/networking/`, admin router, i18n
- **DoD:** `web check` pass। প্রতিটা পাতার test আছে।
- **নির্ভরতা:** T20.02–T20.07 (endpoint না থাকলে MSW mock আর `TODO(api:T20.xx)`)

## যা আগে থেকে আছে (পুনরায় বানানো লাগবে না)
- Node-এর একটা public IP আর hostname (enrollment থেকে) — T20.01 এগুলোকে main IP-তে নিয়ে যাবে।
- ডোমেইন-প্রতি IP আটকানো (`domain_ip_blocks`) — এটা দর্শক আটকানোর জন্য, সার্ভারের IP ব্যবস্থাপনার অংশ নয়।
