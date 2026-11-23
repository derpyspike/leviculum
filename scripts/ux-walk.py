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

`--selftest` runs the format's own controls in release: a malformed way
is refused with its line number, a way round-trips through its text, a
way played twice gives the same walk and a shifted input time does not,
and the committed ways parse. The parser, player and recorder live in
`loquax/tests/support/ux_way.rs`.

Usage:
  python3 -I scripts/ux-walk.py --play WAY [--store DIR] [--out DIR]
  python3 -I scripts/ux-walk.py --selftest
"""

import argparse
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import walk_ratchet  # noqa: E402

COLUMNS = [
    "variant", "kind", "sequence", "size", "centre", "zoom", "image",
    "rule", "value", "limit", "verdict", "note",
]


def host():
    out = subprocess.run(["rustc", "-vV"], capture_output=True, text=True, check=True)
    for line in out.stdout.splitlines():
        if line.startswith("host: "):
            return line.split(": ", 1)[1]
    raise RuntimeError("rustc -vV names no host")


def cargo(filter_, env):
    cmd = ["cargo", "test", "--release", "-p", "loquax", "--features", "gui",
           "--bins", "--target", host(), filter_, "--", "--nocapture"]
    return subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True)


def read_rows(out):
    rows = []
    for name in sorted(os.listdir(out)):
        if name.startswith("rows-") and name.endswith(".tsv"):
            with open(os.path.join(out, name)) as f:
                for line in f:
                    cells = line.rstrip("\n").split("\t")
                    if len(cells) == len(COLUMNS):
                        rows.append(dict(zip(COLUMNS, cells)))
    return rows


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--play", metavar="WAY")
    ap.add_argument("--store", metavar="DIR")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--out", default=os.path.join(ROOT, "target", "ux-walk"))
    args = ap.parse_args()
    if args.selftest == bool(args.play):
        ap.error("one of --play WAY or --selftest")
    env = dict(os.environ)
    if args.selftest:
        done = cargo("gui::ux_way", env)
        sys.stdout.write(done.stdout[-4000:])
        if done.returncode != 0:
            sys.stderr.write(done.stderr[-4000:])
            print("FAIL the ux walk's selftest")
            return 1
        print("PASS the ux walk's selftest")
        return 0
    out = args.out
    if os.path.isdir(out):
        shutil.rmtree(out)
    os.makedirs(out)
    env["LOQUAX_UX_WALK_PLAY"] = os.path.abspath(args.play)
    env["LOQUAX_UX_WALK_OUT"] = os.path.abspath(out)
    if args.store:
        env["LOQUAX_UX_WALK_STORE"] = os.path.abspath(args.store)
    done = cargo("gui::ux_way::the_ux_walk_plays_a_way", env)
    with open(os.path.join(out, "walk.log"), "w") as log:
        log.write(done.stdout + done.stderr)
    # A red rule fails the test after writing its rows; anything else
    # that stops it is the walk's failure.
    if done.returncode != 0 and "ux-walk" not in done.stdout + done.stderr:
        sys.stderr.write(done.stderr[-4000:])
        raise RuntimeError("the play did not run; see walk.log")
    rows = read_rows(out)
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
