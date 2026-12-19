//! `nixdeploy switch`: the body of the switch unit.
//!
//! The receiver does not run a state-changing activation as its own child. A child dies with
//! the unit it belongs to, and stopping a receiver unit is a routine operator act; a switch
//! killed between stopping and starting services leaves a machine with services down and
//! nothing that remembers it. Instead the receiver records its intent in the transition
//! journal (`transition.rs`) and asks the init system to run this subcommand under a unit of its
//! own (`activation.supervisor`). Stopping the receiver then only stops waiting.
//!
//! This command reads the journal, runs the backend's `activate` for the journal's target,
//! records what happened in the journal (phase `switched`, the exit status, the path the machine
//! reports afterwards) and exits zero whenever that record was made. It deliberately does NOT
//! turn a failed activation into a failed unit: the verdict belongs to the receiver, which reads
//! the journal, and a failed unit here would be one more unrelated-looking failure on a machine
//! that is being switched. It exits non-zero only when it could not do or record its job.
//!
//! Running it again after it finished is a no-op (phase `switched`); running it for a journal in
//! phase `switching` repeats the activation, which is exactly how an interrupted switch is
//! completed.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::activate::{self, ActivationError, RawCommandResult};
use crate::outcome::Outcome;
use crate::receive;
use crate::transition::{self, Phase};

pub const USAGE: &str = "\
nixdeploy switch -config PATH

  Runs the activation of the transition recorded in the transition journal of the plane in
  PATH, records the result in the journal, and exits 0 when it did. Started by the receiver
  through `activation.supervisor`; not meant to be run by hand.";

pub fn run(config_path: &Path) -> Result<(), String> {
    let cfg = receive::load_config(config_path)
        .map_err(|detail| format!("{}: {}", config_path.display(), detail))?;
    let now = now();
    let mut journal = transition::load(&cfg)?
        .ok_or_else(|| "there is no transition journal: nothing to switch".to_string())?;
    match journal.phase {
        Phase::Switched => return Ok(()),
        Phase::Switching => {}
        other => {
            return Err(format!(
                "the transition journal is in phase {:?}, not switching: nothing to switch",
                other
            ))
        }
    }

    // The floor is asked here too. The receiver asks it before it writes the journal, so a
    // journal below the floor is a stale or restored one that only an operator starting this
    // unit by hand can make run: it records that nothing was activated, like any other
    // activation that could not start.
    if let Err(refusal) = receive::floor_permits(&cfg, &receive::RealEnv::new(), &journal.target) {
        journal.switch_ran = false;
        journal.switch_exit = None;
        journal.switch_ok = false;
        journal.observed_path = None;
        journal.detail = Some(match refusal {
            Outcome::Failed { detail, .. } => detail,
            other => format!("{:?}", other),
        });
        journal.phase = Phase::Switched;
        return transition::store(&cfg, &mut journal, now);
    }

    match activate::activate(&cfg.activation, &journal.target) {
        Ok(attempt) => {
            journal.switch_ran = attempt.raw.ran();
            journal.switch_exit = attempt.raw.exit_code();
            journal.switch_ok = attempt.raw.succeeded();
            journal.observed_path = Some(attempt.observed_path);
            journal.detail = match &attempt.raw {
                RawCommandResult::CouldNotRun(detail) => Some(detail.clone()),
                _ => None,
            };
        }
        Err(ActivationError::Observe { raw, error }) => {
            journal.switch_ran = raw.ran();
            journal.switch_exit = raw.exit_code();
            journal.switch_ok = raw.succeeded();
            journal.observed_path = None;
            journal.detail = Some(format!("observing the path afterwards: {}", error));
        }
        Err(ActivationError::Prepare(error)) => {
            journal.switch_ran = false;
            journal.switch_exit = None;
            journal.switch_ok = false;
            journal.observed_path = None;
            journal.detail = Some(error.to_string());
        }
    }
    journal.phase = Phase::Switched;
    transition::store(&cfg, &mut journal, now)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
