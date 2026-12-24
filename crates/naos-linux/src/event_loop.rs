// event_loop.rs
//
// The event-loop thread: an epoll loop that waits on file descriptors and
// calls the subscriber that owns whichever one becomes ready.
//
// KVM_RUN blocks the vCPU thread, so anything that has to wait on the host
// (stdin, a tap device, a guest's queue notification) waits here instead. The
// loop itself is rust-vmm's `event-manager`; this module adds the one thing
// every VM needs, which is a way to stop.
//
// Stopping works through `exit_evt`, an eventfd. Writing to it wakes the loop,
// and the loop returns.
//
// Pausing works through a second eventfd, in `LoopControl`. Its subscriber
// does not return until the pause is over, and while it has not returned the
// loop serves nothing: no queue, no device and no input.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow};
use event_manager::{EventManager, EventOps, EventSet, Events, MutEventSubscriber, SubscriberOps};
use vmm_sys_util::eventfd::EventFd;

/// How the loop holds a subscriber. A device is shared between this thread and
/// the vCPU thread, so each subscriber sits behind its own lock.
pub type Subscriber = Arc<Mutex<dyn MutEventSubscriber + Send>>;

/// Create the eventfd that stops the event loop.
///
/// Nonblocking, so that draining it can never stall the loop.
pub fn exit_event() -> Result<EventFd> {
    EventFd::new(libc::EFD_NONBLOCK).context("Failed to create the exit eventfd")
}

/// How the host pauses the event-loop thread, and how it learns that the
/// thread has stopped by itself.
pub struct LoopControl {
    /// Wakes the loop for a pause.
    pause_evt: EventFd,
    state: Mutex<LoopState>,
    /// Signalled when the state changes.
    changed: Condvar,
}

#[derive(Default)]
struct LoopState {
    /// The host wants the loop to wait.
    pause: bool,
    /// The loop is waiting.
    waiting: bool,
    /// The loop's thread has ended.
    ended: bool,
}

impl LoopControl {
    /// The control for one event loop.
    pub fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            pause_evt: EventFd::new(libc::EFD_NONBLOCK)
                .context("Failed to create the event loop's pause eventfd")?,
            state: Mutex::default(),
            changed: Condvar::new(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, LoopState> {
        // Three flags, each set in one step: right after a panic too.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stop the loop between two events, and return when it has stopped.
    ///
    /// Returns at once if the loop's thread has ended: nothing is then
    /// being served, which is what was asked for.
    pub fn pause(&self) {
        let mut state = self.state();
        state.pause = true;
        // The write fails only if the counter is at its maximum, and then
        // the loop is being woken anyway.
        let _ = self.pause_evt.write(1);
        while !state.waiting && !state.ended {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Let a paused loop go on.
    pub fn resume(&self) {
        self.state().pause = false;
        self.changed.notify_all();
    }

    /// On the loop's thread: wait for as long as a pause is wanted.
    fn wait_while_paused(&self) {
        let mut state = self.state();
        if !state.pause {
            return;
        }
        state.waiting = true;
        self.changed.notify_all();
        while state.pause {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.waiting = false;
    }
}

/// On the loop's thread, for as long as it runs. When it is dropped the
/// thread is ending: nobody must wait for it to pause, and if nobody asked
/// it to end, the host is told through `failed`.
struct LoopEnd {
    control: Arc<LoopControl>,
    failed: EventFd,
    /// Set when the loop returned because `exit_evt` was written.
    asked: bool,
}

impl Drop for LoopEnd {
    fn drop(&mut self) {
        self.control.state().ended = true;
        self.control.changed.notify_all();
        if !self.asked {
            let _ = self.failed.write(1);
        }
    }
}

/// Holds the loop still while a pause is wanted.
struct PauseSubscriber(Arc<LoopControl>);

impl MutEventSubscriber for PauseSubscriber {
    fn process(&mut self, _events: Events, _ops: &mut EventOps) {
        let _ = self.0.pause_evt.read();
        self.0.wait_while_paused();
    }

    fn init(&mut self, ops: &mut EventOps) {
        ops.add(Events::new(&self.0.pause_evt, EventSet::IN))
            .expect("failed to register the pause eventfd with epoll");
    }
}

struct ExitSubscriber {
    exit_evt: EventFd,
    stop: Arc<AtomicBool>,
}

impl MutEventSubscriber for ExitSubscriber {
    fn process(&mut self, _events: Events, _ops: &mut EventOps) {
        // Any event on this fd means stop, including an error. Drain the
        // counter so the fd does not stay readable.
        let _ = self.exit_evt.read();
        self.stop.store(true, Ordering::Release);
    }

    fn init(&mut self, ops: &mut EventOps) {
        // `init` cannot return an error. Without this registration the loop
        // could never stop, so there is nothing sensible to continue with.
        ops.add(Events::new(&self.exit_evt, EventSet::IN))
            .expect("failed to register exit_evt with epoll");
    }
}

/// The epoll loop and the flag that ends it.
struct EventLoop {
    manager: EventManager<Subscriber>,
    stop: Arc<AtomicBool>,
}

impl EventLoop {
    /// Build a loop that stops when `exit_evt` is written.
    fn new(exit_evt: EventFd) -> Result<Self> {
        let mut manager: EventManager<Subscriber> =
            EventManager::new().map_err(|e| anyhow!("Failed to create the event manager: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        manager.add_subscriber(Arc::new(Mutex::new(ExitSubscriber {
            exit_evt,
            stop: Arc::clone(&stop),
        })));
        Ok(Self { manager, stop })
    }

    /// Dispatch events until `exit_evt` is written.
    fn run(mut self) -> Result<()> {
        while !self.stop.load(Ordering::Acquire) {
            self.manager
                .run()
                .map_err(|e| anyhow!("Event loop failed: {e}"))?;
        }
        Ok(())
    }
}

/// Start the event loop on its own thread.
///
/// The loop serves `subscribers`, each of which registers its own file
/// descriptors, until `exit_evt` is written. The thread then returns `Ok`. It
/// returns an error if epoll fails.
///
/// `control` pauses the loop. If the thread ends without having been asked
/// to, on an error or a panic, it writes `failed`.
///
/// # Panics
///
/// Panics if `exit_evt` cannot be registered with epoll, or if a subscriber
/// panics while registering.
pub fn spawn(
    exit_evt: EventFd,
    subscribers: Vec<Subscriber>,
    control: Arc<LoopControl>,
    failed: EventFd,
) -> Result<JoinHandle<Result<()>>> {
    let mut event_loop = EventLoop::new(exit_evt)?;
    event_loop
        .manager
        .add_subscriber(Arc::new(Mutex::new(PauseSubscriber(Arc::clone(&control)))));
    for subscriber in subscribers {
        event_loop.manager.add_subscriber(subscriber);
    }
    thread::Builder::new()
        .name("event-loop".to_owned())
        .spawn(move || {
            let mut end = LoopEnd {
                control,
                failed,
                asked: false,
            };
            event_loop.run()?;
            end.asked = true;
            Ok(())
        })
        .context("Failed to spawn the event-loop thread")
}

/// Start an event loop that nobody pauses and whose failure nobody waits
/// for, for tests.
#[cfg(test)]
pub fn spawn_alone(
    exit_evt: EventFd,
    subscribers: Vec<Subscriber>,
) -> Result<JoinHandle<Result<()>>> {
    spawn(exit_evt, subscribers, LoopControl::new()?, exit_event()?)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use event_manager::{EventOps, EventSet, Events, MutEventSubscriber, SubscriberOps};
    use vmm_sys_util::eventfd::EventFd;

    use super::{EventLoop, LoopControl, exit_event, spawn, spawn_alone};

    /// Counts how often its eventfd became ready.
    struct Counter {
        evt: EventFd,
        calls: Arc<AtomicUsize>,
    }

    impl MutEventSubscriber for Counter {
        fn process(&mut self, _events: Events, _ops: &mut EventOps) {
            self.evt.read().unwrap();
            self.calls.fetch_add(1, Ordering::SeqCst);
        }

        fn init(&mut self, ops: &mut EventOps) {
            ops.add(Events::new(&self.evt, EventSet::IN)).unwrap();
        }
    }

    #[test]
    fn a_subscriber_runs_when_its_fd_is_signalled() {
        let mut event_loop = EventLoop::new(exit_event().unwrap()).unwrap();
        let evt = exit_event().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        event_loop
            .manager
            .add_subscriber(Arc::new(Mutex::new(Counter {
                evt: evt.try_clone().unwrap(),
                calls: Arc::clone(&calls),
            })));

        // Nothing is ready yet, so one pass dispatches nothing.
        assert_eq!(event_loop.manager.run_with_timeout(0).unwrap(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        evt.write(1).unwrap();
        assert_eq!(event_loop.manager.run_with_timeout(1000).unwrap(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // A device's event does not stop the loop.
        assert!(!event_loop.stop.load(Ordering::SeqCst));
    }

    #[test]
    fn writing_exit_evt_stops_the_thread() {
        let exit_evt = exit_event().unwrap();
        let handle = spawn_alone(exit_evt.try_clone().unwrap(), Vec::new()).unwrap();
        exit_evt.write(1).unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn exit_evt_written_before_the_loop_starts_still_stops_it() {
        let exit_evt = exit_event().unwrap();
        exit_evt.write(1).unwrap();
        exit_evt.write(1).unwrap(); // A second signal is harmless.
        spawn_alone(exit_evt, Vec::new())
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
    }

    // The loop serves nothing while it is paused, and what arrived
    // meanwhile is served when it goes on.
    #[test]
    fn a_paused_loop_serves_nothing_until_it_is_resumed() {
        let exit_evt = exit_event().unwrap();
        let evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let counter: super::Subscriber = Arc::new(Mutex::new(Counter {
            evt: evt.try_clone().unwrap(),
            calls: Arc::clone(&count),
        }));
        let control = LoopControl::new().unwrap();
        let handle = spawn(
            exit_evt.try_clone().unwrap(),
            vec![counter],
            Arc::clone(&control),
            exit_event().unwrap(),
        )
        .unwrap();

        control.pause();
        evt.write(1).unwrap();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(count.load(Ordering::Acquire), 0);
        // A second pause of a paused loop returns too.
        control.pause();

        control.resume();
        let deadline = Instant::now() + Duration::from_secs(5);
        while count.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline, "the event was never served");
            thread::sleep(Duration::from_millis(1));
        }

        exit_evt.write(1).unwrap();
        handle.join().unwrap().unwrap();
        // A loop that has ended is not waited for.
        control.pause();
    }

    // Asked to stop while paused, the loop stops once it is resumed: the
    // host resumes before it stops, and must not be left waiting.
    #[test]
    fn a_paused_loop_stops_when_resumed_after_being_asked() {
        let exit_evt = exit_event().unwrap();
        let control = LoopControl::new().unwrap();
        let handle = spawn(
            exit_evt.try_clone().unwrap(),
            Vec::new(),
            Arc::clone(&control),
            exit_event().unwrap(),
        )
        .unwrap();
        control.pause();
        exit_evt.write(1).unwrap();
        control.resume();
        handle.join().unwrap().unwrap();
    }

    // A loop that ends without being asked says so, and one that was asked
    // does not.
    #[test]
    fn a_loop_that_fails_tells_the_host_and_one_that_was_asked_does_not() {
        struct Panics(EventFd);
        impl MutEventSubscriber for Panics {
            fn process(&mut self, _events: Events, _ops: &mut EventOps) {
                panic!("a device went wrong");
            }
            fn init(&mut self, ops: &mut EventOps) {
                ops.add(Events::new(&self.0, EventSet::IN)).unwrap();
            }
        }

        let failed = exit_event().unwrap();
        let exit_evt = exit_event().unwrap();
        let handle = spawn(
            exit_evt.try_clone().unwrap(),
            Vec::new(),
            LoopControl::new().unwrap(),
            failed.try_clone().unwrap(),
        )
        .unwrap();
        exit_evt.write(1).unwrap();
        handle.join().unwrap().unwrap();
        assert!(failed.read().is_err());

        let evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let control = LoopControl::new().unwrap();
        let handle = spawn(
            exit_event().unwrap(),
            vec![Arc::new(Mutex::new(Panics(evt.try_clone().unwrap())))],
            Arc::clone(&control),
            failed.try_clone().unwrap(),
        )
        .unwrap();
        evt.write(1).unwrap();
        assert!(handle.join().is_err());
        assert_eq!(failed.read().unwrap(), 1);
        // And nobody waits for it to pause.
        control.pause();
    }
}
