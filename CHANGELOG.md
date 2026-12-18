# Changelog

## Unreleased

- release and receiver: a plane entry may declare its transition compatibility (`transition: { noReturnFrom: "switch" | "gate", needs }`, written by `promote --no-return HOST/PLANE=switch|gate[:NEEDS]` inside the signed set). Past that point a failed switch or gate does not activate the predecessor and pins nothing: the transition is `blocked` (new outcome stage `blocked`, saying what it needs) and every run continues it forward. Without a declaration the behaviour is unchanged.
- receiver: the transition journal (`transition-<plane>.json`). Before a state-changing activation the receiver records target, predecessor, phase, expected mounts and the services that must return; an unfinished journal is resumed forward at the start of the next run, before any other target is accepted. `activation.supervisor` runs the switch under a unit of its own (the new `nixdeploy switch` subcommand is its body), so stopping the receiver never abandons a switch; `activation.pending` lets the receiver complete a switch that was cut short. One receiver run at a time per plane (an advisory lock). New outcome stage `transition`.
- receiver: `manifest.sources`, a list of manifest sources tried in order (http(s) URL, `file://` URL or absolute path); the first source whose bytes fetch and verify decides. `manifest.url` stays as the single-source spelling.

## 0.1.0

- `nixdeploy`: publisher and receiver in one static binary.
- `publisher/`: the queue worker and the descriptor helpers.
- `fleet-wait/`: the read-only wait-for-fact tool, every fleet fact a setting.
