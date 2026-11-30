#!/usr/bin/env bash
# Drives scripts/just-timed.py on a fixture justfile (LV-1127): every recipe
# the root reaches ends with `RECIPE name=<r> secs=<n> rc=<n>` on stderr, a
# shared dependency runs once, `&&` subsequents run after the body, and a red
# recipe gets its line with its exit code and stops the walk with that code.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT
fail=0
check() { if eval "$2"; then echo "  PASS: $1"; else echo "  FAIL: $1"; fail=1; fi; }

cat > "$dir/justfile" <<'EOF'
root: slow shared && after
    @echo body-root
slow: shared
    @sleep 2
shared:
    @echo ran-shared >> {{justfile_directory()}}/shared.count
after:
    @true
red: shared
    @exit 7
EOF

echo "=== case 1: a green walk names every recipe once, with its time ==="
python3 -I "$here/just-timed.py" --justfile "$dir/justfile" root 2> "$dir/err" > "$dir/out"
rc=$?
check "the walk exits 0" '[ "$rc" -eq 0 ]'
check "slow ran about two seconds" 'grep -Eq "^RECIPE name=slow secs=(2|3) rc=0$" "$dir/err"'
check "shared ran once and was timed once" '[ "$(wc -l < "$dir/shared.count")" -eq 1 ] && [ "$(grep -c "^RECIPE name=shared " "$dir/err")" -eq 1 ]'
check "order: dependencies, body, then the subsequent" \
    '[ "$(grep -o "^RECIPE name=[a-z]*" "$dir/err" | tr "\n" " ")" = "RECIPE name=shared RECIPE name=slow RECIPE name=root RECIPE name=after " ]'

echo "=== case 2: a red recipe is named with its exit code ==="
rm -f "$dir/shared.count"
python3 -I "$here/just-timed.py" --justfile "$dir/justfile" red 2> "$dir/err" > "$dir/out"
rc=$?
check "the walk exits with the recipe's code" '[ "$rc" -eq 7 ]'
check "the red recipe has its line" 'grep -Eq "^RECIPE name=red secs=[0-9]+ rc=7$" "$dir/err"'

[ "$fail" -eq 0 ] && echo "just-timed selftest: GREEN" || echo "just-timed selftest: RED"
exit "$fail"
