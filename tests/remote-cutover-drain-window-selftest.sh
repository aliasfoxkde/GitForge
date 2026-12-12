#!/usr/bin/env bash
# Regression selftest for the cutover's drain window.
#
# The drain gate waits for zero in-flight jobs before the release flips. On
# a fleet whose queues never fall silent - CI for other repositories runs
# back to back - there is no idle window at any poll granularity, and the
# unbounded drain turns the cutover into an unreachable state: the operator
# holds a verified bundle and a release that never lands. The window makes
# that state reachable, and the expiry has to be stated in the log so the
# residual race stays on the record.
#
# The cases below drive the real script with a stubbed systemctl and a real
# sqlite fixture store, so the drain gate reads genuine job rows:
#   - a store with one running job: the window expires, the cutover
#     continues, and the expiry is reported,
#   - a store with no in-flight job: the drain passes immediately,
#   - a rejected --drain-interval: the script refuses to run.
set -u -o pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
script="$repo_root/scripts/gitforge-remote-cutover"

[[ -f "$script" ]] || { printf 'selftest: missing %s\n' "$script" >&2; exit 1; }

tmp=$(mktemp -d)
trap 'find "$tmp" -depth -delete 2>/dev/null || true' EXIT

mkdir -p "$tmp/bin" "$tmp/bundle/bin"
install -m 0755 /dev/null "$tmp/bundle/bin/ci"
ln -sfn "$tmp/bundle" "$tmp/link"

# The fixture store: the schema the busy gate reads, plus a helper that
# writes one job row in the given status.
make_store() {
    local db="$1" status="$2"
    find "$db" -maxdepth 0 -type f -delete 2>/dev/null
    # The fixture is written with the python3 standard library, not the
    # sqlite3 CLI: the CI image ships no sqlite3 CLI, so a CLI-dependent
    # selftest cannot run there.
    python3 - "$db" "$status" <<'PY'
import sqlite3
import sys

db_path, status = sys.argv[1], sys.argv[2]
connection = sqlite3.connect(db_path)
connection.executescript(
    "CREATE TABLE jobs (id TEXT, status TEXT, runner_id TEXT, heartbeat_at TEXT, started_at TEXT);"
    "CREATE TABLE runners (id TEXT, last_heartbeat TEXT);"
    "INSERT INTO runners VALUES ('runner-1', datetime('now'));"
)
connection.execute(
    "INSERT INTO jobs VALUES ('job-1', ?, 'runner-1', datetime('now'), datetime('now'))",
    (status,),
)
connection.commit()
connection.close()
PY
}

# A sqlite3 CLI that cannot be used, so the busy gate reads the fixture
# through its python3 fallback exactly as it does in the CI image. The stub
# keeps that path deterministic wherever this selftest runs.
cat >"$tmp/bin/sqlite3" <<'STUB'
#!/usr/bin/env bash
printf 'sqlite3: command unavailable in this environment\n' >&2
exit 127
STUB
chmod +x "$tmp/bin/sqlite3"

cat >"$tmp/bin/systemctl" <<'STUB'
#!/usr/bin/env bash
# Stub systemctl: answers the unit-detection queries and records every
# stop/start so the test can assert the unit sequence.
set -u
verb=""
args=()
for arg in "$@"; do
    case "$arg" in
        --user|--system|--all|--no-legend|--plain) continue ;;
    esac
    if [[ -z "$verb" ]]; then
        case "$arg" in
            list-unit-files|list-units|show|stop|start|is-active) verb="$arg"; continue ;;
        esac
        continue
    fi
    case "$arg" in
        -p|--value|LoadState) continue ;;
    esac
    args+=("$arg")
done

case "$verb" in
    list-unit-files)
        for a in "${args[@]:-}"; do printf '%s enabled\n' "$a"; done
        ;;
    list-units)
        for a in "${args[@]:-}"; do printf '%s loaded active running Stub Unit\n' "$a"; done
        ;;
    show)
        printf 'loaded\n'
        ;;
    stop|start|is-active)
        for a in "${args[@]:-}"; do printf '%s %s\n' "$verb" "$a" >>"${GF_CALLS:?}"; done
        ;;
esac
exit 0
STUB
chmod +x "$tmp/bin/systemctl"

: >"$tmp/calls"
export GF_CALLS="$tmp/calls"

run_cutover() {
    PATH="$tmp/bin:$PATH" bash "$script" \
        --units user --db "$1" --bundle "$tmp/bundle" --link "$tmp/link" \
        --drain-timeout "${2:-2}" --drain-interval "${3:-1}" 2>&1
}

fail=0
check() {
    if printf '%s\n' "$3" | grep -qF -- "$2"; then
        printf 'ok   %s\n' "$1"
    else
        printf 'FAIL %s: expected to find: %s\n' "$1" "$2" >&2
        printf '%s\n' "$3" >&2
        fail=1
    fi
}
check_absent() {
    if printf '%s\n' "$3" | grep -qF -- "$2"; then
        printf 'FAIL %s: expected NOT to find: %s\n' "$1" "$2" >&2
        printf '%s\n' "$3" >&2
        fail=1
    else
        printf 'ok   %s\n' "$1"
    fi
}
# The scheduler must be stopped before it is started again: a scheduler
# that is still up while the symlink flips is a release that reports
# success without having switched binaries.
check_order() {
    local first second
    first=$(grep -n -- "$1" "$tmp/calls" | head -1 | cut -d: -f1)
    second=$(grep -n -- "$2" "$tmp/calls" | head -1 | cut -d: -f1)
    if [[ -n "$first" && -n "$second" && "$first" -lt "$second" ]]; then
        printf 'ok   %s\n' "$3"
    else
        printf 'FAIL %s: %s (line %s) must precede %s (line %s)\n' "$3" "$1" "${first:-none}" "$2" "${second:-none}" >&2
        fail=1
    fi
}

# --- Case A: a busy store - the window expires and the cutover continues ---
make_store "$tmp/busy.db" running
: >"$tmp/calls"
out=$(run_cutover "$tmp/busy.db" 2 1)
rc=$?
check "the window is stated" "drain window: 2s, polling every 1s" "$out"
check "the expiry is stated" "drain window of 2s expired with in-flight=1; continuing" "$out"
check "the race is stated" "the drain is an optimization, not a correctness gate" "$out"
if ((rc == 0)); then printf 'ok   the cutover continues after the window\n'; else printf 'FAIL the cutover continues after the window (rc=%d)\n' "$rc" >&2; fail=1; fi
if [[ "$(readlink -f "$tmp/link")" == "$tmp/bundle" ]]; then
    printf 'ok   the release symlink flipped\n'
else
    printf 'FAIL the release symlink flipped (link=%s)\n' "$(readlink -f "$tmp/link")" >&2
    fail=1
fi
check "the scheduler is stopped" "stop gitforge-ci" "$(cat "$tmp/calls")"
check "the scheduler is started" "start gitforge-ci" "$(cat "$tmp/calls")"
check "the stateless unit is started" "start gitforge-api" "$(cat "$tmp/calls")"
check_order "stop gitforge-ci" "start gitforge-ci" "the scheduler is stopped before it is started"

# --- Case B: an idle store - the drain passes immediately -------------------
make_store "$tmp/idle.db" pending
out=$(run_cutover "$tmp/idle.db" 30 1)
check "an idle store drains" "drained; cutting over" "$out"
check_absent "an idle store does not expire the window" "expired with in-flight" "$out"

# --- Case C: a rejected poll interval --------------------------------------
make_store "$tmp/rejected.db" running
out=$(PATH="$tmp/bin:$PATH" bash "$script" --units user --db "$tmp/rejected.db" \
    --bundle "$tmp/bundle" --link "$tmp/link" --drain-interval 0 2>&1)
rc=$?
if ((rc != 0)); then printf 'ok   a zero poll interval is rejected\n'; else printf 'FAIL a zero poll interval is rejected (rc=%d)\n' "$rc" >&2; fail=1; fi
check "the rejection names the option" "--drain-interval must be a positive integer" "$out"

if ((fail)); then
    printf 'selftest: FAILED\n' >&2
    exit 1
fi
printf 'selftest: OK\n'
