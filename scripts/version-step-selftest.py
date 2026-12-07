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

UNITS = [("b", "b"), ("c", "c"), ("f", "f"), ("n", "n")]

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
    in f's build closure), `t` (0.8.0, declares itself an internal tool),
    `b/h` (0.7.0, under b's directory but linked by nothing), `g` (0.5.0,
    in nobody's closure). Tagged `v0.2.0`, then the own unit `n` (0.9.0)
    appears, and b and a change; c, e, f and g do not."""
    root = Path(tmp) / "repo"
    write(
        root / "Cargo.toml",
        '[workspace]\nresolver = "2"\nmembers = ["a", "b", "c", "e", "f", "g", "b/h", "t"]\n\n'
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
    write(
        root / "t" / "Cargo.toml",
        '[package]\nname = "fx-t"\nversion = "0.8.0"\nedition = "2021"\n\n'
        "[package.metadata.leviculum]\ninternal-tool = true\n",
    )
    write(root / "t" / "src" / "lib.rs", "")
    sh(root, "git", "init", "-q", "-b", "master")
    sh(root, "cargo", "generate-lockfile", "--offline")
    commit(root, "base")
    sh(root, "git", "tag", "v0.2.0")
    text = (root / "Cargo.toml").read_text().replace('"0.3.0-dev"', '"0.3.0-dev.4"')
    write(root / "Cargo.toml", text.replace('"t"]', '"t", "n"]'))
    write(root / "n" / "Cargo.toml", '[package]\nname = "fx-n"\nversion = "0.9.0"\nedition = "2021"\n')
    write(root / "n" / "src" / "lib.rs", "")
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
        self.assertEqual(step.closure(self.root, ["f"]), {"a", "e", "f", "Cargo.lock"})

    def test_every_crate_with_a_number_of_its_own_is_accounted_for(self):
        # Three groups with their sums; single lines only for units (and
        # for a crate that is none of the three).
        self.assertIn("CLOSURE-MEMBERS count=1", self.stdout)
        self.assertIn("INTERNAL-TOOLS count=1", self.stdout)
        self.assertNotIn("crate=fx-e", self.stdout)
        self.assertNotIn("crate=fx-t", self.stdout)
        self.assertIn("UNCOVERED crate=fx-g version=0.5.0", self.stdout)
        self.assertNotIn("crate=fx-a ", self.stdout)
        self.assertEqual([c["name"] for c in step.uncovered(self.root, UNITS)], ["fx-b-h", "fx-g"])

    def test_a_crate_under_a_units_directory_that_it_does_not_link_is_uncovered(self):
        # Lying under b/ is not being built into b.
        self.assertIn("UNCOVERED crate=fx-b-h version=0.7.0", self.stdout)

    def test_a_crate_declares_itself_an_internal_tool(self):
        rows = {r["name"]: r["kind"] for r in step.accounting(self.root, UNITS, step.unit_closures(self.root, UNITS))}
        self.assertEqual(rows["fx-t"], "internal")
        self.assertEqual(rows["fx-e"], "closure")
        self.assertIsNone(rows["fx-g"])

    def test_a_unit_new_since_the_tag_is_kept_and_says_so(self):
        self.assertEqual((self.unit("n")["from"], self.unit("n")["to"]), ("0.9.0", "0.9.0"))
        self.assertIn("KEPT unit=n version=0.9.0", self.stdout)
        self.assertIn("(new since v0.2.0)", self.stdout)

    def test_each_raised_unit_names_the_path_that_changed(self):
        self.assertRegex(self.stdout, r"RAISED unit=b from=0\.1\.0 to=0\.1\.1 .*\(closure changed: b/src/lib\.rs\)")
        self.assertRegex(self.stdout, r"RAISED unit=f from=0\.4\.0 to=0\.4\.1 .*\(closure changed: a/src/lib\.rs\)")
        self.assertIn("UNITS count=5 raised=3 kept=2", self.stdout)

    def test_a_stale_entry_at_the_runs_own_path_is_cleared(self):
        # A run killed before its `finally` leaves `<out>/tree` registered
        # with no directory; the next run with the same --out must work,
        # and must not touch the foreign stale entry.
        again = Path(self.tmp.name) / "again"
        sh(self.root, "git", "worktree", "add", "-q", "--detach", str(again / "tree"), "HEAD")
        shutil.rmtree(again / "tree")
        step.run(self.root, "0.3.0", "v0.2.0", again, UNITS, code_unit="c", out=io.StringIO())
        listed = sh(self.root, "git", "worktree", "list", "--porcelain")
        self.assertIn(str(Path(self.tmp.name).resolve() / "stale"), listed)
        self.assertNotIn(str((again / "tree").resolve()), listed)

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

    def test_the_android_code_moves_with_the_version_and_only_with_it(self):
        # A unit's numbers move together or not at all (E39).
        record = {"unit": "c", "changed": True, "base": "0.2.0", "head": "0.2.0", "base_code": 7, "code_floor": 7, "head_code": 7}
        record["to"] = step.target(record, "0.3.0")
        self.assertEqual((record["to"], step.target_code(record)), ("0.2.1", 8))
        record.update(head_code=9)
        self.assertEqual(step.target_code(record), 10)
        # Already raised since the tag: the version is kept, so is the code.
        record = {"unit": "c", "changed": True, "base": "0.2.0", "head": "0.2.3", "base_code": 7, "code_floor": 7, "head_code": 7}
        record["to"] = step.target(record, "0.3.0")
        self.assertEqual((record["to"], step.target_code(record)), ("0.2.3", 7))
        record = {"unit": "c", "changed": False, "base": "0.2.0", "head": "0.2.0", "base_code": 7, "code_floor": 7, "head_code": 7}
        record["to"] = step.target(record, "0.3.0")
        self.assertEqual((record["to"], step.target_code(record)), ("0.2.0", 7))

    def test_a_unit_new_since_the_tag_keeps_its_code(self):
        # loquax-android did not exist at v0.9.0: neither number moves.
        record = {"unit": "c", "changed": True, "base": None, "head": "0.1.22", "base_code": None, "code_floor": 23, "head_code": 23}
        record["to"] = step.target(record, "0.10.0")
        self.assertEqual((record["to"], step.target_code(record)), ("0.1.22", 23))

    def test_the_step_decides_the_code_against_the_landings_floor(self):
        # The tag has no code; the first commit since gave 5, a later one
        # went back to 3 (LV-1307). The landing grows past code_floor, the
        # first code since the tag (5), and the step does the same. A higher
        # code shipped between them and lowered again at HEAD is in neither
        # floor nor head_code, so neither the landing nor the step sees it.
        record = {"unit": "c", "changed": True, "base": "0.2.0", "head": "0.2.0", "base_code": None, "code_floor": 5, "head_code": 3}
        record["to"] = step.target(record, "0.3.0")
        landing = step.bt.next_android_code(True, record["head_code"], record["code_floor"])
        self.assertEqual((record["to"], step.target_code(record)), ("0.2.1", landing))
        self.assertEqual(landing, 6)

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


class RootLock(unittest.TestCase):
    """A registry or git package moving in the root Cargo.lock is a change
    of every root-workspace unit; a path crate's version moving there (what
    every landing's bump does) is not."""

    REG = (
        '\n[[package]]\nname = "fx-reg"\nversion = "{}"\n'
        'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
    )

    def test_a_registry_move_in_the_root_lock_raises_a_root_unit(self):
        with tempfile.TemporaryDirectory(prefix="version-step-lock-") as tmp:
            root = fixture(tmp)
            # The closures first: cargo would drop the made-up package.
            closures = step.unit_closures(root, UNITS)
            self.assertIn("Cargo.lock", closures["b"])
            lock = root / "Cargo.lock"
            write(lock, lock.read_text() + self.REG.format("1.0.0"))
            commit(root, "lock: a registry package")
            sh(root, "git", "tag", "lockbase")
            write(lock, lock.read_text().replace('"1.0.0"', '"1.0.1"'))
            commit(root, "lock: the registry package moves")
            records = {r["unit"]: r for r in step.bt.survey(root, "lockbase", UNITS, "c", paths_of=closures)}
            self.assertTrue(records["b"]["changed"])
            self.assertEqual(step.target(records["b"], "0.3.0"), "0.1.1")
            self.assertTrue(step.bt.changed(root, "lockbase", closures["f"]))
            sh(root, "git", "tag", "lockbase2")
            write(lock, lock.read_text().replace('"0.3.0-dev.4"', '"0.3.0-dev.5"'))
            commit(root, "lock: a path crate's version moves")
            self.assertFalse(step.bt.changed(root, "lockbase2", closures["b"]))


class Conflict(unittest.TestCase):
    """A crate is exactly one of three: one that a unit links and that also
    declares itself an internal tool is a conflict, not a closure member."""

    def test_a_linked_crate_that_declares_itself_an_internal_tool_is_a_conflict(self):
        with tempfile.TemporaryDirectory(prefix="version-step-conflict-") as tmp:
            root = fixture(tmp)
            manifest = root / "e" / "Cargo.toml"
            write(manifest, manifest.read_text() + "\n[package.metadata.leviculum]\ninternal-tool = true\n")
            commit(root, "e: declares itself an internal tool")
            rows = {r["name"]: r for r in step.accounting(root, UNITS, step.unit_closures(root, UNITS))}
            self.assertEqual(rows["fx-e"]["kind"], "conflict")
            self.assertEqual(rows["fx-e"]["units"], ["f"])
            self.assertIn("fx-e", [c["name"] for c in step.uncovered(root, UNITS)])
            sink = io.StringIO()
            step.run(root, "0.3.0", "v0.2.0", Path(tmp) / "out", UNITS, code_unit="c", out=sink)
            self.assertIn(
                "CONFLICT crate=fx-e version=0.6.0 (linked by f and declared an internal tool)", sink.getvalue()
            )
            self.assertIn("CLOSURE-MEMBERS count=0", sink.getvalue())


class CodeFloor(unittest.TestCase):
    """The dry run itself, not a hand-built record, against a tag whose
    code unit carries no version-code (LV-1307, LV-1305)."""

    def codeless_tag(self, root, tag):
        manifest = root / "c" / "Cargo.toml"
        coded = manifest.read_text()
        write(manifest, coded.replace("\n[package.metadata.android]\nversion-code = 7\n", ""))
        commit(root, "c without a code")
        sh(root, "git", "tag", tag)
        return manifest, coded

    def test_the_dry_run_moves_the_code_above_the_first_code_since_a_codeless_tag(self):
        with tempfile.TemporaryDirectory(prefix="version-step-floor-") as tmp:
            root = fixture(tmp)
            manifest, coded = self.codeless_tag(root, "floorbase")
            write(manifest, coded.replace("version-code = 7", "version-code = 5"))
            commit(root, "c gains code 5")
            write(manifest, coded.replace("version-code = 7", "version-code = 3"))
            write(root / "c" / "src" / "lib.rs", "pub fn c() {}\n")
            commit(root, "c goes back to code 3")
            sink = io.StringIO()
            step.run(root, "0.3.0", "floorbase", Path(tmp) / "out", UNITS, code_unit="c", out=sink)
            line = next(l for l in sink.getvalue().splitlines() if " unit=c " in l)
            self.assertIn("RAISED unit=c from=0.2.0 to=0.2.1 code_from=3 code_to=6 ", line)
            self.assertEqual(step.bt.next_android_code(True, 3, 5), 6)

    def test_a_code_unit_manifest_that_does_not_parse_since_the_tag_fails_the_dry_run(self):
        with tempfile.TemporaryDirectory(prefix="version-step-badtoml-") as tmp:
            root = fixture(tmp)
            manifest, coded = self.codeless_tag(root, "badtomlbase")
            write(manifest, "[package\nname = broken\n")
            commit(root, "c manifest broken")
            write(manifest, coded.replace("version-code = 7", "version-code = 5"))
            write(root / "c" / "src" / "lib.rs", "pub fn c() {}\n")
            commit(root, "c manifest repaired with code 5")
            broken = sh(root, "git", "rev-parse", "HEAD~1").strip()[:12]
            with self.assertRaises(step.Failure) as caught:
                step.run(root, "0.3.0", "badtomlbase", Path(tmp) / "out", UNITS, code_unit="c", out=io.StringIO())
            self.assertIn(f"c/Cargo.toml at {broken}", str(caught.exception))
            self.assertIn("does not parse", str(caught.exception))


class RealTree(unittest.TestCase):
    def test_every_crate_in_the_tree_is_a_unit_in_a_unit_or_the_trees(self):
        # A new crate with a number of its own that no artefact builds would
        # never be raised by the version step: name it a unit, give it the
        # workspace's version, or link it from a unit.
        missing = step.uncovered(step.ROOT, step.bt.OWN_UNITS)
        self.assertEqual(missing, [], "crates no version step raises")


if __name__ == "__main__":
    unittest.main(verbosity=2)
