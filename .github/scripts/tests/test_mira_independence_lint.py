"""Tests for .github/scripts/mira-independence-lint.py: EpiScience names no MIRA
term and depends on no MIRA adapter (backlog 1116d02e).

Run from the repository root (the CI `test` job does, before anything else):

    python3 -m unittest discover -s .github/scripts/tests -v

MIRA_LINT_ROOT points the live-repository test at another checkout.
"""

import contextlib
import importlib.util
import io
import os
import shutil
import subprocess
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "mira-independence-lint.py")
ROOT = os.environ.get("MIRA_LINT_ROOT") or os.path.join(HERE, "..", "..", "..")


def load():
    spec = importlib.util.spec_from_file_location("mira_independence_lint", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


lint = load()


def classes(text):
    return [cls for _, cls, _ in lint.scan_text(text)]


class ScanText(unittest.TestCase):
    def test_mira_vocabulary_iri_is_m1(self):
        self.assertEqual(classes('"@context": "https://purl.org/mira-science/context.jsonld"'), ["M1"])
        # A run-time fetch of the schema from its source organisation.
        self.assertEqual(classes("let url = \"https://raw.githubusercontent.com/MIRA-science/schema/main/mira.shacl\";"), ["M1"])
        # A versioned or suffixed namespace is still the MIRA vocabulary.
        self.assertEqual(classes('"@context": "https://purl.org/mira-science-v2/"'), ["M1"])

    def test_mira_prefixed_name_is_m2(self):
        self.assertEqual(classes('kind: "mira:Claim"'), ["M2"])
        self.assertEqual(classes("-- maps to mira:observationBase"), ["M2"])
        self.assertEqual(classes('{"@type": "mira:Evidence"}'), ["M2"])

    def test_discourse_graphs_base_is_m3(self):
        self.assertEqual(classes("const DG: &str = \"https://discoursegraphs.com/schema/\";"), ["M3"])
        self.assertEqual(classes("prefix dg_base"), ["M3"])

    def test_adapter_package_is_m4(self):
        self.assertEqual(classes('mira-bridge = { path = "../mira-bridge" }'), ["M4", "M4"])
        self.assertEqual(classes("from mira_bridge import plan"), ["M4"])
        self.assertEqual(classes('name = "MIRA_Bridge"'), ["M4"])
        # An adapter split into suffixed packages is still the adapter.
        self.assertEqual(classes('mira-bridge-core = "0.1"'), ["M4"])
        self.assertEqual(classes("use mira_bridge_types::Claim;"), ["M4"])
        self.assertEqual(classes('mira-bridges = "0.1"'), ["M4"])

    def test_bare_word_and_look_alikes_pass(self):
        # The bare word is also a person's name; it is never a finding.
        for ok in (
            "Mira Kestrel joined Halvren Optics",
            "(Mira Kestrel: Person)",
            "a mirage, admiration",
            "admira:x",
            "palmira:y",
            "x.mira:z",
            "dg_baseline",
            "my_dg_base",
            "mirascience",
            "MIRA: an acronym in prose",
        ):
            self.assertEqual(classes(ok), [], ok)

    def test_findings_carry_line_numbers(self):
        self.assertEqual(
            lint.scan_text("ok\n// see mira:Claim\n"),
            [(2, "M2", "MIRA prefixed name (`mira:`)")],
        )


class InScope(unittest.TestCase):
    def test_the_repository_is_scanned(self):
        for rel in (
            "crates/episcience-core/src/lib.rs",
            "crates/episcience-api/Cargo.toml",
            "crates/episcience-db/tests/x.rs",
            # A skill prompt is Markdown, but it ships in the binaries.
            "crates/episcience-core/src/synthesis/skills/markdown/baseline.md",
            "migrations/5043_external_blobs.sql",
            "migrations/legacy/5004_create_protocols.sql",
            "migrations/README.md",
            # Operators apply these to the database.
            "docs/runbooks/5043-undo.sql",
            "scripts/ci-seed.sql",
            "ci/providers.toml",
            "Cargo.toml",
            "Cargo.lock",
            # Default-in: a surface added later needs no change to the lint.
            ".cargo/config.toml",
            "newdir/x.py",
        ):
            self.assertTrue(lint.in_scope(rel), rel)

    def test_the_prose_and_the_lint_are_not(self):
        for rel in (
            "README.md",
            "CLAUDE.md",
            "docs/mira-independence.md",
            "docs/runbooks/wiki-curator-agent.md",
            ".github/workflows/ci.yml",
            ".github/scripts/mira-independence-lint.py",
            ".github/scripts/tests/test_mira_independence_lint.py",
        ):
            self.assertFalse(lint.in_scope(rel), rel)


class Scan(unittest.TestCase):
    def tree(self, files, git=False):
        d = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, d, ignore_errors=True)
        for rel, text in files.items():
            path = os.path.join(d, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as f:
                f.write(text)
        if git:
            subprocess.run(["git", "-C", d, "init", "-q"], check=True)
            subprocess.run(["git", "-C", d, "add", "-A"], check=True)
        return d

    def run_main(self, root):
        # Keep the findings the script prints out of the plan job's log.
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return lint.main(["lint", "--root", root])

    def test_a_planted_term_is_red(self):
        root = self.tree({
            "crates/episcience-core/src/lib.rs": "pub fn f() {}\n// mira:Claim\n",
            "migrations/5999_x.sql": "-- https://purl.org/mira-science/\n",
            "docs/runbooks/5999-undo.sql": "-- dg_base\n",
            "Cargo.toml": "[dependencies]\nmira-bridge = \"0.1\"\n",
        })
        self.assertEqual(
            [(rel, n, cls) for rel, n, cls, _ in lint.scan(root)],
            [
                ("Cargo.toml", 2, "M4"),
                ("crates/episcience-core/src/lib.rs", 2, "M2"),
                ("docs/runbooks/5999-undo.sql", 1, "M3"),
                ("migrations/5999_x.sql", 1, "M1"),
            ],
        )
        self.assertEqual(self.run_main(root), 1)

    def test_the_rule_text_is_green(self):
        root = self.tree({
            "docs/mira-independence.md": "never `mira:` or purl.org/mira-science\n",
            "README.md": "no `mira-bridge` dependency\n",
            "crates/episcience-core/src/lib.rs": "// Mira Kestrel\n",
        })
        self.assertEqual(lint.scan(root), [])
        self.assertEqual(self.run_main(root), 0)

    def test_a_git_tree_scans_its_tracked_files(self):
        # In a work tree the files are `git ls-files`: a tracked planted term
        # is red, and an untracked build artefact is not read.
        root = self.tree({"crates/a/src/lib.rs": "// dg_base\n"}, git=True)
        with open(os.path.join(root, "crates", "a", "src", "untracked.rs"), "w") as f:
            f.write("// mira:Claim\n")
        self.assertEqual([(rel, cls) for rel, _, cls, _ in lint.scan(root)], [("crates/a/src/lib.rs", "M3")])


class LiveRepository(unittest.TestCase):
    """The CI check: this checkout names no MIRA term."""

    def test_the_scan_reads_the_repository(self):
        # An empty file list would make the check below pass on anything.
        scanned = {rel for rel in lint.list_files(ROOT) if lint.in_scope(rel)}
        for rel in (
            "Cargo.toml",
            "Cargo.lock",
            "crates/episcience-core/Cargo.toml",
            "crates/episcience-db/src/lib.rs",
            "migrations/5043_external_blobs.sql",
        ):
            self.assertIn(rel, scanned)

    def test_the_repository_is_independent_of_mira(self):
        findings = lint.scan(ROOT)
        self.assertEqual(findings, [], "\n".join(f"{r}:{n}: {c} {d}" for r, n, c, d in findings))


if __name__ == "__main__":
    unittest.main()
