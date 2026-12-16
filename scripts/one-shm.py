#!/usr/bin/env python3
"""Fails when the workspace's Lemnos crates do not all come from the one pinned Lemnos rev.

Two checks, on the resolved graph (`cargo metadata --locked`):

- One source per `shm-*` crate. Two crates that take the shared ring from different revisions get
  different types for the same ring, pool and hold table, and cannot hand them to each other.
- One Lemnos pin. Every Lemnos dependency in the root `[workspace.dependencies]` is pinned by git
  and `rev` (a full 40-hex rev; no branch, tag or version), all at the same rev, and every resolved
  Lemnos crate (any package from the Lemnos repository, spelled with `.git` or not, and any
  `lemnos-*` or `shm-*` package from elsewhere) is at that rev. A crate pulled in through another
  dependency (Orion's shm, lemnosd's drivers) at another rev fails here, by name.
"""
import json
import re
import subprocess
import sys
import time
import tomllib
from pathlib import Path

LEMNOS_URL = re.compile(r"^(git\+)?https://github\.com/Prometheus-Dynamics/Lemnos(\.git)?/?([?#]|$)")
REV = re.compile(r"^[0-9a-f]{40}$")



def cargo(args, cwd=None):
    """Runs cargo, returning its stdout. Its stderr goes to the gate log as it comes (a "Blocking
    waiting for file lock" or an "Updating git repository" shows there), and the call's wall time
    is said on stderr: the step once passed its 60 s bound under load with nothing to say where
    (2026-12-01, docs/gate.md "Step bounds under load")."""
    start = time.monotonic()
    out = subprocess.run(["cargo", *args], check=True, stdout=subprocess.PIPE, text=True, cwd=cwd).stdout
    print(f"one-shm: cargo {args[0]}: {time.monotonic() - start:.2f} s", file=sys.stderr, flush=True)
    return out


root = Path(cargo(["locate-project", "--workspace", "--message-format", "plain"]).strip()).parent
meta = json.loads(cargo(["metadata", "--locked", "--format-version", "1", "--all-features"], cwd=root))
failed = False

seen = {}
for package in meta["packages"]:
    if package["name"].startswith("shm-"):
        seen.setdefault(package["name"], set()).add((package["version"], package["source"] or "path"))
bad = {name: sorted(where) for name, where in seen.items() if len(where) > 1}
for name, where in sorted(bad.items()):
    print(f"{name} is resolved {len(where)} times:")
    for version, source in where:
        print(f"  {version} from {source}")
failed |= bool(bad)

deps = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["dependencies"]
pins = {}
for name, spec in sorted(deps.items()):
    if not isinstance(spec, dict) or not LEMNOS_URL.match(spec.get("git", "")):
        continue
    extra = sorted(k for k in ("branch", "tag", "version") if k in spec)
    rev = spec.get("rev", "")
    if extra or not REV.match(rev):
        print(f"{name}: a Lemnos dependency is pinned by git and a full rev only, found rev={rev!r} {extra}")
        failed = True
    pins.setdefault(rev, []).append(name)
if len(pins) > 1:
    print("the Lemnos dependencies name more than one rev:")
    for rev, names in sorted(pins.items()):
        print(f"  {rev}: {', '.join(names)}")
    failed = True
if not pins:
    print("no Lemnos dependency in [workspace.dependencies]: cannot tell the pin")
    sys.exit(1)
pin = next(iter(pins))

lemnos = 0
strays = []
for package in meta["packages"]:
    source = package["source"] or "path"
    if LEMNOS_URL.match(source):
        lemnos += 1
        if source.rsplit("#", 1)[-1] != pin:
            strays.append(f"{package['name']} {package['version']} from {source}")
    elif package["name"].startswith(("lemnos-", "shm-")) or package["name"] == "lemnosd":
        lemnos += 1
        strays.append(f"{package['name']} {package['version']} from {source}")
for stray in sorted(strays):
    print(f"not at the Lemnos pin {pin}: {stray}")
failed |= bool(strays)

if failed:
    sys.exit(1)
print(f"{len(seen)} shm crates, one source each; {lemnos} Lemnos crates, all at {pin}")
