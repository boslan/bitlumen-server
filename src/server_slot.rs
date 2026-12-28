//! The lifecycle of a server that a host starts and stops by calls that may race each other
//! (Android `EngineBridge.nativeStart` / `nativeStop`), kept free of JNI so it is tested on
//! every target.
#![forbid(unsafe_code)]
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

enum SlotState<T> {
    Idle,
    /// A start is running outside the lock; a stop sets the flag instead of finding nothing.
    Starting(Arc<AtomicBool>),
    Running(T),
}

/// Which server, if any, is up; a start registers itself before it waits or spawns.
pub(crate) struct ServerSlot<T> {
    state: Mutex<SlotState<T>>,
}

/// Proof that this caller owns the start in progress.
pub(crate) struct StartTicket {
    cancelled: Arc<AtomicBool>,
}

impl StartTicket {
    /// A stop arrived while this start was running.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Why a start was not begun.
pub(crate) enum StartRefused<R> {
    /// A server is up; carries what the caller read from it.
    Running(R),
    /// Another start is in progress.
    Starting,
}

impl<T> ServerSlot<T> {
    pub(crate) const fn new() -> Self {
        Self {
            state: Mutex::new(SlotState::Idle),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SlotState<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn begin_start<R>(
        &self,
        read_running: impl FnOnce(&T) -> R,
    ) -> Result<StartTicket, StartRefused<R>> {
        let mut state = self.lock();
        match &*state {
            SlotState::Running(server) => Err(StartRefused::Running(read_running(server))),
            SlotState::Starting(_) => Err(StartRefused::Starting),
            SlotState::Idle => {
                let cancelled = Arc::new(AtomicBool::new(false));
                *state = SlotState::Starting(cancelled.clone());
                Ok(StartTicket { cancelled })
            }
        }
    }

    /// Registers the started server; when a stop came in meanwhile, `stop` gets it instead
    /// (nobody else would stop it) and `false` is returned. `stop` runs before the slot reads
    /// Idle, so it can park the server's thread where the next start waits for it.
    pub(crate) fn finish_start(
        &self,
        ticket: &StartTicket,
        server: T,
        stop: impl FnOnce(T),
    ) -> bool {
        let mut state = self.lock();
        if ticket.is_cancelled() {
            stop(server);
            *state = SlotState::Idle;
            return false;
        }
        *state = SlotState::Running(server);
        true
    }

    /// The start failed; the slot is free again.
    pub(crate) fn abort_start(&self, _ticket: StartTicket) {
        *self.lock() = SlotState::Idle;
    }

    /// Hands the running server to `stop` (run before the slot reads Idle, as in
    /// `finish_start`), or cancels a start in progress. `true` when a server was stopped.
    pub(crate) fn stop_with(&self, stop: impl FnOnce(T)) -> bool {
        let mut state = self.lock();
        match std::mem::replace(&mut *state, SlotState::Idle) {
            SlotState::Running(server) => {
                stop(server);
                true
            }
            SlotState::Starting(cancelled) => {
                cancelled.store(true, Ordering::SeqCst);
                *state = SlotState::Starting(cancelled);
                false
            }
            SlotState::Idle => false,
        }
    }

    pub(crate) fn with_running<R>(&self, read: impl FnOnce(&T) -> R) -> Option<R> {
        match &*self.lock() {
            SlotState::Running(server) => Some(read(server)),
            _ => None,
        }
    }
}

/// Server threads asked to stop that have not ended yet.
///
/// A host that starts and stops the server in one process parks the thread here instead of
/// forgetting it, and waits on it before the next start, so two engines never run on one data
/// dir and one set of ports.
pub(crate) struct StoppingThreads {
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl StoppingThreads {
    pub(crate) const fn new() -> Self {
        Self {
            threads: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn park(&self, handle: JoinHandle<()>) {
        self.lock().push(handle);
    }

    /// Waits up to `timeout` for every parked thread to end; `true` when none is left.
    /// Threads stay listed while they run (so a concurrent caller sees them too), and the lock
    /// is held only to look, never while sleeping.
    pub(crate) fn wait_all(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let done: Vec<JoinHandle<()>> = {
                let mut threads = self.lock();
                let (done, alive) = std::mem::take(&mut *threads)
                    .into_iter()
                    .partition(|t| t.is_finished());
                *threads = alive;
                if threads.is_empty() {
                    drop(threads);
                    for handle in done {
                        let _ = handle.join();
                    }
                    return true;
                }
                done
            };
            for handle in done {
                let _ = handle.join();
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.threads.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn stop_during_start_hands_the_server_back_to_the_starter() {
        let slot: ServerSlot<u16> = ServerSlot::new();
        let ticket = slot.begin_start(|p| *p).ok().unwrap();
        assert!(matches!(
            slot.begin_start(|p| *p),
            Err(StartRefused::Starting)
        ));
        assert!(!slot.stop_with(|_| panic!("nothing to stop yet")));
        assert!(ticket.is_cancelled());
        let mut stopped = None;
        assert!(!slot.finish_start(&ticket, 8090, |p| stopped = Some(p)));
        assert_eq!(stopped, Some(8090), "the starter stops what it started");
        assert_eq!(slot.with_running(|p| *p), None);
        assert!(slot.begin_start(|p| *p).is_ok(), "the slot is free again");
    }

    #[test]
    fn started_server_is_reported_and_stopped_once() {
        let slot: ServerSlot<u16> = ServerSlot::new();
        let ticket = slot.begin_start(|p| *p).ok().unwrap();
        assert!(slot.finish_start(&ticket, 8090, |_| panic!("not cancelled")));
        assert!(matches!(
            slot.begin_start(|p| *p),
            Err(StartRefused::Running(8090))
        ));
        assert_eq!(slot.with_running(|p| *p), Some(8090));
        let mut stopped = None;
        assert!(slot.stop_with(|p| stopped = Some(p)));
        assert_eq!(stopped, Some(8090));
        assert!(!slot.stop_with(|_| panic!("stopped once")));

        let ticket = slot.begin_start(|p| *p).ok().unwrap();
        slot.abort_start(ticket);
        assert!(slot.begin_start(|p| *p).is_ok());
    }

    #[test]
    fn stopping_threads_block_a_restart_until_they_end() {
        let stopping = StoppingThreads::new();
        assert!(stopping.wait_all(Duration::ZERO));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        stopping.park(std::thread::spawn(move || {
            let _ = release_rx.recv();
        }));
        assert!(
            !stopping.wait_all(Duration::from_millis(60)),
            "a live stopping thread refuses the start"
        );
        // While one caller waits, the thread stays visible to a second caller (a start on
        // another thread), and parking is not blocked by the wait.
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| stopping.wait_all(Duration::from_millis(300)));
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                !stopping.wait_all(Duration::ZERO),
                "a concurrent caller still sees it"
            );
            stopping.park(std::thread::spawn(|| {}));
            assert!(!waiter.join().unwrap());
        });
        release_tx.send(()).unwrap();
        assert!(stopping.wait_all(Duration::from_secs(5)));
        assert!(stopping.wait_all(Duration::ZERO));
    }
}
