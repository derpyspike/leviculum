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
import os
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
    """Workspace crate `a` at 0.3.0-dev.4, own units `b` (0.1.0) and `c`
    (0.2.0, Android code 7), `d` new since the tag; tagged `v0.2.0`, then
    b and a change, c does not."""
    root = Path(tmp) / "repo"
    write(
        root / "Cargo.toml",
        '[workspace]\nresolver = "2"\nmembers = ["a", "b", "c"]\n\n'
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
        cls.before = state(cls.root)
        cls.out = Path(cls.tmp.name) / "out"
        with open(os.devnull, "w") as sink:
            cls.summary = step.run(
                cls.root, "0.3.0", "v0.2.0", cls.out, [("b", "b"), ("c", "c")], code_unit="c", out=sink
            )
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

    def test_a_version_that_is_not_plain_is_refused(self):
        with self.assertRaises(step.Failure):
            step.run(self.root, "0.3.0-rc.1", "v0.2.0", Path(self.tmp.name) / "bad", [], out=sys.stderr)

    def test_a_tag_that_is_no_ancestor_is_refused(self):
        sh(self.root, "git", "tag", "-f", "nowhere", sh(self.root, "git", "commit-tree", "-m", "x", "HEAD^{tree}").strip())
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


if __name__ == "__main__":
    unittest.main(verbosity=2)
