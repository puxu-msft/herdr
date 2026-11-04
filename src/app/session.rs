use std::time::{Duration, Instant};

use super::{App, SESSION_SAVE_DEBOUNCE};
use crate::persist::SessionWriteOutcome;

/// First retry delay after a failed save. It doubles with each consecutive failure.
const SESSION_SAVE_RETRY_BASE: Duration = Duration::from_secs(1);
/// Longest retry delay, so a recovered disk is noticed within a minute.
const SESSION_SAVE_RETRY_MAX: Duration = Duration::from_secs(60);
/// Consecutive failures after which every further failure is logged as an error.
const SESSION_SAVE_ESCALATE_AFTER: u32 = 3;
/// Extra attempts for the final save, kept well inside logind's shutdown delay.
const SHUTDOWN_SAVE_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(100), Duration::from_millis(300)];

enum SessionSaveJob {
    Clear,
    Save {
        snapshot: crate::persist::SessionSnapshot,
        history: Option<crate::persist::SessionHistorySnapshot>,
    },
}

pub(super) fn session_save_retry_delay(consecutive_failures: u32) -> Duration {
    let doublings = consecutive_failures.saturating_sub(1).min(16);
    SESSION_SAVE_RETRY_BASE
        .saturating_mul(1 << doublings)
        .min(SESSION_SAVE_RETRY_MAX)
}

impl App {
    pub(super) fn schedule_session_save(&mut self) {
        if self.policy.persist_session {
            self.pane_exit_checkpoint_pending = false;
            self.session_save_deadline = Some(Instant::now() + SESSION_SAVE_DEBOUNCE);
        }
    }

    pub(crate) fn sync_session_save_schedule(&mut self) {
        if self.state.session_dirty {
            self.state.session_dirty = false;
            self.schedule_session_save();
        }
    }

    fn reap_finished_session_save(&mut self) {
        if self
            .session_save_thread
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
        {
            if let Some(thread) = self.session_save_thread.take() {
                let result = thread.join();
                self.record_session_save_result(result, Instant::now());
            }
        }
    }

    /// Collect a finished background save so that a failure schedules its retry.
    pub(crate) fn poll_session_save_outcome(&mut self) {
        self.reap_finished_session_save();
    }

    pub(super) fn record_session_save_result(
        &mut self,
        result: std::thread::Result<SessionWriteOutcome>,
        now: Instant,
    ) {
        let failure = match result {
            Ok(outcome) => outcome.error().map(ToString::to_string),
            Err(_) => Some("session save thread panicked".to_owned()),
        };
        match failure {
            None => {
                if self.session_save_failures > 0 {
                    tracing::info!(
                        event = "persist.retry",
                        subsystem = "persist",
                        outcome = "recovered",
                        failures = self.session_save_failures,
                        "session saving recovered"
                    );
                    self.session_save_failures = 0;
                }
            }
            Some(err) => self.schedule_session_save_retry(&err, now),
        }
    }

    fn schedule_session_save_retry(&mut self, err: &str, now: Instant) {
        if !self.policy.persist_session {
            return;
        }
        self.session_save_failures = self.session_save_failures.saturating_add(1);
        let failures = self.session_save_failures;
        let delay = session_save_retry_delay(failures);
        let retry_at = now + delay;
        self.session_save_deadline = Some(
            self.session_save_deadline
                .map_or(retry_at, |deadline| deadline.min(retry_at)),
        );
        let retry_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        if failures >= SESSION_SAVE_ESCALATE_AFTER {
            tracing::error!(
                event = "persist.retry",
                subsystem = "persist",
                outcome = "scheduled",
                failures,
                retry_in_ms,
                err,
                "session save keeps failing; retrying"
            );
        } else {
            tracing::warn!(
                event = "persist.retry",
                subsystem = "persist",
                outcome = "scheduled",
                failures,
                retry_in_ms,
                err,
                "session save failed; retrying"
            );
        }
    }

    fn capture_session_save_job(&self) -> SessionSaveJob {
        if self.state.workspaces.is_empty() {
            SessionSaveJob::Clear
        } else {
            let snapshot = crate::persist::capture(
                &self.state.workspaces,
                &self.state.terminals,
                &self.terminal_runtimes,
                self.state.active,
                self.state.selected,
            );
            let history = self.persist_pane_history.then(|| {
                crate::persist::capture_history(
                    &snapshot,
                    &self.state.workspaces,
                    &self.terminal_runtimes,
                )
            });
            SessionSaveJob::Save { snapshot, history }
        }
    }

    pub(crate) fn start_background_session_save(&mut self) {
        if !self.policy.persist_session {
            self.session_save_deadline = None;
            return;
        }

        if self.pane_exit_checkpoint_pending && !self.state.session_dirty {
            self.session_save_deadline = None;
            return;
        }

        self.reap_finished_session_save();
        if self.session_save_thread.is_some() {
            self.session_save_deadline = Some(Instant::now() + Duration::from_millis(250));
            return;
        }

        let job = self.capture_session_save_job();
        self.pane_exit_checkpoint_pending = false;
        self.session_save_deadline = None;
        let writer = self.session_writer.clone();
        match std::thread::Builder::new()
            .name("herdr-session-save".into())
            .spawn(move || run_session_save_job(job, &writer))
        {
            Ok(thread) => self.session_save_thread = Some(thread),
            Err(err) => {
                tracing::warn!(err = %err, "failed to spawn session save thread; saving inline");
                let outcome =
                    run_session_save_job(self.capture_session_save_job(), &self.session_writer);
                self.record_session_save_result(Ok(outcome), Instant::now());
            }
        }
    }

    pub(crate) fn save_session_now(&mut self) {
        self.save_session_now_with_retries(&[]);
    }

    fn save_session_now_with_retries(&mut self, retry_delays: &[Duration]) {
        if let Some(thread) = self.session_save_thread.take() {
            let result = thread.join();
            self.record_session_save_result(result, Instant::now());
        }

        if !self.policy.persist_session {
            self.session_save_deadline = None;
            return;
        }

        let mut outcome =
            run_session_save_job(self.capture_session_save_job(), &self.session_writer);
        for delay in retry_delays {
            if outcome.is_ok() {
                break;
            }
            std::thread::sleep(*delay);
            outcome = run_session_save_job(self.capture_session_save_job(), &self.session_writer);
        }
        self.pane_exit_checkpoint_pending = false;
        self.session_save_deadline = None;
        self.record_session_save_result(Ok(outcome), Instant::now());
    }

    pub(crate) fn checkpoint_session_before_pane_exit(&mut self) {
        if !self.policy.persist_session
            || (self.pane_exit_checkpoint_pending && !self.state.session_dirty)
        {
            return;
        }
        self.save_session_now();
        self.pane_exit_checkpoint_pending = true;
        self.state.session_dirty = false;
    }

    pub(crate) fn finish_checkpointed_pane_exit(&mut self) {
        if self.pane_exit_checkpoint_pending {
            self.state.session_dirty = false;
            self.session_save_deadline = None;
        }
    }

    pub(crate) fn save_session_on_shutdown(&mut self) {
        if self.pane_exit_checkpoint_pending && !self.state.session_dirty {
            self.session_save_deadline = None;
            return;
        }
        self.save_session_now_with_retries(&SHUTDOWN_SAVE_RETRY_DELAYS);
    }

    /// Last-chance save while the server main loop unwinds from a panic.
    pub(crate) fn save_session_after_panic(&mut self) {
        if !self.policy.persist_session
            || (self.pane_exit_checkpoint_pending && !self.state.session_dirty)
        {
            return;
        }
        if let Some(thread) = self.session_save_thread.take() {
            let _ = thread.join();
        }
        // An empty in-memory session after a panic is far more likely a half-finished mutation than an intentional close, so never clear the saved file here.
        let SessionSaveJob::Save { snapshot, history } = self.capture_session_save_job() else {
            tracing::warn!(
                event = "persist.panic_save",
                subsystem = "persist",
                outcome = "skipped",
                "server panicked with no workspaces in memory; keeping the last saved session"
            );
            return;
        };
        let outcome =
            lock_session_writer(&self.session_writer).save_after_panic(&snapshot, history.as_ref());
        match outcome.error() {
            None => tracing::info!(
                event = "persist.panic_save",
                subsystem = "persist",
                outcome = "ok",
                workspaces = snapshot.workspaces.len(),
                "saved session after a server panic"
            ),
            Some(err) => tracing::error!(
                event = "persist.panic_save", subsystem = "persist", outcome = "error",
                err = %err, "could not save session after a server panic"
            ),
        }
    }
}

fn lock_session_writer(
    writer_lock: &std::sync::Mutex<crate::persist::SessionWriter>,
) -> std::sync::MutexGuard<'_, crate::persist::SessionWriter> {
    match writer_lock.lock() {
        Ok(writer) => writer,
        Err(poisoned) => {
            // The writer only holds a path and a flag, and every file operation is atomic, so a panic mid-save leaves nothing to repair.
            tracing::warn!("session writer was poisoned by an earlier panic; continuing to save");
            writer_lock.clear_poison();
            poisoned.into_inner()
        }
    }
}

fn run_session_save_job(
    job: SessionSaveJob,
    writer_lock: &std::sync::Mutex<crate::persist::SessionWriter>,
) -> SessionWriteOutcome {
    let mut writer = lock_session_writer(writer_lock);
    match job {
        SessionSaveJob::Clear => writer.clear(),
        SessionSaveJob::Save { snapshot, history } => writer.save(&snapshot, history.as_ref()),
    }
}
