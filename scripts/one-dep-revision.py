#!/usr/bin/env python3
"""Fails when Cargo.lock holds a Prometheus-Dynamics git crate at two or more revisions.

A git dependency at two revisions is two crates to Cargo: their types and traits differ, so a
value made by one cannot be handed to the other (Daedalus's `Typed` on `StyxFrame`, Lemnos's
shared ring). This happens when a pin moves in one place and not another (a workspace pin and a
crate pulled in through another dependency). The check reads every committed Cargo.lock and, per
repository under github.com/Prometheus-Dynamics (Daedalus, Lemnos, Eidos, Orion, ...), takes the
revisions its crates are locked at. One repository at two or more revisions fails, naming each of
its crates and the revisions it is at.

Usage: scripts/one-dep-revision.py [Cargo.lock ...]   (default: every Cargo.lock git tracks)
"""
import re
import subprocess
import sys
import tomllib
from collections import defaultdict
from pathlib import Path

ORG = re.compile(
    r"^git\+https://github\.com/Prometheus-Dynamics/(?P<repo>[^?#/]+?)(?:\.git)?(?:\?[^#]*)?#(?P<rev>[0-9a-f]+)$",
    re.IGNORECASE,
)


def locks() -> list[Path]:
    if len(sys.argv) > 1:
        return [Path(p) for p in sys.argv[1:]]
    out = subprocess.run(
        ["git", "ls-files", "--", "Cargo.lock", "*/Cargo.lock"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return [Path(p) for p in out.split()]


def check(lock: Path) -> list[str]:
    packages = tomllib.loads(lock.read_text()).get("package", [])
    # repository -> crate -> revisions
    repos: dict[str, dict[str, set[str]]] = defaultdict(lambda: defaultdict(set))
    for package in packages:
        m = ORG.match(package.get("source", ""))
        if m:
            repos[m["repo"].lower()][package["name"]].add(m["rev"])
    problems = []
    for repo, crates in sorted(repos.items()):
        revs = set().union(*crates.values())
        if len(revs) < 2:
            continue
        lines = [f"{lock}: {repo} is locked at {len(revs)} revisions:"]
        for name, crate_revs in sorted(crates.items()):
            lines.append(f"  {name}: {', '.join(sorted(r[:12] for r in crate_revs))}")
        problems.append("\n".join(lines))
    return problems


def main() -> int:
    paths = locks()
    if not paths:
        print("one-dep-revision: no Cargo.lock to check", file=sys.stderr)
        return 1
    problems = [p for lock in paths for p in check(lock)]
    for p in problems:
        print(p)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
