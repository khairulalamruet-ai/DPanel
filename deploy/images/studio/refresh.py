#!/usr/bin/env python3
"""Pins the newest Tabularis image and the newest release of every Tabularis database driver.

Writes deploy/images/studio/plugins.toml: one entry per driver of the Tabularis plugin registry
(https://registry.tabularis.dev), with its newest version and, for Linux x64 and arm64, the
download address and SHA-256. A driver whose license lets us ship it (an open-source license,
from the registry or confirmed in its repository) is `bundle = true`: the studio image carries
it. The others stay listed with `bundle = false` and the reason, so no database is dropped
silently.

It also prints the newest stable tag of the official image (ghcr.io/tabularisdb/tabularis) and
its digest, for deploy/stack/images.toml.

    python3 deploy/images/studio/refresh.py            # rewrite plugins.toml
    python3 deploy/images/studio/refresh.py --check    # exit 1 when something newer exists
"""

from __future__ import annotations

import hashlib
import json
import re
import sys
import urllib.error
import urllib.request
from pathlib import Path

REGISTRY = "https://registry.tabularis.dev"
OUT = Path(__file__).resolve().parent / "plugins.toml"
PLATFORMS = ("linux-x64", "linux-arm64")
AGENT = {"User-Agent": "builtpanel-refresh"}

# Licenses that let us ship the binary in our image.
OPEN = {"Apache-2.0", "MIT", "BSD-2-Clause", "BSD-3-Clause", "MPL-2.0", "ISC", "MIT AND Apache-2.0"}

# Where the registry shows no license but the plugin's own repository carries one (its LICENSE
# file, checked by hand; check again when the plugin moves).
LICENSE_IN_REPOSITORY = {
    "dynamodb": "Apache-2.0",
    "firebird": "Apache-2.0",
    "google-sheets": "Apache-2.0",
    "harper": "Apache-2.0",
    "trino": "Apache-2.0",
}


# Drivers Tabularis lists that are not in its registry (only in its own plugins/registry.json):
# their newest GitHub release, by the names their releases use.
GITHUB_DRIVERS = [
    {
        "id": "redis",
        "name": "Redis (Go)",
        "engine": "redis",
        "repo": "gzamboni/tabularis-redis-plugin-go",
        "license": "MIT",
        "files": {
            "linux-x64": "tabularis-redis-plugin-go-linux-amd64.zip",
            "linux-arm64": "tabularis-redis-plugin-go-linux-arm64.zip",
        },
    },
    {
        "id": "redis-rust",
        "name": "Redis (Rust)",
        "engine": "redis",
        "repo": "nicholas-papachriston/tabularis-redis-plugin",
        "license": "",
        "files": {
            "linux-x64": "redis-plugin-rust-linux-x64.zip",
            "linux-arm64": "redis-plugin-rust-linux-arm64.zip",
        },
    },
    {
        "id": "informix",
        "name": "IBM Informix",
        "engine": "informix",
        "repo": "danielnuld/tabularis-informix-plugin",
        "license": "Apache-2.0",
        "files": {
            "linux-x64": "tabularis-informix-plugin-linux-x64-v{version}.zip",
            "linux-arm64": "tabularis-informix-plugin-linux-arm64-v{version}.zip",
        },
    },
    {
        "id": "tubularis-d1",
        "name": "Cloudflare D1 (HTTP API)",
        "engine": "d1",
        "repo": "GabrielMalava/cloudflare-tabularis",
        "license": "",
        "files": {
            "linux-x64": "tubularis-d1-linux-x64.zip",
            "linux-arm64": "tubularis-d1-linux-arm64.zip",
        },
    },
]


def latest_github_tag(repo: str) -> str | None:
    """The tag of a repository's newest release, from the redirect of /releases/latest."""

    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, *args, **kwargs):  # noqa: ANN002, ANN003
            return None

    opener = urllib.request.build_opener(NoRedirect)
    try:
        opener.open(urllib.request.Request(f"https://github.com/{repo}/releases/latest", headers=AGENT), timeout=60)
    except urllib.error.HTTPError as e:
        location = e.headers.get("Location", "")
        if "/releases/tag/" in location:
            return location.rsplit("/releases/tag/", 1)[1]
    return None


def github_entry(d: dict) -> dict:
    tag = latest_github_tag(d["repo"]) or ""
    version = tag.removeprefix("v")
    files = {}
    for platform, name in d["files"].items():
        url = f"https://github.com/{d['repo']}/releases/download/{tag}/{name.format(version=version)}"
        sha = sha256_of(url) if tag else None
        if sha:
            files[platform] = (url, sha)
    return decide(
        {
            "id": d["id"],
            "name": d["name"],
            "engine": d["engine"],
            "version": version,
            "license": d["license"],
            "repository": f"https://github.com/{d['repo']}",
        },
        files,
    )


def get(url: str):
    request = urllib.request.Request(url, headers=AGENT)
    with urllib.request.urlopen(request, timeout=60) as response:  # noqa: S310 (https only)
        return json.load(response)


def sha256_of(url: str) -> str | None:
    """The SHA-256 of a download, or None when it cannot be fetched."""
    digest = hashlib.sha256()
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers=AGENT), timeout=300) as r:  # noqa: S310
            for chunk in iter(lambda: r.read(1 << 20), b""):
                digest.update(chunk)
    except urllib.error.URLError:
        return None
    return digest.hexdigest()


def drivers() -> list[dict]:
    items, page = [], 1
    while True:
        data = get(f"{REGISTRY}/api/plugins?page={page}&limit=50")
        items += data["plugins"]
        if len(items) >= data["total"] or not data["plugins"]:
            return [p for p in items if "driver" in (p.get("tags") or [])]
        page += 1


def version_key(version: str) -> tuple:
    """Numeric parts first; a pre-release sorts below its release."""
    core, _, pre = version.partition("-")
    return tuple(int(x) for x in re.findall(r"\d+", core)) + ((1,) if not pre else (0, pre))


def entry(plugin: dict) -> dict:
    releases = get(f"{REGISTRY}/api/plugins/{plugin['id']}").get("releases") or []
    release = next((r for r in releases if r["version"] == plugin.get("latestVersion")), None)
    if release is None and releases:
        release = max(releases, key=lambda r: version_key(r["version"]))
    license_ = plugin.get("license") or LICENSE_IN_REPOSITORY.get(plugin["id"]) or ""
    # Every Linux file, with its SHA-256 (fetched once and pinned when the registry has none;
    # a file that cannot be fetched is left out).
    files = {}
    for platform, asset in ((release or {}).get("assets") or {}).items():
        if platform in PLATFORMS:
            sha = asset.get("sha256") or sha256_of(asset["url"])
            if sha:
                files[platform] = (asset["url"], sha)
    out = {
        "id": plugin["id"],
        "name": plugin["name"],
        "engine": (plugin.get("extensions") or {}).get("engine", plugin["id"]),
        "version": release["version"] if release else "",
        "license": license_,
        "repository": plugin.get("repoUrl") or "",
    }
    return decide(out, files)


def decide(out: dict, files: dict) -> dict:
    """Whether a driver goes into the image, and its files."""
    license_ = out["license"]
    if not license_:
        out["bundle"] = False
        out["reason"] = (
            "the plugin has no license, so we may not ship it; the node fetches it from the "
            "Tabularis registry itself"
        )
    elif license_ not in OPEN:
        out["bundle"] = False
        out["reason"] = f"its license ({license_}) does not let us ship it"
    elif "linux-x64" not in files:
        out["bundle"] = False
        out["reason"] = "its newest release has no Linux build that can be downloaded"
    else:
        out["bundle"] = True
    for platform, (url, sha) in files.items():
        key = platform.replace("-", "_")
        out[f"{key}_url"] = url
        out[f"{key}_sha256"] = sha
    return out


def toml(entries: list[dict]) -> str:
    lines = [
        "# The Tabularis database drivers (written by refresh.py; do not edit by hand).",
        "# bundle = true: the studio image carries it (checked against its SHA-256).",
        "# bundle = false: listed with the reason; nothing is dropped silently.",
        "",
    ]
    for e in entries:
        lines.append("[[driver]]")
        for key, value in e.items():
            text = ("true" if value else "false") if isinstance(value, bool) else json.dumps(value)
            lines.append(f"{key} = {text}")
        lines.append("")
    return "\n".join(lines)


def official_image() -> tuple[str, str]:
    token = get("https://ghcr.io/token?scope=repository:tabularisdb/tabularis:pull")["token"]
    auth = {**AGENT, "Authorization": f"Bearer {token}"}
    tags_url = "https://ghcr.io/v2/tabularisdb/tabularis/tags/list"
    with urllib.request.urlopen(urllib.request.Request(tags_url, headers=auth), timeout=60) as r:  # noqa: S310
        tags = json.load(r)["tags"]
    newest = max((t for t in tags if re.fullmatch(r"\d+\.\d+\.\d+", t)), key=version_key)
    head = urllib.request.Request(
        f"https://ghcr.io/v2/tabularisdb/tabularis/manifests/{newest}",
        method="HEAD",
        headers={
            **auth,
            "Accept": "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json",
        },
    )
    with urllib.request.urlopen(head, timeout=60) as r:  # noqa: S310
        return newest, r.headers["Docker-Content-Digest"]


def main() -> int:
    entries = [entry(p) for p in drivers()] + [github_entry(d) for d in GITHUB_DRIVERS]
    entries.sort(key=lambda e: e["id"])
    text = toml(entries)
    tag, digest = official_image()
    print(f"official image: ghcr.io/tabularisdb/tabularis:{tag} = ghcr.io/tabularisdb/tabularis@{digest}")
    for e in entries:
        mark = "bundled" if e["bundle"] else f"not bundled: {e['reason']}"
        print(f"  {e['id']:16} {e['version'] or '-':16} {e['license'] or '-':12} {mark}")
    if "--check" in sys.argv:
        return 0 if OUT.exists() and OUT.read_text() == text else 1
    OUT.write_text(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
