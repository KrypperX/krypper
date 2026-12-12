//! Prepared and supervised lifecycle for one contained Linux sandbox run.

use super::cgroup::Supervisor;
use super::recovery::{
    hold_for_recovery, is_cleanup_uncertain, mark_cleanup_uncertain, try_active_lock,
    ActiveLockError, HostLease, HostLeaseError,
};
use crate::seccomp::compile_filter_for;
use crate::{
    validate_test_filter, LandlockRequirement, ProcessOutputObserver, RunLimits, SandboxBackend,
    SandboxIsolationEvidence, SandboxOutcome, SandboxRunRequest, SandboxRunResult,
    SandboxRunnerPin,
};
use std::io;
use std::sync::atomic::Ordering;
use std::time::Instant;

pub(super) fn run_with_containment(
    request: SandboxRunRequest,
    contained: bool,
    observer: &mut dyn ProcessOutputObserver,
) -> SandboxRunResult {
    let prepared = match PreparedRun::prepare(request, contained) {
        Ok(prepared) => prepared,
        Err(result) => return *result,
    };
    let active = match ActiveRun::start(prepared) {
        Ok(active) => active,
        Err(result) => return *result,
    };
    active.run(observer)
}

struct PreparedRun {
    result: SandboxRunResult,
    evidence: SandboxIsolationEvidence,
    directories: crate::DirectoryDescriptors,
    landlock_requirement: LandlockRequirement,
    requirements: crate::ValidatedExecutionRequirements,
    test_filter: Option<String>,
    limits: RunLimits,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    spawn_gate: Option<crate::SpawnAuthorizationGate>,
    runner: Option<SandboxRunnerPin>,
    filter: Vec<u8>,
}

impl PreparedRun {
    fn prepare(request: SandboxRunRequest, contained: bool) -> Result<Self, Box<SandboxRunResult>> {
        let SandboxRunRequest {
            run_id,
            directories,
            landlock_requirement,
            requirements,
            test_filter,
            limits,
            cancelled,
            spawn_gate,
            #[cfg(feature = "bounded-workspace-host-fixture")]
                bounded_workspace_host_fixture: _,
        } = request;
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        evidence.request(crate::SandboxControl::LandlockFilesystemWrites);
        if landlock_requirement == LandlockRequirement::Disabled {
            evidence.unavailable(crate::SandboxControl::LandlockFilesystemWrites);
        }
        let Some(limits) = RunLimits::new(
            limits.wall_millis,
            limits.cpu_budget_usec,
            limits.memory_bytes,
            limits.output_bytes,
            limits.processes,
        )
        .ok() else {
            let mut result = SandboxRunResult::empty(run_id, SandboxOutcome::SandboxSetupFailed, 0);
            result.diagnostic = Some("invalid fixed offline Cargo limits".into());
            return Err(Box::new(finish_before_launch(result, evidence)));
        };
        let mut result = SandboxRunResult::empty(run_id, SandboxOutcome::SandboxUnavailable, 0);
        result.sandbox_evidence = Some(evidence.clone());
        if validate_test_filter(test_filter.as_deref()).is_err() {
            result.outcome = SandboxOutcome::InvalidTestFilter;
            result.diagnostic = Some("test_filter is invalid".into());
            return Err(Box::new(finish_before_launch(result, evidence)));
        }
        if !contained {
            return Err(Box::new(finish_before_launch(result, evidence)));
        }
        let runner = match landlock_requirement {
            LandlockRequirement::Disabled => None,
            LandlockRequirement::Optional | LandlockRequirement::Required => {
                match SandboxRunnerPin::resolve_sibling() {
                    Ok(runner) => Some(runner),
                    Err(error) => {
                        evidence.unavailable(crate::SandboxControl::LandlockFilesystemWrites);
                        result.outcome = SandboxOutcome::SandboxUnavailable;
                        result.diagnostic = Some(format!(
                            "fixed sandbox runner sibling is unavailable: {error}"
                        ));
                        return Err(Box::new(finish_before_launch(result, evidence)));
                    }
                }
            }
        };
        let Some(directories) = directories else {
            result.diagnostic = Some("captured sandbox directory descriptors unavailable".into());
            return Err(Box::new(finish_before_launch(result, evidence)));
        };
        if !directories.all_are_directories() {
            result.outcome = SandboxOutcome::SandboxSetupFailed;
            result.diagnostic = Some("captured sandbox descriptor is not a directory".into());
            return Err(Box::new(finish_before_launch(result, evidence)));
        }
        let filter = match compile_filter_for(requirements.syscall()) {
            Ok(filter) => filter,
            Err(error) => {
                result.outcome = SandboxOutcome::SandboxSetupFailed;
                result.diagnostic = Some(format!("fixed syscall filter setup failed: {error}"));
                return Err(Box::new(finish_before_launch(result, evidence)));
            }
        };

        Ok(Self {
            result,
            evidence,
            directories,
            landlock_requirement,
            requirements,
            test_filter,
            limits,
            cancelled,
            spawn_gate,
            runner,
            filter,
        })
    }

    fn finish_before_launch(mut self) -> SandboxRunResult {
        self.evidence.mark_unknown();
        self.result.sandbox_evidence = Some(self.evidence);
        self.result
    }

    fn finish_supervisor_failure(
        mut self,
        error: io::Error,
        mut lease: HostLease,
    ) -> SandboxRunResult {
        self.evidence.mark_unknown();
        self.result.sandbox_evidence = Some(self.evidence);
        self.result.diagnostic = Some(error.to_string());
        self.result.cleanup_confirmed = !is_cleanup_uncertain();
        if self.result.cleanup_confirmed {
            let _ = lease.clear_receipt();
        } else {
            self.result.outcome = SandboxOutcome::OutcomeUnknown;
            self.result.recovery_hold = true;
        }
        self.result
    }
}

pub(super) struct ActiveRun {
    // Keep cleanup and lease owners ahead of the host-wide lock so they drop in that order.
    supervisor: Supervisor,
    lease: HostLease,
    _guard: std::sync::MutexGuard<'static, ()>,
    prepared: PreparedRun,
    started: Instant,
    launched: bool,
}

impl ActiveRun {
    fn start(mut prepared: PreparedRun) -> Result<Self, Box<SandboxRunResult>> {
        if is_cleanup_uncertain() {
            hold_for_recovery(
                &mut prepared.result,
                "previous process cleanup is unconfirmed",
            );
            return Err(Box::new(prepared.finish_before_launch()));
        }
        let guard = match try_active_lock() {
            Ok(guard) => guard,
            Err(ActiveLockError::Busy) => {
                prepared.result.outcome = SandboxOutcome::Denied;
                return Err(Box::new(prepared.finish_before_launch()));
            }
            Err(ActiveLockError::Poisoned) => {
                hold_for_recovery(
                    &mut prepared.result,
                    "process supervisor lock is poisoned; restart to recheck the persisted cleanup receipt",
                );
                return Err(Box::new(prepared.finish_before_launch()));
            }
        };
        if prepared.cancelled.load(Ordering::SeqCst) {
            prepared.result.outcome = SandboxOutcome::Cancelled;
            return Err(Box::new(prepared.finish_before_launch()));
        }
        let mut lease = match HostLease::acquire() {
            Ok(lease) => lease,
            Err(HostLeaseError::Unavailable(error)) => {
                prepared.result.diagnostic = Some(error.to_string());
                return Err(Box::new(prepared.finish_before_launch()));
            }
            Err(HostLeaseError::CleanupUnconfirmed(error)) => {
                hold_for_recovery(&mut prepared.result, error.to_string());
                return Err(Box::new(prepared.finish_before_launch()));
            }
        };
        let unit = format!("rejentt-test-{}.service", prepared.result.run_id.simple());
        if lease.record(&format!("{unit}\n")).is_err() {
            return Err(Box::new(prepared.finish_before_launch()));
        }
        let supervisor = match Supervisor::create(
            prepared.result.run_id,
            prepared.limits,
            &mut prepared.evidence,
        ) {
            Ok(supervisor) => supervisor,
            Err(error) => {
                return Err(Box::new(prepared.finish_supervisor_failure(error, lease)));
            }
        };
        prepared.result.output_limit = prepared.limits.output_bytes;
        let started = Instant::now();
        Ok(Self {
            supervisor,
            lease,
            _guard: guard,
            prepared,
            started,
            launched: false,
        })
    }

    fn run(mut self, observer: &mut dyn ProcessOutputObserver) -> SandboxRunResult {
        let execution = launch::execute_payload(&mut self, observer);
        self.finish(execution)
    }

    fn finish(mut self, execution: io::Result<()>) -> SandboxRunResult {
        if let Err(error) = execution {
            self.prepared.result.diagnostic = Some(error.to_string());
            if self.launched {
                self.prepared.result.outcome = SandboxOutcome::OutcomeUnknown;
            } else if self.prepared.result.outcome == SandboxOutcome::SandboxUnavailable {
                self.prepared.result.outcome = SandboxOutcome::SandboxSetupFailed;
            }
        }
        self.prepared.evidence.mark_unknown();
        self.prepared.result.cleanup_confirmed &= self.supervisor.clean();
        self.prepared.result.elapsed_ms =
            self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if !self.prepared.result.cleanup_confirmed {
            mark_cleanup_uncertain();
            self.prepared.result.outcome = SandboxOutcome::OutcomeUnknown;
            self.prepared.result.recovery_hold = true;
        }
        if self.prepared.result.cleanup_confirmed {
            let _ = self.lease.clear_receipt();
        }

        let Self {
            supervisor,
            lease,
            _guard,
            prepared,
            ..
        } = self;
        drop(supervisor);
        drop(lease);
        drop(_guard);
        let PreparedRun {
            mut result,
            mut evidence,
            ..
        } = prepared;
        evidence.mark_unknown();
        result.sandbox_evidence = Some(evidence);
        result
    }
}

mod launch;

fn finish_before_launch(
    mut result: SandboxRunResult,
    mut evidence: SandboxIsolationEvidence,
) -> SandboxRunResult {
    evidence.mark_unknown();
    result.sandbox_evidence = Some(evidence);
    result
}
