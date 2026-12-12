#!/bin/sh
# Pure JSON and provenance helpers for the build -> release-service handoff.

nixdeploy_artifact_json() (
  target="$1"
  store_root="${NIXDEPLOY_STORE_ROOT:-/nix/store}"
  case "$target" in
    "$store_root"/*) ;;
    *) echo "nixdeploy: refusing non-store artifact: $target" >&2; return 1 ;;
  esac

  : "${NIXDEPLOY_SOURCE_REPOSITORY:?missing source repository}"
  : "${NIXDEPLOY_SOURCE_REVISION:?missing source revision}"
  : "${NIXDEPLOY_SOURCE_LOCK_DIGEST:?missing source lock digest}"
  : "${NIXDEPLOY_BUILDER_ID:?missing builder id}"
  : "${NIXDEPLOY_BUILDER_NIX_VERSION:?missing builder Nix version}"
  : "${NIXDEPLOY_BUILDER_STORE_VERSION:?missing builder store version}"
  : "${NIXDEPLOY_ARTIFACT_SYSTEM:?missing artifact system}"
  : "${NIXDEPLOY_MINIMUM_STORE_VERSION:?missing minimum store version}"

  closure=$(nix path-info --json-format 1 --json -r "$target") || return 1
  nar_hash=$(printf '%s\n' "$closure" | jq -er --arg target "$target" '.[$target].narHash') || return 1
  closure_canonical=$(printf '%s\n' "$closure" | jq -cS '
    to_entries
    | sort_by(.key)
    | map({path: .key, narHash: .value.narHash, references: (.value.references | sort)})
  ') || return 1
  closure_digest=$(printf '%s' "$closure_canonical" | sha256sum | awk '{print "sha256:" $1}') || return 1

  jq -cn \
    --arg target "$target" \
    --arg nar_hash "$nar_hash" \
    --arg closure_digest "$closure_digest" \
    --arg repository "$NIXDEPLOY_SOURCE_REPOSITORY" \
    --arg revision "$NIXDEPLOY_SOURCE_REVISION" \
    --arg lock_digest "$NIXDEPLOY_SOURCE_LOCK_DIGEST" \
    --arg builder_id "$NIXDEPLOY_BUILDER_ID" \
    --arg nix_version "$NIXDEPLOY_BUILDER_NIX_VERSION" \
    --arg store_version "$NIXDEPLOY_BUILDER_STORE_VERSION" \
    --arg system "$NIXDEPLOY_ARTIFACT_SYSTEM" \
    --arg minimum_store_version "$NIXDEPLOY_MINIMUM_STORE_VERSION" \
    '{target: $target, narHash: $nar_hash, closureDigest: $closure_digest,
      provenance: {
        source: {repository: $repository, revision: $revision, lockDigest: $lock_digest},
        builder: {id: $builder_id, nixVersion: $nix_version, storeVersion: $store_version}
      },
      requirements: {system: $system, minimumStoreVersion: $minimum_store_version}}'
)

nixdeploy_record_artifact() (
  targets_file="$1"
  host="$2"
  plane="$3"
  backend="$4"
  artifact="$5"
  identity="${6:-}"
  boot_mode="${7:-}"
  rescue_artifact="${8:-}"
  next="${targets_file}.next"

  case "$boot_mode" in
    "")
      [ "$backend" != nixos ] || {
        echo "nixdeploy: nixos artifact $host/$plane must declare boot authority" >&2
        return 1
      }
      boot=null
      ;;
    none)
      case "$backend" in nixos|system-manager) ;; *)
        echo "nixdeploy: $backend cannot declare boot authority" >&2
        return 1
      esac
      [ -z "$rescue_artifact" ] || {
        echo "nixdeploy: unmanaged boot artifact $host/$plane cannot carry nixrescue" >&2
        return 1
      }
      boot='{"mode":"none"}'
      ;;
    managed)
      case "$backend" in nixos|system-manager) ;; *)
        echo "nixdeploy: $backend cannot declare boot authority" >&2
        return 1
      esac
      if [ -n "$rescue_artifact" ]; then
        boot=$(jq -cn --argjson primary "$artifact" --argjson rescue "$rescue_artifact" \
          '{mode:"managed",roles:{primary:{artifact:$primary},nixrescue:{artifact:$rescue}}}') || return 1
      else
        boot=$(jq -cn --argjson primary "$artifact" \
          '{mode:"managed",roles:{primary:{artifact:$primary}}}') || return 1
      fi
      ;;
    *)
      echo "nixdeploy: unknown boot mode for $host/$plane: $boot_mode" >&2
      return 1
      ;;
  esac

  jq --arg host "$host" --arg plane "$plane" --arg backend "$backend" \
    --arg identity "$identity" --argjson artifact "$artifact" --argjson boot "$boot" '
      ({backend: $backend, artifact: $artifact}
        + (if $identity == "" then {} else {identity: $identity} end)
        + (if $boot == null then {} else {boot: $boot} end)) as $leaf
      | .[$host].planes[$plane] = $leaf
    ' "$targets_file" > "$next" || return 1
  mv "$next" "$targets_file"
)

nixdeploy_record_target() (
  targets_file="$1"
  host="$2"
  plane="$3"
  backend="$4"
  target="$5"
  identity="${6:-}"
  boot_mode="${7:-}"
  rescue_target="${8:-}"
  artifact=$(nixdeploy_artifact_json "$target") || return 1
  rescue_artifact=""
  if [ -n "$rescue_target" ]; then
    rescue_artifact=$(nixdeploy_artifact_json "$rescue_target") || return 1
  fi
  nixdeploy_record_artifact "$targets_file" "$host" "$plane" "$backend" \
    "$artifact" "$identity" "$boot_mode" "$rescue_artifact"
)

nixdeploy_selector_json() (
  selected="$1"
  set -f
  for value in $selected; do
    printf '%s\n' "$value"
  done | jq -Rsc 'split("\n") | map(select(length > 0))'
)

# The build selectors are short operator-facing names, while the signed release is addressed by
# the receiver's publication key (its gethostname(2), or a DECLARED nixdeploy.receiver.hostKey
# when the OS hostname differs). The mapping is a setting of the deployment, not of this file:
#   NIXDEPLOY_FOREIGN_HOSTNAMES="<selector>=<publication key> ..."   e.g. "laptop=example-laptop desk=desk"
nixdeploy_foreign_runtime_hostname() (
  for pair in ${NIXDEPLOY_FOREIGN_HOSTNAMES:-}; do
    case "$pair" in
      "$1="?*) printf '%s\n' "${pair#*=}"; return 0 ;;
    esac
  done
  echo "nixdeploy: no runtime hostname registered for foreign target '$1'" >&2
  return 1
)

# A publication key that is being retired but must still be published next to the new one, so a
# receiver that has not yet picked up its declared key keeps finding its entry (rename in flight).
# Prints nothing when no rename is in flight. Setting, same form as above:
#   NIXDEPLOY_FOREIGN_LEGACY_HOSTNAMES="<selector>=<old publication key> ..."   (usually empty)
# Remove the entry once the receiver reports under the new key.
nixdeploy_foreign_legacy_hostname() (
  for pair in ${NIXDEPLOY_FOREIGN_LEGACY_HOSTNAMES:-}; do
    case "$pair" in
      "$1="?*) printf '%s\n' "${pair#*=}"; return 0 ;;
    esac
  done
  :
)

nixdeploy_target_hosts() (
  jq -r 'keys[]' "$1"
)

nixdeploy_target_planes() (
  jq -r '[.[] | .planes | keys[]] | unique[]' "$1"
)

# A target deny-list is just as partial as a host or plane allow-list. Without
# selectors on the queue descriptor the publisher interprets the candidate as
# a full replacement, which would delete held targets instead of preserving
# their previously signed leaves from stable.
nixdeploy_publication_is_partial() {
  [ -n "${NIXDEPLOY_HOSTS:-}" ] \
    || [ -n "${NIXDEPLOY_PLANES:-}" ] \
    || [ -n "${NIXDEPLOY_EXCLUDE_TARGETS:-}" ]
}

# Read only the deployment-set ID used for optimistic concurrency. Authenticity
# is enforced at the signing boundary; an untrusted/stale hint can only produce
# `superseded`, never move stable.
nixdeploy_read_expected_base() (
  url="$1"
  temporary="${TMPDIR:-/tmp}/nixdeploy-stable.$$.json"
  trap 'rm -f -- "$temporary"' EXIT HUP INT TERM
  status=$(curl -sS -o "$temporary" -w '%{http_code}' "$url") || return 1
  case "$status" in
    404) printf '%s\n' none ;;
    200)
      jq -er '
        .payload
        | @base64d
        | fromjson
        | .deploymentSetId
        | select(test("^sha256:[0-9a-f]{64}$"))
      ' "$temporary"
      ;;
    *)
      echo "nixdeploy: stable channel returned HTTP $status from $url" >&2
      return 1
      ;;
  esac
)

# Write one immutable schema-v2 queue request and print its content-derived ID.
# The request ID hashes every field except itself; the publisher recomputes it.
nixdeploy_write_descriptor() (
  output="$1"
  targets="$2"
  expected_base="$3"
  built_at="$4"
  hosts="$5"
  planes="$6"
  store_root="${NIXDEPLOY_STORE_ROOT:-/nix/store}"
  case "$targets" in "$store_root"/*) ;; *) return 1 ;; esac
  case "$expected_base" in
    none) expected_json=null ;;
    sha256:[0-9a-f][0-9a-f]*)
      [ "${#expected_base}" -eq 71 ] || return 1
      expected_json=$(jq -cn --arg value "$expected_base" '$value') || return 1
      ;;
    *) return 1 ;;
  esac
  case "$built_at" in ????-??-??T??:??:??Z) ;; *) return 1 ;; esac
  hosts_json=$(nixdeploy_selector_json "$hosts") || return 1
  planes_json=$(nixdeploy_selector_json "$planes") || return 1
  body=$(jq -cSn \
    --arg targets "$targets" \
    --argjson expected_base "$expected_json" \
    --arg built_at "$built_at" \
    --argjson hosts "$hosts_json" \
    --argjson planes "$planes_json" \
    '{schemaVersion: 2, targetsFile: $targets, expectedBase: $expected_base,
      builtAt: $built_at, hosts: $hosts, planes: $planes}') || return 1
  request_id="request-$(printf '%s' "$body" | sha256sum | awk '{print $1}')" || return 1
  printf '%s\n' "$body" | jq -S --arg request_id "$request_id" '. + {requestId: $request_id}' > "$output" || return 1
  chmod 0444 "$output"
  printf '%s\n' "$request_id"
)
