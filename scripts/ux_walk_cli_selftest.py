#!/usr/bin/env python3
"""Controls over `ux-walk.py`'s command line and matrix judgement (order 2094).

Pure Python, no cargo: the script is loaded in-process and its `cargo`
step is replaced by a fake that writes a chosen `cells.tsv` and chosen
verdict rows, so each control decides one judgement in milliseconds.

- `--store` without `--play` is refused with exit 2, whatever else is
  given, and nothing is run;
- a played cell with no verdict rows, or fewer than `cells.tsv` counts,
  fails the matrix;
- a name given to `--only-way` or `--only-store` that selects nothing
  fails the matrix and is named;
- an `--out` that is, holds or lies inside `LOQUAX_UX_STORES` is refused
  with exit 2 before anything is removed;
- an unfiltered matrix is a complete run for the ratchet, a filtered one
  is not.

Usage: python3 -I scripts/ux_walk_cli_selftest.py
"""

import contextlib
import importlib.util
import io
import os
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("ux_walk", os.path.join(HERE, "ux-walk.py"))
uxw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(uxw)

HEAD = "\t".join(uxw.CELL_COLUMNS) + "\n"
RAN = "test result: ok. 1 passed; 0 failed; 0 ignored\nux-walk-complete matrix\n"


def cell_dir(way, store, window):
    return f"{way}--{store.replace(':', '-')}--{window}"


def row(name, rule, verdict="pass"):
    values = {c: "-" for c in uxw.walk_driver.COLUMNS}
    values.update(sequence=name, rule=rule, verdict=verdict)
    return "\t".join(values[c] for c in uxw.walk_driver.COLUMNS) + "\n"


class Fake:
    """Stands in for `cargo` and the ratchet; records what it was given."""

    def __init__(self, cells=(), rows=None):
        self.cells, self.rows = list(cells), rows or {}
        self.calls, self.complete = [], []

    def cargo(self, filter_, env):
        self.calls.append(filter_)
        out = env.get("LOQUAX_UX_WALK_MATRIX")
        if out:
            with open(os.path.join(out, "cells.tsv"), "w") as f:
                f.write(HEAD)
                for way, store, window, verdicts in self.cells:
                    f.write(f"{way}\t{store}\t{window}\t{verdicts}\t0\t1.0\t2.0\t3.0\tplayed\n")
            for (way, store, window), n in self.rows.items():
                d = os.path.join(out, cell_dir(way, store, window))
                os.makedirs(d, exist_ok=True)
                with open(os.path.join(d, f"rows-ux-{cell_dir(way, store, window)}.tsv"), "w") as f:
                    f.writelines(row(cell_dir(way, store, window), f"r{i}") for i in range(n))
        return subprocess.CompletedProcess(["cargo"], 0, RAN, "")

    def apply(self, name, walk, rows, complete):
        self.complete.append(complete)
        return True, []


def run(argv, fake, stores=None):
    """`ux-walk.py argv` in-process with `fake`; returns (exit, output)."""
    saved = (uxw.cargo, uxw.walk_ratchet.apply, sys.argv, os.environ.get("LOQUAX_UX_STORES"))
    uxw.cargo, uxw.walk_ratchet.apply = fake.cargo, fake.apply
    sys.argv = ["ux-walk.py"] + argv
    if stores is not None:
        os.environ["LOQUAX_UX_STORES"] = stores
    else:
        os.environ.pop("LOQUAX_UX_STORES", None)
    buf = io.StringIO()
    try:
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            try:
                code = uxw.main()
            except SystemExit as stop:
                code = stop.code
    finally:
        uxw.cargo, uxw.walk_ratchet.apply, sys.argv = saved[:3]
        if saved[3] is None:
            os.environ.pop("LOQUAX_UX_STORES", None)
        else:
            os.environ["LOQUAX_UX_STORES"] = saved[3]
    return code, buf.getvalue()


def main():
    checks = []

    def check(what, cond, detail=""):
        checks.append((what, bool(cond), detail))

    with tempfile.TemporaryDirectory() as tmp:
        store = os.path.join(tmp, "store")
        os.makedirs(store)

        for argv in (["--store", store],
                     ["--grow", "1", "--minutes", "1", "--out", os.path.join(tmp, "g"),
                      "--store", store],
                     ["--selftest", "--store", store]):
            fake = Fake()
            code, out = run(argv, fake)
            check(f"{' '.join(a if a != store else 'DIR' for a in argv)} is refused with 2 "
                  "and runs nothing", code == 2 and not fake.calls, f"exit {code}, ran {fake.calls}")

        def matrix(name, cells, rows, extra=()):
            out = os.path.join(tmp, name)
            fake = Fake(cells, rows)
            code, text = run(["--out", out] + list(extra), fake)
            return code, text, fake

        code, text, _ = matrix("good", [("a", "fresh", "8x8", 2)], {("a", "fresh", "8x8"): 2})
        check("control: a played cell with all its rows passes", code == 0 and "PASS" in text,
              f"exit {code}\n{text}")

        code, text, _ = matrix("zero", [("a", "fresh", "8x8", 0)], {})
        check("a played cell with no verdict rows fails", code == 1 and "PASS" not in text,
              f"exit {code}\n{text}")

        code, text, _ = matrix("short", [("a", "fresh", "8x8", 3)], {("a", "fresh", "8x8"): 1})
        check("a played cell with fewer rows than cells.tsv counts fails",
              code == 1 and "PASS" not in text, f"exit {code}\n{text}")

        both = ([("a", "fresh", "8x8", 1)], {("a", "fresh", "8x8"): 1})
        code, text, _ = matrix("onlystore", *both, extra=["--only-store", "fresh,lived:nope"])
        check("an --only-store name that selects nothing fails and is named",
              code == 1 and "lived:nope" in text and "PASS" not in text, f"exit {code}\n{text}")

        code, text, _ = matrix("onlyway", *both, extra=["--only-way", "a,no-such-way"])
        check("an --only-way name that selects nothing fails and is named",
              code == 1 and "no-such-way" in text and "PASS" not in text, f"exit {code}\n{text}")

        code, text, fake = matrix("filtered", *both, extra=["--only-store", "fresh"])
        check("control: a filter that selects passes, as a partial run",
              code == 0 and fake.complete == [False], f"exit {code} {fake.complete}\n{text}")

        code, text, fake = matrix("whole", *both)
        check("an unfiltered matrix is a complete run for the ratchet",
              fake.complete == [True], f"{fake.complete}")

        for what, out, stores in (
                ("equals", os.path.join(tmp, "s1"), os.path.join(tmp, "s1")),
                ("lies inside", os.path.join(tmp, "s2", "out"), os.path.join(tmp, "s2")),
                ("holds", os.path.join(tmp, "o3"), os.path.join(tmp, "o3", "stores"))):
            os.makedirs(out, exist_ok=True)
            os.makedirs(stores, exist_ok=True)
            open(os.path.join(out, uxw.OUT_MARK), "w").close()
            keep = os.path.join(stores, "keep.lmr")
            open(keep, "w").close()
            fake = Fake()
            code, text = run(["--out", out], fake, stores=stores)
            check(f"an --out that {what} LOQUAX_UX_STORES is refused with 2, nothing removed",
                  code == 2 and os.path.isfile(keep) and not fake.calls,
                  f"exit {code}, kept {os.path.isfile(keep)}, ran {fake.calls}\n{text}")

    bad = [c for c in checks if not c[1]]
    for what, ok, detail in checks:
        print(f"{'ok  ' if ok else 'FAIL'} {what}")
        if not ok and detail:
            print("     " + detail.replace("\n", "\n     "))
    print(f"{'PASS' if not bad else 'FAIL'} the ux walk's command line: "
          f"{len(checks) - len(bad)} of {len(checks)} controls")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
