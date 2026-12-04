#!/usr/bin/env python3
"""Fixtures for scripts/version-step.py (LV-1073 slice 2).

A scripted git repository with a workspace and two units of their own, one
changed since the previous tag and one not, run through the dry run. What
must hold: only the changed unit is raised, the tree's development number
becomes the plain one, the notes list the commits, and the fixture's working
tree, index and worktree list are as they were before.

Usage: python3 -I scripts/version-step-selftest.py
"""

import importlib.util
import io
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


step = load("version_step", "version-step.py")

UNITS = [("b", "b"), ("c", "c"), ("f", "f")]

GIT_ID = ["-c", "user.name=fx", "-c", "user.email=fx@example.invalid", "-c", "commit.gpgsign=false"]


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def sh(root, *args):
    return subprocess.run(args, cwd=root, check=True, capture_output=True, text=True).stdout


def commit(root, message):
    sh(root, "git", "add", "-A")
    sh(root, "git", *GIT_ID, "commit", "-q", "-m", message)


def fixture(tmp):
    """Workspace crate `a` at 0.3.0-dev.4, own units `b` (0.1.0), `c`
    (0.2.0, Android code 7) and `f` (0.4.0, path dependencies on `a` and
    `e`); crates with a number of their own that are no unit: `e` (0.6.0,
    in f's build closure), `b/h` (0.7.0, under b's directory), `g` (0.5.0,
    in nobody's closure). Tagged `v0.2.0`, then b and a change, c, e, f
    and g do not."""
    root = Path(tmp) / "repo"
    write(
        root / "Cargo.toml",
        '[workspace]\nresolver = "2"\nmembers = ["a", "b", "c", "e", "f", "g", "b/h"]\n\n'
        '[workspace.package]\n# the window\nversion = "0.3.0-dev"\nedition = "2021"\n',
    )
    write(root / "a" / "Cargo.toml", '[package]\nname = "fx-a"\nversion.workspace = true\nedition.workspace = true\n')
    write(root / "a" / "src" / "lib.rs", "")
    write(root / "b" / "Cargo.toml", '[package]\nname = "fx-b"\nversion = "0.1.0"\nedition = "2021"\n')
    write(root / "b" / "src" / "lib.rs", "")
    write(
        root / "c" / "Cargo.toml",
        '[package]\nname = "fx-c"\nversion = "0.2.0"\nedition = "2021"\n\n'
        "[package.metadata.android]\nversion-code = 7\n",
    )
    write(root / "c" / "src" / "lib.rs", "")
    for name, version in [("e", "0.6.0"), ("g", "0.5.0"), ("b/h", "0.7.0")]:
        crate = name.replace("/", "-")
        write(root / name / "Cargo.toml", f'[package]\nname = "fx-{crate}"\nversion = "{version}"\nedition = "2021"\n')
        write(root / name / "src" / "lib.rs", "")
    write(
        root / "f" / "Cargo.toml",
        '[package]\nname = "fx-f"\nversion = "0.4.0"\nedition = "2021"\n\n'
        '[dependencies]\nfx-a = { path = "../a" }\nfx-e = { path = "../e" }\n\n'
        '[dev-dependencies]\nfx-g = { path = "../g" }\n',
    )
    write(root / "f" / "src" / "lib.rs", "")
    sh(root, "git", "init", "-q", "-b", "master")
    sh(root, "cargo", "generate-lockfile", "--offline")
    commit(root, "base")
    sh(root, "git", "tag", "v0.2.0")
    text = (root / "Cargo.toml").read_text().replace('"0.3.0-dev"', '"0.3.0-dev.4"')
    write(root / "Cargo.toml", text)
    sh(root, "cargo", "generate-lockfile", "--offline")
    commit(root, "versions: workspace 0.3.0-dev.4")
    write(root / "b" / "src" / "lib.rs", "pub fn b() {}\n")
    commit(root, "b: a function\n\nChangelog: fx-b gains a function.\n")
    write(root / "a" / "src" / "lib.rs", "pub fn a() {}\n")
    commit(root, "a: a function")
    write(root / "docs" / "x.md", "x\n")
    commit(root, "docs: outside every unit")
    return root


def state(root):
    """What a dry run must not move: HEAD, index and tree status, worktrees,
    every manifest's bytes."""
    manifests = {p: (root / p).read_text() for p in ["Cargo.toml", "Cargo.lock", "b/Cargo.toml", "c/Cargo.toml"]}
    return (
        sh(root, "git", "rev-parse", "HEAD"),
        sh(root, "git", "status", "--porcelain", "--untracked-files=all"),
        sh(root, "git", "worktree", "list", "--porcelain"),
        manifests,
    )


class DryRun(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory(prefix="version-step-")
        cls.root = fixture(cls.tmp.name)
        # Two worktrees that are not the step's: a live one and a stale one
        # whose directory is gone. Both must survive the dry run; `git
        # worktree prune` would take the stale one with it.
        sh(cls.root, "git", "worktree", "add", "-q", "--detach", str(Path(cls.tmp.name) / "live"), "HEAD")
        stale = Path(cls.tmp.name) / "stale"
        sh(cls.root, "git", "worktree", "add", "-q", "--detach", str(stale), "HEAD")
        shutil.rmtree(stale)
        cls.before = state(cls.root)
        cls.out = Path(cls.tmp.name) / "out"
        sink = io.StringIO()
        cls.summary = step.run(cls.root, "0.3.0", "v0.2.0", cls.out, UNITS, code_unit="c", out=sink)
        cls.stdout = sink.getvalue()
        cls.after = state(cls.root)
        cls.patch = (cls.out / "version-0.3.0.patch").read_text()
        cls.notes = (cls.out / "notes-0.3.0.md").read_text()

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def unit(self, name):
        return next(u for u in self.summary["units"] if u["unit"] == name)

    def test_only_the_changed_unit_is_raised(self):
        self.assertEqual((self.unit("b")["from"], self.unit("b")["to"]), ("0.1.0", "0.1.1"))
        self.assertEqual((self.unit("c")["from"], self.unit("c")["to"]), ("0.2.0", "0.2.0"))
        self.assertIn('+version = "0.1.1"', self.patch)
        self.assertNotIn("c/Cargo.toml", self.patch)

    def test_a_change_in_a_path_dependency_raises_the_unit(self):
        # f's own directory did not change, a (its path dependency) did:
        # the binary f builds is a new one and gets a new number.
        self.assertEqual((self.unit("f")["from"], self.unit("f")["to"]), ("0.4.0", "0.4.1"))
        self.assertIn("a: a function", self.section("f"))
        self.assertNotIn("b: a function", self.section("f"))

    def test_a_dev_dependency_is_not_in_the_build_closure(self):
        self.assertEqual(step.closure(self.root, ["f"]), {"a", "e", "f"})

    def test_every_crate_with_a_number_of_its_own_is_accounted_for(self):
        self.assertIn("NOT-A-UNIT crate=fx-e version=0.6.0 (in the build closure of f)", self.stdout)
        self.assertIn("NOT-A-UNIT crate=fx-b-h version=0.7.0 (under a directory of the build closure of b)", self.stdout)
        self.assertIn("UNCOVERED crate=fx-g version=0.5.0", self.stdout)
        self.assertNotIn("crate=fx-a ", self.stdout)
        self.assertEqual([c["name"] for c in step.uncovered(self.root, UNITS, exempt={})], ["fx-g"])
        self.assertEqual(step.uncovered(self.root, UNITS, exempt={"fx-g": "a lab"}), [])

    def test_the_tree_gets_its_plain_version(self):
        ws = self.unit(step.WORKSPACE)
        self.assertEqual((ws["from"], ws["to"]), ("0.3.0-dev.4", "0.3.0"))
        self.assertIn('-version = "0.3.0-dev.4"\n+version = "0.3.0"', self.patch)

    def test_the_lock_follows_the_raised_numbers(self):
        self.assertIn('+version = "0.3.0"', self.patch.split("Cargo.lock", 1)[1])
        self.assertIn('+version = "0.1.1"', self.patch.split("Cargo.lock", 1)[1])

    def test_the_patch_applies_to_head(self):
        check = subprocess.run(
            ["git", "apply", "--check", str(self.out / "version-0.3.0.patch")], cwd=self.root, capture_output=True
        )
        self.assertEqual(check.returncode, 0, check.stderr)

    def test_the_dry_run_leaves_the_fixture_untouched(self):
        self.assertEqual(self.after, self.before)

    def test_foreign_worktree_entries_survive(self):
        listed = self.after[2]
        self.assertIn(str(Path(self.tmp.name).resolve() / "live"), listed)
        self.assertIn(str(Path(self.tmp.name).resolve() / "stale"), listed)

    def section(self, name):
        """The lines of the notes' `### <name> (...)` section."""
        part = self.notes.split(f"\n### {name} (", 1)[1]
        return part.split("\n#", 1)[0]

    def test_the_notes_put_each_commit_under_its_own_unit(self):
        self.assertIn("0.1.0 -> 0.1.1, 1 commits)", self.section("b"))
        self.assertIn("b: a function", self.section("b"))
        self.assertNotIn("a: a function", self.section("b"))
        self.assertIn("0.2.0, kept, 0 commits)", self.section("c"))
        self.assertNotIn("- ", self.section("c"))
        self.assertIn("a: a function", self.section(step.WORKSPACE))
        self.assertNotIn("b: a function", self.section(step.WORKSPACE))

    def test_the_summary_names_raised_and_kept_units(self):
        self.assertIn("RAISED unit=b from=0.1.0 to=0.1.1", self.stdout)
        self.assertIn("KEPT unit=c version=0.2.0", self.stdout)

    def test_an_out_inside_the_working_tree_is_refused(self):
        before = state(self.root)
        for inside in [self.root / "dry", self.root / "docs" / ".." / "dry2"]:
            with self.assertRaises(step.Failure):
                step.run(self.root, "0.3.0", "v0.2.0", inside, [("b", "b")], out=io.StringIO())
        self.assertEqual(state(self.root), before)

    def test_the_notes_list_the_commits(self):
        self.assertEqual(self.summary["commits"], 4)
        for subject in ["b: a function", "a: a function", "docs: outside every unit"]:
            self.assertIn(subject, self.notes)
        self.assertIn("fx-b gains a function.", self.notes)
        self.assertIn("without a changelog line: 3", self.notes)

    def test_a_unit_raised_since_the_tag_keeps_its_number(self):
        # Later passes raised b by hand: the step must not raise it again.
        record = {"unit": "b", "changed": True, "base": "0.1.0", "head": "0.1.4"}
        self.assertEqual(step.target(record, "0.3.0"), "0.1.4")
        record = {"unit": "d", "changed": True, "base": None, "head": "0.0.1"}
        self.assertEqual(step.target(record, "0.3.0"), "0.0.1")

    def test_the_android_code_grows_with_a_raised_unit(self):
        record = {"unit": "c", "changed": True, "base": "0.2.0", "head": "0.2.0", "base_code": 7, "head_code": 7}
        self.assertEqual(step.target_code(record), 8)
        record.update(head_code=9)
        self.assertEqual(step.target_code(record), 9)
        record.update(changed=False, head_code=7)
        self.assertEqual(step.target_code(record), 7)

    def test_a_tag_without_a_version_code_moves_the_code(self):
        # The tag cannot show that the code grew, so it grows: one step too
        # many costs nothing, one too few and Android refuses the update.
        record = {"unit": "c", "changed": True, "base": None, "head": "0.2.0", "base_code": None, "head_code": 23}
        self.assertEqual(step.target_code(record), 24)
        record.update(head_code=None)
        self.assertEqual(step.target_code(record), 1)
        record.update(changed=False, head_code=23)
        self.assertEqual(step.target_code(record), 23)
        # bump-touched answers from the same rule.
        self.assertEqual(step.bt.next_android_code(True, 23, None), 24)
        self.assertEqual(step.bt.next_android_code(True, 9, 7), 9)
        self.assertEqual(step.bt.next_android_code(True, 7, 7), 8)

    def test_a_version_that_is_not_plain_is_refused(self):
        with self.assertRaises(step.Failure):
            step.run(self.root, "0.3.0-rc.1", "v0.2.0", Path(self.tmp.name) / "bad", [], out=sys.stderr)

    def test_a_tag_that_is_no_ancestor_is_refused(self):
        sh(self.root, "git", "tag", "-f", "nowhere", sh(self.root, "git", *GIT_ID, "commit-tree", "-m", "x", "HEAD^{tree}").strip())
        try:
            with self.assertRaises(step.Failure):
                step.run(self.root, "0.3.0", "nowhere", Path(self.tmp.name) / "bad2", [], out=sys.stderr)
        finally:
            sh(self.root, "git", "tag", "-d", "nowhere")

    def test_the_manifests_parse_after_the_patch(self):
        tree = Path(self.tmp.name) / "applied"
        sh(self.root, "git", "worktree", "add", "-q", "--detach", str(tree), "HEAD")
        try:
            sh(tree, "git", "apply", str(self.out / "version-0.3.0.patch"))
            data = tomllib.loads((tree / "Cargo.toml").read_text())
            self.assertEqual(data["workspace"]["package"]["version"], "0.3.0")
            self.assertIn("# the window\n", (tree / "Cargo.toml").read_text())
        finally:
            sh(self.root, "git", "worktree", "remove", "--force", str(tree))


class RealTree(unittest.TestCase):
    def test_every_crate_in_the_tree_is_a_unit_in_a_unit_or_the_trees(self):
        # A new crate with a number of its own that no artefact builds would
        # never be raised by the version step: name it a unit, give it the
        # workspace's version, or link it from a unit.
        missing = step.uncovered(step.ROOT, step.bt.OWN_UNITS)
        self.assertEqual(missing, [], "crates no version step raises")


if __name__ == "__main__":
    unittest.main(verbosity=2)
