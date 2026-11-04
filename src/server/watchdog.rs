//! Detects a server main loop that stopped making progress. A hung loop can neither save nor answer requests, so the watchdog reports it, lets API callers fail fast, and lets an explicit stop end the process.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Silence after which the loop counts as hung. A healthy loop wakes at least every 250 ms.
pub(crate) const HANG_THRESHOLD: Duration = Duration::from_secs(30);
/// How long a stop request waits on a hung loop before the process exits without it.
const STOP_GRACE: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

const PHASE_RUNNING: u8 = 0;
const PHASE_LONG_OPERATION: u8 = 1;
const PHASE_SHUTTING_DOWN: u8 = 2;

static REGISTERED: OnceLock<Arc<LoopHeartbeat>> = OnceLock::new();

/// Progress marker the main loop updates on every iteration.
pub(crate) struct LoopHeartbeat {
    origin: Instant,
    last_beat_ms: AtomicU64,
    phase: AtomicU8,
}

impl LoopHeartbeat {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            origin: Instant::now(),
            last_beat_ms: AtomicU64::new(0),
            phase: AtomicU8::new(PHASE_RUNNING),
        })
    }

    pub(crate) fn beat(&self) {
        self.beat_at(Instant::now());
    }

    fn beat_at(&self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.origin).as_millis();
        self.last_beat_ms.store(
            u64::try_from(elapsed).unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    /// Mark work that blocks the loop on purpose, such as a live handoff. The loop does not count as hung until the guard drops.
    pub(crate) fn long_operation(self: &Arc<Self>) -> LongOperation {
        self.phase.store(PHASE_LONG_OPERATION, Ordering::Release);
        LongOperation(Arc::clone(self))
    }

    /// The loop has finished; shutdown may take a while and is not watched.
    pub(crate) fn shutting_down(&self) {
        self.phase.store(PHASE_SHUTTING_DOWN, Ordering::Release);
    }

    /// How long the loop has gone without a beat, or `None` while it is in an exempt phase.
    pub(crate) fn stalled_for(&self, now: Instant) -> Option<Duration> {
        if self.phase.load(Ordering::Acquire) != PHASE_RUNNING {
            return None;
        }
        let last_beat =
            self.origin + Duration::from_millis(self.last_beat_ms.load(Ordering::Acquire));
        Some(now.saturating_duration_since(last_beat))
    }
}

pub(crate) struct LongOperation(Arc<LoopHeartbeat>);

impl Drop for LongOperation {
    fn drop(&mut self) {
        self.0.beat();
        let _ = self.0.phase.compare_exchange(
            PHASE_LONG_OPERATION,
            PHASE_RUNNING,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// The heartbeat of this process's server loop, once its watchdog has started.
pub(crate) fn registered_heartbeat() -> Option<&'static LoopHeartbeat> {
    REGISTERED.get().map(Arc::as_ref)
}

#[derive(Debug, PartialEq, Eq)]
enum WatchdogAction {
    None,
    ReportHang(Duration),
    ReportRecovered(Duration),
    ForceExit(Duration),
}

#[derive(Default)]
struct WatchdogState {
    reported_hang: Option<Duration>,
    stop_seen_at: Option<Instant>,
}

impl WatchdogState {
    fn evaluate(
        &mut self,
        now: Instant,
        stalled: Option<Duration>,
        stop_requested: bool,
    ) -> WatchdogAction {
        if stop_requested {
            self.stop_seen_at.get_or_insert(now);
        }
        if let (Some(stop_seen_at), Some(stalled)) = (self.stop_seen_at, stalled) {
            if now.saturating_duration_since(stop_seen_at) >= STOP_GRACE && stalled >= STOP_GRACE {
                return WatchdogAction::ForceExit(stalled);
            }
        }
        match (
            stalled.filter(|stalled| *stalled >= HANG_THRESHOLD),
            self.reported_hang,
        ) {
            (Some(stalled), None) => {
                self.reported_hang = Some(stalled);
                WatchdogAction::ReportHang(stalled)
            }
            (None, Some(reported)) => {
                self.reported_hang = None;
                WatchdogAction::ReportRecovered(reported)
            }
            _ => WatchdogAction::None,
        }
    }
}

/// Watches the loop until dropped.
pub(crate) struct Watchdog {
    running: Arc<AtomicBool>,
}

impl Watchdog {
    pub(crate) fn start(
        heartbeat: Arc<LoopHeartbeat>,
        stop: crate::server::shutdown::ServerStop,
    ) -> Self {
        let _ = REGISTERED.set(Arc::clone(&heartbeat));
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = Arc::clone(&running);
        let spawned = std::thread::Builder::new()
            .name("herdr-watchdog".into())
            .spawn(move || {
                let mut state = WatchdogState::default();
                while thread_running.load(Ordering::Acquire) {
                    std::thread::sleep(CHECK_INTERVAL);
                    let now = Instant::now();
                    let action =
                        state.evaluate(now, heartbeat.stalled_for(now), stop.is_requested());
                    report(action);
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(err = %err, "failed to start the server watchdog");
        }
        Self { running }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
    }
}

fn report(action: WatchdogAction) {
    match action {
        WatchdogAction::None => {}
        WatchdogAction::ReportHang(stalled) => tracing::error!(
            event = "server.watchdog",
            subsystem = "server",
            outcome = "hung",
            stalled_secs = stalled.as_secs(),
            "server main loop stopped responding"
        ),
        WatchdogAction::ReportRecovered(stalled) => tracing::info!(
            event = "server.watchdog",
            subsystem = "server",
            outcome = "recovered",
            stalled_secs = stalled.as_secs(),
            "server main loop is responding again"
        ),
        WatchdogAction::ForceExit(stalled) => {
            tracing::error!(
                event = "server.watchdog",
                subsystem = "server",
                outcome = "forced_exit",
                stalled_secs = stalled.as_secs(),
                "stop requested while the server main loop is hung; exiting without a final save"
            );
            crate::logging::shutdown("server");
            std::process::exit(1);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LoopReplyError {
    Disconnected,
    Unresponsive(Duration),
}

/// Wait for the main loop's reply to an API request. Instead of waiting forever, give up once the loop is known to be hung.
pub(crate) fn wait_for_loop_reply<T>(
    reply: &std::sync::mpsc::Receiver<T>,
    heartbeat: Option<&LoopHeartbeat>,
) -> Result<T, LoopReplyError> {
    wait_for_loop_reply_every(reply, heartbeat, CHECK_INTERVAL)
}

fn wait_for_loop_reply_every<T>(
    reply: &std::sync::mpsc::Receiver<T>,
    heartbeat: Option<&LoopHeartbeat>,
    check_interval: Duration,
) -> Result<T, LoopReplyError> {
    let Some(heartbeat) = heartbeat else {
        return reply.recv().map_err(|_| LoopReplyError::Disconnected);
    };
    loop {
        match reply.recv_timeout(check_interval) {
            Ok(value) => return Ok(value),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(LoopReplyError::Disconnected)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Some(stalled) = heartbeat
                    .stalled_for(Instant::now())
                    .filter(|stalled| *stalled >= HANG_THRESHOLD)
                {
                    return Err(LoopReplyError::Unresponsive(stalled));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heartbeat_beaten_at(beat: Instant) -> Arc<LoopHeartbeat> {
        let heartbeat = Arc::new(LoopHeartbeat {
            origin: beat - Duration::from_secs(1),
            last_beat_ms: AtomicU64::new(0),
            phase: AtomicU8::new(PHASE_RUNNING),
        });
        heartbeat.beat_at(beat);
        heartbeat
    }

    #[test]
    fn heartbeat_measures_silence_and_exempts_long_operations_and_shutdown() {
        let beat = Instant::now();
        let heartbeat = heartbeat_beaten_at(beat);
        let later = beat + Duration::from_secs(45);
        assert_eq!(heartbeat.stalled_for(later), Some(Duration::from_secs(45)));

        let operation = heartbeat.long_operation();
        assert_eq!(heartbeat.stalled_for(later), None);
        drop(operation);
        let resumed = heartbeat.stalled_for(Instant::now()).unwrap();
        assert!(
            resumed < Duration::from_secs(1),
            "ending a long operation counts as a beat"
        );

        heartbeat.shutting_down();
        assert_eq!(heartbeat.stalled_for(later), None);
    }

    #[test]
    fn watchdog_reports_a_hang_once_and_its_recovery() {
        let mut state = WatchdogState::default();
        let now = Instant::now();
        assert_eq!(
            state.evaluate(now, Some(Duration::from_secs(5)), false),
            WatchdogAction::None
        );
        assert_eq!(
            state.evaluate(now, Some(HANG_THRESHOLD), false),
            WatchdogAction::ReportHang(HANG_THRESHOLD)
        );
        assert_eq!(
            state.evaluate(now, Some(HANG_THRESHOLD * 2), false),
            WatchdogAction::None,
            "one report per hang"
        );
        assert_eq!(
            state.evaluate(now, Some(Duration::from_millis(100)), false),
            WatchdogAction::ReportRecovered(HANG_THRESHOLD)
        );
    }

    #[test]
    fn stop_forces_an_exit_only_after_the_grace_on_a_stalled_loop() {
        let mut state = WatchdogState::default();
        let stop_at = Instant::now();
        let stalled = Some(Duration::from_secs(120));
        assert_ne!(
            state.evaluate(stop_at, stalled, true),
            WatchdogAction::ForceExit(Duration::from_secs(120)),
            "a stop request first gets its grace period"
        );
        assert_eq!(
            state.evaluate(stop_at + STOP_GRACE, stalled, true),
            WatchdogAction::ForceExit(Duration::from_secs(120))
        );

        let mut healthy = WatchdogState::default();
        assert_eq!(
            healthy.evaluate(
                stop_at + STOP_GRACE * 3,
                Some(Duration::from_millis(200)),
                true
            ),
            WatchdogAction::None,
            "a responsive loop handles the stop itself"
        );
        let mut shutting_down = WatchdogState::default();
        shutting_down.evaluate(stop_at, None, true);
        assert_eq!(
            shutting_down.evaluate(stop_at + STOP_GRACE * 3, None, true),
            WatchdogAction::None,
            "shutdown is exempt even when it is slow"
        );
    }

    #[test]
    fn loop_reply_wait_fails_fast_only_when_the_loop_is_hung() {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<&str>();
        let hung = heartbeat_beaten_at(Instant::now() - HANG_THRESHOLD - Duration::from_secs(1));
        assert!(matches!(
            wait_for_loop_reply_every(&reply_rx, Some(&hung), Duration::from_millis(5)),
            Err(LoopReplyError::Unresponsive(stalled)) if stalled >= HANG_THRESHOLD
        ));

        let healthy = LoopHeartbeat::new();
        healthy.beat();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            reply_tx.send("reply").unwrap();
        });
        assert_eq!(
            wait_for_loop_reply_every(&reply_rx, Some(&healthy), Duration::from_millis(5)),
            Ok("reply"),
            "a slow reply from a healthy loop is still awaited"
        );
        sender.join().unwrap();
        assert_eq!(
            wait_for_loop_reply_every(&reply_rx, Some(&healthy), Duration::from_millis(5)),
            Err(LoopReplyError::Disconnected)
        );
    }
}
