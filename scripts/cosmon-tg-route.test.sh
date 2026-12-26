#!/usr/bin/env bash
# cosmon-tg-route.test.sh — routing + idempotency test for the receptionist.
#
# Builds an isolated state dir with fake presence sessions and a fake Telegram
# inbox, stubs `cs` with a recorder, and asserts the router aims each message
# at the right ensemble primitive:
#   - addressed @<sid-prefix>:  → cs whisper --to-session <full-sid>
#   - addressed @<mol-id>:      → cs whisper <mol-id>  (positional)
#   - @all:                     → whisper to every fresh session
#   - unaddressed               → freshest session
#   - unaddressed, no session   → cs drop
#   - marker prevents re-processing (idempotent tick)
#   - a tick launches as many external commands with 5 as with 205 handled
#     messages (T9)
#
# Usage: ./scripts/cosmon-tg-route.test.sh   (exit 0 pass, non-zero fail)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROUTER="$HERE/cosmon-tg-route.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

STATE="$WORK/state"
INBOX="$WORK/inbox"
MARKER="$WORK/marker"
CSLOG="$WORK/cs-calls.log"
STUB="$WORK/cs-stub"
mkdir -p "$STATE/presence" "$INBOX"

pass() { echo "PASS: $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

# ── cs stub: record argv, one line per call ──────────────────────────────────
cat > "$STUB" <<STUBEOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$CSLOG"
exit 0
STUBEOF
chmod +x "$STUB"

# ── Fresh presence sessions (heartbeat = now) ────────────────────────────────
now_iso() { python3 -c 'from datetime import datetime,timezone;print(datetime.now(timezone.utc).isoformat())'; }
old_iso() { python3 -c 'from datetime import datetime,timezone,timedelta;print((datetime.now(timezone.utc)-timedelta(hours=3)).isoformat())'; }

mk_session() { # <sid> <iso>
  cat > "$STATE/presence/$1.json" <<JSON
{"session_id":"$1","galaxy":"cosmon","cwd":"/x","pid":1,"started_at":"$2","heartbeat_at":"$2","headline":""}
JSON
}

# session-aaaa1111 is the freshest; session-bbbb2222 fresh but older.
mk_session "session-bbbb2222" "$(python3 -c 'from datetime import datetime,timezone,timedelta;print((datetime.now(timezone.utc)-timedelta(seconds=60)).isoformat())')"
sleep 0.01
mk_session "session-aaaa1111" "$(now_iso)"

mk_inbox() { # <ts-basename> <text>
  cat > "$INBOX/$1.txt" <<TXT
from: Noogram
at: $(now_iso)
chat_id: 100000000
text: $2
TXT
}

run_router() {
  COSMON_TG_ROUTE_STATE_DIR="$STATE" \
  COSMON_TG_ROUTE_INBOX="$INBOX" \
  COSMON_TG_ROUTE_MARKER="$MARKER" \
  COSMON_TG_ROUTE_CS="$STUB" \
  COSMON_TG_ROUTE_FRESH_SECONDS=900 \
  HOME="$WORK" \
    bash "$ROUTER" "$@" 2>/dev/null
}

# ── T1: unaddressed → freshest session (aaaa1111) ────────────────────────────
mk_inbox "20260101T000001Z-1" "hello there"
run_router
grep -q -- "whisper --config $STATE --to-session session-aaaa1111 -m hello there" "$CSLOG" \
  || fail "T1 unaddressed did not route to freshest session; log:$(cat "$CSLOG")"
pass "T1 unaddressed → freshest session"

# ── T2: idempotency — re-running does NOT re-route T1 ────────────────────────
: > "$CSLOG"
run_router
[ -s "$CSLOG" ] && fail "T2 re-run re-processed messages (marker broken): $(cat "$CSLOG")"
pass "T2 marker prevents re-processing"

# ── T3: addressed @<sid-prefix>: → that session ──────────────────────────────
: > "$CSLOG"
mk_inbox "20260101T000002Z-2" "@bbbb2222: ping you specifically"
run_router
grep -q -- "whisper --config $STATE --to-session session-bbbb2222 -m ping you specifically" "$CSLOG" \
  || fail "T3 sid-prefix routing failed; log:$(cat "$CSLOG")"
pass "T3 @sid-prefix → matching session"

# ── T4: addressed @<mol-id>: → positional whisper ────────────────────────────
: > "$CSLOG"
mk_inbox "20260101T000003Z-3" "@task-20260711-b0a4: check your worktree"
run_router
grep -q -- "whisper --config $STATE task-20260711-b0a4 -m check your worktree" "$CSLOG" \
  || fail "T4 mol-id routing failed; log:$(cat "$CSLOG")"
pass "T4 @mol-id → positional whisper (worker pane)"

# ── T5: @all: → broadcast to every fresh session ─────────────────────────────
: > "$CSLOG"
mk_inbox "20260101T000004Z-4" "@all: standup in 5"
run_router
grep -q -- "--to-session session-aaaa1111 -m standup in 5" "$CSLOG" \
  || fail "T5 broadcast missed aaaa1111; log:$(cat "$CSLOG")"
grep -q -- "--to-session session-bbbb2222 -m standup in 5" "$CSLOG" \
  || fail "T5 broadcast missed bbbb2222; log:$(cat "$CSLOG")"
pass "T5 @all → broadcast to all fresh sessions"

# T6: legacy raw-id snapshot remains routable during transition.
: > "$CSLOG"
raw_sid="0199aabb-ccdd-7000-8000-112233445566"
mk_session "$raw_sid" "$(now_iso)"
mk_inbox "20260101T000005Z-5" "@11223344: reach the hook session"
run_router
grep -q -- "--to-session $raw_sid -m reach the hook session" "$CSLOG" \
  || fail "T6 legacy raw-id presence was not routable; log:$(cat "$CSLOG")"
pass "T6 legacy raw-id presence remains routable"

# ── T7: unaddressed with NO fresh session → cs drop ──────────────────────────
: > "$CSLOG"
rm -f "$STATE"/presence/*.json     # no sessions at all
mk_inbox "20260101T000006Z-6" "nobody home"
run_router
grep -Fxq -- "drop --store-dir $STATE --formulas-dir $WORK/formulas --tag source:telegram nobody home" "$CSLOG" \
  || fail "T7 no-session fallback did not cs drop; log:$(cat "$CSLOG")"
pass "T7 unaddressed + no session → cs drop fallback"

# ── T8: --dry-run does NOT advance the marker (repeatable) ────────────────────
: > "$CSLOG"
rm -f "$MARKER"
mk_session "session-cccc3333" "$(now_iso)"
mk_inbox "20260101T000007Z-7" "dry probe"
run_router --dry-run
[ -f "$MARKER" ] && fail "T8 dry-run advanced the marker"
pass "T8 dry-run leaves marker untouched"

# ── T9: the cost of a tick does not depend on the handled messages ───────────
# The router runs forever, so a per-file command makes every idle tick dearer
# as the inbox grows. Recorders placed first in PATH log each external command,
# then run the real one by its absolute path.
RECORDERS="$WORK/recorders"
EXTLOG="$WORK/external-calls.log"
mkdir -p "$RECORDERS"
for cmd in basename dirname cat date mkdir grep python3; do
  real="$(type -P "$cmd")" || fail "T9 setup: $cmd not found"
  cat > "$RECORDERS/$cmd" <<RECEOF
#!/bin/bash
echo "$cmd" >> "$EXTLOG"
exec "$real" "\$@"
RECEOF
  chmod +x "$RECORDERS/$cmd"
done

# Without this probe, recorders that log nothing would make 0 equal 0.
: > "$EXTLOG"
PATH="$RECORDERS:$PATH" basename /probe/x >/dev/null
[ "$(cat "$EXTLOG")" = "basename" ] || fail "T9 setup: recorders do not record"

tick_cost() { # <handled-count> → number of external commands of one tick
  (
    INBOX="$WORK/inbox-$1"
    MARKER="$WORK/marker-$1"
    mkdir -p "$INBOX"
    for ((i = 1; i <= $1; i++)); do
      printf 'text: handled %d\n' "$i" > "$INBOX/20260101T000000Z-$i.txt"
    done
    printf '%s' "20260102T000000Z-0" > "$MARKER"
    : > "$EXTLOG"
    PATH="$RECORDERS:$PATH"
    run_router
  ) || return 1
  wc -l < "$EXTLOG" | tr -d ' '
}

: > "$CSLOG"
cost_5="$(tick_cost 5)" || fail "T9 router failed with 5 handled messages"
cost_205="$(tick_cost 205)" || fail "T9 router failed with 205 handled messages"
[ -s "$CSLOG" ] && fail "T9 handled messages were routed again: $(cat "$CSLOG")"
[ "$cost_5" -eq "$cost_205" ] \
  || fail "T9 a tick launches $cost_5 external commands with 5 handled messages, $cost_205 with 205"
pass "T9 tick cost independent of handled messages ($cost_5 = $cost_205 external commands)"

echo "ALL PASS"
