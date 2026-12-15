#!/usr/bin/env python3
"""Assemble the spec context for the advisory PR review (#7240).

Always includes the constitution and the system invariants; for every changed
`crates/<name>/...` path it adds the specs that mention that crate (the three with the most
mentions). From each spec only the `Key Invariants` and `NEVER` sections are kept, which are
the binding constraints per specs/README.md. Output is Markdown on stdout, capped in size.
Usage: spec_context.py CHANGED_FILE_LIST
"""
import glob
import re
import sys

MAX_CHARS = 90_000
PER_CRATE_SPECS = 3
KEEP = re.compile(r"key invariants|never", re.IGNORECASE)


def sections(text):
    parts = re.split(r"(?m)^(?=## )", text)
    return [p for p in parts if p.startswith("## ") and KEEP.search(p.splitlines()[0])]


def render(path, text, whole=False):
    body = text if whole else "\n".join(sections(text)) or text[:3000]
    return f"\n### {path}\n\n{body.strip()}\n"


def main():
    with open(sys.argv[1], encoding="utf-8") as f:
        changed = [ln.strip() for ln in f if ln.strip()]
    crates = sorted({m.group(1) for p in changed if (m := re.match(r"crates/([^/]+)/", p))})
    if any(p.startswith(("src/", "tests/")) for p in changed):
        crates.append("zeph")

    specs = {p: open(p, encoding="utf-8").read() for p in sorted(glob.glob("specs/*/spec.md"))}
    out = ["# Binding specification excerpts\n"]
    out.append(render("specs/constitution.md", open("specs/constitution.md", encoding="utf-8").read(), whole=True))
    inv = "specs/001-system-invariants/spec.md"
    out.append(render(inv, specs[inv]))

    chosen = []
    for crate in crates:
        needle = re.compile(r"(?<![\w-])" + re.escape(crate) + r"(?![\w-])")
        ranked = sorted(
            ((len(needle.findall(t)), p) for p, t in specs.items() if p != inv),
            reverse=True,
        )
        chosen += [p for n, p in ranked[:PER_CRATE_SPECS] if n > 0 and p not in chosen]
    for p in chosen:
        out.append(render(p, specs[p]))
    text = "".join(out)
    if len(text) > MAX_CHARS:
        text = text[:MAX_CHARS] + "\n\n[spec context truncated]\n"
    print(text)
    print(f"\nChanged crates: {', '.join(crates) or 'none'}")


if __name__ == "__main__":
    main()
