//! What a target says must be true of the machine once its activation is over.
//!
//! The contract rides in the target's own shipped receiver config (`receive::shipped_config_path`)
//! next to `healthGate`, so it is generated from the same declarations that built the closure
//! and is judged by the generation that is being judged, never by the one that happened to start
//! the process.
//!
//! # Why a contract and not "no unit may be failed"
//!
//! A gate that asks "is anything on this machine failed?" confuses the health of the machine
//! with the correctness of THIS activation. An unrelated unit that was already failing, or one
//! that fails because the cluster it reports to is being restarted by the very activation under
//! test, then rolls back a perfectly good switch, and the rollback itself can do more damage than
//! the failure it answers. The contract names what THIS activation must have produced:
//!
//! * mounts that must be mounted;
//! * every service the target declares, in the state it declares (`active`, or deliberately
//!   `inactive`), including the ones the switch stops and that must return (`mustReturn`);
//! * a small permanent `baseline` of indispensable units, whether or not the change touched them;
//! * readiness commands for what changed;
//! * the machine's continued ability to read a signed publication (the receiver judges that
//!   itself: a machine that cannot receive its next target cannot be repaired).
//!
//! Everything else is REPORTED, never fatal: units that failed outside the contract are listed in
//! the verdict's notes, and `deferred` units (those that depend on something the activation
//! restarts) are started only once the rest holds, each reporting its own result.
//!
//! A probe that cannot run is not an unhealthy machine (`outcome::Stage::HealthCheckUnavailable`):
//! it lands in `unavailable`, not `fatal`.

use std::fs;

use serde::{Deserialize, Serialize};

use crate::activate;

/// The state a service is declared to be in once the activation is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExpectedState {
    #[default]
    Active,
    /// Deliberately stopped by the target: running is the deviation.
    Inactive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceExpectation {
    pub unit: String,
    #[serde(default)]
    pub state: ExpectedState,
}

/// The facts a target declares about its own activation. Absent from a closure's config means
/// the closure declares no contract and only its `healthGate` commands judge it, as before.
///
/// Unknown fields are tolerated for the reason `ReceiverConfig` tolerates them: the file may be
/// rendered by a module newer than this binary, and ignoring one field loses one check, while
/// refusing the file loses the machine's path to its repair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contract {
    /// Mount points that must be mounted once the activation is over.
    #[serde(default)]
    pub mounts: Vec<String>,
    /// Services that may be stopped on the way and must be running again at the end.
    #[serde(default)]
    pub must_return: Vec<String>,
    /// Services in the state the target declares.
    #[serde(default)]
    pub services: Vec<ServiceExpectation>,
    /// Indispensable units that must be active whatever the change touched.
    #[serde(default)]
    pub baseline: Vec<String>,
    /// Units whose failure during the activation is expected and only reported: a unit that is
    /// known to fail while the switch runs, or one the operator decided not to judge. Anything
    /// ELSE that the switch itself failed is fatal (see `judge`).
    #[serde(default)]
    pub informational: Vec<String>,
    /// Commands (an absolute path and fixed arguments, no shell) that must exit zero: readiness
    /// of what the activation changed.
    #[serde(default)]
    pub readiness: Vec<String>,
    /// Units that depend on something the activation restarts. They are started once the rest of
    /// the contract holds; their own result is reported and never fatal.
    #[serde(default)]
    pub deferred: Vec<String>,
    /// Prints the state of the unit given as its last argument (`active`, `inactive`, ...). The
    /// exit status is not judged. Required for `mustReturn`, `services` and `baseline`.
    #[serde(default)]
    pub state_command: Option<String>,
    /// Starts the unit given as its last argument. Required for `deferred`.
    #[serde(default)]
    pub start_command: Option<String>,
    /// Prints the machine's failed units, one per line, unit name first. Optional: when set, the
    /// ones outside the contract are reported.
    #[serde(default)]
    pub failed_command: Option<String>,
    /// How long, at most, a unit that is still `activating` (a slow start, an auto-restart
    /// waiting out its delay) is given to become active before it is judged. One bound for the
    /// whole judgement, not per unit. 0 judges at once. A good change must not be rolled back
    /// because a unit needs fifteen more seconds.
    #[serde(default = "default_settle_seconds")]
    pub settle_seconds: u64,
    /// After a unit that must run is active, how long it must STAY active, without restarting,
    /// before the contract passes it: a crash-looping unit is `active` for a moment between its
    /// restarts, and a single glance (or the first `active` of a settle wait) would pass it.
    /// Needs the state command to print `systemctl show` form (`ActiveState=`, `SubState=`,
    /// `NRestarts=`) to see restarts; with a bare state word only the state is watched. 0 (the
    /// default of a config that does not say) judges at the first sample.
    #[serde(default)]
    pub stable_seconds: u64,
    /// Where the mounts are read from. Defaults to `/proc/self/mountinfo`; a test points it at a
    /// file.
    #[serde(default)]
    pub mounts_file: Option<String>,
}

/// What judging a contract found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verdict {
    /// Set when the judgement ran out of its deadline: where it was. The gate then fails
    /// ("timed out"): a probe that cannot answer is not a pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<String>,
    /// Required facts that do not hold. Any entry fails the gate.
    pub fatal: Vec<String>,
    /// Probes that could not run. Not a verdict on the machine; the gate is `unavailable`.
    pub unavailable: Vec<String>,
    /// Everything reported that does not fail the gate.
    pub notes: Vec<String>,
}

impl Verdict {
    pub fn is_clean(&self) -> bool {
        self.fatal.is_empty() && self.unavailable.is_empty() && self.timed_out.is_none()
    }
}

fn default_settle_seconds() -> u64 {
    60
}

/// How often an `activating` unit is asked again while it settles.
const SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// At most this long is spent waiting for one deferred unit's start to return: such a unit
/// depends on something the activation restarts and may legitimately take a while, and it
/// reports its own result; the gate does not wait for it.
const DEFERRED_START_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

const MOUNTINFO: &str = "/proc/self/mountinfo";

/// The names of the machine's failed units according to the contract's `failedCommand`: `None`
/// when the contract has no such command or it could not be asked, `Some(empty)` when nothing is
/// failed. Taken BEFORE a switch, it is what tells a unit the switch broke from one that was
/// already failing.
pub fn failed_units(contract: &Contract) -> Option<Vec<String>> {
    let command = contract.failed_command.as_deref()?;
    let bound = std::time::Instant::now() + std::time::Duration::from_secs(60);
    match activate::capture_with_arguments_until(command, &[], Some(bound)) {
        Ok(listing) => Some(unit_names(&listing)),
        Err(e) if e.contains("printed nothing") => Some(Vec::new()),
        Err(_) => None,
    }
}

fn unit_names(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// What is known of the failed units from before the activation.
#[derive(Debug, Clone, Copy)]
pub enum FailedBefore<'a> {
    /// No activation to compare against (a target that was already active): the failed units are
    /// only reported.
    NotApplicable,
    /// The failed units as they were when the transition was decided.
    Snapshot(&'a [String]),
    /// An activation happened and the snapshot could not be taken: a unit the switch broke cannot
    /// be told from one that was already failing, so no verdict on them is possible.
    Missing,
}

/// Judges `contract` against this machine. `repair` is the receiver's own answer to "can this
/// machine still read a signed publication?" (`None`: not asked, `Some(Err(why))`: it cannot).
/// `failed_before` is `failed_units` as taken before the activation (`None`: no snapshot, as for a
/// target that was already active): with it, a unit that is failed now and was not before is a
/// failure of THIS switch and is fatal unless the contract names it (then its own state is
/// judged) or declares it `deferred` or `informational`. Failures that were already there are
/// only reported.
pub fn judge(
    contract: &Contract,
    repair: Option<Result<(), String>>,
    failed_before: FailedBefore<'_>,
    deadline: std::time::Instant,
) -> Verdict {
    let mut verdict = Verdict::default();

    if !contract.mounts.is_empty() {
        let path = contract.mounts_file.as_deref().unwrap_or(MOUNTINFO);
        match fs::read_to_string(path) {
            Ok(text) => {
                let mounted = mount_points(&text);
                for mount in &contract.mounts {
                    if !mounted.iter().any(|m| m == mount) {
                        verdict.fatal.push(format!("{} is not mounted", mount));
                    }
                }
            }
            Err(e) => verdict
                .unavailable
                .push(format!("reading the mounts from {}: {}", path, e)),
        }
    }

    // Every unit the contract names, with the state it must be in. A unit named twice keeps its
    // strictest reading: `mustReturn` and `baseline` mean `active`.
    let mut expected: Vec<(String, ExpectedState)> = Vec::new();
    let mut expect = |unit: &str, state: ExpectedState| {
        if !expected.iter().any(|(u, _)| u == unit) {
            expected.push((unit.to_string(), state));
        }
    };
    for unit in contract.must_return.iter().chain(&contract.baseline) {
        expect(unit, ExpectedState::Active);
    }
    for service in &contract.services {
        expect(&service.unit, service.state);
    }
    if !expected.is_empty() {
        match contract.state_command.as_deref() {
            None => verdict.unavailable.push(
                "the contract names units but declares no stateCommand to ask their state"
                    .to_string(),
            ),
            Some(command) => judge_units(contract, command, &expected, deadline, &mut verdict),
        }
    }

    for command in &contract.readiness {
        if verdict.timed_out.is_some() {
            break;
        }
        match activate::probe_until(command, Some(deadline)) {
            Ok(true) => {}
            Ok(false) => verdict
                .fatal
                .push(format!("readiness command {:?} did not succeed", command)),
            Err(e) if e.starts_with(activate::TIMED_OUT) => {
                verdict.timed_out = Some(format!("running the readiness command {:?}", command))
            }
            Err(e) => verdict
                .unavailable
                .push(format!("readiness command {:?}: {}", command, e)),
        }
    }

    if let Some(Err(why)) = repair {
        verdict.fatal.push(format!(
            "this machine can no longer read a signed publication, so it could not receive a repair: {}",
            why
        ));
    }

    if let (Some(command), None) = (contract.failed_command.as_deref(), &verdict.timed_out) {
        // An empty listing is the healthy answer for a failed-units query: not an error.
        let after = match activate::capture_with_arguments_until(command, &[], Some(deadline)) {
            Ok(listing) => Ok(unit_names(&listing)),
            Err(e) if e.contains("printed nothing") => Ok(Vec::new()),
            Err(e) if e.starts_with(activate::TIMED_OUT) => {
                verdict.timed_out = Some("listing the failed units".to_string());
                Err(e)
            }
            Err(e) => Err(e),
        };
        if matches!(failed_before, FailedBefore::Missing) {
            verdict.unavailable.push(
                "the failed units could not be listed before the activation: a unit the switch \
                 broke cannot be told from one that was already failing"
                    .to_string(),
            );
        }
        match after {
            Err(e) if matches!(failed_before, FailedBefore::Snapshot(_)) => {
                verdict.unavailable.push(format!(
                    "the failed units could not be listed after the activation: {}",
                    e
                ))
            }
            Err(e) => verdict
                .notes
                .push(format!("the failed units could not be listed: {}", e)),
            Ok(after) => {
                let named: Vec<&String> = contract
                    .must_return
                    .iter()
                    .chain(&contract.baseline)
                    .chain(contract.services.iter().map(|s| &s.unit))
                    .collect();
                let excused = |unit: &str| {
                    contract.deferred.iter().any(|u| u == unit)
                        || contract.informational.iter().any(|u| u == unit)
                };
                let mut old_failures = Vec::new();
                for unit in &after {
                    if named.iter().any(|n| n.as_str() == unit) {
                        continue; // judged by its own state above
                    }
                    let (judging, before) = match failed_before {
                        FailedBefore::Snapshot(b) => (true, b.contains(unit)),
                        _ => (false, false),
                    };
                    if judging && !before && !excused(unit) {
                        verdict.fatal.push(format!(
                            "{} failed during the activation and the contract does not name it \
                             (declare it deferred or informational if that is expected)",
                            unit
                        ));
                    } else {
                        old_failures.push(unit.as_str());
                    }
                }
                if !old_failures.is_empty() {
                    verdict.notes.push(format!(
                        "failed units outside the contract (reported, not judged): {}",
                        old_failures.join(", ")
                    ));
                }
            }
        }
    }

    // Deferred units come last and only on a clean verdict: they start when what they depend on
    // is ready, and what they report is their own.
    if verdict.is_clean() {
        for unit in &contract.deferred {
            if std::time::Instant::now() >= deadline {
                verdict.notes.push(format!(
                    "{} was not started: the gate deadline passed",
                    unit
                ));
                continue;
            }
            match contract.start_command.as_deref() {
                None => verdict.notes.push(format!(
                    "{} is deferred but the contract declares no startCommand",
                    unit
                )),
                Some(command) => match activate::run_with_arguments_until(
                    command,
                    &[unit],
                    Some(deadline.min(std::time::Instant::now() + DEFERRED_START_BOUND)),
                ) {
                    Ok(raw) if raw.succeeded() => verdict
                        .notes
                        .push(format!("{} started once the rest was ready", unit)),
                    Ok(activate::RawCommandResult::CouldNotRun(why))
                        if why == activate::TIMED_OUT =>
                    {
                        verdict.notes.push(format!(
                            "{} did not answer its start in time and was left to start on its own",
                            unit
                        ))
                    }
                    Ok(raw) => verdict.notes.push(format!(
                        "{} was started once the rest was ready and reports its own failure: {}",
                        unit, raw
                    )),
                    Err(e) => verdict
                        .notes
                        .push(format!("{} could not be started: {}", unit, e)),
                },
            }
        }
    }

    verdict
}

/// What a state command printed about one unit. `systemctl show --property
/// ActiveState,SubState,NRestarts` prints `Key=Value` lines; a bare word is only the ActiveState.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnitState {
    active: String,
    sub: Option<String>,
    restarts: Option<u64>,
}

impl UnitState {
    fn parse(text: &str) -> UnitState {
        if !text.contains('=') {
            return UnitState {
                active: text.trim().to_string(),
                sub: None,
                restarts: None,
            };
        }
        let mut state = UnitState {
            active: String::new(),
            sub: None,
            restarts: None,
        };
        for line in text.lines() {
            match line.split_once('=') {
                Some(("ActiveState", v)) => state.active = v.trim().to_string(),
                Some(("SubState", v)) => state.sub = Some(v.trim().to_string()),
                Some(("NRestarts", v)) => state.restarts = v.trim().parse().ok(),
                _ => {}
            }
        }
        state
    }

    fn running(&self) -> bool {
        // `reloading` is a running service; `activating` is not yet one.
        matches!(self.active.as_str(), "active" | "reloading")
    }

    /// `activating` with the sub-state `auto-restart` is not a start in progress: it is a service
    /// that failed and is waiting out its restart delay. Since systemd 254 the same failure
    /// reads `auto-restart-queued` while its restart job waits behind other jobs.
    fn crash_looping(&self) -> bool {
        matches!(
            self.sub.as_deref(),
            Some("auto-restart" | "auto-restart-queued")
        )
    }

    fn coming_up(&self) -> bool {
        self.active == "activating" && !self.crash_looping()
    }
}

fn ask_until(command: &str, unit: &str, deadline: std::time::Instant) -> Result<UnitState, String> {
    activate::capture_with_arguments_until(command, &[unit], Some(deadline))
        .map(|text| UnitState::parse(&text))
}

/// Judges the state of every unit the contract names: wait (bounded) for units that are still
/// coming up, then require every unit that must run to STAY running, without restarting, for the
/// stable period; a unit in `auto-restart` (or `auto-restart-queued`) or whose restart counter
/// rises is crash-looping and fails, however briefly it looked active.
fn judge_units(
    contract: &Contract,
    command: &str,
    expected: &[(String, ExpectedState)],
    deadline: std::time::Instant,
    verdict: &mut Verdict,
) {
    use std::time::{Duration, Instant};

    // Every question to the state command is bounded by the gate's deadline.
    let ask = |unit: &str| ask_until(command, unit, deadline);

    let mut states: Vec<(String, ExpectedState, Result<UnitState, String>)> = expected
        .iter()
        .map(|(unit, want)| (unit.clone(), *want, ask(unit)))
        .collect();

    // Phase 1, settle: units that are still starting get a bounded wait. One deadline for all.
    let settle_until =
        (Instant::now() + Duration::from_secs(contract.settle_seconds)).min(deadline);
    while Instant::now() < settle_until
        && states.iter().any(|(_, want, state)| {
            *want == ExpectedState::Active && matches!(state, Ok(s) if s.coming_up())
        })
    {
        std::thread::sleep(SETTLE_POLL);
        for (unit, want, state) in &mut states {
            if *want == ExpectedState::Active && matches!(state, Ok(s) if s.coming_up()) {
                *state = ask(unit);
            }
        }
    }

    // Phase 2, stable: every unit that must run and runs now must keep running, unrestarted.
    let mut unstable: Vec<(String, String)> = Vec::new();
    if contract.stable_seconds > 0 {
        let baseline: Vec<(String, Option<u64>)> = states
            .iter()
            .filter(|(_, want, state)| {
                *want == ExpectedState::Active && matches!(state, Ok(s) if s.running())
            })
            .map(|(unit, _, state)| (unit.clone(), state.as_ref().ok().and_then(|s| s.restarts)))
            .collect();
        let stable_until =
            (Instant::now() + Duration::from_secs(contract.stable_seconds)).min(deadline);
        'watch: while Instant::now() < stable_until && !baseline.is_empty() {
            std::thread::sleep(SETTLE_POLL);
            for (unit, restarts_at_first) in &baseline {
                if unstable.iter().any(|(u, _)| u == unit) {
                    continue;
                }
                match ask(unit) {
                    Ok(now) => {
                        if !now.running() || now.crash_looping() {
                            unstable.push((
                                unit.clone(),
                                format!(
                                    "it left `active` during the stable period (now {})",
                                    now.active
                                ),
                            ));
                        } else if let (Some(then), Some(now)) = (restarts_at_first, now.restarts) {
                            if now > *then {
                                unstable.push((
                                    unit.clone(),
                                    format!(
                                        "it restarted {} time(s) during the stable period",
                                        now - then
                                    ),
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        unstable.push((unit.clone(), format!("its state could not be read: {}", e)))
                    }
                }
            }
            if unstable.len() == baseline.len() {
                break 'watch;
            }
        }
    }

    for (unit, want, state) in &states {
        match state {
            Err(e) if e.starts_with(activate::TIMED_OUT) => {
                verdict
                    .timed_out
                    .get_or_insert(format!("asking the state of {}", unit));
            }
            Err(e) => verdict
                .unavailable
                .push(format!("the state of {} could not be read: {}", unit, e)),
            Ok(state) => {
                if *want == ExpectedState::Active && state.crash_looping() {
                    verdict.fatal.push(format!(
                        "{} must be active and is restarting after a failure (auto-restart): it is crash-looping",
                        unit
                    ));
                } else {
                    judge_state(verdict, unit, &state.active, *want);
                    // A start by the switch resets the restart counter, so a must-return unit
                    // that is up but has restarted since has failed after the switch started
                    // it: it crashed between the switch and this gate, or ran longer than the
                    // stable period before crashing. Not asked of other units: a baseline
                    // unit may not have been started by the switch, and its counter may
                    // predate it.
                    if *want == ExpectedState::Active && state.running() {
                        if let Some(restarts) = state.restarts.filter(|n| *n > 0) {
                            if contract.must_return.iter().any(|u| u == unit) {
                                verdict.fatal.push(format!(
                                    "{} must be active and has restarted {} time(s) since the switch started it: it is crash-looping",
                                    unit, restarts
                                ));
                            }
                        }
                    }
                }
            }
        }
        if let Some((_, why)) = unstable.iter().find(|(u, _)| u == unit) {
            verdict.fatal.push(format!(
                "{} must stay active and {}: it is crash-looping",
                unit, why
            ));
        }
    }
}

fn judge_state(verdict: &mut Verdict, unit: &str, state: &str, want: ExpectedState) {
    // `reloading` is a running service; `activating` is not yet one.
    let running = matches!(state, "active" | "reloading");
    match want {
        ExpectedState::Active if !running => verdict
            .fatal
            .push(format!("{} must be active and is {}", unit, state)),
        ExpectedState::Inactive if running => verdict
            .fatal
            .push(format!("{} must be stopped and is {}", unit, state)),
        _ => {}
    }
}

/// The mount points of a `mountinfo` listing (field 5 of each line, octal escapes decoded).
fn mount_points(mountinfo: &str) -> Vec<String> {
    mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(unescape_mount)
        .collect()
}

/// `\040` and friends: the kernel escapes space, tab, newline and backslash in mount points.
fn unescape_mount(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 4 <= bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value = u32::from(bytes[i + 1] - b'0') * 64
                + u32::from(bytes[i + 2] - b'0') * 8
                + u32::from(bytes[i + 3] - b'0');
            out.push(u8::try_from(value).unwrap_or(b'?'));
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn far() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(60)
    }

    #[test]
    fn mount_points_are_field_five_with_escapes_decoded() {
        let listing =
            "22 1 8:1 / / rw - ext4 /dev/sda1 rw\n40 22 0:30 / /data\\040disk rw - xfs d rw\n";
        assert_eq!(
            mount_points(listing),
            vec!["/".to_string(), "/data disk".to_string()]
        );
    }

    #[test]
    fn states_are_judged_against_what_the_target_declares() {
        let mut v = Verdict::default();
        judge_state(&mut v, "a.service", "active", ExpectedState::Active);
        judge_state(&mut v, "b.service", "reloading", ExpectedState::Active);
        judge_state(&mut v, "c.service", "inactive", ExpectedState::Inactive);
        assert!(v.fatal.is_empty());
        judge_state(&mut v, "d.service", "failed", ExpectedState::Active);
        judge_state(&mut v, "e.service", "activating", ExpectedState::Active);
        judge_state(&mut v, "f.service", "active", ExpectedState::Inactive);
        assert_eq!(v.fatal.len(), 3, "{:?}", v.fatal);
    }

    #[test]
    fn a_contract_that_names_units_without_a_state_command_cannot_be_judged() {
        let contract = Contract {
            baseline: vec!["sshd.service".to_string()],
            ..Contract::default()
        };
        let verdict = judge(&contract, None, FailedBefore::NotApplicable, far());
        assert!(verdict.fatal.is_empty());
        assert_eq!(verdict.unavailable.len(), 1);
    }

    #[test]
    fn an_empty_contract_is_clean() {
        assert!(judge(
            &Contract::default(),
            None,
            FailedBefore::NotApplicable,
            far()
        )
        .is_clean());
    }
}
