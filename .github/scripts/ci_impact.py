#!/usr/bin/env python3
"""Map changed paths to affected workspace packages and CI integration suites (#7236).

Reads changed file paths (one per line) and `cargo metadata --no-deps` output, resolves
each path to its owning workspace package, expands to reverse transitive workspace
dependents, and prints GITHUB_OUTPUT-style `impact-<key>=value` lines:

  full=true|false        run every suite (unknown or global path changed)
  suites=,a,b,           integration suites whose target crate is affected
  postgres=true|false    any postgres archive/suite is needed
  test-filter=EXPR       nextest filterset for the unit-test shards (#7246); empty means
                         run every test (full result, nothing affected, or --full-tests)
  shards=["1/N",..]      JSON array for the unit-test shard matrix: 12 entries for a full run,
                         else scaled to the share of tests in the affected packages (#7259)

Test counts come from `#[test]`-style attribute lines per owning package. Macro-generated
tests (rstest cases, proptest!) are under-counted, which only costs speed, never coverage.

Unknown paths fall back to `full=true`, so a missed mapping only costs time, never coverage.
Usage:
  ci_impact.py --changed FILE [--metadata FILE] [--root DIR] [--full-tests]
  ci_impact.py --full
  ci_impact.py --self-test
"""
import argparse
import json
import math
import os
import re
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
MAX_SHARDS = 12
TEST_ATTR_RE = re.compile(r"^\s*#\[(?:\w+::)*test(?=[\]\(\s])", re.MULTILINE)
POSTGRES_SUITES = [s for s in SUITES if s.endswith("-postgres")]

# Paths that cannot influence compiled code or tests.
NEUTRAL_PREFIXES = ("book/", "docs/", "specs/", ".local/")
NEUTRAL_SUFFIXES = (".md",)
NEUTRAL_NAMES = ("LICENSE", "LICENSE-APACHE")

# Files read at test time by a package that does not own them and does not depend on the
# owning package. The owner is seeded in addition to the file's directory owner, and the
# lookup runs before the neutral-path rule so `book/` can still seed a package.
EXTRA_OWNERS = {
    "crates/zeph-core/config/default.toml": ["zeph-config"],
    "book/src/advanced/sub-agents.md": ["zeph-subagent"],
}

# Source files that reach outside their own package through CARGO_MANIFEST_DIR, mapped to why
# the impact map stays correct. Any new such file must be added here after the dependency is
# mapped (EXTRA_OWNERS entry, or a path that already resolves to a full run); the self-test
# audit fails on an unlisted reader.
CROSS_READERS = {
    "crates/zeph-config/tests/default_toml_consistency.rs": "reads crates/zeph-core/config/default.toml (EXTRA_OWNERS)",
    "crates/zeph-config/tests/interaction_config.rs": "reads crates/zeph-core/config/default.toml (EXTRA_OWNERS)",
    "crates/zeph-config/src/providers/thinking.rs": "reads root config/default.toml (unknown root path, full run)",
    "crates/zeph-config/src/security.rs": "reads root config/default.toml (unknown root path, full run)",
    "crates/zeph-subagent/tests/book_examples.rs": "reads book/src/advanced/sub-agents.md (EXTRA_OWNERS)",
    "crates/zeph-subagent/tests/bundled_definitions.rs": "reads root .zeph/agents (unknown root path, full run)",
    "crates/zeph-tui/tests/e2e.rs": "runs the whole binary through cargo (owner-independent e2e)",
}
SOURCE_ROOTS = ("crates", "src", "tests")
MANIFEST_READER_WINDOW = 6
MANIFEST_DIR_ESCAPE = re.compile(r"\.parent\(\)|\.ancestors\(\)|\.pop\(\)|/\.\.|\"\.\.|\.\./")
INCLUDE_RE = re.compile(r'include_(?:str|bytes|dir)!\(\s*"([^"]+)"\s*\)')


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


def workspace_packages(metadata):
    root = metadata["workspace_root"].rstrip("/")
    packages = {}
    for pkg in metadata["packages"]:
        manifest_dir = os.path.dirname(pkg["manifest_path"])
        rel = os.path.relpath(manifest_dir, root)
        packages[pkg["name"]] = {
            "dir": "" if rel == "." else rel.replace(os.sep, "/"),
            "deps": {d["name"] for d in pkg["dependencies"]},
        }
    return packages


def owner_of(path, packages):
    """Return the workspace package owning `path`, or None when the path is not package-owned."""
    for name, info in packages.items():
        d = info["dir"]
        if d and path.startswith(d + "/"):
            return name
    # Root package owns src/, tests/, build.rs only; anything else is global.
    root_pkg = next((n for n, i in packages.items() if i["dir"] == ""), None)
    if root_pkg and (path.startswith(("src/", "tests/")) or path == "build.rs"):
        return root_pkg
    return None


def is_neutral(path):
    return path.startswith(NEUTRAL_PREFIXES) or path.endswith(NEUTRAL_SUFFIXES) or path in NEUTRAL_NAMES


def transitive_dependents(seeds, packages):
    affected = set(seeds)
    queue = list(seeds)
    while queue:
        current = queue.pop()
        for name, info in packages.items():
            if current in info["deps"] and name not in affected:
                affected.add(name)
                queue.append(name)
    return affected


def transitive_dependencies(start, packages):
    seen = set()
    queue = [start]
    while queue:
        info = packages.get(queue.pop())
        if info is None:
            continue
        for dep in info["deps"]:
            if dep in packages and dep not in seen:
                seen.add(dep)
                queue.append(dep)
    return seen


def compute(changed, metadata):
    packages = workspace_packages(metadata)
    names = set(packages)

    seeds = set()
    for path in changed:
        path = path.strip()
        if not path:
            continue
        extra = EXTRA_OWNERS.get(path)
        if extra:
            seeds.update(extra)
        owner = owner_of(path, packages)
        if owner is not None:
            seeds.add(owner)
            continue
        if extra or is_neutral(path):
            continue
        return {"full": True, "affected": names}

    return {"full": False, "affected": transitive_dependents(seeds, packages)}


def test_filter(result, full_tests):
    """Nextest filterset for the affected packages; empty string means run every test."""
    if full_tests or result["full"] or not result["affected"]:
        return ""
    return " | ".join(f"package(={name})" for name in sorted(result["affected"]))


def shard_count(result, full_tests, test_counts):
    """Shards for the unit-test job: MAX_SHARDS unless the filterset selects a small share."""
    if not test_filter(result, full_tests) or not test_counts:
        return MAX_SHARDS
    total = sum(test_counts.values())
    if total == 0:
        return MAX_SHARDS
    selected = sum(test_counts.get(name, 0) for name in result["affected"])
    return min(max(math.ceil(MAX_SHARDS * selected / total), 1), MAX_SHARDS)


def render(result, full_tests=False, test_counts=None):
    full = result["full"]
    affected = result["affected"]
    suites = [s for s, crate in SUITES.items() if full or crate in affected]
    postgres = any(s in suites for s in POSTGRES_SUITES)
    return {
        "full": str(full).lower(),
        "suites": "," + ",".join(suites) + "," if suites else ",",
        "postgres": str(postgres).lower(),
        "test-filter": test_filter(result, full_tests),
        "shards": json.dumps(
            [f"{i}/{n}" for n in [shard_count(result, full_tests, test_counts)] for i in range(1, n + 1)],
            separators=(",", ":"),
        ),
    }


def count_tests(root, packages):
    """Test attribute lines per owning workspace package."""
    counts = dict.fromkeys(packages, 0)
    for rel in source_files(root):
        owner = owner_of(rel, packages)
        if owner is None:
            continue
        with open(os.path.join(root, rel), encoding="utf-8") as f:
            counts[owner] += len(TEST_ATTR_RE.findall(f.read()))
    return counts


def source_files(root):
    for top in SOURCE_ROOTS:
        base = os.path.join(root, top)
        if os.path.isfile(base) or not os.path.isdir(base):
            continue
        for dirpath, dirnames, filenames in os.walk(base):
            dirnames[:] = [d for d in dirnames if d not in ("target", "node_modules")]
            for filename in filenames:
                if filename.endswith(".rs"):
                    yield os.path.relpath(os.path.join(dirpath, filename), root).replace(os.sep, "/")


def reads_outside_package(lines):
    """True when CARGO_MANIFEST_DIR is followed within a few lines by an upward path step."""
    for i, line in enumerate(lines):
        if "CARGO_MANIFEST_DIR" not in line:
            continue
        window = lines[i : i + 1 + MANIFEST_READER_WINDOW]
        if any(MANIFEST_DIR_ESCAPE.search(w) for w in window):
            return True
    return False


def audit_cross_readers(root, metadata, cross_readers=None, extra_owners=None):
    """Return error strings for test-time reads that the impact map does not cover (#7246)."""
    cross_readers = CROSS_READERS if cross_readers is None else cross_readers
    extra_owners = EXTRA_OWNERS if extra_owners is None else extra_owners
    packages = workspace_packages(metadata)
    errors = []
    for rel in source_files(root):
        with open(os.path.join(root, rel), encoding="utf-8") as f:
            text = f.read()
        lines = text.splitlines()
        if rel not in cross_readers and reads_outside_package(lines):
            errors.append(f"{rel}: reads outside its package via CARGO_MANIFEST_DIR but is not in CROSS_READERS")
        reader = owner_of(rel, packages)
        if reader is None:
            continue
        reader_dir = packages[reader]["dir"]
        allowed = {reader} | transitive_dependencies(reader, packages)
        for match in INCLUDE_RE.finditer(text):
            literal = match.group(1)
            if literal.startswith(("$", "/")):
                continue
            target = os.path.normpath(os.path.join(os.path.dirname(rel), literal)).replace(os.sep, "/")
            if reader_dir and target.startswith(reader_dir + "/"):
                continue
            if target in extra_owners:
                continue
            owner = owner_of(target, packages)
            if owner is None:
                if is_neutral(target):
                    errors.append(f"{rel}: include of neutral path {target} is invisible to the impact map")
                continue
            if owner not in allowed:
                errors.append(f"{rel}: include of {target} (owner {owner}) is neither a dependency nor an EXTRA_OWNERS key")
    for key in extra_owners:
        if not os.path.exists(os.path.join(root, key)):
            errors.append(f"EXTRA_OWNERS key {key} does not exist")
    for key in cross_readers:
        if not os.path.exists(os.path.join(root, key)):
            errors.append(f"CROSS_READERS key {key} does not exist")
    return errors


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
    FULL_SHARDS = json.dumps([f"{i}/{MAX_SHARDS}" for i in range(1, MAX_SHARDS + 1)], separators=(",", ":"))

    def run(files, full_tests=False):
        return render(compute(files, meta), full_tests)

    leaf = run(["crates/zeph-tui/src/app.rs"])
    assert leaf == {
        "full": "false",
        "suites": ",",
        "postgres": "false",
        "test-filter": "package(=zeph) | package(=zeph-tui)",
        "shards": FULL_SHARDS,
    }, leaf
    assert run(["crates/zeph-tui/src/app.rs"], full_tests=True)["test-filter"] == "", "--full-tests keeps suites, drops filter"
    vault = run(["crates/zeph-vault/src/lib.rs", "README.md"])
    assert vault["suites"] == "," and vault["postgres"] == "false", vault
    assert vault["test-filter"] == "package(=zeph-vault)", vault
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
    assert root_src["test-filter"] == "package(=zeph)", root_src
    for global_path in ["Cargo.toml", "Cargo.lock", ".github/workflows/ci.yml", ".cargo/config.toml", "docker/Dockerfile"]:
        res = run(["crates/zeph-vault/src/lib.rs", global_path])
        assert res["full"] == "true" and res["suites"] == all_suites and res["test-filter"] == "", (global_path, res)
    moved = run(["crates/zeph-vault/src/a.rs", "crates/zeph-index/src/a.rs"])
    assert moved["suites"] == ",zeph-index-postgres,", moved
    docs = run(["book/src/a.md", "specs/x/spec.md"])
    assert docs == {"full": "false", "suites": ",", "postgres": "false", "test-filter": "", "shards": FULL_SHARDS}, docs
    assert render({"full": True, "affected": set()})["test-filter"] == ""
    shard_self_test(meta)

    # A .md inside a package is owned by it (zeph-skills embeds skills/**/SKILL.md).
    skill = run(["crates/zeph-vault/skills/x/SKILL.md"])
    assert skill["test-filter"] == "package(=zeph-vault)", skill
    assert run(["crates/zeph-tui/README.md"])["test-filter"] == "package(=zeph) | package(=zeph-tui)"

    # EXTRA_OWNERS: one case per entry, evaluated before the neutral-path rule.
    extra_meta = {
        "workspace_root": "/w",
        "packages": meta["packages"]
        + [pkg("zeph-config", "crates/zeph-config", []), pkg("zeph-subagent", "crates/zeph-subagent", [])],
    }
    cfg = render(compute(["crates/zeph-core/config/default.toml"], extra_meta))
    assert cfg["full"] == "false" and cfg["test-filter"] == (
        "package(=zeph) | package(=zeph-config) | package(=zeph-core) | package(=zeph-tui)"
    ), cfg
    book = render(compute(["book/src/advanced/sub-agents.md"], extra_meta))
    assert book["full"] == "false" and book["test-filter"] == "package(=zeph-subagent)", book
    assert run(["book/src/other.md"])["test-filter"] == "", "other book pages stay neutral"

    audit_self_test(meta)
    print("ci_impact self-test OK")


def shard_self_test(meta):
    counts = {"zeph": 100, "zeph-vault": 20, "zeph-core": 300, "zeph-tui": 80, "zeph-common": 500}
    total = sum(counts.values())

    def shards(files, full_tests=False, test_counts=counts):
        out = render(compute(files, meta), full_tests, test_counts)["shards"]
        parsed = json.loads(out)
        n = len(parsed)
        assert parsed == [f"{i}/{n}" for i in range(1, n + 1)], out
        return n

    assert "\n" not in render({"full": True, "affected": set()})["shards"]
    assert shards(["crates/zeph-vault/src/lib.rs"]) == 1, "20/1000 of 12 rounds up to 1"
    assert shards(["crates/zeph-tui/src/a.rs"]) == math.ceil(MAX_SHARDS * (100 + 80) / total)
    assert shards(["crates/zeph-core/src/a.rs"]) == math.ceil(MAX_SHARDS * (300 + 100 + 80) / total)
    assert shards(["crates/zeph-common/src/a.rs"]) == MAX_SHARDS, "closure covering everything"
    assert shards(["crates/zeph-vault/src/lib.rs"], full_tests=True) == MAX_SHARDS
    assert shards(["crates/zeph-vault/src/lib.rs"], test_counts=None) == MAX_SHARDS
    assert shards(["crates/zeph-vault/src/lib.rs"], test_counts={"zeph": 0}) == MAX_SHARDS, "zero total"
    assert shards(["Cargo.toml"]) == MAX_SHARDS, "global path"
    assert shards(["book/src/a.md"]) == MAX_SHARDS, "empty affected set"
    assert len(TEST_ATTR_RE.findall("#[test]\n  #[tokio::test(flavor = \"x\")]\n#[cfg(test)]\n#[test_case(1)]\n")) == 2


def audit_self_test(meta):
    import tempfile

    # The real tree must satisfy the audit (needs real metadata, so the helper loads its own).
    root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    real = load_metadata(None)
    errors = audit_cross_readers(root, real)
    assert not errors, "\n".join(errors)

    def write(base, rel, text):
        path = os.path.join(base, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)

    with tempfile.TemporaryDirectory() as tmp:
        base = os.path.realpath(tmp)
        write(base, "crates/zeph-vault/src/lib.rs", "// vault\n")
        write(base, "crates/zeph-tui/src/lib.rs", "// tui\n")
        write(base, "crates/zeph-core/src/lib.rs", "// core\n")
        # Unlisted reader that climbs out with .parent() (the shape a grep for '../..' misses).
        write(
            base,
            "crates/zeph-vault/tests/reader.rs",
            'let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))\n    .parent()\n    .unwrap();\n',
        )
        errs = audit_cross_readers(base, meta, cross_readers={}, extra_owners={})
        assert any("tests/reader.rs" in e and "CROSS_READERS" in e for e in errs), errs
        assert not audit_cross_readers(
            base, meta, cross_readers={"crates/zeph-vault/tests/reader.rs": "test"}, extra_owners={}
        ), "listed reader passes"
        forms = {
            "join_dotdot_slash": 'Path::new(env!("CARGO_MANIFEST_DIR")).join("../x")',
            "join_dotdot": 'Path::new(env!("CARGO_MANIFEST_DIR")).join("..")',
            "ancestors": 'Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2)',
            "pop": 'let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR")); p.pop();',
        }
        for name, line in forms.items():
            write(base, f"crates/zeph-vault/tests/{name}.rs", line + "\n")
        errs = audit_cross_readers(base, meta, cross_readers={}, extra_owners={})
        for name in forms:
            assert any(f"tests/{name}.rs" in e for e in errs), (name, errs)
        write(base, "crates/zeph-vault/tests/inside.rs", 'let d = env!("CARGO_MANIFEST_DIR");\nlet f = Path::new(d).join("fixtures");\n')
        errs = audit_cross_readers(base, meta, cross_readers={}, extra_owners={})
        assert not any("inside.rs" in e for e in errs), errs

    with tempfile.TemporaryDirectory() as tmp:
        base = os.path.realpath(tmp)
        write(base, "crates/zeph-vault/src/lib.rs", "// vault\n")
        write(base, "crates/zeph-core/src/lib.rs", "// core\n")
        write(base, "crates/zeph-core/data.txt", "x\n")
        # include_str! into a package the reader does not depend on.
        write(base, "crates/zeph-vault/src/inc.rs", 'const X: &str = include_str!("../../zeph-core/data.txt");\n')
        errs = audit_cross_readers(base, meta, cross_readers={}, extra_owners={})
        assert any("inc.rs" in e and "zeph-core" in e for e in errs), errs
        # Same include is fine when the reader depends on the owner (zeph-core -> zeph-memory).
        write(base, "crates/zeph-memory/data.txt", "x\n")
        write(base, "crates/zeph-memory/src/lib.rs", "// mem\n")
        write(base, "crates/zeph-core/src/inc.rs", 'const X: &str = include_str!("../../zeph-memory/data.txt");\n')
        errs = audit_cross_readers(base, meta, cross_readers={}, extra_owners={})
        assert not any("zeph-core/src/inc.rs" in e for e in errs), errs
        # Stale EXTRA_OWNERS key is reported.
        errs = audit_cross_readers(base, meta, cross_readers={}, extra_owners={"gone/file.toml": ["zeph-core"]})
        assert any("gone/file.toml" in e for e in errs), errs


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--changed")
    parser.add_argument("--metadata")
    parser.add_argument("--root", default=".", help="workspace root used to count tests per package")
    parser.add_argument("--full", action="store_true", help="emit the all-suites result without inspecting paths")
    parser.add_argument(
        "--full-tests",
        action="store_true",
        help="keep the suite scoping but emit an empty test-filter (run every unit test)",
    )
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return
    test_counts = None
    if args.full:
        result = {"full": True, "affected": set()}
    elif args.changed:
        with open(args.changed, encoding="utf-8") as f:
            changed = f.read().splitlines()
        metadata = load_metadata(args.metadata)
        result = compute(changed, metadata)
        test_counts = count_tests(args.root, workspace_packages(metadata))
    else:
        parser.error("--changed or --full is required")
    for key, value in render(result, args.full_tests, test_counts).items():
        print(f"impact-{key}={value}")


if __name__ == "__main__":
    sys.exit(main())
