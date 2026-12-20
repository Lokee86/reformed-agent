#!/usr/bin/env bash
# Exercise the workflow's own shell step, with NUL-delimited Git output.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
workflow=.github/workflows/codeql.yml
tmp=$(mktemp -d)
trap 'rm -f "$tmp/paths" "$tmp/output" "$tmp/classify"; rmdir "$tmp"' EXIT

awk '
    { sub(/\r$/, "") }
    /^        id: classify$/ { step = 1 }
    step && /^        run: \|$/ { body = 1; next }
    body && NF && !/^          / { exit }
    body { sub(/^          /, ""); print }
' "$workflow" > "$tmp/classify"
test -s "$tmp/classify"
bash -n "$tmp/classify"
export GITHUB_OUTPUT="$tmp/output" ROUTE_PATHS="$tmp/paths"

git() {
    if [[ "$*" == 'rev-parse --verify --quiet HEAD^2' ]]; then
        [[ $ROUTE_CASE != badref ]]
        return
    fi
    [[ "$*" == 'diff --name-only --no-renames -z HEAD^1 HEAD' ]] || exit 1
    [[ $ROUTE_CASE != baddiff ]] || return 1
    cat "$ROUTE_PATHS"
}
export -f git

check() {
    local name=$1 expected=,$2, key
    shift 2
    printf '%s\0' "$@" > "$ROUTE_PATHS"
    : > "$GITHUB_OUTPUT"
    ROUTE_CASE=$name GITHUB_EVENT_NAME=$event bash "$tmp/classify"
    for key in rust js_ts python actions; do
        if [[ $expected == *",$key,"* ]]; then
            echo "$key=true"
        else
            echo "$key=false"
        fi
    done | diff -u - "$GITHUB_OUTPUT" || {
        echo "Wrong CodeQL languages for $name" >&2
        exit 1
    }
}

event=pull_request
all=rust,js_ts,python,actions
check python python scripts/publish.py
check type-stub python file.pyi
check windowed python file.pyw
check docs '' README.md docs/guide.md
check under-docs python docs/example.py
check whitespace python $'plugins/test name\nfile.py'
check mixed rust,js_ts,python lib/main.rs index.ts script.py
check root-build rust build.rs
check crate-build rust crates/tools/build.rs
check renamed python before.py after.md
check deleted python old/module.py
check other-workflow actions .github/workflows/prerelease.yml
check workflow "$all" "$workflow"
check unknown "$all" changed.lock
check badref "$all" unrelated.md
check baddiff "$all" unrelated.md
for event in push schedule workflow_dispatch; do
    check "$event" "$all" README.md
done
