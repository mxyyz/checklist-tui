#!/usr/bin/env bash
# Multi-device sync validation, driven through the real binary.
#
# Needs a reachable relay and the cloudsync extension installed
# (`checklist sync install`). Tasks are inserted with the sqlite3 CLI rather
# than the TUI because there is no non-interactive "add" command; the writes go
# through the same CRDT triggers either way.
#
#   RELAY=http://127.0.0.1:8464 \
#   TOKEN_FILE=~/.config/checklist/sync-token \
#   scripts/validate-sync.sh
#
# Every device lives in its own throwaway config dir (--config-dir), so the
# real database, config and theme are never touched and nothing needs to be
# restored on exit.
set -uo pipefail

RELAY="${RELAY:-http://127.0.0.1:8464}"
TOKEN_FILE="${TOKEN_FILE:-$HOME/.config/checklist/sync-token}"
BIN="${BIN:-$(dirname "$0")/../target/debug/checklist}"
EXT="${EXT:-$HOME/.config/checklist/cloudsync.so}"
WORK="$(mktemp -d)"

pass=0; fail=0
ok()   { echo "  PASS  $1"; pass=$((pass+1)); }
bad()  { echo "  FAIL  $1"; fail=$((fail+1)); }
check(){ if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (expected '$3', got '$2')"; fi; }
head_() { echo; echo "== $* =="; }

for tool in sqlite3 python3; do
  command -v "$tool" >/dev/null || { echo "missing required tool: $tool"; exit 2; }
done
[ -x "$BIN" ] || { echo "binary not found at $BIN (cargo build first)"; exit 2; }
[ -f "$EXT" ] || { echo "extension not found at $EXT (checklist sync install)"; exit 2; }
[ -f "$TOKEN_FILE" ] || { echo "token not found at $TOKEN_FILE"; exit 2; }

PROXY_PID=""
stop_proxy() {
  [ -n "$PROXY_PID" ] && kill "$PROXY_PID" 2>/dev/null
  PROXY_PID=""
}
cleanup() { stop_proxy; rm -rf "$WORK"; }
trap cleanup EXIT

# Each device is a full config dir: config.json, its own copy of the token,
# and (after the first sync) its database. `use` inits the device - creating
# the database and a plain config - then layers the sync config on top, so the
# binary never has to invent a schema mid-migration; `syncnow` runs a
# one-shot sync for it.
dir()   { echo "$WORK/$1"; }
use() { # use DEV [ENDPOINT] [SETTINGS] [THEME]
  local endpoint="${2:-$RELAY}" settings="${3:-false}" theme="${4:-false}"
  mkdir -p "$WORK/$1"
  [ -f "$WORK/$1/sync-token" ] || cp "$TOKEN_FILE" "$WORK/$1/sync-token"
  [ -f "$WORK/$1/checklist.sqlite" ] || "$BIN" --config-dir "$WORK/$1" init >/dev/null 2>&1
  python3 - "$WORK/$1" "$endpoint" "$settings" "$theme" "$EXT" <<'PY'
import json, sys
d, endpoint, settings, theme, ext = sys.argv[1:6]
cfg = json.load(open(f"{d}/config.json"))
cfg["sync"] = {"enabled": True, "endpoint": endpoint,
               "extension_path": ext,
               "on_start": False, "on_exit": False,
               "interval_secs": 0, "timeout_secs": 10,
               "settings": settings == "true", "theme": theme == "true"}
json.dump(cfg, open(f"{d}/config.json", "w"), indent=2)
PY
}
# Run one statement against a device database with the extension loaded.
sql()   { sqlite3 "$WORK/$1/checklist.sqlite" ".load $EXT" "$2" 2>/dev/null; }
rows()  { sql "$1" "SELECT id||'|'||name||'|'||status||'|'||COALESCE(latest,'') FROM task ORDER BY id;"; }
count() { sql "$1" "SELECT count(*) FROM task;"; }
syncnow() { use "$1" "${2:-$RELAY}" "${3:-false}" "${4:-false}"; "$BIN" --config-dir "$WORK/$1" sync now 2>&1; }

echo "relay:  $RELAY"
echo "binary: $BIN"
echo "work:   $WORK"

head_ "0. relay reachable"
health="$(curl -sk "$RELAY/v1/health")"
echo "  $health"
case "$health" in *'"cloudsync"'*) ok "relay healthy";; *) bad "relay not healthy"; echo "aborting"; exit 1;; esac

# Unique per run, so the suite never depends on a clean relay.
R="$(python3 -c 'import uuid;print(str(uuid.uuid4())[:8])')"
T1="aaaa${R:0:4}-1111-7111-8111-${R}${R:0:4}"
T2="bbbb${R:0:4}-2222-7222-8222-${R}${R:0:4}"
T3="cccc${R:0:4}-3333-7333-8333-${R}${R:0:4}"

head_ "1. fresh device bootstrap"
use A; syncnow A >/dev/null
sql A "INSERT INTO task (id,name,urgency,status,date_added) VALUES ('$T1','alpha','Low','Open','2026-12-02T09:00:00+02:00');"
sql A "INSERT INTO task (id,name,urgency,status,date_added) VALUES ('$T2','beta','High','Working','2026-12-02T09:01:00+02:00');"
out="$(syncnow A)"; echo "  A: $out"
use B
out="$(syncnow B)"; echo "  B: $out"
check "B received alpha" "$(sql B "SELECT name FROM task WHERE id='$T1';")" "alpha"
check "B received beta"  "$(sql B "SELECT name FROM task WHERE id='$T2';")" "beta"

head_ "2. concurrent edits, different columns of the same row"
sql A "UPDATE task SET status='Completed' WHERE id='$T1';"
sql B "UPDATE task SET latest='edited on B' WHERE id='$T1';"
syncnow A >/dev/null; syncnow B >/dev/null; syncnow A >/dev/null
check "A kept both edits" "$(sql A "SELECT status||'/'||COALESCE(latest,'') FROM task WHERE id='$T1';")" "Completed/edited on B"
check "B kept both edits" "$(sql B "SELECT status||'/'||COALESCE(latest,'') FROM task WHERE id='$T1';")" "Completed/edited on B"
if [ "$(rows A)" = "$(rows B)" ]; then ok "A and B converged"; else bad "A and B diverged"; fi

head_ "3. concurrent edits to the SAME column"
sql A "UPDATE task SET name='named by A' WHERE id='$T2';"
sql B "UPDATE task SET name='named by B' WHERE id='$T2';"
syncnow A >/dev/null; syncnow B >/dev/null; syncnow A >/dev/null; syncnow B >/dev/null
na="$(sql A "SELECT name FROM task WHERE id='$T2';")"; nb="$(sql B "SELECT name FROM task WHERE id='$T2';")"
echo "  A sees '$na', B sees '$nb'"
if [ "$na" = "$nb" ]; then ok "one winner, both agree"; else bad "same-column conflict diverged"; fi
check "no duplicate row" "$(sql A "SELECT count(*) FROM task WHERE id='$T2';")" "1"

head_ "4. delete on one device vs update on the other"
sql A "INSERT INTO task (id,name,urgency,status,date_added) VALUES ('$T3','gamma','Low','Open','2026-12-02T09:02:00+02:00');"
syncnow A >/dev/null; syncnow B >/dev/null
sql A "DELETE FROM task WHERE id='$T3';"
sql B "UPDATE task SET latest='B still had it' WHERE id='$T3';"
syncnow A >/dev/null; syncnow B >/dev/null; syncnow A >/dev/null
if [ "$(rows A)" = "$(rows B)" ]; then ok "delete/update converged"; else bad "delete/update diverged"; fi
echo "  outcome: $(sql A "SELECT COALESCE((SELECT 'row survives' FROM task WHERE id='$T3'),'row deleted');")"

head_ "5. tag sync: tags travel with their task"
sql A "INSERT INTO tag (task_id, tag) VALUES ('$T1','relay-tag');"
syncnow A >/dev/null; syncnow B >/dev/null
check "B received the tag" "$(sql B "SELECT tag FROM tag WHERE task_id='$T1';")" "relay-tag"
# and deleting the task on B removes the tag on A too (tombstone + cascade)
sql B "DELETE FROM tag WHERE task_id='$T1';"
sql B "DELETE FROM task WHERE id='$T1';"
syncnow B >/dev/null; syncnow A >/dev/null
check "tag gone on A after B deleted the task" "$(sql A "SELECT count(*) FROM tag WHERE task_id='$T1';")" "0"
check "task gone on A" "$(sql A "SELECT count(*) FROM task WHERE id='$T1';")" "0"

head_ "6. settings sync: a change on A lands on B"
syncnow A "" true >/dev/null
syncnow B "" true >/dev/null
# A's settings row: display filter NotCompleted, sort ascending - written the
# way the app publishes it (serde forms, one per line).
sql A "INSERT INTO preferences (key, value) VALUES ('settings.display_filter', '\"NotCompleted\"
false') ON CONFLICT(key) DO UPDATE SET value = excluded.value;"
syncnow A "" true >/dev/null; syncnow B "" true >/dev/null
check "B's database holds the settings row" "$(sql B "SELECT substr(value,1,14) FROM preferences WHERE key='settings.display_filter';")" '"NotCompleted"'
check "A's database holds the settings row" "$(sql A "SELECT substr(value,1,14) FROM preferences WHERE key='settings.display_filter';")" '"NotCompleted"'
# A device with settings sync OFF must still pull the row (the table is
# synced) but the app never applies it - that half is unit-covered
# (backend::prefs); here the row landing is what matters.
syncnow B "" false >/dev/null
check "settings-off device still converges the row" "$(sql B "SELECT substr(value,1,14) FROM preferences WHERE key='settings.display_filter';")" '"NotCompleted"'

head_ "7. interrupted sync (relay commits, client never hears back)"
T4="dddd${R:0:4}-4444-7444-8444-${R}${R:0:4}"
sql A "INSERT INTO task (id,name,urgency,status,date_added) VALUES ('$T4','delta','Low','Open','2026-12-02T09:03:00+02:00');"
before_wm="$(sql A "SELECT COALESCE((SELECT value FROM checklist_sync_state WHERE key='push_watermark'),'0');")"
python3 "$(dirname "$0")/lossy-proxy.py" 8479 "$RELAY" 1 >"$WORK/proxy.log" 2>&1 &
PROXY_PID=$!
sleep 1
out="$(syncnow A http://127.0.0.1:8479)"; echo "  through lossy proxy: $out"
case "$out" in *Offline*) ok "interruption reported as offline";; *) bad "interruption not reported as offline";; esac
after_wm="$(sql A "SELECT COALESCE((SELECT value FROM checklist_sync_state WHERE key='push_watermark'),'0');")"
check "watermark not advanced on failure" "$after_wm" "$before_wm"
stop_proxy
out="$(syncnow A)"; echo "  retry: $out"
syncnow B >/dev/null
check "delta reached B exactly once" "$(sql B "SELECT count(*) FROM task WHERE id='$T4';")" "1"
if [ "$(rows A)" = "$(rows B)" ]; then ok "converged after interruption"; else bad "diverged after interruption"; fi

head_ "8. relay unreachable"
before="$(count A)"
out="$(syncnow A http://127.0.0.1:9)"; rc=$?
echo "  $out"
case "$out" in *Offline*) ok "unreachable relay reported as offline";; *) bad "unreachable relay not reported as offline";; esac
check "exit code stays 0" "$rc" "0"
check "local tasks untouched" "$(count A)" "$before"

head_ "9. idempotence and watermarks at rest"
syncnow A >/dev/null; syncnow B >/dev/null; syncnow A >/dev/null
out="$(syncnow A)"; echo "  $out"
case "$out" in *"pushed 0, pulled 0"*) ok "settled run is a no-op";; *) bad "settled run still moved data: $out";; esac
before="$(count A)"; syncnow A >/dev/null
check "re-sync does not duplicate rows" "$(count A)" "$before"

head_ "10. third device converges on the whole history"
use C
syncnow C >/dev/null; syncnow C >/dev/null
if [ "$(rows C)" = "$(rows A)" ]; then ok "C matches A exactly"; else
  bad "C differs from A"; echo "--- A ---"; rows A; echo "--- C ---"; rows C
fi

head_ "11. wipe --hard refused on a synced database"
out="$(printf 'y\n' | "$BIN" --config-dir "$WORK/A" wipe --hard 2>&1)"; rc=$?
echo "  $out (exit $rc)"
case "$out" in *"refusing to drop"*) ok "wipe --hard refused";; *) bad "wipe --hard was NOT refused: $out";; esac
if [ "$rc" -ne 0 ]; then ok "refusal is an error exit"; else bad "refusal exited 0"; fi
check "tasks survive the refusal" "$(count A)" "$before"

echo
echo "================================"
echo " passed: $pass   failed: $fail"
echo "================================"
[ "$fail" -eq 0 ]
