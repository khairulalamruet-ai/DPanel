#!/usr/bin/env python3
"""Fetches the bundled Tabularis drivers of plugins.toml for one platform (in the image build).

Every file is checked against its pinned SHA-256 before it is unpacked; a mismatch stops the
build. Each driver lands in <out>/drivers/<its manifest id>/ (the archive's files as they are), the layout Tabularis reads, and
<out>/THIRD-PARTY.md lists what was bundled, with its version, license and source.

    python3 fetch.py plugins.toml linux-x64 /out
"""

import hashlib
import io
import json
import sys
import tomllib
import urllib.request
import zipfile
from pathlib import Path


def main(listing: str, platform: str, out: str) -> int:
    drivers = tomllib.loads(Path(listing).read_text())["driver"]
    root = Path(out) / "drivers"
    root.mkdir(parents=True, exist_ok=True)
    key = platform.replace("-", "_")
    notes = ["# Tabularis drivers in this image", "", "| Driver | Version | License | Source |", "|---|---|---|---|"]
    for d in drivers:
        if not d["bundle"] or f"{key}_url" not in d:
            continue
        request = urllib.request.Request(d[f"{key}_url"], headers={"User-Agent": "builtpanel-image"})
        with urllib.request.urlopen(request, timeout=300) as r:  # noqa: S310 (pinned https)
            data = r.read()
        if hashlib.sha256(data).hexdigest() != d[f"{key}_sha256"]:
            print(f"{d['id']}: the download does not match its pinned SHA-256", file=sys.stderr)
            return 1
        with zipfile.ZipFile(io.BytesIO(data)) as z:
            names = z.namelist()
            # The manifest at the top of the archive: `.tabularium`, or the older manifest.json.
            manifest = ".tabularium" if ".tabularium" in names else "manifest.json"
            if manifest not in names:
                print(f"{d['id']}: no manifest in the archive", file=sys.stderr)
                return 1
            meta = json.loads(z.read(manifest))
            plugin_id = meta.get("id") or meta["name"]
            executable = meta.get("executable")
            target = root / plugin_id
            target.mkdir(exist_ok=True)
            for name in names:
                if name.endswith("/"):
                    continue
                relative = Path(name)
                if relative.is_absolute() or ".." in relative.parts:
                    print(f"{d['id']}: an unsafe path in the archive: {name}", file=sys.stderr)
                    return 1
                dest = target / relative
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(z.read(name))
                mode = (z.getinfo(name).external_attr >> 16) & 0o777
                dest.chmod(0o755 if mode & 0o111 or relative.name == executable else 0o644)
        notes.append(f"| {d['name']} | {d['version']} | {d['license']} | {d['repository']} |")
        print(f"{d['id']} {d['version']}: ok")
    (Path(out) / "THIRD-PARTY.md").write_text("\n".join(notes) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:4]))
