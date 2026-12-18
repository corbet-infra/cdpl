# cdpl

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

Delivery of prebuilt system closures: signed release pointers, receivers and activation. The deployment system's own code,
released as files; the Nix modules that run it on a machine live in the deployer repository `nixdeploy`, which fetches a
release of this repository by version and checksum and compiles nothing.

| Path | What it is |
|---|---|
| `src/`, `tests/`, `Cargo.toml` | `nixdeploy`, publisher and receiver in one binary: `publish` signs a manifest naming what each machine should run; `receive` sizes that change against the machine's OWN store from narinfo metadata and activates, refuses, or routes the refusal to a reimage, reporting a typed outcome; `promote`, `rollout`, `notify`, `watch`, `recover`, `verify-release` around them (`nixdeploy --help`) |
| `lib/schema.json` | the manifest schema, compiled into the binary |
| [`publisher/`](publisher/README.md) | the publisher's queue worker (Python) and the build side's descriptor helpers (sh + jq) |
| [`fleet-wait/`](fleet-wait/README.md) | a read-only wait-for-fact tool for the people and agents who land changes (landed, converged, published, CI gates) |

```
cargo test --locked
sh publisher/nixdeploy-publisher.test.sh
sh publisher/nixdeploy-publication.test.sh
bash fleet-wait/fleet-wait.test.sh
```

Build: `cargo build --release --locked`. Run: `nixdeploy --help` lists the subcommands; `publisher/` and `fleet-wait/` are run as they are (their settings are listed in their own READMEs).

The crate's tests start no external tool: the store, the substituter and the clock are fakes. The publisher tests need
`python3` and `jq`, the wait tool's test `git`.

## Releases

A release is cut by dispatching the release workflow (`.forgejo/workflows/release.yml`) on `main`. It carries, with a `SHA256SUMS` file, on the forge's release page:

| Asset | What |
|---|---|
| `nixdeploy-v<version>-x86_64-unknown-linux-musl` | the binary, static (musl), no libraries at run time; `nixdeploy --version` names the release |
| `nixdeploy-publisher-v<version>.py` | the publisher's queue worker |
| `nixdeploy-publication-v<version>.sh` | the descriptor helpers |
| `fleet-wait-v<version>` | the wait tool |

The receiver starts `nix`, `nix-store` and the activation commands of the machine by name or by configured path. A release
is built from the tagged commit by `.ci/release-build.sh`, only when one is dispatched. A deployment consumes a release by pinning its version and the checksum from `SHA256SUMS`; the deployer repository `nixdeploy` fetches the files and verifies them. The changes of each release are in [CHANGELOG.md](CHANGELOG.md).

## Transitions

A state-changing activation is a journaled transition, not one instant. Before it changes anything the receiver writes
`transition-<plane>.json` in its state directory: the target, the predecessor, the deployment set, the phase
(`intent`, `switching`, `switched`, `verifying`, then `completed`, `rolledBack` or `blocked`), the mounts the target expects and the
services that must return. At the start of every run an unfinished journal is finished FORWARD before any publication is read:
`intent` (nothing started) is closed, a later phase has its target activated again (which also completes a switch that was cut
short) and judged by its own gate.

`activation.supervisor` is a command that runs the switch under a unit of its own and waits (for example
`systemctl start --wait <unit>` of a unit whose `ExecStart` is `nixdeploy switch -config <config>`). The receiver then reads the
result from the journal; stopping the receiver stops only the waiting. `activation.pending` is a probe (exit 0 = an interrupted
switch left work behind) that makes the receiver complete such a switch before it accepts any target. Without either option the
receiver spawns `activate` itself, as before, and still journals.

### The gate judges the activation, not the machine

A target's shipped receiver config may carry a `contract` next to `healthGate`. After the gate commands pass, the receiver
checks it: `mounts` must be mounted (`/proc/self/mountinfo`), every unit in `services` (state `active` or `inactive`),
`mustReturn` (stopped on the way, must be back) and `baseline` (indispensable whatever changed) is asked its state through
`stateCommand`, every `readiness` command must exit zero, and the generation about to run must still be able to read a
signed publication from its own sources (a machine that cannot receive its next target cannot be repaired). A failed
required fact fails the gate; a probe that cannot run makes it unavailable (no rollback, as for a broken `healthGate`
command). A unit that is failed after the switch and was not failed before it (`failedCommand`, snapshotted when the transition is decided) is a failure of THAT switch and fails the gate, unless the contract names it or lists it as `informational` or `deferred`. Everything else is only reported, in the log, in `contract-<plane>.json` and in the metric `nixdeploy_contract_notes`: failures that were already there, and `deferred` units, which depend on something the activation restarts and are started with
`startCommand` only once the rest holds, each reporting its own result. With `activation.selectedExitCodes` (NixOS: `[4]`),
a switch that selected the target but reported failed jobs goes on to the contract instead of being rolled back, for targets
that declare one; without a contract nothing changes.

### The floor: the old closure does not come back

Not going back automatically is not enough: a later publication can name the old closure again (a revert under pressure), and
the boot menu can fall back to it. A closure that changes how persistent state is read declares `transition.stateEpoch = N`.
When its transition crosses the point of no return the receiver writes `floor-<plane>.json` (epoch N), durably, BEFORE the
switch can write anything. From then on every closure whose own epoch (0 for one that declares nothing) is below the floor is
refused with stage `floor`: as a new target, on resume, when completing a switch, and as the supersede of a blocked
transition; and an active closure below it is not called current. A target that declares `migratesFrom = N` is the only way
down (it is the procedure that reads the newer layout back); it lowers the floor to its own epoch when it crosses. To lower the
floor by hand remove the file.

The bootloader: `switch-to-configuration` installs the boot entry of the target BEFORE it stops anything, so a switch that has
begun boots the target. What the receiver cannot do is stop the boot menu or systemd-boot boot counting from falling back to an
older entry later; the floor then makes the receiver refuse to call that older closure current and keep converging forward, and
the nixdeploy module asserts that boot counting is off on a host that declares a transition. After completion, remove the
pre-change generations from the boot menu.

### The pointer, replay and the receiver's result

`promote --pointer` adds a second channel. `channels/stable.json` stays the bare release in every mode (so a receiver that
predates pointers keeps reading it); `channels/stable.pointer.json` is a signed pointer:
`{ originEpoch, generation, deploymentSetId, predecessorDeploymentSetId, release }`, the release being the immutable release
envelope itself (both signatures verify). The generation rises with every promotion and is never reused, so going back is a new
generation that names an older set. The receiver keeps the newest (epoch, generation) it accepted in `pointer-<plane>.json` and
refuses an older one (replay), another set under the same one (fork) and a publication without a pointer afterwards (downgrade).
The marker is the receiver's memory: delete the file to reset a plane on purpose.

An origin that is restored from a backup counts its generations from further back and would be refused as a replay by every
receiver. The declared recovery is the origin epoch: `promote --pointer --origin-epoch N` (N never goes down; the queue worker's
`NIXDEPLOY_PUBLISH_ORIGIN_EPOCH`) makes the origin's pointers rank by epoch first. Only the holder of the signing key can do it.

Migration, in this order: (1) release v0.2.0 and roll it out WITH the plain channel only, every receiver listing the plain
source; (2) when every host's report shows v0.2.0, turn pointer mode on (the plain channel does not change) and add the pointer
source to the receivers' `manifest.sources`; (3) retire the plain channel only when every host reads pointers. A host that was
offline for a week still reads the plain channel and upgrades.

What became of each generation is written to `result-<plane>.json` (state directory, world-readable): `applied` (the machine runs
the target, judged), `superseded` (a newer generation was applied, or the older one was refused as a replay), `blocked` (past a
point of no return, or waiting for a reimage), `failed`; `appliedGeneration` with `appliedOriginEpoch` is the one-read answer,
since a newer application satisfies every older notification. A hold writes nothing: it decides nothing. This is the receipt of
ARRIVAL; the publisher's read-back of its own origin proves only publication, and the two are kept apart. A remote publisher reads
the same fact from the activation report (`report.rs`), which carries the deployment-set id.

### Rollback is conditional

Going back is only safe while the old software can still run against the state the new one touched. A release can say where
that stops: `promote --no-return HOST/PLANE=switch|gate[:NEEDS]` writes `transition` into the signed plane entry. With `switch`
(a storage-format change: the new writers may run before the switch has ended) the predecessor is never activated once the
switch has been started; with `gate` only once the target is active and being judged. Past that point a failure leaves the
machine as it is, pins nothing and ends as `failed` with stage `blocked`, whose detail says what the transition needs; every
later run continues it forward (activate again, judge again). Without a declaration a failure is pinned and rolled back, as
before.

## The publisher as a subcommand (not done)

The queue worker stays Python until it is rewritten on its own (one unit, its tests as the contract). A Rust
`nixdeploy publish-queue` needs: strict JSON reading that refuses duplicate keys (serde_json does not by default: a
visitor or a `serde_json::Value` pass with a key set); the descriptor checks (`requestId`, `sha256:` deployment set,
token and plane allow-lists, store-path containment with no symlink escape); the canonical request encoding and its
SHA-256; the drain loop (one pass, or a watch window polled at an interval); the hand-over to `promote` as a function
call instead of a child process; the terminal-result read and the directory `fsync` before a queue root is removed. The
two shell tests drive the worker from outside and stay the contract.

## Licence

LGPL-3.0-only WITH LGPL-3.0-linking-exception; see [LICENSE.md](LICENSE.md).
