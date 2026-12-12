#!/usr/bin/env bash
# fleet-wait against a throwaway origin: the facts that need no network (landed, rejected, lock-free, the refusals).
set -eu
tool="$(cd "$(dirname "$0")" && pwd)/fleet-wait"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
export FLEET_WAIT_CONFIG=/dev/null FLEET_POLL=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
g() { git -c user.name=t -c user.email=t@example.org -c commit.gpgsign=false -c maintenance.auto=false "$@"; }
g init -q --bare -b main "$tmp/origin.git"
g clone -q "$tmp/origin.git" "$tmp/work" 2>/dev/null
g -C "$tmp/work" commit -q --allow-empty -m one
g -C "$tmp/work" push -q origin HEAD:main
landed=$(g -C "$tmp/work" rev-parse HEAD)
g -C "$tmp/work" commit -q --allow-empty -m two
rejected=$(g -C "$tmp/work" rev-parse HEAD)
g -C "$tmp/work" push -q origin HEAD:refs/heads/queue-rejected/x
g clone -q "$tmp/origin.git" "$tmp/repo" 2>/dev/null
g -C "$tmp/repo" fetch -q origin '+refs/heads/*:refs/remotes/origin/*'
export FLEET_REPO="$tmp/repo"
fail() { echo "fleet-wait test: $*" >&2; exit 1; }
expect() { local want=$1; shift; set +e; "$tool" "$@" >"$tmp/out" 2>&1; local rc=$?; set -e
  [ "$rc" = "$want" ] || { cat "$tmp/out" >&2; fail "'$*' exited $rc, expected $want"; }; }

expect 2                                       # no command: usage
expect 2 landed abc123                         # a short sha is refused
expect 2 landed 0123456789012345678901234567890123456789   # an unknown sha is refused
expect 0 landed "$landed"
grep -q "is part of main" "$tmp/out" || fail "landed did not say so"
expect 1 landed "$rejected"                    # a queue-rejected tip fails at once, no waiting
grep -q REJECTED "$tmp/out" || fail "rejection not reported"
expect 2 converged hub "$landed"               # no FLEET_HOST_hub setting
FLEET_HOST_hub=root@hub.example.org expect 2 converged hub "$landed"   # a root login is refused
grep -q "refusing a root login" "$tmp/out" || fail "root login not refused"
expect 2 lock-free deploy                      # no FLEET_LOCK_ROOT
mkdir -p "$tmp/locks/deploy"; echo "lane-a" > "$tmp/locks/deploy/owner"
FLEET_LOCK_ROOT="$tmp/locks" expect 1 --timeout 0 lock-free deploy
rm -r "$tmp/locks/deploy"
FLEET_LOCK_ROOT="$tmp/locks" expect 0 lock-free deploy
expect 2 published "$landed"                   # no FLEET_PUBLISHED_URL
expect 2 gate "$landed"                        # no FLEET_FORGE_API
echo "fleet-wait: passed"
