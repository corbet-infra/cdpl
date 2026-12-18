#!/usr/bin/env python3
"""Serialize content-addressed nixdeploy promotion requests.

The worker builds and evaluates nothing. It verifies the immutable request,
invokes the configured current release runtime, and removes queue roots only
after nixdeploy has written a durable terminal result. Recovery verifies the
signed promotion journal; it never replays historical queue entries.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path
from typing import Any


QUEUE_DIR = Path(os.environ.get("NIXDEPLOY_PUBLISH_QUEUE", "/var/spool/nixdeploy-publisher"))
STATE_DIR = Path(os.environ.get("NIXDEPLOY_PUBLISH_STATE", "/var/lib/nixdeploy-publisher"))
SIGNING_KEY = Path(
    os.environ.get(
        "NIXDEPLOY_MANIFEST_SIGNING_KEY",
        "/run/secrets/nixdeploy-publisher/manifest.key",
    )
)
STORE_ROOT = Path(os.environ.get("NIXDEPLOY_STORE_ROOT", "/nix/store"))
RUNTIME = Path(os.environ.get("NIXDEPLOY_RUNTIME", "/run/current-system/sw/bin/nixdeploy"))
RUNTIME_INTERPRETER = os.environ.get("NIXDEPLOY_RUNTIME_INTERPRETER")
ORIGIN_DIR = STATE_DIR / "origin"
RESULTS_DIR = STATE_DIR / "results"
# After the first pass, keep watching the queue this long and publish a new request within
# WATCH_INTERVAL seconds of its arrival instead of at the next scheduled run (the CronJob starts one
# run per minute; 0 = one pass, as before). Each pass is the same transaction as the first.
# Pointer mode (`nixdeploy promote --pointer`): the stable channel carries a rising generation and the
# predecessor. Off unless asked for; receivers must understand pointers before it is turned on.
POINTER = os.environ.get("NIXDEPLOY_PUBLISH_POINTER", "") not in ("", "0")
# A declared recovery: set after restoring the origin from a backup (see `promote --origin-epoch`).
ORIGIN_EPOCH = os.environ.get("NIXDEPLOY_PUBLISH_ORIGIN_EPOCH", "")
WATCH_SECONDS = float(os.environ.get("NIXDEPLOY_PUBLISH_WATCH_SECONDS", "0"))
WATCH_INTERVAL = float(os.environ.get("NIXDEPLOY_PUBLISH_WATCH_INTERVAL", "2"))
MAX_DESCRIPTOR_BYTES = 1024 * 1024
REQUEST_ID = re.compile(r"^request-[0-9a-f]{64}$")
DEPLOYMENT_SET_ID = re.compile(r"^sha256:[0-9a-f]{64}$")
TOKEN = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._@-]{0,127}$")
PLANES = {"nixos", "system-manager", "home-manager", "nix-darwin"}
TERMINAL = {"promoted", "unchanged", "superseded", "rejected"}
DESCRIPTOR_KEYS = {
    "schemaVersion",
    "requestId",
    "targetsFile",
    "expectedBase",
    "builtAt",
    "hosts",
    "planes",
}


class PublisherError(RuntimeError):
    pass


def fail(message: str) -> None:
    raise PublisherError(message)


def object_without_duplicates(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            fail(f"duplicate JSON key {key!r}")
        result[key] = value
    return result


def load_json_bytes(data: bytes, source: Path) -> dict[str, Any]:
    try:
        decoded = json.loads(data, object_pairs_hook=object_without_duplicates)
    except (UnicodeDecodeError, json.JSONDecodeError, PublisherError) as exc:
        fail(f"cannot parse {source}: {exc}")
    if not isinstance(decoded, dict):
        fail(f"{source} must contain one JSON object")
    return decoded


def read_immutable_descriptor(path: Path) -> dict[str, Any]:
    flags = os.O_RDONLY | getattr(os, "O_CLOEXEC", 0) | getattr(os, "O_NOFOLLOW", 0)
    try:
        descriptor_fd = os.open(path, flags)
    except OSError as exc:
        fail(f"cannot open queue descriptor {path}: {exc}")
    try:
        before = os.fstat(descriptor_fd)
        if not stat.S_ISREG(before.st_mode):
            fail(f"queue descriptor {path} is not a regular file")
        if before.st_mode & 0o222:
            fail(f"queue descriptor {path} must have mode 0444")
        if before.st_size > MAX_DESCRIPTOR_BYTES:
            fail(f"queue descriptor {path} exceeds {MAX_DESCRIPTOR_BYTES} bytes")
        data = os.read(descriptor_fd, MAX_DESCRIPTOR_BYTES + 1)
        after = os.fstat(descriptor_fd)
    finally:
        os.close(descriptor_fd)
    identity_before = (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns)
    identity_after = (after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns)
    if identity_before != identity_after or len(data) != before.st_size:
        fail(f"queue descriptor {path} changed while it was being read")
    return load_json_bytes(data, path)


def require_string(value: Any, field: str) -> str:
    if not isinstance(value, str) or not value or "\x00" in value or "\n" in value:
        fail(f"{field} must be a non-empty, single-line string")
    return value


def require_token(value: Any, field: str) -> str:
    value = require_string(value, field)
    if not TOKEN.fullmatch(value):
        fail(f"{field} contains unsupported characters: {value!r}")
    return value


def require_selector_list(value: Any, field: str) -> list[str]:
    if not isinstance(value, list):
        fail(f"{field} must be an array")
    selected = [require_token(item, f"{field} entry") for item in value]
    if selected != sorted(set(selected)):
        fail(f"{field} must be unique and sorted")
    return selected


def require_store_file(value: Any, field: str) -> Path:
    raw = require_string(value, field)
    path = Path(raw)
    try:
        resolved_root = STORE_ROOT.resolve(strict=True)
        resolved = path.resolve(strict=True)
        resolved.relative_to(resolved_root)
    except (OSError, ValueError) as exc:
        fail(f"{field} must resolve beneath {STORE_ROOT}: {raw!r} ({exc})")
    if not resolved.is_file():
        fail(f"{field} is not a regular file: {raw}")
    return path


def canonical_request(value: dict[str, Any]) -> bytes:
    body = {key: item for key, item in value.items() if key != "requestId"}
    return json.dumps(body, sort_keys=True, separators=(",", ":")).encode()


def validate_descriptor(path: Path, value: dict[str, Any]) -> dict[str, Any]:
    keys = set(value)
    if keys != DESCRIPTOR_KEYS:
        fail(
            f"{path} has wrong fields; "
            f"missing={sorted(DESCRIPTOR_KEYS - keys)}, unknown={sorted(keys - DESCRIPTOR_KEYS)}"
        )
    if type(value["schemaVersion"]) is not int or value["schemaVersion"] != 2:
        fail(f"{path} has unsupported schemaVersion {value['schemaVersion']!r}")
    request_id = require_string(value["requestId"], "requestId")
    if not REQUEST_ID.fullmatch(request_id):
        fail(f"requestId is not a content-addressed request: {request_id!r}")
    if path.stem != request_id:
        fail(f"{path} filename must equal requestId {request_id!r}")
    expected_request_id = "request-" + hashlib.sha256(canonical_request(value)).hexdigest()
    if request_id != expected_request_id:
        fail(f"{path} requestId does not match its canonical request bytes")

    targets = require_store_file(value["targetsFile"], "targetsFile")
    expected_base = value["expectedBase"]
    if expected_base is not None:
        expected_base = require_string(expected_base, "expectedBase")
        if not DEPLOYMENT_SET_ID.fullmatch(expected_base):
            fail("expectedBase must be null or a sha256 deployment-set ID")
    built_at = require_string(value["builtAt"], "builtAt")
    try:
        datetime.strptime(built_at, "%Y-%m-%dT%H:%M:%SZ")
    except ValueError:
        fail("builtAt must be UTC in YYYY-MM-DDTHH:MM:SSZ form")
    hosts = require_selector_list(value["hosts"], "hosts")
    planes = require_selector_list(value["planes"], "planes")
    unknown_planes = sorted(set(planes) - PLANES)
    if unknown_planes:
        fail(f"planes contains unsupported values: {unknown_planes}")
    return {
        "request_id": request_id,
        "targets": targets,
        "expected_base": expected_base,
        "built_at": built_at,
        "hosts": hosts,
        "planes": planes,
        "path": path,
    }


def runtime_argv(*args: str) -> list[str]:
    argv = [str(RUNTIME), *args]
    if RUNTIME_INTERPRETER:
        argv.insert(0, RUNTIME_INTERPRETER)
    return argv


def run_runtime(*args: str) -> None:
    completed = subprocess.run(runtime_argv(*args), check=False)
    if completed.returncode != 0:
        fail(f"nixdeploy {' '.join(args[:1])} failed with exit {completed.returncode}")


def load_terminal_result(descriptor: dict[str, Any], result_path: Path) -> dict[str, Any]:
    try:
        result = load_json_bytes(result_path.read_bytes(), result_path)
    except FileNotFoundError:
        fail(f"nixdeploy returned success without terminal result {result_path}")
    outcome = result.get("outcome")
    status = outcome.get("status") if isinstance(outcome, dict) else None
    if (
        result.get("version") != 1
        or result.get("requestId") != descriptor["request_id"]
        or status not in TERMINAL
    ):
        fail(f"terminal result {result_path} does not match request {descriptor['request_id']}")
    return result


def fsync_directory(path: Path) -> None:
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def release_request(descriptor: dict[str, Any]) -> str:
    result_path = RESULTS_DIR / f"{descriptor['request_id']}.json"
    if result_path.exists():
        result = load_terminal_result(descriptor, result_path)
    else:
        argv = [
            "promote",
            "--targets",
            str(descriptor["targets"]),
            "--origin",
            str(ORIGIN_DIR),
            "--expected-base",
            descriptor["expected_base"] or "none",
            "--signing-key-file",
            str(SIGNING_KEY),
            "--published-at",
            descriptor["built_at"],
            "--request-id",
            descriptor["request_id"],
            "--result",
            str(result_path),
        ]
        for host in descriptor["hosts"]:
            argv.extend(["--host", host])
        for plane in descriptor["planes"]:
            argv.extend(["--plane", plane])
        if POINTER:
            argv.append("--pointer")
            if ORIGIN_EPOCH:
                argv.extend(["--origin-epoch", ORIGIN_EPOCH])
        run_runtime(*argv)
        result = load_terminal_result(descriptor, result_path)

    status = result["outcome"]["status"]
    root = QUEUE_DIR / "gcroots" / f"{descriptor['request_id']}-targets"
    descriptor["path"].unlink(missing_ok=True)
    root.unlink(missing_ok=True)
    fsync_directory(QUEUE_DIR)
    fsync_directory(root.parent)
    return status


def main() -> int:
    for path, label in ((QUEUE_DIR, "queue"), (STATE_DIR, "state"), (STORE_ROOT, "store")):
        if not path.is_dir():
            fail(f"declared {label} directory is unavailable: {path}")
    if not SIGNING_KEY.is_file():
        fail(f"manifest signing key is unavailable: {SIGNING_KEY}")
    if not RUNTIME.is_file() or not os.access(RUNTIME, os.X_OK):
        fail(f"configured nixdeploy runtime is unavailable: {RUNTIME}")
    (QUEUE_DIR / "gcroots").mkdir(mode=0o750, exist_ok=True)
    ORIGIN_DIR.mkdir(mode=0o755, exist_ok=True)
    RESULTS_DIR.mkdir(mode=0o700, exist_ok=True)

    run_runtime(
        "recover",
        "--origin",
        str(ORIGIN_DIR),
        "--signing-key-file",
        str(SIGNING_KEY),
    )

    drain()
    deadline = time.monotonic() + WATCH_SECONDS
    while time.monotonic() + WATCH_INTERVAL < deadline:
        time.sleep(WATCH_INTERVAL)
        if any(QUEUE_DIR.glob("request-*.json")):
            drain()
    return 0


def drain() -> None:
    descriptors = [
        validate_descriptor(path, read_immutable_descriptor(path))
        for path in sorted(QUEUE_DIR.glob("request-*.json"))
    ]
    # If several builds captured the same base, the newest candidate gets the
    # only possible CAS win and the others become terminal `superseded` work.
    descriptors.sort(key=lambda item: (item["built_at"], item["request_id"]), reverse=True)
    outcomes = {status: 0 for status in TERMINAL}
    for descriptor in descriptors:
        status = release_request(descriptor)
        outcomes[status] += 1
        print(f"nixdeploy publisher: id={descriptor['request_id']} outcome={status}", flush=True)

    rendered = " ".join(f"{key}={outcomes[key]}" for key in sorted(outcomes))
    print(f"nixdeploy publisher: queued={len(descriptors)} {rendered}", flush=True)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except PublisherError as exc:
        print(f"nixdeploy publisher: {exc}", file=sys.stderr)
        raise SystemExit(1)
