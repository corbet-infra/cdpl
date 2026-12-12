#!/bin/sh
set -eu

. "$(dirname "$0")/nixdeploy-publication.sh"

test_dir="$PWD/.nixdeploy-publication-test.$$"
targets="$test_dir/targets.json"
descriptor="$test_dir/descriptor.json"
cleanup() { rm -rf -- "$test_dir"; }
trap cleanup EXIT HUP INT TERM
mkdir "$test_dir"
printf '{}\n' > "$targets"

artifact='{
  "target":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-host-a",
  "narHash":"sha256-root=",
  "closureDigest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "provenance":{
    "source":{"repository":"https://github.com/example/infra","revision":"0123456789abcdef","lockDigest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},
    "builder":{"id":"builder/x86_64-linux","nixVersion":"nix (Determinate Nix rolling) 2.35.1","storeVersion":"2.35.1"}
  },
  "requirements":{"system":"x86_64-linux","minimumStoreVersion":"2.18.0"}
}'
nixdeploy_record_artifact "$targets" example-hub nixos nixos "$artifact" "" managed "$artifact"
nixdeploy_record_artifact "$targets" example-laptop system-manager system-manager "$artifact" "" managed "$artifact"
nixdeploy_record_artifact "$targets" desk system-manager system-manager "$artifact" "" none
nixdeploy_record_artifact "$targets" example-laptop home-manager home-manager "$artifact" alice

jq -e '
  .["example-hub"].planes.nixos == {
    backend: "nixos",
    artifact: $artifact,
    boot: {mode: "managed", roles: {
      primary: {artifact: $artifact},
      nixrescue: {artifact: $artifact}
    }}
  }
  and .["desk"].planes["system-manager"] == {
    backend: "system-manager", artifact: $artifact, boot: {mode: "none"}
  }
  and .["example-laptop"].planes["system-manager"] == {
    backend: "system-manager",
    artifact: $artifact,
    boot: {mode: "managed", roles: {
      primary: {artifact: $artifact},
      nixrescue: {artifact: $artifact}
    }}
  }
  and .["example-laptop"].planes["home-manager"] == {
    backend: "home-manager", identity: "alice", artifact: $artifact
  }
' --argjson artifact "$artifact" "$targets" >/dev/null

export NIXDEPLOY_FOREIGN_HOSTNAMES="laptop=example-laptop desk=desk"
[ "$(nixdeploy_foreign_runtime_hostname laptop)" = example-laptop ]
[ "$(nixdeploy_foreign_runtime_hostname desk)" = desk ]
[ -z "$(nixdeploy_foreign_legacy_hostname desk)" ]
[ -z "$(nixdeploy_foreign_legacy_hostname laptop)" ]
if nixdeploy_foreign_runtime_hostname unknown >/dev/null 2>&1; then
  echo "unknown foreign host alias was accepted" >&2
  exit 1
fi

hosts=$(nixdeploy_target_hosts "$targets")
planes=$(nixdeploy_target_planes "$targets")
request_id=$(nixdeploy_write_descriptor "$descriptor" \
  /nix/store/dddddddddddddddddddddddddddddddd-targets.json none \
  2026-08-12T08:00:00Z "$hosts" "$planes")

case "$request_id" in request-[0-9a-f][0-9a-f]*) [ "${#request_id}" -eq 72 ] ;; *) exit 1 ;; esac
jq -e --arg request_id "$request_id" '
  (keys | sort) == (["schemaVersion", "requestId", "targetsFile",
    "expectedBase", "builtAt", "hosts", "planes"] | sort)
  and .schemaVersion == 2
  and .requestId == $request_id
  and .targetsFile == "/nix/store/dddddddddddddddddddddddddddddddd-targets.json"
  and .expectedBase == null
  and .hosts == ["desk", "example-hub", "example-laptop"]
  and .planes == ["home-manager", "nixos", "system-manager"]
' "$descriptor" >/dev/null
[ "$(stat -c %a "$descriptor")" = 444 ]

unset NIXDEPLOY_HOSTS NIXDEPLOY_PLANES NIXDEPLOY_EXCLUDE_TARGETS
if nixdeploy_publication_is_partial; then
  echo "full fleet selection was classified as partial" >&2
  exit 1
fi
NIXDEPLOY_EXCLUDE_TARGETS="host-b/nixos"
nixdeploy_publication_is_partial \
  || { echo "target deny-list was not classified as partial" >&2; exit 1; }
unset NIXDEPLOY_EXCLUDE_TARGETS
NIXDEPLOY_HOSTS="host-a"
nixdeploy_publication_is_partial \
  || { echo "host allow-list was not classified as partial" >&2; exit 1; }
unset NIXDEPLOY_HOSTS
NIXDEPLOY_PLANES="nixos"
nixdeploy_publication_is_partial \
  || { echo "plane allow-list was not classified as partial" >&2; exit 1; }
unset NIXDEPLOY_PLANES

# The ID is stable for the same request and changes with its expected base.
same="$test_dir/same.json"
[ "$(nixdeploy_write_descriptor "$same" \
  /nix/store/dddddddddddddddddddddddddddddddd-targets.json none \
  2026-08-12T08:00:00Z "$hosts" "$planes")" = "$request_id" ]
different="$test_dir/different.json"
[ "$(nixdeploy_write_descriptor "$different" \
  /nix/store/dddddddddddddddddddddddddddddddd-targets.json \
  sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc \
  2026-08-12T08:00:00Z "$hosts" "$planes")" != "$request_id" ]

if nixdeploy_write_descriptor "$test_dir/bad.json" relative none \
  2026-08-12T08:00:00Z "$hosts" "$planes" >/dev/null 2>&1; then
  echo "non-store targets file was accepted" >&2
  exit 1
fi

if nixdeploy_record_artifact "$targets" missing nixos nixos "$artifact" >/dev/null 2>&1; then
  echo "NixOS artifact without explicit boot authority was accepted" >&2
  exit 1
fi
if nixdeploy_record_artifact "$targets" user home-manager home-manager \
  "$artifact" alice none >/dev/null 2>&1; then
  echo "user artifact with boot authority was accepted" >&2
  exit 1
fi
if nixdeploy_record_artifact "$targets" unmanaged nixos nixos \
  "$artifact" "" none "$artifact" >/dev/null 2>&1; then
  echo "unmanaged boot artifact with nixrescue was accepted" >&2
  exit 1
fi

echo "nixdeploy publication JSON: passed"
