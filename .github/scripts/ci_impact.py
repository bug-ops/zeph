#!/usr/bin/env python3
"""Map changed paths to affected workspace packages and CI integration suites (#7236).

Reads changed file paths (one per line) and `cargo metadata --no-deps` output, resolves
each path to its owning workspace package, expands to reverse transitive workspace
dependents, and prints GITHUB_OUTPUT-style `impact-<key>=value` lines:

  full=true|false        run every suite (unknown or global path changed)
  suites=,a,b,           integration suites whose target crate is affected
  postgres=true|false    any postgres archive/suite is needed

Unknown paths fall back to `full=true`, so a missed mapping only costs time, never coverage.
Usage:
  ci_impact.py --changed FILE [--metadata FILE]
  ci_impact.py --full
  ci_impact.py --self-test
"""
import argparse
import json
import os
import subprocess
import sys

# Integration suite -> workspace package whose closure must contain a change to run it.
SUITES = {
    "qdrant": "zeph-memory",
    "zeph-db-postgres": "zeph-db",
    "zeph-memory-postgres": "zeph-memory",
    "zeph-index-postgres": "zeph-index",
    "zeph-orchestration-postgres": "zeph-orchestration",
}
POSTGRES_SUITES = [s for s in SUITES if s.endswith("-postgres")]

# Paths that cannot influence compiled code or tests.
NEUTRAL_PREFIXES = ("book/", "docs/", "specs/", ".local/")
NEUTRAL_SUFFIXES = (".md",)
NEUTRAL_NAMES = ("LICENSE", "LICENSE-APACHE")


def load_metadata(path):
    if path:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(out.stdout)


def compute(changed, metadata):
    root = metadata["workspace_root"].rstrip("/")
    packages = {}
    for pkg in metadata["packages"]:
        manifest_dir = os.path.dirname(pkg["manifest_path"])
        rel = os.path.relpath(manifest_dir, root)
        packages[pkg["name"]] = {
            "dir": "" if rel == "." else rel.replace(os.sep, "/"),
            "deps": {d["name"] for d in pkg["dependencies"]},
        }
    names = set(packages)

    seeds = set()
    for path in changed:
        path = path.strip()
        if not path:
            continue
        if path.startswith(NEUTRAL_PREFIXES) or path.endswith(NEUTRAL_SUFFIXES) or path in NEUTRAL_NAMES:
            continue
        owner = None
        for name, info in packages.items():
            d = info["dir"]
            if d and path.startswith(d + "/"):
                owner = name
                break
        if owner is None:
            # Root package owns src/, tests/, build.rs only; anything else is global.
            root_pkg = next((n for n, i in packages.items() if i["dir"] == ""), None)
            if root_pkg and (path.startswith(("src/", "tests/")) or path == "build.rs"):
                owner = root_pkg
        if owner is None:
            return {"full": True, "affected": names}
        seeds.add(owner)

    affected = set(seeds)
    queue = list(seeds)
    while queue:
        current = queue.pop()
        for name, info in packages.items():
            if current in info["deps"] and name not in affected:
                affected.add(name)
                queue.append(name)
    return {"full": False, "affected": affected}


def render(result):
    full = result["full"]
    affected = result["affected"]
    suites = [s for s, crate in SUITES.items() if full or crate in affected]
    postgres = any(s in suites for s in POSTGRES_SUITES)
    return {
        "full": str(full).lower(),
        "suites": "," + ",".join(suites) + "," if suites else ",",
        "postgres": str(postgres).lower(),
    }


def self_test():
    def pkg(name, d, deps):
        return {
            "name": name,
            "manifest_path": f"/w/{d}/Cargo.toml" if d else "/w/Cargo.toml",
            "dependencies": [{"name": x} for x in deps],
        }

    meta = {
        "workspace_root": "/w",
        "packages": [
            pkg("zeph", "", ["zeph-core", "zeph-tui"]),
            pkg("zeph-common", "crates/zeph-common", []),
            pkg("zeph-db", "crates/zeph-db", ["zeph-common"]),
            pkg("zeph-memory", "crates/zeph-memory", ["zeph-db"]),
            pkg("zeph-index", "crates/zeph-index", ["zeph-db"]),
            pkg("zeph-orchestration", "crates/zeph-orchestration", ["zeph-db"]),
            pkg("zeph-core", "crates/zeph-core", ["zeph-memory"]),
            pkg("zeph-tui", "crates/zeph-tui", ["zeph-core"]),
            pkg("zeph-vault", "crates/zeph-vault", []),
        ],
    }
    all_suites = "," + ",".join(SUITES) + ","

    def run(files):
        return render(compute(files, meta))

    leaf = run(["crates/zeph-tui/src/app.rs"])
    assert leaf == {"full": "false", "suites": ",", "postgres": "false"}, leaf
    vault = run(["crates/zeph-vault/src/lib.rs", "README.md"])
    assert vault["suites"] == "," and vault["postgres"] == "false", vault
    common = run(["crates/zeph-common/src/lib.rs"])
    assert common["suites"] == all_suites and common["postgres"] == "true", common
    db = run(["crates/zeph-db/Cargo.toml"])
    assert db["suites"] == all_suites, db
    mem = run(["crates/zeph-memory/src/x.rs"])
    assert mem["suites"] == ",qdrant,zeph-memory-postgres,", mem
    idx = run(["crates/zeph-index/src/x.rs"])
    assert idx["suites"] == ",zeph-index-postgres," and idx["postgres"] == "true", idx
    root_src = run(["src/main.rs"])
    assert root_src["full"] == "false" and root_src["suites"] == ",", root_src
    for global_path in ["Cargo.toml", "Cargo.lock", ".github/workflows/ci.yml", ".cargo/config.toml", "docker/Dockerfile"]:
        res = run(["crates/zeph-vault/src/lib.rs", global_path])
        assert res["full"] == "true" and res["suites"] == all_suites, (global_path, res)
    moved = run(["crates/zeph-vault/src/a.rs", "crates/zeph-index/src/a.rs"])
    assert moved["suites"] == ",zeph-index-postgres,", moved
    docs = run(["book/src/a.md", "specs/x/spec.md"])
    assert docs == {"full": "false", "suites": ",", "postgres": "false"}, docs
    print("ci_impact self-test OK")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--changed")
    parser.add_argument("--metadata")
    parser.add_argument("--full", action="store_true", help="emit the all-suites result without inspecting paths")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return
    if args.full:
        result = {"full": True, "affected": set()}
    elif args.changed:
        with open(args.changed, encoding="utf-8") as f:
            changed = f.read().splitlines()
        result = compute(changed, load_metadata(args.metadata))
    else:
        parser.error("--changed or --full is required")
    for key, value in render(result).items():
        print(f"impact-{key}={value}")


if __name__ == "__main__":
    sys.exit(main())
