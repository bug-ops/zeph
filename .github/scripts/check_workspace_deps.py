#!/usr/bin/env python3
"""Fail when a root [workspace.dependencies] entry has no consumer (#7238).

`[lints.cargo] unused_dependencies` only inspects each crate's own tables, so an orphaned
root entry (the #6901/#6963 bug class) goes unnoticed. This reads every workspace member
manifest, collects dependency keys declared with `workspace = true` (all dependency kinds
and target-specific tables), and reports root entries nobody consumes. Entries that must
stay without a consumer go to .github/workspace-deps-allow.txt, one name per line, with a
reason in a `#` comment.
"""
import glob
import sys
import tomllib

ALLOW_FILE = ".github/workspace-deps-allow.txt"
KINDS = ("dependencies", "dev-dependencies", "build-dependencies")


def uses(manifest):
    names = set()

    def scan(tables):
        for kind in KINDS:
            for name, spec in tables.get(kind, {}).items():
                if isinstance(spec, dict) and spec.get("workspace") is True:
                    names.add(name)

    scan(manifest)
    for target in manifest.get("target", {}).values():
        scan(target)
    scan(manifest.get("workspace", {}))
    return names


def main():
    with open("Cargo.toml", "rb") as f:
        root = tomllib.load(f)
    declared = set(root.get("workspace", {}).get("dependencies", {}))
    consumed = uses({k: v for k, v in root.items() if k != "workspace"})
    for path in glob.glob("crates/*/Cargo.toml"):
        with open(path, "rb") as f:
            consumed |= uses(tomllib.load(f))
    try:
        with open(ALLOW_FILE, encoding="utf-8") as f:
            allowed = {ln.split("#")[0].strip() for ln in f if ln.split("#")[0].strip()}
    except FileNotFoundError:
        allowed = set()
    orphans = sorted(declared - consumed - allowed)
    stale = sorted(allowed - declared)
    if orphans:
        print("Unused [workspace.dependencies] entries (remove them, or allow-list with a reason in "
              f"{ALLOW_FILE}):", file=sys.stderr)
        for name in orphans:
            print(f"  {name}", file=sys.stderr)
    if stale:
        print(f"Entries in {ALLOW_FILE} that are no longer declared (remove them):", file=sys.stderr)
        for name in stale:
            print(f"  {name}", file=sys.stderr)
    if orphans or stale:
        sys.exit(1)
    print(f"OK: {len(declared)} workspace dependencies, all consumed")


if __name__ == "__main__":
    main()
