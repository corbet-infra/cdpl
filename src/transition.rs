//! The transition journal: what the receiver was in the middle of, on disk, before it changed
//! anything.
//!
//! A state-changing activation is not one instant. The receiver records its intent, the
//! switch runs (possibly under another unit, see `switch.rs`), the machine is judged, and only
//! then is the transition over. Any of those steps can be interrupted: an operator stops the
//! receiver unit, the host loses power, the switch is killed between stopping and starting
//! units. A machine that finds an unfinished transition must not infer from "no unit is
//! failed" that all is well; it must read what it had decided and finish it. That is what this
//! file holds.
//!
//! `transition-<plane>.json` in the state directory carries the identity of the transition
//! (target, predecessor, deployment set), its phase and the facts a resume needs (the
//! mounts and services that must be there when it is over). It is written atomically and the
//! directory entry is synced, BEFORE the switch starts. `receive.rs` resumes an unfinished
//! journal at the start of every run and refuses every other target until it is over.
//!
//! Resuming goes FORWARD: the target of the journal is activated again (activation of an
//! already-selected system also completes a switch that was cut short, because the backend
//! re-reads the work its interrupted run left behind) and judged by its own gate. Whether a
//! failure may instead go backward is `receive.rs`'s decision per target; this file only
//! records.

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::atomicfile;
use crate::receive::ReceiverConfig;
use crate::release::NoReturnPoint;

pub const JOURNAL_VERSION: u32 = 1;

/// Where a transition stands. Everything before `Completed` and `RolledBack` is unfinished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    /// Decided and recorded; nothing on the machine has changed yet.
    Intent,
    /// The switch has been started (or may have been): the machine may be half way.
    Switching,
    /// The switch ended and its result is recorded in `switchExit`.
    Switched,
    /// The machine is being judged by the target's own gate.
    Verifying,
    /// The target is active and judged healthy. Terminal.
    Completed,
    /// A newer publication (a higher pointer generation) took the place of a blocked transition,
    /// which was left as it was. Terminal.
    Superseded,
    /// The target was rejected and the predecessor restored (or the transition never began).
    /// Terminal.
    RolledBack,
    /// The transition could not be completed and may not go backward. The machine is left as
    /// it is; `needs` says what it waits for. Unfinished: every run tries to continue forward.
    Blocked,
}

impl Phase {
    pub fn is_unfinished(self) -> bool {
        !matches!(
            self,
            Phase::Completed | Phase::RolledBack | Phase::Superseded
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Journal {
    pub version: u32,
    pub plane: String,
    /// A digest over target, predecessor, deployment set and the start time: one value per
    /// attempt, so a supervisor unit can tell its own journal from an older one.
    pub transition_id: String,
    pub target: String,
    /// The closure that was active when the transition was decided.
    pub predecessor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_set_id: Option<String>,
    /// The generation of the signed pointer that named the target, when the origin publishes
    /// them: a newer generation may supersede a blocked transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_generation: Option<u64>,
    /// The origin epoch of that pointer (`release::PointerDocument::origin_epoch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_epoch: Option<u64>,
    pub phase: Phase,
    /// Mounts the target's contract expects once the transition is over.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_mounts: Vec<String>,
    /// Services that may be stopped during the switch and must be back afterwards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub must_return: Vec<String>,
    /// Whether the activation command was started by the last switch (false: it could not run).
    #[serde(default)]
    pub switch_ran: bool,
    /// The exit status the activation command ended with, once it ended (`None` after a signal
    /// or before it ended).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_exit: Option<i32>,
    /// Whether the activation command ended with a zero status.
    #[serde(default)]
    pub switch_ok: bool,
    /// What the switch reported the machine to be running afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_path: Option<String>,
    /// How many times the switch has been started for this transition.
    #[serde(default)]
    pub attempts: u32,
    /// The signed point after which the predecessor must not run again, copied from the
    /// target's declaration when the transition was decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_return_from: Option<NoReturnPoint>,
    /// The machine's failed units as they were when the transition was decided (the contract's
    /// `failedCommand`), so that a unit the switch itself broke can be told from one that was
    /// already failing. `None`: no contract, no command, or the command could not be asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_before: Option<Vec<String>>,
    /// The restart counters of the units the contract expects to run, as they were when the
    /// transition was decided: the gate counts restarts as a delta from them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts_before: Option<std::collections::BTreeMap<String, u64>>,
    /// The machine's boot identity when `restarts_before` was read. After a reboot the counters
    /// of the new boot are not comparable with it, and the gate measures restarts from its own
    /// first look instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts_before_boot_id: Option<String>,
    /// The state epoch the target declares (`transition.stateEpoch` of its own shipped config):
    /// raised into the plane's floor when the transition crosses its point of no return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_epoch: Option<u64>,
    /// The target's own `activation.selectedExitCodes` (see `Shipped`): consulted besides the
    /// running generation's, so the switch that first introduces a contract is judged by it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_exit_codes: Vec<i32>,
    /// Whether the target declares an ENFORCED contract (`contract.rs`): a contract in `report`
    /// mode judges nothing, so it does not let a switch that reported failed jobs proceed.
    #[serde(default)]
    pub contract: bool,
    /// Whether the machine has been judged at least once (the switch ended with the target
    /// selected and the gate was reached): the `gate` no-return point.
    #[serde(default)]
    pub reached_gate: bool,
    /// What an unfinished transition waits for, in words an operator can act on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<String>,
    /// The last thing that went wrong.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub started_at: u64,
    pub updated_at: u64,
}

impl Journal {
    /// A fresh journal in phase `Intent`.
    pub fn intent(
        cfg: &ReceiverConfig,
        target: &str,
        predecessor: &str,
        deployment_set_id: Option<String>,
        now: u64,
    ) -> Journal {
        let identity = format!(
            "{}\n{}\n{}\n{}\n{}",
            cfg.plane.name,
            target,
            predecessor,
            deployment_set_id.as_deref().unwrap_or(""),
            now
        );
        Journal {
            version: JOURNAL_VERSION,
            plane: cfg.plane.name.clone(),
            transition_id: crate::release::digest_id(identity.as_bytes()),
            target: target.to_string(),
            predecessor: predecessor.to_string(),
            deployment_set_id,
            pointer_generation: None,
            pointer_epoch: None,
            phase: Phase::Intent,
            expected_mounts: Vec::new(),
            must_return: Vec::new(),
            switch_ran: false,
            switch_exit: None,
            switch_ok: false,
            observed_path: None,
            attempts: 0,
            no_return_from: None,
            failed_before: None,
            restarts_before: None,
            restarts_before_boot_id: None,
            selected_exit_codes: Vec::new(),
            state_epoch: None,
            contract: false,
            reached_gate: false,
            needs: None,
            detail: None,
            started_at: now,
            updated_at: now,
        }
    }
}

impl Journal {
    /// Whether going backward is now forbidden by the target's signed declaration.
    pub fn past_no_return(&self) -> bool {
        match self.no_return_from {
            None => false,
            // The switch may have started the new writers: any attempt counts.
            Some(NoReturnPoint::Switch) => self.attempts > 0,
            Some(NoReturnPoint::Gate) => self.reached_gate,
        }
    }
}

pub fn journal_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.state_directory
        .join(format!("transition-{}.json", cfg.plane.name))
}

/// The journal of this plane, if there is one. An unreadable or foreign journal is an error:
/// guessing around it would be exactly the "infer from absence" this file exists to prevent.
pub fn load(cfg: &ReceiverConfig) -> Result<Option<Journal>, String> {
    let path = journal_path(cfg);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("reading {}: {}", path.display(), e)),
    };
    let journal: Journal =
        serde_json::from_slice(&bytes).map_err(|e| format!("parsing {}: {}", path.display(), e))?;
    if journal.version != JOURNAL_VERSION {
        return Err(format!(
            "{} has unsupported transition journal version {}, want {}",
            path.display(),
            journal.version,
            JOURNAL_VERSION
        ));
    }
    if journal.plane != cfg.plane.name {
        return Err(format!(
            "{} belongs to plane {:?}, but this receiver owns {:?}",
            path.display(),
            journal.plane,
            cfg.plane.name
        ));
    }
    Ok(Some(journal))
}

/// Writes the journal durably: the file is synced before the rename (`write_atomic`) and the
/// directory entry afterwards, so that a power cut after this returns still finds the journal.
pub fn store(cfg: &ReceiverConfig, journal: &mut Journal, now: u64) -> Result<(), String> {
    journal.updated_at = now;
    let mut bytes = serde_json::to_vec_pretty(journal)
        .map_err(|e| format!("serializing the transition journal: {}", e))?;
    bytes.push(b'\n');
    let path = journal_path(cfg);
    fs::create_dir_all(&cfg.state_directory).map_err(|e| {
        format!(
            "preparing declared state directory {}: {}",
            cfg.state_directory.display(),
            e
        )
    })?;
    atomicfile::write_atomic(&path, &bytes, 0o600).map_err(|e| {
        format!(
            "persisting the transition journal {}: {}",
            path.display(),
            e
        )
    })?;
    fs::File::open(&cfg.state_directory)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| {
            format!(
                "syncing {} after persisting the transition journal: {}",
                cfg.state_directory.display(),
                e
            )
        })
}

/// An exclusive advisory lock on this plane's transition state, held for the whole of one
/// receiver run. A second process waits for it. It is released when the process ends, whatever
/// the way, so a crashed run never leaves a stale lock behind.
pub struct RunLock {
    _file: fs::File,
}

impl RunLock {
    pub fn acquire(cfg: &ReceiverConfig) -> Result<RunLock, String> {
        use std::os::unix::io::AsRawFd as _;
        fs::create_dir_all(&cfg.state_directory).map_err(|e| {
            format!(
                "preparing declared state directory {}: {}",
                cfg.state_directory.display(),
                e
            )
        })?;
        let path = cfg
            .state_directory
            .join(format!("transition-{}.lock", cfg.plane.name));
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("opening {}: {}", path.display(), e))?;
        // SAFETY: flock on a file descriptor this value owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "locking {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(RunLock { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn cfg(dir: &std::path::Path) -> ReceiverConfig {
        serde_json::from_value(serde_json::json!({
            "manifest": { "url": "https://example.org/m.json", "publicKey": "k" },
            "plane": { "name": "nixos", "backend": "nixos" },
            "stateDirectory": dir,
            "activation": { "activate": "/bin/true", "currentPath": "/bin/true" }
        }))
        .expect("config")
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nixdeploy-transition-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_journal_round_trips_and_a_missing_one_is_none() {
        let dir = tmpdir("roundtrip");
        let cfg = cfg(&dir);
        assert_eq!(load(&cfg).unwrap(), None);
        let mut journal = Journal::intent(
            &cfg,
            "/nix/store/t",
            "/nix/store/p",
            Some("sha256:x".into()),
            10,
        );
        journal.expected_mounts = vec!["/data".into()];
        journal.must_return = vec!["db.service".into()];
        store(&cfg, &mut journal, 11).unwrap();
        let read = load(&cfg).unwrap().expect("journal");
        assert_eq!(read, journal);
        assert_eq!(read.updated_at, 11);
        assert!(read.phase.is_unfinished());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_journal_of_another_plane_or_version_is_an_error_not_a_guess() {
        let dir = tmpdir("foreign");
        let cfg = cfg(&dir);
        let mut journal = Journal::intent(&cfg, "/nix/store/t", "/nix/store/p", None, 10);
        journal.plane = "home-manager".into();
        fs::write(journal_path(&cfg), serde_json::to_vec(&journal).unwrap()).unwrap();
        assert!(load(&cfg).unwrap_err().contains("belongs to plane"));
        journal.plane = "nixos".into();
        journal.version = 99;
        fs::write(journal_path(&cfg), serde_json::to_vec(&journal).unwrap()).unwrap();
        assert!(load(&cfg).unwrap_err().contains("unsupported"));
        fs::write(journal_path(&cfg), b"not json").unwrap();
        assert!(load(&cfg).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_run_lock_makes_a_second_run_wait_for_the_first() {
        let dir = tmpdir("lock");
        let cfg = std::sync::Arc::new(cfg(&dir));
        let first = RunLock::acquire(&cfg).unwrap();
        let (tx, rx) = mpsc::channel();
        let other = cfg.clone();
        let waiter = std::thread::spawn(move || {
            let _second = RunLock::acquire(&other).unwrap();
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the second run must wait while the first holds the lock"
        );
        drop(first);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the second run proceeds once released");
        waiter.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}

/// What a closure declares about its own transition in its shipped receiver config
/// (`nixdeploy.receiver.transition`). It lives IN THE CLOSURE, so it is covered by the closure
/// the release signs and travels with it into every later publication that names it; a promotion
/// flag, by contrast, belongs to one promotion and is gone from the next.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShippedTransition {
    /// From where the predecessor may not run again (`release::NoReturnPoint`).
    #[serde(default)]
    pub no_return_from: Option<NoReturnPoint>,
    /// What an operator must do or wait for when the transition cannot complete.
    #[serde(default)]
    pub needs: Option<String>,
    /// The version of the persistent state this closure reads and writes. A closure without a
    /// declaration is epoch 0. Crossing the point of no return raises the plane's floor to this.
    #[serde(default)]
    pub state_epoch: Option<u64>,
    /// The epoch this closure knows how to migrate back from: the one declared way below the
    /// floor (a procedure that reads the newer layout, not just the old software).
    #[serde(default)]
    pub migrates_from: Option<u64>,
}

/// The declaration in force: the closure's own and the release's, whichever are present. Where
/// both name a point, the EARLIER wins: nothing weakens a declaration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveTransition {
    pub no_return_from: Option<NoReturnPoint>,
    pub needs: Option<String>,
    pub state_epoch: Option<u64>,
    pub migrates_from: Option<u64>,
}

pub fn combine(
    release: Option<&crate::release::TransitionDeclaration>,
    shipped: Option<&ShippedTransition>,
) -> EffectiveTransition {
    let points = [
        release.map(|r| r.no_return_from),
        shipped.and_then(|s| s.no_return_from),
    ];
    let rank = |point: &NoReturnPoint| match point {
        NoReturnPoint::Switch => 0,
        NoReturnPoint::Gate => 1,
    };
    EffectiveTransition {
        no_return_from: points.into_iter().flatten().min_by_key(rank),
        needs: shipped
            .and_then(|s| s.needs.clone())
            .or_else(|| release.and_then(|r| r.needs.clone())),
        state_epoch: shipped.and_then(|s| s.state_epoch),
        migrates_from: shipped.and_then(|s| s.migrates_from),
    }
}

const FLOOR_VERSION: u32 = 1;

/// The lowest state epoch this plane may run, `floor-<plane>.json`: raised, durably, BEFORE a
/// transition that may not go backward can write anything its predecessor cannot read. It keeps
/// the old closure from running again by any route the receiver controls: a later publication
/// naming it (a revert), a supersede, a completion, or a fallback it finds active.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Floor {
    pub version: u32,
    pub plane: String,
    pub epoch: u64,
    pub raised_by: String,
    pub at: u64,
}

pub fn floor_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.state_directory
        .join(format!("floor-{}.json", cfg.plane.name))
}

pub fn load_floor(cfg: &ReceiverConfig) -> Result<Option<Floor>, String> {
    let path = floor_path(cfg);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("reading {}: {}", path.display(), e)),
    };
    let floor: Floor =
        serde_json::from_slice(&bytes).map_err(|e| format!("parsing {}: {}", path.display(), e))?;
    if floor.version != FLOOR_VERSION || floor.plane != cfg.plane.name {
        return Err(format!(
            "{} is not this plane's floor (version {}, plane {:?})",
            path.display(),
            floor.version,
            floor.plane
        ));
    }
    Ok(Some(floor))
}

/// Sets the floor to `epoch` (durably: file, then directory). Raising is the normal case; a
/// target that was admitted through `migratesFrom` lowers it to its own epoch.
pub fn store_floor(
    cfg: &ReceiverConfig,
    epoch: u64,
    raised_by: &str,
    now: u64,
) -> Result<(), String> {
    let floor = Floor {
        version: FLOOR_VERSION,
        plane: cfg.plane.name.clone(),
        epoch,
        raised_by: raised_by.to_string(),
        at: now,
    };
    let mut bytes =
        serde_json::to_vec_pretty(&floor).map_err(|e| format!("serializing the floor: {}", e))?;
    bytes.push(b'\n');
    let path = floor_path(cfg);
    fs::create_dir_all(&cfg.state_directory)
        .map_err(|e| format!("preparing {}: {}", cfg.state_directory.display(), e))?;
    atomicfile::write_atomic(&path, &bytes, 0o600)
        .map_err(|e| format!("persisting the floor {}: {}", path.display(), e))?;
    fs::File::open(&cfg.state_directory)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| {
            format!(
                "syncing {} after the floor: {}",
                cfg.state_directory.display(),
                e
            )
        })
}
