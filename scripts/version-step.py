#!/usr/bin/env python3
"""The version step, as a dry run (LV-1073 slice 2, rule:strands).

A version is the last step of a repair strand, made by this script: one
number for the tree, and every unit with a number of its own raised only
when its files changed since the previous tag. This order builds the dry
run alone: it computes the step in a scratch worktree, writes the result as
a patch and the draft notes into `--out`, removes the worktree and prints a
summary. It tags nothing, commits nothing, pushes nothing, and the real
tree, its index and its worktree list are as they were.

A unit is an artefact the version step builds and publishes: a package,
an APK, a firmware image in the release (decision E39); flashable alone is
not enough. Every crate in the tree is exactly one of three, read from the
tree and not from a list in this file:

  * a published unit (bump-touched.py's OWN_UNITS, and the workspace);
  * a closure member: its directory is in the build closure of a unit
    (or it carries the workspace's version);
  * an internal tool, declared by the crate itself in its own manifest:

        [package.metadata.leviculum]
        internal-tool = true

    for a lab, a fuzz target, a measurement image: built here, never
    published, its number never raised.

A crate with a number of its own that is none of the three is UNCOVERED,
one that a unit links and that also carries the key is a CONFLICT, and the
selftest's real-tree case refuses both. Lying under a unit's
directory is not being built into it. The summary prints the units one per
line, and the closure members and internal tools as two sums.

What moves:

  * the tree (the workspace's `[workspace.package] version`) gets the
    plain version asked for: 0.10.0-dev.24 -> 0.10.0, the development
    suffix goes;
  * a unit of its own (the list and the paths a unit answers for are
    bump-touched.py's OWN_UNITS and EXTRA_PATHS, one list for both) gets
    its next patch number when a file in its build closure changed since
    the tag and it still carries the tag's number. The build closure is
    the unit's own directory and that of every local crate it builds in
    (normal and build dependencies, not dev ones), from `cargo metadata`:
    a firmware whose leviculum-core moved is a new binary (decision E36).
    The closure holds the Cargo.lock of the unit's workspace too (the root
    lock for the root workspace's units), and a lock counts only when a
    registry or git package in it moved (bump-touched's first_change). A
    unit already raised since the tag (bump-touched raises at every landing
    until the slice removes it), or new since the tag, keeps its number: a
    version never goes backwards. Each unit's line names its reason;
  * a unit's numbers move together or not at all (E39): loquax-android's
    version-code rises by one above the larger of its code and its floor
    exactly when its version rises. The floor is the landing's
    (bump-touched's code_floor): the tag's code, or, when the tag has none,
    the first code a commit since the tag shows;
  * every Cargo.lock naming a raised crate follows (bump-touched's
    refresh_locks, offline).

The notes: a commit may carry `Changelog: <text>` lines in its message;
they are collected first. No commit carried one when this was written
(design, section 5), so the notes of 0.10.0 are handwork once, and what the
script gives is the raw material: the commits per unit, and the count of
commits without a changelog line.

Usage:
  python3 -I scripts/version-step.py 0.10.0 --since v0.9.0 --out DIR [--dry-run]
The fixtures are scripts/version-step-selftest.py.

Exit 0 = the dry run was written. Exit 2 = it could not be (not a plain
version, a tag that does not resolve or is no ancestor of HEAD, a cargo or
git failure).
"""

import argparse
import importlib.util
import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def _load_bump_touched():
    spec = importlib.util.spec_from_file_location("bump_touched", Path(__file__).resolve().parent / "bump-touched.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


bt = _load_bump_touched()
Failure = bt.Failure
WORKSPACE = bt.WORKSPACE
git = bt.git

PLAIN = re.compile(r"^\d+\.\d+\.\d+$")
CHANGELOG = re.compile(r"^changelog:\s*(.+)$", re.I | re.M)


def target(record, version):
    """The number a unit leaves the step with."""
    if record["unit"] == WORKSPACE:
        return version
    if record["changed"] and record["base"] is not None and record["head"] == record["base"]:
        return bt.next_version(record["head"])
    return record["head"]


def target_code(record):
    """The Android version-code a unit leaves the step with: it moves with
    the version and only with it (E39), to code_above(head_code,
    code_floor), the landing's own rule (LV-1307). survey puts code_floor in
    the record: the tag's code, or, when the tag has none, the FIRST code a
    commit since the tag carries. Only that floor and HEAD are read: a
    higher code that a later landing shipped and that HEAD lowered again is
    not seen, and the step can pick a code below it."""
    if record["to"] == record["head"]:
        return record["head_code"]
    return bt.code_above(record["head_code"], record["code_floor"])


def _metadata(root, crate_dir, cache):
    """`cargo metadata` of the workspace `crate_dir` belongs to, cached by
    that workspace's members."""
    if crate_dir not in cache:
        proc = subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--offline", "--all-features"]
            + ["--manifest-path", str(root / crate_dir / "Cargo.toml")],
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            raise Failure(f"cargo metadata in {crate_dir}: {proc.stderr.strip()}")
        meta = json.loads(proc.stdout)
        packages = {p["id"]: p for p in meta["packages"]}
        for member in meta["workspace_members"]:
            cache[_rel(root, packages[member])] = meta
        cache.setdefault(crate_dir, meta)
    return cache[crate_dir]


def _rel(root, package):
    crate_dir = Path(package["manifest_path"]).parent.resolve()
    try:
        return crate_dir.relative_to(Path(root).resolve()).as_posix()
    except ValueError as error:
        raise Failure(f"{package['name']} lies outside the tree: {crate_dir}") from error


def closure(root, paths, cache=None):
    """The directories of the build closure of the crates at `paths`: each
    path, and every local crate (no registry or git source) reached by a
    normal or build dependency. Dev dependencies build no artefact. All
    features are on: a board image enables features the default leaves out
    (leviculum-nrf's GNSS links vendor/nmea0183), and a closure too wide
    raises a number once too often, never one too few."""
    root = Path(root)
    cache = {} if cache is None else cache
    dirs = set()
    for path in paths:
        path = path.rstrip("/")
        dirs.add(path)
        if not (root / path / "Cargo.toml").exists():
            continue
        meta = _metadata(root, path, cache)
        packages = {p["id"]: p for p in meta["packages"]}
        nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
        todo = [i for i, p in packages.items() if p["source"] is None and _rel(root, p) == path]
        seen = set(todo)
        while todo:
            for dep in nodes[todo.pop()]["deps"]:
                if dep["pkg"] in seen or all(k["kind"] == "dev" for k in dep["dep_kinds"]):
                    continue
                seen.add(dep["pkg"])
                todo.append(dep["pkg"])
        dirs |= {_rel(root, packages[i]) for i in seen if packages[i]["source"] is None}
        # The workspace's lock, as a file: a registry or git package moving
        # in it is a new binary too.
        lock = Path(meta["workspace_root"]).resolve().relative_to(root.resolve()) / "Cargo.lock"
        if (root / lock).exists():
            dirs.add(lock.as_posix())
    return dirs


def unit_closures(root, own_units, extra_paths=bt.EXTRA_PATHS):
    """{unit: sorted build-closure paths}, the workspace unit first."""
    cache = {}
    return {name: sorted(closure(root, paths, cache)) for name, _, _, paths in bt.units(root, own_units, extra_paths)}


def own_numbered_crates(root, own_units):
    """[{name, version, dir, internal}] of every tracked crate with a
    version of its own (not `version.workspace`) that is not a unit's
    crate; `internal` is its own `internal-tool` declaration."""
    unit_dirs = {crate_dir for _, crate_dir in own_units}
    tracked = git(root, "ls-files", "--", "Cargo.toml", "*/Cargo.toml").stdout.split()
    crates = []
    for manifest in tracked:
        package = tomllib.loads((Path(root) / manifest).read_text()).get("package", {})
        crate_dir = str(Path(manifest).parent)
        if isinstance(package.get("version"), str) and crate_dir not in unit_dirs:
            internal = package.get("metadata", {}).get("leviculum", {}).get("internal-tool") is True
            crates.append({"name": package["name"], "version": package["version"], "dir": crate_dir, "internal": internal})
    return crates


def accounting(root, own_units, closures):
    """Every crate of `own_numbered_crates` with its kind: "closure" when a
    unit builds it in, "internal" when it declares itself an internal tool,
    "conflict" when both hold (a crate is exactly one of the three, and a
    stale key on a crate a unit came to link would hide that its number
    ships), None when it is neither."""
    rows = []
    for crate in own_numbered_crates(root, own_units):
        holders = [name for name, dirs in closures.items() if crate["dir"] in dirs]
        if holders and crate["internal"]:
            kind = "conflict"
        else:
            kind = "closure" if holders else "internal" if crate["internal"] else None
        rows.append({**crate, "units": holders, "kind": kind})
    return rows


def uncovered(root, own_units, extra_paths=bt.EXTRA_PATHS):
    """The crates with a number of their own that are not exactly one of the
    three: no unit, in no unit's build closure and not declared an internal
    tool, or linked by a unit and declared an internal tool (a conflict)."""
    closures = unit_closures(Path(root), own_units, extra_paths)
    return [r for r in accounting(root, own_units, closures) if r["kind"] in (None, "conflict")]


def specs(paths):
    # A trailing slash, as bump-touched: `loquax` must not take `loquax-android/`.
    # A closure's lock is left out: every landing rewrites it.
    return [p.rstrip("/") + "/" for p in paths if Path(p).name != "Cargo.lock"]


def commits(root, since, paths=None):
    """[(sha12, subject, [changelog lines])], oldest first."""
    args = ["log", "--reverse", "--format=%h%x00%s%x00%B%x1e", "--abbrev=12", f"{since}..HEAD"]
    if paths is not None:
        if not specs(paths):
            return []
        args += ["--", *specs(paths)]
    result = []
    for entry in git(root, *args).stdout.split("\x1e"):
        if not entry.strip():
            continue
        sha, subject, body = entry.strip("\n").split("\x00", 2)
        result.append((sha, subject, [m.strip() for m in CHANGELOG.findall(body)]))
    return result


def notes(version, since, since_sha, records, per_unit, everything):
    lines = [f"# Leviculum {version}: draft notes", ""]
    lines.append(f"Generated by scripts/version-step.py from the {len(everything)} commits since {since} ({since_sha}).")
    lined = [(sha, text) for sha, _, texts in everything for text in texts]
    bare = sum(1 for _, _, texts in everything if not texts)
    lines += ["", "## Changelog lines", ""]
    if lined:
        lines += [f"- {text} ({sha})" for sha, text in lined]
    else:
        lines.append(
            f"No commit since {since} carries a `Changelog:` line: these notes are handwork once, "
            "and the commits per unit below are their raw material."
        )
    lines += ["", f"Commits without a changelog line: {bare}", "", "## Units", ""]
    for record in records:
        name = record["unit"]
        moved = f"{record['head']} -> {record['to']}" if record["to"] != record["head"] else f"{record['head']}, kept"
        lines += [f"### {name} ({moved}, {len(per_unit[name])} commits)", ""]
        lines += [f"- {sha} {subject}" for sha, subject, _ in per_unit[name]]
        lines.append("")
    lines += ["## All commits", ""]
    lines += [f"- {sha} {subject}" for sha, subject, _ in everything]
    return "\n".join(lines) + "\n"


def apply(tree, records, code_unit):
    """Write the new numbers into the scratch worktree; refresh its locks."""
    raised = [r for r in records if r["to"] != r["head"] or r.get("code_to") != r.get("head_code")]
    names = {r["unit"]: bt.package_names(tree, r) for r in raised}
    for record in raised:
        path = tree / record["manifest"]
        text = path.read_text()
        if record["to"] != record["head"]:
            text = bt.set_section_version(text, record["section"], record["to"])
        if record["unit"] == code_unit and record["code_to"] != record["head_code"]:
            text = bt.set_android_code(text, record["code_to"])
        path.write_text(text)
    bumped = [name for r in raised for name in names[r["unit"]]]
    if bumped:
        bt.refresh_locks(tree, bumped)


def run(
    root,
    version,
    since,
    out_dir,
    own_units=bt.OWN_UNITS,
    code_unit=bt.ANDROID_CODE_UNIT,
    extra_paths=bt.EXTRA_PATHS,
    out=sys.stdout,
):
    """The dry run; returns the summary it printed, as a dict."""
    root = Path(root)
    if not PLAIN.match(version):
        raise Failure(f"{version!r} is not a plain version (major.minor.patch)")
    if not bt.base_resolves(root, since):
        raise Failure(f"tag {since} does not resolve")
    if not bt.is_ancestor(root, since):
        raise Failure(f"{since} is not an ancestor of HEAD")
    since_sha = git(root, "rev-parse", "--short=12", f"{since}^{{commit}}").stdout.strip()
    head_sha = git(root, "rev-parse", "--short=12", "HEAD").stdout.strip()
    out_dir = Path(out_dir).resolve()
    toplevel = Path(git(root, "rev-parse", "--show-toplevel").stdout.strip()).resolve()
    if out_dir.is_relative_to(toplevel):
        # The patch and the notes would be left in the tree the run claims
        # to leave as it was.
        raise Failure(f"--out {out_dir} lies inside the working tree {toplevel}")
    out_dir.mkdir(parents=True, exist_ok=True)
    tree = out_dir / "tree"
    if not tree.exists():
        # A run killed before its `finally` left its own entry registered;
        # only that one goes, by its path (`prune` would take every stale one).
        git(root, "worktree", "remove", "--force", str(tree), check=False)
    git(root, "worktree", "add", "-q", "--detach", str(tree), "HEAD")
    try:
        closures = unit_closures(tree, own_units, extra_paths)
        records = bt.survey(tree, since, own_units, code_unit, extra_paths, paths_of=closures)
        for record in records:
            record["to"] = target(record, version)
            if record["unit"] == code_unit:
                record["code_to"] = target_code(record)
        apply(tree, records, code_unit)
        patch = git(tree, "diff", "--binary", "HEAD").stdout
        per_unit = {r["unit"]: commits(tree, since, closures[r["unit"]]) for r in records}
        everything = commits(tree, since)
        crates = accounting(tree, own_units, closures)
    finally:
        # Only the worktree this run added, by its path: `git worktree
        # prune` would also drop other worktrees' stale entries.
        git(root, "worktree", "remove", "--force", str(tree), check=False)
    patch_path = out_dir / f"version-{version}.patch"
    notes_path = out_dir / f"notes-{version}.md"
    patch_path.write_text(patch)
    notes_path.write_text(notes(version, since, since_sha, records, per_unit, everything))

    print(f"version-step: dry run, {version} against {since} ({since_sha}), HEAD {head_sha}", file=out)
    raised = [r for r in records if r["to"] != r["head"]]
    print(f"UNITS count={len(records)} raised={len(raised)} kept={len(records) - len(raised)}", file=out)
    units = []
    for r in records:
        count = len(per_unit[r["unit"]])
        code = ""
        if r["unit"] == code_unit:
            code = f" code_from={r['head_code']} code_to={r['code_to']}"
        if r["base"] is None:
            why = f"new since {since}"
        elif r["changed"]:
            why = f"closure changed: {r['first_change']}"
            if r["to"] == r["head"]:
                why = f"already raised since {since}'s {r['base']}; {why}"
        else:
            why = f"unchanged since {since}"
        if r["to"] != r["head"]:
            print(f"RAISED unit={r['unit']} from={r['head']} to={r['to']}{code} commits={count} ({why})", file=out)
        else:
            print(f"KEPT unit={r['unit']} version={r['head']}{code} commits={count} ({why})", file=out)
        units.append({"unit": r["unit"], "from": r["head"], "to": r["to"], "commits": count})
    for kind, label in [("closure", "CLOSURE-MEMBERS"), ("internal", "INTERNAL-TOOLS")]:
        print(f"{label} count={sum(1 for c in crates if c['kind'] == kind)}", file=out)
    for c in crates:
        if c["kind"] is None:
            print(f"UNCOVERED crate={c['name']} version={c['version']} (no unit builds it, no internal-tool key)", file=out)
        elif c["kind"] == "conflict":
            linked = ", ".join(c["units"])
            print(
                f"CONFLICT crate={c['name']} version={c['version']} (linked by {linked} and declared an internal tool)",
                file=out,
            )
    bare = sum(1 for _, _, texts in everything if not texts)
    print(f"commits={len(everything)} without_changelog_line={bare}", file=out)
    print(f"patch: {patch_path}", file=out)
    print(f"notes: {notes_path}", file=out)
    print("dry run: nothing tagged, committed or pushed; the tree is as it was", file=out)
    return {"units": units, "commits": len(everything), "patch": patch_path, "notes": notes_path}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("version", help="the plain version of the tree, e.g. 0.10.0")
    parser.add_argument("--since", required=True, help="the previous version's tag, e.g. v0.9.0")
    parser.add_argument("--out", required=True, help="directory for the scratch worktree, patch and notes")
    parser.add_argument("--dry-run", action="store_true", default=True, help="the default and only mode")
    args = parser.parse_args()
    try:
        run(ROOT, args.version, args.since, args.out)
    except Failure as error:
        print(f"version-step: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
