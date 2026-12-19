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

/// Whether a judged contract decides the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContractMode {
    /// A required fact that does not hold fails the gate and rolls the activation back; a probe
    /// that cannot run makes it unavailable. The only behaviour before `contract.mode` existed.
    #[default]
    Enforce,
    /// The contract is judged and recorded (`contract-<plane>.json`, the notes metric) and never
    /// decides: what would have failed or been unavailable is written down as a note, and the
    /// gate passes on the contract. The `healthGate` commands still judge as before.
    Report,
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
    /// `enforce` (absent: the default) or `report`: see `ContractMode`.
    #[serde(default)]
    pub mode: ContractMode,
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
    /// The readiness window: how long, at most, a unit that is still `activating` (a slow start,
    /// or the one allowed restart waiting out its delay) is given to become active before it is
    /// judged. One bound for the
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
    /// How many failed starts, each followed by a restart, a unit that must run may show before
    /// it is fatal. Counted as a DELTA from the activation: the restart counter is read before
    /// the switch and again at the gate, never judged as an absolute number. A unit within the
    /// allowance is given the readiness window (`settleSeconds`) to come back, must then stay
    /// up for the stable period and pass the contract's `readiness` commands, and is reported
    /// in the verdict's notes (the recovery is recorded and alerted, never silent). Absent: 1.
    /// A recovered restart is only accepted when `stableSeconds` and `readiness` are declared
    /// (they are what proves the recovery); without them it is fatal.
    #[serde(default)]
    pub allowed_restarts: Option<u32>,
    /// Units that must run and allow NO restart at all: a critical writer fails the gate on
    /// its first failed start, whatever `allowedRestarts` says.
    #[serde(default)]
    pub no_restart_units: Vec<String>,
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

    /// The verdict of a contract in `report` mode: everything that would have failed the gate or
    /// made it unavailable becomes a note, in the words it was found in, so it is recorded,
    /// counted by the notes metric and alerted, and nothing in it can decide the gate.
    pub fn into_report_only(mut self) -> Verdict {
        const PREFIX: &str = "report-only, not enforced: ";
        let mut notes = Vec::new();
        if let Some(wher) = self.timed_out.take() {
            notes.push(format!(
                "{PREFIX}the judgement ran out of time while {wher}"
            ));
        }
        notes.extend(
            self.fatal
                .drain(..)
                .map(|fact| format!("{PREFIX}would have failed the gate: {fact}")),
        );
        notes.extend(
            self.unavailable
                .drain(..)
                .map(|probe| format!("{PREFIX}probe could not run: {probe}")),
        );
        notes.append(&mut self.notes);
        self.notes = notes;
        self
    }
}

fn default_settle_seconds() -> u64 {
    60
}

/// How long a unit must stay in `auto-restart` past its allowed restarts before that is called a
/// second failure (see `judge_units`).
const CONFIRM_SECOND_FAILURE: std::time::Duration = std::time::Duration::from_millis(1500);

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

/// The restart counters of the units the contract expects to run, as they are now (taken
/// BEFORE a switch): the baseline the gate measures restarts against. `None`: no state command.
/// A unit whose counter cannot be read (a bare state word, an error) is simply absent: its
/// restarts are then measured from zero, which is what the switch's own start leaves it at.
pub fn restarts_before(contract: &Contract) -> Option<std::collections::BTreeMap<String, u64>> {
    let command = contract.state_command.as_deref()?;
    let bound = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut units: Vec<&str> = contract
        .must_return
        .iter()
        .chain(&contract.baseline)
        .map(String::as_str)
        .collect();
    units.extend(
        contract
            .services
            .iter()
            .filter(|service| service.state == ExpectedState::Active)
            .map(|service| service.unit.as_str()),
    );
    let mut counters = std::collections::BTreeMap::new();
    for unit in units {
        if let Ok(state) = ask_until(command, unit, bound) {
            if let Some(restarts) = state.restarts {
                counters.insert(unit.to_string(), restarts);
            }
        }
    }
    Some(counters)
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
    restarts_before: Option<&std::collections::BTreeMap<String, u64>>,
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
            Some(command) => judge_units(
                contract,
                command,
                &expected,
                restarts_before,
                deadline,
                &mut verdict,
            ),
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

/// Restarts of `unit` since the activation: the counter now against the counter before the
/// switch. A counter below its baseline was reset by the switch's own start, so it counts from
/// zero. Without a counter (a bare state word) nothing is known and none are counted.
fn restart_delta(
    unit: &str,
    state: &UnitState,
    before: Option<&std::collections::BTreeMap<String, u64>>,
) -> u64 {
    let Some(now) = state.restarts else { return 0 };
    match before.and_then(|b| b.get(unit)) {
        Some(then) if now >= *then => now - then,
        _ => now,
    }
}

/// Failed starts a unit has shown: restarts since the activation, plus the failure it is
/// waiting out right now (`auto-restart` counts the restart that has not happened yet).
fn failures_of(
    unit: &str,
    state: &UnitState,
    before: Option<&std::collections::BTreeMap<String, u64>>,
) -> u64 {
    restart_delta(unit, state, before) + u64::from(state.crash_looping())
}

fn allowance(contract: &Contract, unit: &str) -> u64 {
    if contract.no_restart_units.iter().any(|u| u == unit) {
        0
    } else {
        u64::from(contract.allowed_restarts.unwrap_or(1))
    }
}

/// Judges the state of every unit the contract names. A unit that is still coming up, or is
/// waiting out the restart of ONE failed start (within `allowedRestarts`), gets the readiness
/// window. Then every unit that must run has to STAY running, without a further restart, for the
/// stable period. A unit past its allowance (a second failure, a zero-restart unit's first), one
/// that keeps restarting, one that is not up when the window ends and one that restarts during
/// the stable period is fatal; an allowed recovery is a note.
fn judge_units(
    contract: &Contract,
    command: &str,
    expected: &[(String, ExpectedState)],
    before: Option<&std::collections::BTreeMap<String, u64>>,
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

    // No baseline (a resumed transition after a reboot, a target that was already active): the
    // counters the gate sees at its first look are the baseline, so only restarts from here on
    // count. What happened before the first look is unknown and is not guessed.
    let first_look: std::collections::BTreeMap<String, u64> = states
        .iter()
        .filter_map(|(unit, _, state)| {
            state
                .as_ref()
                .ok()
                .and_then(|s| s.restarts)
                .map(|n| (unit.clone(), n))
        })
        .collect();
    let before = before.or(Some(&first_look));

    // Still to wait for: coming up, or within its allowance and waiting out a restart. systemd
    // raises the restart counter when the restart job is scheduled and the unit stays in
    // `auto-restart` for a moment after that, so a unit that is in `auto-restart` with exactly
    // the allowed number of restarts may be a second failure or the instant before its allowed
    // restart starts. It is waited on, and only fatal once it has stayed in that state.
    let mut over_since: std::collections::BTreeMap<String, Instant> =
        std::collections::BTreeMap::new();
    let waiting = |unit: &str,
                   want: &ExpectedState,
                   state: &Result<UnitState, String>,
                   over_since: &mut std::collections::BTreeMap<String, Instant>| {
        let (true, Ok(s)) = (*want == ExpectedState::Active, state) else {
            return false;
        };
        if s.coming_up() {
            return true;
        }
        if !s.crash_looping() {
            over_since.remove(unit);
            return false;
        }
        let allowed = allowance(contract, unit);
        if failures_of(unit, s, before) <= allowed {
            over_since.remove(unit);
            true
        } else if restart_delta(unit, s, before) == allowed {
            Instant::now()
                < *over_since
                    .entry(unit.to_string())
                    .or_insert_with(Instant::now)
                    + CONFIRM_SECOND_FAILURE
        } else {
            false
        }
    };

    // Phase 1, the readiness window: one bound for all units.
    let settle_until =
        (Instant::now() + Duration::from_secs(contract.settle_seconds)).min(deadline);
    while Instant::now() < settle_until
        && states
            .iter()
            .any(|(unit, want, state)| waiting(unit, want, state, &mut over_since))
    {
        std::thread::sleep(SETTLE_POLL);
        for (unit, want, state) in &mut states {
            if waiting(unit, want, state, &mut over_since) {
                *state = ask(unit);
            }
        }
    }

    // Phase 2, stable: every unit that must run and runs now must keep running, with no further
    // restart, for the stable period.
    let mut unstable: Vec<(String, String)> = Vec::new();
    if contract.stable_seconds > 0 {
        let baseline: Vec<(String, u64)> = states
            .iter()
            .filter(|(_, want, state)| {
                *want == ExpectedState::Active && matches!(state, Ok(s) if s.running())
            })
            .map(|(unit, _, state)| {
                let at_first = state.as_ref().map_or(0, |s| restart_delta(unit, s, before));
                (unit.clone(), at_first)
            })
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
                        } else {
                            let delta = restart_delta(unit, &now, before);
                            if delta > *restarts_at_first {
                                unstable.push((
                                    unit.clone(),
                                    format!(
                                        "it restarted {} time(s) during the stable period",
                                        delta - restarts_at_first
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
            Ok(state) => judge_one(contract, before, verdict, unit, *want, state),
        }
        if let Some((_, why)) = unstable.iter().find(|(u, _)| u == unit) {
            verdict.fatal.push(format!(
                "{} must stay active and {}: it is crash-looping",
                unit, why
            ));
        }
    }
}

/// The verdict on one unit once the readiness window and the stable period are over.
fn judge_one(
    contract: &Contract,
    before: Option<&std::collections::BTreeMap<String, u64>>,
    verdict: &mut Verdict,
    unit: &str,
    want: ExpectedState,
    state: &UnitState,
) {
    if want != ExpectedState::Active {
        judge_state(verdict, unit, &state.active, want);
        return;
    }
    let failures = failures_of(unit, state, before);
    let allowed = allowance(contract, unit);
    if failures > allowed {
        let policy = if allowed == 0 {
            "its policy allows no restart".to_string()
        } else {
            format!("{} failed start(s) are allowed", allowed)
        };
        let how = if state.crash_looping() {
            "is restarting after a failure (auto-restart)"
        } else {
            "has restarted since the activation"
        };
        verdict.fatal.push(format!(
            "{} must be active and {} ({} failed start(s) in all; {}): it is crash-looping",
            unit, how, failures, policy
        ));
    } else if state.crash_looping() {
        verdict.fatal.push(format!(
            "{} must be active and is still waiting out a restart when the readiness window of {} s ended",
            unit, contract.settle_seconds
        ));
    } else {
        judge_state(verdict, unit, &state.active, want);
        if state.running() && failures > 0 {
            if contract.stable_seconds == 0 || contract.readiness.is_empty() {
                verdict.fatal.push(format!(
                    "{} must be active and recovered after {} failed start(s), but the contract declares no {} to prove the recovery",
                    unit,
                    failures,
                    if contract.stable_seconds == 0 { "stableSeconds" } else { "readiness command" }
                ));
            } else {
                verdict.notes.push(format!(
                    "{} recovered after {} failed start(s) within the readiness window and stayed up for {} s: recorded, not silent",
                    unit, failures, contract.stable_seconds
                ));
            }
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
    fn report_only_turns_every_decisive_finding_into_a_note() {
        let verdict = Verdict {
            timed_out: Some("reading a unit".into()),
            fatal: vec!["a.service must be active and is failed".into()],
            unavailable: vec!["state command could not run".into()],
            notes: vec!["b.service failed outside the contract".into()],
        };
        let report = verdict.clone().into_report_only();
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.notes.len(), 4, "{report:?}");
        assert!(report.notes.iter().all(|n| n.contains("reading a unit")
            || n.contains("a.service must be active and is failed")
            || n.contains("state command could not run")
            || n == "b.service failed outside the contract"));
        assert!(report.notes[1].starts_with("report-only, not enforced: would have failed"));
        // A clean verdict is untouched.
        let clean = Verdict::default();
        assert_eq!(clean.clone().into_report_only(), clean);
    }

    #[test]
    fn the_mode_defaults_to_enforce() {
        assert_eq!(Contract::default().mode, ContractMode::Enforce);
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
        let verdict = judge(&contract, None, FailedBefore::NotApplicable, None, far());
        assert!(verdict.fatal.is_empty());
        assert_eq!(verdict.unavailable.len(), 1);
    }

    /// A state command that always prints the same `systemctl show` answer.
    fn steady_state_command(tag: &str, restarts: u64) -> String {
        let path = std::env::temp_dir().join(format!(
            "nixdeploy-contract-test-{}-{}.sh",
            tag,
            std::process::id()
        ));
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf 'ActiveState=active\\nSubState=running\\nNRestarts={restarts}\\n'\n"
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    fn writer_contract(command: String) -> Contract {
        Contract {
            must_return: vec!["worker.service".to_string()],
            state_command: Some(command),
            settle_seconds: 1,
            ..Contract::default()
        }
    }

    #[test]
    fn without_a_baseline_the_gate_counts_restarts_from_its_own_first_look() {
        // after a reboot the counters of the new boot say nothing about the activation: a unit
        // that shows one restart at the first look is not judged by it
        let contract = writer_contract(steady_state_command("nobase", 1));
        let verdict = judge(&contract, None, FailedBefore::NotApplicable, None, far());
        assert!(verdict.fatal.is_empty(), "{:?}", verdict.fatal);
        assert!(verdict.notes.is_empty(), "{:?}", verdict.notes);
    }

    #[test]
    fn with_a_baseline_the_same_counter_is_a_recovered_restart() {
        let contract = writer_contract(steady_state_command("withbase", 1));
        let mut before = std::collections::BTreeMap::new();
        before.insert("worker.service".to_string(), 0);
        let verdict = judge(
            &contract,
            None,
            FailedBefore::NotApplicable,
            Some(&before),
            far(),
        );
        assert_eq!(verdict.fatal.len(), 1, "{:?}", verdict.fatal);
        assert!(
            verdict.fatal[0].contains("recovered after 1 failed start"),
            "{:?}",
            verdict.fatal
        );
    }

    #[test]
    fn an_empty_contract_is_clean() {
        assert!(judge(
            &Contract::default(),
            None,
            FailedBefore::NotApplicable,
            None,
            far()
        )
        .is_clean());
    }
}
