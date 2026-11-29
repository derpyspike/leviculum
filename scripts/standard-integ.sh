#!/bin/bash
# What `just standard` runs of the integration-test targets beyond the one
# workspace run (#408, LV-1125).
#
# `standard` used to name its integration suites one at a time, and a suite
# nobody named ran in no tier below the nightly: on 2026-10-04 loquax's
# python_interop was red on master for eight commits, the land gate's
# `just standard` passed the red through twice, and only `just complete` on
# origin/master saw it (401). That is the shape #194 describes, one tier up.
# 408 made the selection computed: every target in the tree
# (scripts/integ-targets.sh), less the ones claimed in
# scripts/standard-integ-elsewhere.txt, less the targets and tests whose
# run-time prerequisite is absent on this host (scripts/integ-prerequisites.txt),
# each printed with the path it lacks.
#
# Since LV-1125 the selection is no longer run here as one workspace-wide
# `cargo test --test ...`: `fast` runs the whole `cargo test --workspace`
# once (scripts/tmp-leftovers.sh, manifest gate `workspace-tmp`), and that run
# executes every one of these targets. Running the selection again cost
# 1028 s and 1641 test executions on the land gate on 07aea402 (2026-11-29),
# every one a repeat. What stays:
#
#   * the prerequisite listing: the targets and tests left out on this host,
#     by name, with the path each lacks;
#   * the per-package runs: a selected target whose name a claimed target
#     shares runs from its own package, `-p` resolving features for that
#     package alone (1306, scripts/integ-targets.sh).
#
# scripts/check-standard-integ.py, in `just guards`, holds the declarations to
# the Justfile and the enumeration to `cargo metadata`.
#
# Exit 0 = every per-package run passed. Exit 1 = a test failed, or a
# declaration names a target the tree does not have.
#
# Usage:
#   bash scripts/standard-integ.sh
#   bash scripts/standard-integ.sh --list   # print the selected targets, run nothing
set -uo pipefail

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_DIR" || exit 1

# shellcheck source=scripts/integ-targets.sh
. scripts/integ-targets.sh

ELSEWHERE_FILE="scripts/standard-integ-elsewhere.txt"

say() { echo "[standard-integ] $*" >&2; }

die() {
    echo "" >&2
    echo "standard-integ: FAILED — $*" >&2
    exit 1
}

ALL="$(integ_enumerate | sort)"
[ -n "$ALL" ] || die "the enumeration found no integration-test target at all."

# Claimed targets (see the file): `<dir>/<name>`, or `<dir>/*`.
ELSEWHERE="$(sed -e '/^[[:space:]]*#/d' -e '/^[[:space:]]*$/d' "$ELSEWHERE_FILE" | awk '{ print $1 }')"
UNMET="$(integ_unmet_prerequisites)"

SELECTED=""
while read -r target; do
    [ -n "$target" ] || continue
    covered=""
    while read -r claim; do
        [ -n "$claim" ] || continue
        if [ "$claim" = "$target" ] || [ "$claim" = "${target%/*}/*" ]; then
            covered=1
            break
        fi
    done <<EOF
$ELSEWHERE
EOF
    [ -z "$covered" ] || continue
    missing="$(printf '%s\n' "$UNMET" | awk -F'\t' -v t="$target" '$1 == t && $2 == "-" { print $3 }' | paste -sd' ')"
    if [ -n "$missing" ]; then
        say "skipped: $target ($missing absent, $INTEG_PREREQUISITES)"
        continue
    fi
    SELECTED="$SELECTED$target
"
done <<EOF
$ALL
EOF
SELECTED="$(printf '%s' "$SELECTED" | sed '/^$/d')"

if [ "${1:-}" = "--list" ]; then
    printf '%s\n' "$SELECTED"
    exit 0
fi

[ -n "$SELECTED" ] || die "nothing is selected; a gate that measures nothing reads green forever."

# A selected target whose name a target left out here shares runs from its own
# package below (1306, scripts/integ-targets.sh).
RUN_GROUPS="$(integ_run_groups "$ALL" "$SELECTED")"
SPLIT="$(awk -F'\t' '$1 != "-" { print $1 "/" $2 }' <<<"$RUN_GROUPS")"

# Single tests whose prerequisite is absent, inside a target this run selects.
# `--exact` below makes each `--skip` a whole test name. The membership test
# reads a here-string, not `printf | grep -q`: under `pipefail` that pipeline
# goes red when grep exits on its match before printf is done writing (SIGPIPE,
# #843), and here the `|| continue` would then drop the skip in silence and
# run a test whose prerequisite is absent.
SKIP_ARGS=()
while IFS=$'\t' read -r target test path; do
    { [ -n "$target" ] && [ "$test" != "-" ]; } || continue
    grep -qxF -- "$target" <<<"$SELECTED" || continue
    say "skipped test: $target $test ($path absent, $INTEG_PREREQUISITES)"
    SKIP_ARGS+=(--skip "$test")
done <<EOF
$UNMET
EOF

say "$(printf '%s\n' "$ALL" | wc -l) integration-test targets in the tree, $(printf '%s\n' "$SELECTED" | wc -l) selected and run by the workspace run (workspace-tmp), $(printf '%s' "$SPLIT" | grep -c .) of them again from their own package"
rc=0
while read -r target; do
    [ -n "$target" ] || continue
    pkg="$(integ_package "${target%/*}")"
    [ -n "$pkg" ] || die "no package name in ${target%/*}/Cargo.toml, for $target."
    say "per package: $target (a target left out here has its name)"
    python3 scripts/run-with-manifest.py --gate "standard-integ-$pkg" -- \
        cargo test -p "$pkg" --test "${target##*/}" --no-fail-fast -- --exact "${SKIP_ARGS[@]}"
    split_rc=$?
    [ "$split_rc" -eq 0 ] || rc="$split_rc"
done <<EOF
$SPLIT
EOF
exit "$rc"
