#!/usr/bin/env python3
"""`just ux-walk`: play a way on the window's real path (stage 0a, 1989).

A way is one recorded or scripted user session as a `.uxt` text file
(`docs/src/developer/ux-walk.md`); the committed ways live under
`loquax/tests/ways/`. `--play WAY` plays one on the window's real path
— the same App, scheduler, loader and painter the window runs, headless
— and writes under OUT: `frames.tsv` (one line a presented frame: when,
the view it shows, its draw time, what it drew), `inputs.tsv` (each
input and the presented frame that first reflected it), the rest
pictures under `full/`, every presented frame small under `frames/`
(the film strip's food), and the verdict rows. `--store DIR` plays the
way over a lived-in store instead of the header's named recipe. A
failed rule is judged against the known-failures ratchet
(`scripts/walk-known-failures.tsv`, order 1994): exits 1 on a NEW
failure and on a listed one that now passes; 2 when the list is
refused.

`--store` is only read: the way plays on a private copy, and it belongs
to `--play` alone (refused with 2 elsewhere). `--out` is emptied, so it
must be empty or an earlier walk's output (it carries `.ux-walk-out`),
and may not hold the store or the way; the matrix's `--out` may not
overlap `LOQUAX_UX_STORES` either.

`--selftest` runs the format's own controls in release and fails unless
exactly the tests of `loquax/tests/support/ux_way.rs` ran. A run that
executed no test, or stopped before its completion marker, or wrote no
verdict rows, is a failure.

With no mode it walks the MATRIX (order 1991): every way of the book on
each store its `stores` line declares, a store under `LOQUAX_UX_STORES`
at both window sizes. A declared store that is absent FAILS with its
name, and the summary counts the stores run. A played cell with fewer or
more verdict rows than `cells.tsv` counts, or none, fails, and so does a
filter name that selects nothing; a run with no filter is complete for
the ratchet (order 2094). `--grow SEED --minutes N
--out DIR` leaves the store a seeded wander grows.

Usage:
  python3 -I scripts/ux-walk.py [--only-way A,B] [--only-store S,T] [--out DIR]
  python3 -I scripts/ux-walk.py --play WAY [--store DIR] [--out DIR]
  python3 -I scripts/ux-walk.py --grow SEED --minutes N --out DIR
  python3 -I scripts/ux-walk.py --selftest
"""

import argparse
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import walk_driver  # noqa: E402
import walk_ratchet  # noqa: E402
from walk_driver import host, read_rows  # noqa: E402

MARKER = "ux-walk-complete"
OUT_MARK = ".ux-walk-out"
SELFTEST = "gui::ux_way"
SPAN = re.compile(r"-z(\d+)-(\d+)\.lmr$")
CELL_COLUMNS = ["way", "store", "window", "verdicts", "failed", "draw_p50_ms",
                "draw_p95_ms", "draw_max_ms", "status"]
WAY_TESTS = os.path.join(ROOT, "loquax", "tests", "support", "ux_way.rs")


def expected_tests():
    """The tests `ux_way.rs` declares: the selftest must run all of them."""
    with open(WAY_TESTS) as f:
        return sum(1 for line in f if line.strip() == "#[test]")


def inside(path, parent):
    """Whether `path` is `parent` or lies under it."""
    path, parent = os.path.realpath(path), os.path.realpath(parent)
    return path == parent or path.startswith(parent.rstrip(os.sep) + os.sep)


def refuse_out(out, store, way):
    """Why `--out` may not be emptied, or None."""
    if store and (inside(store, out) or inside(out, store)):
        return f"--out {out} and --store {store} overlap"
    if inside(way, out):
        return f"--out {out} holds the way {way}"
    if os.path.lexists(out):
        if not os.path.isdir(out):
            return f"--out {out} is not a directory"
        if os.listdir(out) and not os.path.isfile(os.path.join(out, OUT_MARK)):
            return f"--out {out} is not empty and is no earlier walk's output"
    return None


def refuse_matrix_out(out, stores):
    """Why the matrix may not empty `out` given the stores root, or None."""
    if stores and (inside(stores, out) or inside(out, stores)):
        return f"--out {out} and LOQUAX_UX_STORES {stores} overlap"
    return None


def cell_faults(cells, out, only_way, only_store):
    """What makes the cells prove less than they claim: a played cell with
    no verdict rows or fewer than `cells.tsv` counts, and a filter name
    that selected nothing. One line each."""
    faults = []
    for c in cells:
        if c["status"] != "played":
            continue
        name = f"{c['way']}--{c['store'].replace(':', '-')}--{c['window']}"
        found = len(read_rows(os.path.join(out, name))) if os.path.isdir(
            os.path.join(out, name)) else 0
        if found == 0 or str(found) != c["verdicts"]:
            faults.append(f"the cell {name} played but wrote {found} verdict rows, "
                          f"cells.tsv counts {c['verdicts']}")
    for flag, given, column in (("--only-way", only_way, "way"),
                                ("--only-store", only_store, "store")):
        for name in (given.split(",") if given else []):
            if not any(c[column] == name for c in cells):
                faults.append(f"{flag} {name} selected nothing")
    return faults


def cargo(filter_, env):
    cmd = ["cargo", "test", "--release", "-p", "loquax", "--features", "gui",
           "--bins", "--target", host(), filter_, "--", "--nocapture"]
    return subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True)


def describe_store(path):
    """Files, megabytes and zoom spans of a store directory."""
    names = sorted(os.listdir(path))
    size = sum(os.path.getsize(os.path.join(path, n)) for n in names)
    spans = {}
    for name in names:
        found = SPAN.search(name)
        if found:
            span = f"z{found.group(1)}-{found.group(2)}"
            spans[span] = spans.get(span, 0) + 1
    listed = " ".join(f"{k}:{v}" for k, v in sorted(spans.items()))
    return f"{len(names)} files, {size / 1e6:.1f} MB, spans {listed}"


def grow(args, env):
    out = args.out
    if os.path.lexists(out) and (not os.path.isdir(out) or os.listdir(out)):
        print(f"FAIL --out {out} must be empty or absent; nothing was touched")
        return 2
    os.makedirs(out, exist_ok=True)
    env["LOQUAX_UX_WALK_GROW"] = f"{args.grow}:{args.minutes}:{os.path.abspath(out)}"
    done = cargo("gui::ux_way::the_ux_walk_grows_a_store", env)
    try:
        walk_driver.check_run(done.returncode, done.stdout + done.stderr, MARKER, "the grow")
    except walk_driver.WalkDidNotRun as err:
        sys.stderr.write(done.stderr[-4000:])
        print(f"FAIL {err}")
        return 1
    if done.returncode != 0:
        sys.stderr.write(done.stderr[-4000:])
        print(f"FAIL the grow exited {done.returncode}")
        return 1
    print(f"PASS grown seed={args.grow} minutes={args.minutes}: {describe_store(out)}; {out}")
    return 0


def matrix(args, env):
    out = args.out
    why = (refuse_matrix_out(out, os.environ.get("LOQUAX_UX_STORES"))
           or refuse_out(out, None, os.path.join(ROOT, "loquax", "tests", "ways")))
    if why:
        print(f"FAIL {why}; nothing was touched")
        return 2
    if os.path.isdir(out):
        shutil.rmtree(out)
    os.makedirs(out)
    with open(os.path.join(out, OUT_MARK), "w") as mark:
        mark.write("an output of just ux-walk; the next run may replace it\n")
    env["LOQUAX_UX_WALK_MATRIX"] = os.path.abspath(out)
    if args.only_way:
        env["LOQUAX_UX_WALK_ONLY_WAY"] = args.only_way
    if args.only_store:
        env["LOQUAX_UX_WALK_ONLY_STORE"] = args.only_store
    done = cargo("gui::ux_way::the_ux_walk_plays_the_matrix", env)
    with open(os.path.join(out, "walk.log"), "w") as log:
        log.write(done.stdout + done.stderr)
    try:
        walk_driver.check_run(done.returncode, done.stdout + done.stderr, MARKER, "the matrix")
    except walk_driver.WalkDidNotRun as err:
        sys.stderr.write(done.stderr[-4000:])
        print(f"FAIL {err}; see {out}/walk.log")
        return 1
    with open(os.path.join(out, "cells.tsv")) as f:
        cells = [dict(zip(CELL_COLUMNS, line.rstrip("\n").split("\t"))) for line in f][1:]
    rows = []
    for name in sorted(os.listdir(out)):
        if os.path.isdir(os.path.join(out, name)):
            rows.extend(read_rows(os.path.join(out, name)))
    refused = False
    try:
        complete = not (args.only_way or args.only_store)
        ok, lines = walk_ratchet.apply("ux-walk", "ux-walk", rows, complete=complete)
    except walk_ratchet.ListError as err:
        ok, lines, refused = False, [f"ux-walk: the known-failures list is refused:\n{err}"], True
    with open(os.path.join(out, "summary.tsv"), "w") as f:
        f.write("\t".join(walk_driver.COLUMNS + ["ratchet"]) + "\n")
        for r in rows:
            f.write("\t".join([r[c] for c in walk_driver.COLUMNS] + [r.get("ratchet", "")]) + "\n")
    for c in cells:
        print(f"{c['status']:7} {c['way']} {c['store']} {c['window']}: {c['failed']} of "
              f"{c['verdicts']} failed, draw p50/p95/max {c['draw_p50_ms']}/{c['draw_p95_ms']}/"
              f"{c['draw_max_ms']} ms")
    table = {}
    for r in rows:
        p, n = table.get(r["rule"], (0, 0))
        table[r["rule"]] = (p + (r["verdict"] == "pass"), n + (r["verdict"] != "pass"))
    for rule, (p, n) in sorted(table.items()):
        print(f"rule {rule}: {p} pass, {n} fail")
    for line in lines:
        print(line)
    missing = [c for c in cells if c["status"] != "played"]
    for c in missing:
        print(f"FAIL the way {c['way']}: store {c['store']} is {c['status']}")
    faults = cell_faults(cells, out, args.only_way, args.only_store)
    for fault in faults:
        print(f"FAIL {fault}")
    stores = sorted({c["store"] for c in cells if c["status"] == "played"})
    failed = sum(r["verdict"] != "pass" for r in rows)
    print(f"stores run: {len(stores)} ({' '.join(stores)}); cells played: "
          f"{len(cells) - len(missing)}, missing or unplayable: {len(missing)}")
    good = ok and not missing and not faults and done.returncode == 0 and bool(cells)
    print(f"{'PASS' if good else 'FAIL'} {len(rows)} verdicts, {failed} failed; {out}")
    if refused:
        return 2
    return 0 if good else 1


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--play", metavar="WAY")
    ap.add_argument("--store", metavar="DIR")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--grow", metavar="SEED", type=int)
    ap.add_argument("--minutes", type=int)
    ap.add_argument("--only-way", metavar="A,B")
    ap.add_argument("--only-store", metavar="S,T")
    ap.add_argument("--out")
    args = ap.parse_args()
    modes = bool(args.selftest) + bool(args.play) + (args.grow is not None)
    if modes > 1:
        ap.error("one of --play WAY, --grow SEED or --selftest")
    if (args.grow is None) != (args.minutes is None):
        ap.error("--grow SEED and --minutes N go together")
    if args.grow is not None and (args.grow < 0 or args.minutes < 1 or not args.out):
        ap.error("--grow needs a seed >= 0, --minutes >= 1 and --out DIR")
    if args.store and not args.play:
        ap.error("--store DIR belongs to --play WAY")
    if modes and (args.only_way or args.only_store):
        ap.error("--only-way and --only-store belong to the matrix")
    env = dict(os.environ)
    if args.grow is not None:
        return grow(args, env)
    if not modes:
        args.out = args.out or os.path.join(ROOT, "target", "ux-walk-matrix")
        return matrix(args, env)
    args.out = args.out or os.path.join(ROOT, "target", "ux-walk")
    if args.selftest:
        # The override exists for the control that no test ran.
        filter_ = os.environ.get("UX_WALK_SELFTEST_FILTER", SELFTEST)
        done = cargo(filter_, env)
        sys.stdout.write(done.stdout[-4000:])
        ran, want = walk_driver.tests_run(done.stdout), expected_tests()
        if done.returncode != 0 or ran != want:
            sys.stderr.write(done.stderr[-4000:])
            print(f"FAIL the ux walk's selftest: {ran} of {want} tests ran, exit {done.returncode}")
            return 1
        print(f"PASS the ux walk's selftest: {ran} tests")
        return 0
    out = args.out
    why = refuse_out(out, args.store, args.play)
    if why:
        print(f"FAIL {why}; nothing was touched")
        return 2
    if not os.path.isfile(args.play):
        print(f"FAIL no way at {args.play}")
        return 2
    if os.path.isdir(out):
        shutil.rmtree(out)
    os.makedirs(out)
    with open(os.path.join(out, OUT_MARK), "w") as mark:
        mark.write("an output of just ux-walk; the next play may replace it\n")
    env["LOQUAX_UX_WALK_PLAY"] = os.path.abspath(args.play)
    env["LOQUAX_UX_WALK_OUT"] = os.path.abspath(out)
    if args.store:
        env["LOQUAX_UX_WALK_STORE"] = os.path.abspath(args.store)
    done = cargo(os.environ.get("UX_WALK_PLAY_FILTER", "gui::ux_way::the_ux_walk_plays_a_way"), env)
    with open(os.path.join(out, "walk.log"), "w") as log:
        log.write(done.stdout + done.stderr)
    try:
        walk_driver.check_run(done.returncode, done.stdout + done.stderr, MARKER, "the play")
    except walk_driver.WalkDidNotRun as err:
        sys.stderr.write(done.stderr[-4000:])
        print(f"FAIL {err}; see {out}/walk.log")
        return 1
    rows = read_rows(out)
    if not rows:
        print(f"FAIL the play wrote no verdict rows; see {out}/walk.log")
        return 1
    refused = False
    try:
        ok, lines = walk_ratchet.apply("ux-walk", "ux-walk", rows, complete=False)
    except walk_ratchet.ListError as err:
        ok, lines, refused = False, [f"ux-walk: the known-failures list is refused:\n{err}"], True
    for r in rows:
        mark = "FAIL" if r["verdict"] != "pass" else "pass"
        tag = f" [{r['ratchet']}]" if r.get("ratchet") else ""
        print(f"{mark}{tag} {r['sequence']} {r['rule']}: {r['value']} (limit {r['limit']})")
    for line in lines:
        print(line)
    failed = [r for r in rows if r["verdict"] != "pass"]
    print(f"{'PASS' if ok else 'FAIL'} {len(rows)} verdicts, {len(failed)} failed; {out}")
    if refused:
        return 2
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
