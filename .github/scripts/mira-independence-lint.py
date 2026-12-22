#!/usr/bin/env python3
"""Fail when EpiScience names MIRA or depends on a MIRA adapter
(stdlib only; backlog 1116d02e).

    .github/scripts/mira-independence-lint.py [--root <dir>]

The mirror, for this repository, of the EpiGraph kernel's lint of the same
name: the classes M1-M4 are the kernel's, the scope is this repository's. A
MIRA adapter lives in its own package and talks to EpiGraph and EpiScience
only through their public REST and MCP APIs. The rule is in
docs/mira-independence.md.

Reports, per file and line, and exits 1 on any finding:
  M1 a MIRA vocabulary IRI or source: `mira-science`, which covers the
     `purl.org/mira-science` namespace (also a suffixed one such as
     `mira-science-v2`) and a run-time fetch of a MIRA context or shape from
     the `MIRA-science` organisation.
  M2 a MIRA prefixed name: lowercase `mira:` not preceded by a letter, digit,
     `_`, `.` or `-` (`mira:Claim`, a `"mira:"` prefix declaration).
  M3 the Discourse Graphs base MIRA builds on: `discoursegraphs.com` or the
     identifier `dg_base`.
  M4 the adapter package: `mira-bridge` or `mira_bridge`, with any suffix
     (`mira-bridge-core`, `mira_bridge_types`): a Cargo or Python dependency,
     an import, a path.
The bare word "mira" is never a finding: it is also a person's name, and a word
is not a dependency. M1, M3 and M4 ignore case; M2 does not (a CURIE prefix is
case-sensitive, and "MIRA:" in prose is not one).

Scanned: every file, except the prose that states the rule and the lint
itself: Markdown under docs/ and at the repository root, and .github/. So
crates/ (with the skill prompts, which are Markdown and ship in the binaries),
migrations/, scripts/, ci/, docs/runbooks/*.sql, Cargo.toml and Cargo.lock are
all read, and a new top-level directory is read without a change here.

Files are the tracked files (`git ls-files`) when <root> is a git work tree,
otherwise every file under <root>. Exit 0 when clean.
"""
import os
import re
import subprocess
import sys

PATTERNS = (
    ("M1", "MIRA vocabulary IRI or source (`mira-science`)",
     re.compile(r"(?<![\w-])mira-science", re.I)),
    ("M2", "MIRA prefixed name (`mira:`)",
     re.compile(r"(?<![\w.-])mira:")),
    ("M3", "Discourse Graphs base (`discoursegraphs.com` / `dg_base`)",
     re.compile(r"(?<![\w-])discoursegraphs\.com|\bdg_base\b", re.I)),
    ("M4", "MIRA adapter package (`mira-bridge`)",
     re.compile(r"(?<![\w-])mira[-_]bridge", re.I)),
)

WALK_SKIP_DIRS = {".git", "target", "node_modules", ".claude"}


def in_scope(rel):
    if rel.startswith(".github/"):
        return False
    prose = rel.endswith(".md") and (rel.startswith("docs/") or "/" not in rel)
    return not prose


def list_files(root):
    """Repo-relative paths, '/'-separated."""
    try:
        out = subprocess.run(
            ["git", "-C", root, "ls-files", "-z"],
            check=True,
            capture_output=True,
        ).stdout
        if out:
            return [p for p in out.decode("utf-8", "replace").split("\0") if p]
    except (OSError, subprocess.CalledProcessError):
        pass
    files = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in WALK_SKIP_DIRS]
        for name in filenames:
            rel = os.path.relpath(os.path.join(dirpath, name), root)
            files.append(rel.replace(os.sep, "/"))
    return files


def scan_text(text):
    """Return [(line number, class, description)] for one file's text."""
    found = []
    for n, line in enumerate(text.split("\n"), 1):
        for cls, desc, rx in PATTERNS:
            for _ in rx.finditer(line):
                found.append((n, cls, desc))
    return sorted(found)


def scan(root):
    findings = []
    for rel in sorted(list_files(root)):
        if not in_scope(rel):
            continue
        try:
            with open(os.path.join(root, rel), encoding="utf-8", errors="replace") as f:
                text = f.read()
        except OSError:
            continue
        for n, cls, desc in scan_text(text):
            findings.append((rel, n, cls, desc))
    return findings


def main(argv):
    root = "."
    if len(argv) == 3 and argv[1] == "--root":
        root = argv[2]
    elif len(argv) != 1:
        print(__doc__.strip().split("\n\n")[1], file=sys.stderr)
        return 2
    findings = scan(root)
    for rel, n, cls, desc in findings:
        print(f"{rel}:{n}: {cls} {desc}")
    if findings:
        print(
            f"mira-independence-lint: {len(findings)} finding(s); "
            "the rule and how to fix one: docs/mira-independence.md",
            file=sys.stderr,
        )
        return 1
    print("mira-independence-lint: clean")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
