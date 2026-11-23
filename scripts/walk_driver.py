"""What `load-walk.py` and `ux-walk.py` share (order 2028): the verdict
columns, the host triple, the rows a run wrote, and the judgement of a
cargo run, which must have run a test and reached its completion marker.

A red rule fails its test after the rows are written, so a nonzero exit
with the marker is a verdict. A nonzero exit without it is a crash, and a
run that executed no test proves nothing, whatever it exits with.
"""

import os
import re
import subprocess

COLUMNS = [
    "variant", "kind", "sequence", "size", "centre", "zoom", "image",
    "rule", "value", "limit", "verdict", "note",
]

_RESULT = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed", re.M)


class WalkDidNotRun(RuntimeError):
    """The cargo run proves nothing: no test ran, or it crashed."""


def host():
    out = subprocess.run(["rustc", "-vV"], capture_output=True, text=True, check=True)
    for line in out.stdout.splitlines():
        if line.startswith("host: "):
            return line.split(": ", 1)[1]
    raise RuntimeError("rustc -vV names no host")


def tests_run(output):
    """How many tests the output's result lines say ran."""
    return sum(int(p) + int(f) for p, f in _RESULT.findall(output))


def check_run(returncode, output, marker, what):
    """Raise unless a test ran and, on a nonzero exit, reached `marker`."""
    if tests_run(output) == 0:
        raise WalkDidNotRun(f"{what}: no test ran (exit {returncode})")
    if returncode != 0 and not re.search(rf"^{re.escape(marker)}\b", output, re.M):
        raise WalkDidNotRun(f"{what}: exit {returncode} before {marker}")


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
