#!/usr/bin/env python3
"""The version step, as a dry run (LV-1073 slice 2, rule:strands).

A version is the last step of a repair strand, made by this script: one
number for the tree, and every unit with a number of its own raised only
when its files changed since the previous tag. This order builds the dry
run alone: it computes the step in a scratch worktree, writes the result as
a patch and the draft notes into `--out`, removes the worktree and prints a
summary. It tags nothing, commits nothing, pushes nothing, and the real
tree, its index and its worktree list are as they were.

A unit is what a user installs or flashes. Every other crate with a
number of its own is named in the summary: NOT-A-UNIT when its directory
lies in a unit's build closure (a library inside an artefact, raised with
it), UNCOVERED when no unit builds it, which the selftest's real-tree case
refuses.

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
    A Cargo.lock counts only when a registry or git package in it moved. A unit already raised since the tag
    (bump-touched raises at every landing until the slice removes it), or
    new since the tag, keeps its number: a version never goes backwards;
  * loquax-android's version-code follows bump-touched's
    next_android_code, the rule a landing uses too;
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
    """The Android version-code a unit leaves the step with (bump-touched's
    next_android_code, the one rule for both)."""
    return bt.next_android_code(record["changed"], record["head_code"], record["base_code"])


# Crates with a number of their own that are no artefact and that no
# artefact builds, each with the line that says so. The reviewer decides
# an entry; the selftest's real-tree case refuses a crate missing here.
NOT_ARTEFACTS = {
    "leviculum-heap-lab": "a host lab linked by nothing (leviculum-heap-lab/Cargo.toml#package)",
}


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
    return dirs


def unit_closures(root, own_units, extra_paths=bt.EXTRA_PATHS):
    """{unit: sorted build-closure paths}, the workspace unit first."""
    cache = {}
    return {name: sorted(closure(root, paths, cache)) for name, _, _, paths in bt.units(root, own_units, extra_paths)}


def _inside(path, dirs):
    return any(path == d or path.startswith(d + "/") for d in dirs)


def own_numbered_crates(root, own_units):
    """[{name, version, dir}] of every tracked crate with a version of its
    own (not `version.workspace`) that is not a unit's crate."""
    unit_dirs = {crate_dir for _, crate_dir in own_units}
    tracked = git(root, "ls-files", "--", "Cargo.toml", "*/Cargo.toml").stdout.split()
    crates = []
    for manifest in tracked:
        package = tomllib.loads((Path(root) / manifest).read_text()).get("package", {})
        crate_dir = str(Path(manifest).parent)
        if isinstance(package.get("version"), str) and crate_dir not in unit_dirs:
            crates.append({"name": package["name"], "version": package["version"], "dir": crate_dir})
    return crates


def accounting(root, own_units, closures, exempt=NOT_ARTEFACTS):
    """Every crate of `own_numbered_crates` with the units whose build
    closure holds it, or the reason it is no artefact."""
    rows = []
    for crate in own_numbered_crates(root, own_units):
        holders = [name for name, dirs in closures.items() if _inside(crate["dir"], dirs)]
        # Built in, or only lying under a crate directory that is (a fuzz
        # crate, a spike): its files count for those units either way.
        linked = any(crate["dir"] in closures[name] for name in holders)
        rows.append({**crate, "units": holders, "linked": linked, "exempt": exempt.get(crate["name"])})
    return rows


def uncovered(root, own_units, extra_paths=bt.EXTRA_PATHS, exempt=NOT_ARTEFACTS):
    """The crates no version step raises: a number of their own, no unit,
    in no unit's build closure, and not named in `exempt`."""
    closures = unit_closures(Path(root), own_units, extra_paths)
    return [r for r in accounting(root, own_units, closures, exempt) if not r["units"] and not r["exempt"]]


def specs(paths):
    # A trailing slash, as bump-touched: `loquax` must not take `loquax-android/`.
    return [p.rstrip("/") + "/" for p in paths]


def commits(root, since, paths=None):
    """[(sha12, subject, [changelog lines])], oldest first."""
    args = ["log", "--reverse", "--format=%h%x00%s%x00%B%x1e", "--abbrev=12", f"{since}..HEAD"]
    if paths is not None:
        if not paths:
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
    units = []
    for r in records:
        count = len(per_unit[r["unit"]])
        code = ""
        if r["unit"] == code_unit:
            code = f" code_from={r['head_code']} code_to={r['code_to']}"
        if r["to"] != r["head"] or r.get("code_to") != r.get("head_code"):
            print(f"RAISED unit={r['unit']} from={r['head']} to={r['to']}{code} commits={count}", file=out)
        else:
            why = "unchanged since the tag"
            if r["changed"]:
                why = "new since the tag" if r["base"] is None else f"already raised since the tag's {r['base']}"
            print(f"KEPT unit={r['unit']} version={r['head']}{code} commits={count} ({why})", file=out)
        units.append({"unit": r["unit"], "from": r["head"], "to": r["to"], "commits": count})
    for c in crates:
        if c["units"]:
            where = "in" if c["linked"] else "under a directory of"
            why = f"{where} the build closure of {','.join(c['units'])}"
            print(f"NOT-A-UNIT crate={c['name']} version={c['version']} ({why})", file=out)
        elif c["exempt"]:
            print(f"NOT-A-UNIT crate={c['name']} version={c['version']} (no artefact: {c['exempt']})", file=out)
        else:
            print(f"UNCOVERED crate={c['name']} version={c['version']} (no unit builds it)", file=out)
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
