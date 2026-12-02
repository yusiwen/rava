//! Per-thread state, the safepoint handshake and the frame-root stack.
//!
//! `Shared` holds no thread-local state. The collector asks a thread to stop by
//! setting its safepoint flag; the interpreter polls it at instruction boundaries.
//! Every active Java frame owns a [`FrameRootsGuard`], so a thread can report the
//! references held by all of its frames, including nested `invokestatic` frames.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::heap::ObjRef;
use crate::value::Value;

#[derive(Debug)]
struct FrameRoots {
    id: u64,
    roots: Vec<ObjRef>,
}

/// Why a monitor operation could not be performed.
///
/// The JVM throws `NullPointerException` or `IllegalMonitorStateException`; this slice
/// has no exception-object synthesis, so the interpreter reports a typed error instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorError {
    /// `monitorenter`/`monitorexit` named the null reference.
    Null,
    /// The executing thread does not own the monitor it tried to exit.
    NotOwned,
}

/// One monitor the executing thread owns and its reentrancy count.
#[derive(Debug, Clone, Copy)]
struct MonitorEntry {
    object: ObjRef,
    count: usize,
}

#[derive(Debug, Default)]
struct SafepointPause {
    requested: bool,
    parked: bool,
}

#[derive(Debug)]
pub struct ThreadState {
    id: u64,
    requests: AtomicU64,
    handled: AtomicU64,
    polls: AtomicU64,
    next_frame: AtomicU64,
    frames: Mutex<Vec<FrameRoots>>,
    monitors: Mutex<Vec<MonitorEntry>>,
    pause: Mutex<SafepointPause>,
    pause_signal: Condvar,
    thread_object: Mutex<Option<ObjRef>>,
    thread_locals: Mutex<HashMap<ObjRef, Value>>,
    interrupted: AtomicBool,
    sleep_lock: Mutex<()>,
    sleep_signal: Condvar,
}

impl ThreadState {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            requests: AtomicU64::new(0),
            handled: AtomicU64::new(0),
            polls: AtomicU64::new(0),
            next_frame: AtomicU64::new(0),
            frames: Mutex::new(Vec::new()),
            monitors: Mutex::new(Vec::new()),
            pause: Mutex::new(SafepointPause::default()),
            pause_signal: Condvar::new(),
            thread_object: Mutex::new(None),
            thread_locals: Mutex::new(HashMap::new()),
            interrupted: AtomicBool::new(false),
            sleep_lock: Mutex::new(()),
            sleep_signal: Condvar::new(),
        }
    }

    /// Set this thread's interrupt flag and wake it if it is sleeping.
    ///
    /// The sleep lock is taken before the notification so a sleeper cannot observe the
    /// flag, start waiting and then miss the wake-up: either it sees the flag at its
    /// check, or this call reaches the notification only after the sleeper is waiting.
    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::SeqCst);
        let _guard = self.sleep_lock.lock().expect("sleep lock poisoned");
        self.sleep_signal.notify_all();
    }

    /// Read this thread's interrupt flag.
    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    /// Read and clear this thread's interrupt flag.
    pub fn take_interrupted(&self) -> bool {
        self.interrupted.swap(false, Ordering::SeqCst)
    }

    /// Sleep for `duration`, returning early when this thread is interrupted.
    ///
    /// Returns `true` when the interrupt flag was set, leaving it set so the caller can
    /// clear it with [`Self::take_interrupted`] as it delivers `InterruptedException`.
    /// A zero duration yields instead of waiting, matching `Thread.sleep(0, 0)`.
    pub fn sleep(&self, duration: Duration) -> bool {
        if duration.is_zero() {
            std::thread::yield_now();
            return self.is_interrupted();
        }
        let mut guard = self.sleep_lock.lock().expect("sleep lock poisoned");
        if self.is_interrupted() {
            return true;
        }
        let start = Instant::now();
        let mut remaining = duration;
        loop {
            let (next, timed_out) = self
                .sleep_signal
                .wait_timeout(guard, remaining)
                .expect("sleep lock poisoned");
            guard = next;
            if self.is_interrupted() {
                return true;
            }
            if timed_out.timed_out() {
                return false;
            }
            // A spurious wake-up does not shorten the sleep: wait out what is left.
            let Some(left) = duration.checked_sub(start.elapsed()) else {
                return false;
            };
            if left.is_zero() {
                return false;
            }
            remaining = left;
        }
    }

    /// The `java.lang.Thread` object for this VM thread.
    pub fn thread_object(&self) -> Option<ObjRef> {
        *self
            .thread_object
            .lock()
            .expect("thread-object lock poisoned")
    }

    /// Associate this VM thread with its `java.lang.Thread` object.
    pub fn set_thread_object(&self, reference: ObjRef) {
        *self
            .thread_object
            .lock()
            .expect("thread-object lock poisoned") = Some(reference);
    }

    /// The value stored in a `ThreadLocal`, if it was set for this thread.
    pub fn thread_local(&self, reference: ObjRef) -> Option<Value> {
        self.thread_locals
            .lock()
            .expect("thread-local lock poisoned")
            .get(&reference)
            .copied()
    }

    /// Store a value in a `ThreadLocal` for this thread.
    pub fn set_thread_local(&self, reference: ObjRef, value: Value) {
        self.thread_locals
            .lock()
            .expect("thread-local lock poisoned")
            .insert(reference, value);
    }

    /// Remove a `ThreadLocal`'s value for this thread.
    pub fn remove_thread_local(&self, reference: ObjRef) {
        self.thread_locals
            .lock()
            .expect("thread-local lock poisoned")
            .remove(&reference);
    }

    /// Every `(key, value)` pair in this thread's `ThreadLocal` map.
    ///
    /// The entries are copied out under the lock, so a caller may run Java
    /// (`InheritableThreadLocal.childValue`) while iterating the snapshot.
    pub fn thread_local_entries(&self) -> Vec<(ObjRef, Value)> {
        self.thread_locals
            .lock()
            .expect("thread-local lock poisoned")
            .iter()
            .map(|(reference, value)| (*reference, *value))
            .collect()
    }

    /// The references retained by this thread's object and thread-local values.
    pub fn thread_local_roots(&self) -> Vec<ObjRef> {
        let mut roots = Vec::new();
        if let Some(reference) = self.thread_object() {
            if !reference.is_null() {
                roots.push(reference);
            }
        }
        for value in self
            .thread_locals
            .lock()
            .expect("thread-local lock poisoned")
            .values()
        {
            if let Value::Ref(reference) = value {
                if !reference.is_null() {
                    roots.push(*reference);
                }
            }
        }
        roots
    }

    /// Ask this thread to park at its next safepoint.
    ///
    /// The request is separate from [`Self::request_safepoint`], which is the interpreter's
    /// polling handshake. A collector uses this method together with
    /// [`Shared::stop_the_world`](crate::Shared::stop_the_world), which waits until every
    /// registered thread has entered [`Self::park_at_safepoint`].
    pub fn request_park(&self) {
        self.pause
            .lock()
            .expect("safepoint park lock poisoned")
            .requested = true;
    }

    /// Park at a safepoint if a stop-the-world request is pending.
    ///
    /// Returns `false` when no request is pending, so an interpreter can call this at an
    /// instruction boundary without blocking. When a request is pending, this publishes
    /// `parked` and waits until the collector resumes the world.
    pub fn park_at_safepoint(&self) -> bool {
        let mut state = self.pause.lock().expect("safepoint park lock poisoned");
        if !state.requested {
            return false;
        }
        state.parked = true;
        self.pause_signal.notify_all();
        while state.requested {
            state = self
                .pause_signal
                .wait(state)
                .expect("safepoint park lock poisoned");
        }
        state.parked = false;
        self.pause_signal.notify_all();
        true
    }

    /// Wait until this thread is parked at a requested safepoint.
    pub fn wait_until_parked(&self) {
        let mut state = self.pause.lock().expect("safepoint park lock poisoned");
        while !state.parked {
            state = self
                .pause_signal
                .wait(state)
                .expect("safepoint park lock poisoned");
        }
    }

    /// Release a parked thread and clear the stop-the-world request.
    pub fn resume_park(&self) {
        let mut state = self.pause.lock().expect("safepoint park lock poisoned");
        state.requested = false;
        state.parked = false;
        self.pause_signal.notify_all();
    }

    /// Whether the thread is currently parked at a safepoint.
    pub fn is_parked(&self) -> bool {
        self.pause
            .lock()
            .expect("safepoint park lock poisoned")
            .parked
    }

    /// Enter `reference`'s monitor, incrementing its reentrancy count.
    ///
    /// M2 is single-threaded, so entering cannot block: ownership and the count are
    /// recorded so a matching `monitorexit` and a later M5 lock implementation keep the
    /// same observable state. A null reference is [`MonitorError::Null`].
    pub fn monitor_enter(&self, reference: ObjRef) -> Result<(), MonitorError> {
        if reference.is_null() {
            return Err(MonitorError::Null);
        }
        let mut monitors = self.monitors.lock().expect("monitor lock poisoned");
        if let Some(entry) = monitors.iter_mut().find(|entry| entry.object == reference) {
            entry.count += 1;
        } else {
            monitors.push(MonitorEntry {
                object: reference,
                count: 1,
            });
        }
        Ok(())
    }

    /// Leave `reference`'s monitor, decrementing its reentrancy count.
    ///
    /// The reference must be owned by this thread. Exiting a monitor this thread does not
    /// own is [`MonitorError::NotOwned`], the condition the JVM reports as
    /// `IllegalMonitorStateException`.
    pub fn monitor_exit(&self, reference: ObjRef) -> Result<(), MonitorError> {
        if reference.is_null() {
            return Err(MonitorError::Null);
        }
        let mut monitors = self.monitors.lock().expect("monitor lock poisoned");
        let Some(position) = monitors.iter().position(|entry| entry.object == reference) else {
            return Err(MonitorError::NotOwned);
        };
        if monitors[position].count > 1 {
            monitors[position].count -= 1;
        } else {
            monitors.remove(position);
        }
        Ok(())
    }

    /// The objects whose monitors this thread currently owns, innermost last.
    ///
    /// A held monitor keeps its object alive, so [`crate::Shared::roots`] enumerates these
    /// alongside the frame roots.
    pub fn monitor_roots(&self) -> Vec<ObjRef> {
        self.monitors
            .lock()
            .expect("monitor lock poisoned")
            .iter()
            .map(|entry| entry.object)
            .collect()
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Request a safepoint. Requests are counted rather than latched in a bool, so a
    /// request that arrives while the previous one is being published is not lost.
    pub fn request_safepoint(&self) {
        self.requests.fetch_add(1, Ordering::SeqCst);
    }

    /// Is a safepoint requested but not yet acknowledged?
    pub fn safepoint_requested(&self) -> bool {
        self.requests.load(Ordering::SeqCst) != self.handled.load(Ordering::SeqCst)
    }

    /// Count one instruction-boundary poll.
    pub fn note_poll(&self) {
        self.polls.fetch_add(1, Ordering::Relaxed);
    }

    /// Poll one instruction boundary. When a request is pending, `publish` runs
    /// before the request is acknowledged, so a collector can never observe the
    /// acknowledgement with the previous epoch's root snapshot. Returns true when a
    /// request was handled.
    pub fn poll_with(&self, publish: impl FnOnce()) -> bool {
        self.note_poll();
        let request = self.requests.load(Ordering::SeqCst);
        if request == self.handled.load(Ordering::SeqCst) {
            return false;
        }
        publish();
        // Acknowledge only the request observed before publishing. A newer request
        // (requests > handled) stays pending for the next poll.
        self.handled.fetch_max(request, Ordering::SeqCst);
        true
    }

    /// Poll at an instruction boundary without publishing a root snapshot. Returns
    /// true once per request. The interpreter uses [`Self::poll_with`] instead, so
    /// the snapshot is published before the request is acknowledged.
    pub fn poll_safepoint(&self) -> bool {
        self.poll_with(|| {})
    }

    pub fn polls(&self) -> u64 {
        self.polls.load(Ordering::Relaxed)
    }

    /// Register a new frame's root slot. The interpreter calls this on method entry
    /// and drops the returned guard when the frame returns, including on an error
    /// path (RAII), so a nested frame never leaves its roots behind.
    pub fn enter_frame(&self) -> FrameRootsGuard<'_> {
        let frame = self.next_frame.fetch_add(1, Ordering::Relaxed);
        self.frames
            .lock()
            .expect("frame root lock poisoned")
            .push(FrameRoots {
                id: frame,
                roots: Vec::new(),
            });
        FrameRootsGuard {
            thread: self,
            frame,
        }
    }

    /// The roots published by every active frame, outermost first. Null handles are
    /// never registered; duplicates across frames are preserved.
    pub fn frame_roots(&self) -> Vec<ObjRef> {
        self.frames
            .lock()
            .expect("frame root lock poisoned")
            .iter()
            .flat_map(|frame| frame.roots.iter().copied())
            .collect()
    }

    /// Number of active frames: one per registered [`FrameRootsGuard`].
    pub fn frame_depth(&self) -> usize {
        self.frames.lock().expect("frame root lock poisoned").len()
    }
}

/// The root slot of one active frame.
///
/// The guard removes the slot when dropped. A frame publishes a fresh snapshot of
/// its roots at each safepoint request and before every Java or native call.
#[derive(Debug)]
pub struct FrameRootsGuard<'a> {
    thread: &'a ThreadState,
    frame: u64,
}

impl FrameRootsGuard<'_> {
    /// Replace this frame's published roots with `roots`, skipping null handles.
    pub fn publish(&self, roots: &[ObjRef]) {
        let mut frames = self.thread.frames.lock().expect("frame root lock poisoned");
        let Some(slot) = frames.iter_mut().find(|slot| slot.id == self.frame) else {
            return;
        };
        slot.roots.clear();
        slot.roots
            .extend(roots.iter().copied().filter(|root| !root.is_null()));
    }
}

impl Drop for FrameRootsGuard<'_> {
    fn drop(&mut self) {
        let mut frames = self.thread.frames.lock().expect("frame root lock poisoned");
        if let Some(position) = frames.iter().position(|slot| slot.id == self.frame) {
            frames.remove(position);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safepoint_is_reported_once_per_request() {
        let thread = ThreadState::new(1);
        assert!(!thread.poll_safepoint());
        thread.request_safepoint();
        assert!(thread.poll_safepoint());
        assert!(!thread.poll_safepoint());
        assert_eq!(thread.polls(), 3);
    }

    #[test]
    fn frame_guards_form_a_nested_root_stack() {
        let thread = ThreadState::new(2);
        let outer = thread.enter_frame();
        outer.publish(&[ObjRef::new(1, 0), ObjRef::NULL]);
        let inner = thread.enter_frame();
        inner.publish(&[ObjRef::new(2, 0)]);

        assert_eq!(thread.frame_depth(), 2);
        assert_eq!(
            thread.frame_roots(),
            vec![ObjRef::new(1, 0), ObjRef::new(2, 0)]
        );

        drop(inner);
        assert_eq!(thread.frame_roots(), vec![ObjRef::new(1, 0)]);
        drop(outer);
        assert!(thread.frame_roots().is_empty());
    }
}
