# Changelog

## Unreleased

- receiver: the gate judges a generated contract of the activation. A target's shipped receiver config may carry `contract` (`mounts`, `services` with their declared state, `mustReturn`, `baseline`, `readiness`, `deferred`, and the commands `stateCommand`, `startCommand`, `failedCommand`) beside `healthGate`: required facts fail the gate, a probe that cannot run makes it unavailable (never a rollback), units that failed outside the contract are reported in `contract-<plane>.json` and never judged, deferred units are started once the rest holds and report their own result, and the generation's continued ability to read a signed publication is checked. `activation.selectedExitCodes` lets a switch that selected the target but reported failed jobs proceed to the contract instead of being rolled back (only for targets that declare one).
- release and receiver: a plane entry may declare its transition compatibility (`transition: { noReturnFrom: "switch" | "gate", needs }`, written by `promote --no-return HOST/PLANE=switch|gate[:NEEDS]` inside the signed set). Past that point a failed switch or gate does not activate the predecessor and pins nothing: the transition is `blocked` (new outcome stage `blocked`, saying what it needs) and every run continues it forward. Without a declaration the behaviour is unchanged.
- receiver: the transition journal (`transition-<plane>.json`). Before a state-changing activation the receiver records target, predecessor, phase, expected mounts and the services that must return; an unfinished journal is resumed forward at the start of the next run, before any other target is accepted. `activation.supervisor` runs the switch under a unit of its own (the new `nixdeploy switch` subcommand is its body), so stopping the receiver never abandons a switch; `activation.pending` lets the receiver complete a switch that was cut short. One receiver run at a time per plane (an advisory lock). New outcome stage `transition`.
- receiver: `manifest.sources`, a list of manifest sources tried in order (http(s) URL, `file://` URL or absolute path); the first source whose bytes fetch and verify decides. `manifest.url` stays as the single-source spelling.

## 0.1.0

- `nixdeploy`: publisher and receiver in one static binary.
- `publisher/`: the queue worker and the descriptor helpers.
- `fleet-wait/`: the read-only wait-for-fact tool, every fleet fact a setting.
