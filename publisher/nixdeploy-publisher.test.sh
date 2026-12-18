#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
publisher="$script_dir/nixdeploy-publisher.py"
helper="$script_dir/nixdeploy-publication.sh"
test_root="$PWD/.nixdeploy-publisher-test.$$"
trap 'rm -rf -- "$test_root"' EXIT HUP INT TERM

. "$helper"
queue="$test_root/queue"
state="$test_root/state"
store="$test_root/store"
NIXDEPLOY_STORE_ROOT="$store"
export NIXDEPLOY_STORE_ROOT
secret="$test_root/secret/manifest.key"
log="$test_root/invocations"
mkdir -p "$queue/gcroots" "$state" "$store/bbbbbbbb-targets" "$(dirname "$secret")"
printf 'test-key-material\n' > "$secret"
printf '{"host-a":{"planes":{}}}\n' > "$store/bbbbbbbb-targets/targets.json"

fake="$test_root/nixdeploy"
cat > "$fake" <<'FAKE'
#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$FAKE_NIXDEPLOY_LOG"
command=$1
shift
case "$command" in
  recover) exit 0 ;;
  promote)
    result=
    request=
    status=${FAKE_PROMOTION_STATUS:-promoted}
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --result) result=$2; shift 2 ;;
        --request-id) request=$2; shift 2 ;;
        --pointer) shift ;;
        --origin-epoch) shift 2 ;;
        --targets|--origin|--expected-base|--signing-key-file|--published-at|--host|--plane) shift 2 ;;
        *) echo "unexpected fake nixdeploy argument $1" >&2; exit 92 ;;
      esac
    done
    [ -n "$result" ] && [ -n "$request" ] || exit 93
    temporary="$result.tmp"
    printf '{"version":1,"requestId":"%s","outcome":{"status":"%s","deploymentSetId":null,"previousDeploymentSetId":null,"generation":null,"details":[]}}\n' \
      "$request" "$status" > "$temporary"
    mv "$temporary" "$result"
    ;;
  *) exit 91 ;;
esac
FAKE
chmod 0555 "$fake"

write_request() {
  expected=$1
  built_at=$2
  hosts=$3
  planes=$4
  temporary="$queue/.request.$$.tmp"
  request_id=$(nixdeploy_write_descriptor "$temporary" \
    "$store/bbbbbbbb-targets/targets.json" "$expected" "$built_at" "$hosts" "$planes")
  mv "$temporary" "$queue/$request_id.json"
  ln -s "$store/bbbbbbbb-targets/targets.json" "$queue/gcroots/$request_id-targets"
  printf '%s\n' "$request_id"
}

run_publisher() {
  FAKE_NIXDEPLOY_LOG="$log" \
  NIXDEPLOY_PUBLISH_QUEUE="$queue" \
  NIXDEPLOY_PUBLISH_STATE="$state" \
  NIXDEPLOY_MANIFEST_SIGNING_KEY="$secret" \
  NIXDEPLOY_STORE_ROOT="$store" \
  NIXDEPLOY_RUNTIME="$fake" \
  NIXDEPLOY_RUNTIME_INTERPRETER=/bin/sh \
  FAKE_PROMOTION_STATUS="${FAKE_PROMOTION_STATUS:-}" \
    python3 "$publisher"
}

first=$(write_request none 2026-08-12T08:00:00Z '' '')
run_publisher
[ ! -e "$queue/$first.json" ]
[ ! -L "$queue/gcroots/$first-targets" ]
[ -s "$state/results/$first.json" ]
jq -e '.outcome.status == "promoted"' "$state/results/$first.json" >/dev/null
[ "$(grep -c '^recover ' "$log")" -eq 1 ]
[ "$(grep -c '^promote ' "$log")" -eq 1 ]

# A durable terminal result makes a re-enqueued identical request cleanup-only.
second_copy="$queue/$first.json"
nixdeploy_write_descriptor "$second_copy" "$store/bbbbbbbb-targets/targets.json" none \
  2026-08-12T08:00:00Z '' '' >/dev/null
ln -s "$store/bbbbbbbb-targets/targets.json" "$queue/gcroots/$first-targets"
run_publisher
[ "$(grep -c '^promote ' "$log")" -eq 1 ]
[ ! -e "$second_copy" ]

# Superseded is terminal, not queue poison, and receives partial selectors.
FAKE_PROMOTION_STATUS=superseded
export FAKE_PROMOTION_STATUS
second=$(write_request sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
  2026-08-12T09:00:00Z host-a system-manager)
run_publisher
jq -e '.outcome.status == "superseded"' "$state/results/$second.json" >/dev/null
[ ! -e "$queue/$second.json" ]
grep -q -- '--host host-a --plane system-manager' "$log"

# Pointer mode is an explicit setting, off by default.
grep -q -- '--pointer' "$log" && { echo "pointer mode was on without NIXDEPLOY_PUBLISH_POINTER" >&2; exit 1; }
third=$(write_request sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb \
  2026-08-12T09:30:00Z '' '')
( NIXDEPLOY_PUBLISH_POINTER=1; export NIXDEPLOY_PUBLISH_POINTER; run_publisher )
grep -q -- '--pointer' "$log"
[ ! -e "$queue/$third.json" ]
grep -q -- '--origin-epoch' "$log" && { echo "origin epoch passed without NIXDEPLOY_PUBLISH_ORIGIN_EPOCH" >&2; exit 1; }
fourth=$(write_request sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc \
  2026-08-12T09:45:00Z '' '')
( NIXDEPLOY_PUBLISH_POINTER=1; NIXDEPLOY_PUBLISH_ORIGIN_EPOCH=2; export NIXDEPLOY_PUBLISH_POINTER NIXDEPLOY_PUBLISH_ORIGIN_EPOCH; run_publisher )
grep -q -- '--pointer --origin-epoch 2' "$log"
[ ! -e "$queue/$fourth.json" ]

# Reusing a content ID for changed request bytes is rejected before promotion.
bad="$queue/$first.json"
cp "$state/results/$first.json" "$test_root/saved-result"
nixdeploy_write_descriptor "$bad" "$store/bbbbbbbb-targets/targets.json" none \
  2026-08-12T10:00:00Z '' '' >/dev/null
chmod 0644 "$bad"
python3 - "$bad" "$first" <<'PY'
import json, sys
path, reused = sys.argv[1:]
with open(path, encoding="utf-8") as source:
    value = json.load(source)
value["requestId"] = reused
with open(path, "w", encoding="utf-8") as output:
    json.dump(value, output, sort_keys=True)
    output.write("\n")
PY
chmod 0444 "$bad"
if run_publisher >"$test_root/bad.out" 2>"$test_root/bad.err"; then
  echo "publisher accepted changed bytes under a reused request ID" >&2
  exit 1
fi
grep -q 'requestId does not match its canonical request bytes' "$test_root/bad.err"
rm -f "$bad"

# Watch mode: a request that arrives while the run is watching is published within the interval, by
# the same transaction, and the run still ends on time (one recover per run, one promote per request).
FAKE_PROMOTION_STATUS=promoted
: > "$log"
started=$(date +%s)
NIXDEPLOY_PUBLISH_WATCH_SECONDS=4 NIXDEPLOY_PUBLISH_WATCH_INTERVAL=0.2 run_publisher > "$test_root/watch.out" 2>&1 &
watcher=$!
sleep 1
late=$(write_request none 2026-08-12T11:00:00Z '' '')
waited=0
while [ -e "$queue/$late.json" ] && [ "$waited" -lt 30 ]; do sleep 0.2; waited=$((waited + 1)); done
[ ! -e "$queue/$late.json" ] || { echo "watching publisher did not take the late request" >&2; exit 1; }
wait "$watcher"
[ $(( $(date +%s) - started )) -le 8 ] || { echo "watching publisher overran its watch window" >&2; exit 1; }
jq -e '.outcome.status == "promoted"' "$state/results/$late.json" >/dev/null
[ ! -L "$queue/gcroots/$late-targets" ]
[ "$(grep -c '^recover ' "$log")" -eq 1 ]
[ "$(grep -c '^promote ' "$log")" -eq 1 ]
grep -q "id=$late outcome=promoted" "$test_root/watch.out"

echo "nixdeploy publisher behavior: passed"
