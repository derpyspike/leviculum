#!/usr/bin/env python3
"""Run a just recipe and everything it reaches, one recipe at a time, timed.

Each recipe ends with `RECIPE name=<recipe> secs=<n> rc=<n>` on stderr, so a
gate log says what every recipe cost (LV-1127). just itself has no per-recipe
hook, and `--timestamp` stamps only the command lines it echoes: no recipe
boundary, no `@` line, no exit code. So this walks just's own dependency graph
(`--dump --dump-format json`) the way just does, prior dependencies, body,
then `&&` subsequents, each recipe once, and runs every body with
`just --no-deps`. The first red recipe stops the walk with its exit code.

Usage: python3 scripts/just-timed.py [--justfile PATH] RECIPE
Selftest: bash scripts/test-just-timed.sh
"""
import argparse
import json
import os
import subprocess
import sys
import time


class Red(Exception):
    pass


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--justfile", default="Justfile")
    parser.add_argument("recipe")
    args = parser.parse_args()
    root = os.path.dirname(os.path.abspath(args.justfile))
    just = ["just", "--justfile", args.justfile, "--working-directory", root]
    dump = subprocess.run(just + ["--dump", "--dump-format", "json"], capture_output=True, text=True)
    if dump.returncode != 0:
        print(dump.stderr, file=sys.stderr)
        return dump.returncode
    recipes = json.loads(dump.stdout)["recipes"]
    done = set()

    def run(name, arguments):
        key = (name, tuple(arguments))
        if key in done:
            return
        done.add(key)
        recipe = recipes[name]
        deps = recipe["dependencies"]
        for dep in deps[: recipe["priors"]]:
            run(dep["recipe"], literal(dep))
        start = time.monotonic()
        rc = subprocess.run(just + ["--no-deps", name, *arguments]).returncode
        secs = round(time.monotonic() - start)
        print(f"RECIPE name={name} secs={secs} rc={rc}", file=sys.stderr, flush=True)
        if rc != 0:
            raise Red(rc)
        for dep in deps[recipe["priors"] :]:
            run(dep["recipe"], literal(dep))

    try:
        run(args.recipe, [])
    except Red as red:
        return red.args[0]
    return 0


def literal(dep):
    """A dependency's arguments, which this walk passes only as plain strings."""
    if not all(isinstance(a, str) for a in dep["arguments"]):
        raise SystemExit(f"just-timed: `{dep['recipe']}` takes a computed argument")
    return dep["arguments"]


if __name__ == "__main__":
    sys.exit(main())
