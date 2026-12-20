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
// and the loop returns. The vCPU thread holds an `ExitNotifier` that writes it
// when that thread ends, for any reason.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

/// Writes `exit_evt` when dropped.
///
/// The vCPU thread owns one. Dropping it is how the event loop learns that the
/// guest has stopped, whether the vCPU thread returned, failed, or panicked.
pub struct ExitNotifier(EventFd);

impl ExitNotifier {
    /// Wrap a handle to `exit_evt`.
    pub fn new(exit_evt: EventFd) -> Self {
        Self(exit_evt)
    }
}

impl Drop for ExitNotifier {
    fn drop(&mut self) {
        // The write fails only when the counter is already at its maximum, and
        // then the eventfd is readable anyway.
        let _ = self.0.write(1);
    }
}

/// The subscriber that stops the loop when `exit_evt` becomes readable.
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
/// # Panics
///
/// Panics if `exit_evt` cannot be registered with epoll, or if a subscriber
/// panics while registering.
pub fn spawn(exit_evt: EventFd, subscribers: Vec<Subscriber>) -> Result<JoinHandle<Result<()>>> {
    let mut event_loop = EventLoop::new(exit_evt)?;
    for subscriber in subscribers {
        event_loop.manager.add_subscriber(subscriber);
    }
    thread::Builder::new()
        .name("event-loop".to_owned())
        .spawn(move || event_loop.run())
        .context("Failed to spawn the event-loop thread")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use event_manager::{EventOps, EventSet, Events, MutEventSubscriber, SubscriberOps};
    use vmm_sys_util::eventfd::EventFd;

    use super::{EventLoop, ExitNotifier, exit_event, spawn};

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
        let handle = spawn(exit_evt.try_clone().unwrap(), Vec::new()).unwrap();
        exit_evt.write(1).unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn exit_evt_written_before_the_loop_starts_still_stops_it() {
        let exit_evt = exit_event().unwrap();
        exit_evt.write(1).unwrap();
        exit_evt.write(1).unwrap(); // A second signal is harmless.
        spawn(exit_evt, Vec::new())
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn a_dropped_notifier_stops_the_loop() {
        let exit_evt = exit_event().unwrap();
        let handle = spawn(exit_evt.try_clone().unwrap(), Vec::new()).unwrap();
        drop(ExitNotifier::new(exit_evt));
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_panicking_thread_still_stops_the_loop() {
        let exit_evt = exit_event().unwrap();
        let handle = spawn(exit_evt.try_clone().unwrap(), Vec::new()).unwrap();
        let notifier = ExitNotifier::new(exit_evt);
        let panicked = thread::spawn(move || {
            let _notifier = notifier;
            panic!("vCPU thread went wrong");
        });
        assert!(panicked.join().is_err());
        handle.join().unwrap().unwrap();
    }
}
