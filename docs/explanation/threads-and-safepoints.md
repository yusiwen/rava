# Threads, safepoints and Java monitors

## Question

How does a registered VM thread stop at a safepoint, how does a Java thread run and
synchronize, and where do thread-local values live?

## Entry points

- `Shared::register_thread`, `Shared::unregister_thread` and `Shared::registered_threads`
  are the registry seam in [`crates/vm/src/shared.rs`](../../crates/vm/src/shared.rs).
- `Shared::stop_the_world` and `SafepointGuard` request, await and release the stop.
- `Shared::init_thread_metadata`, `Shared::ensure_main_thread_metadata`,
  `Shared::thread_metadata`, the name/daemon/priority/lifecycle setters, the
  uncaught-handler slots and the inheritable-thread-local snapshot are the `Thread`
  metadata seam in the same file.
- `ThreadState::park_at_safepoint` is the per-thread acknowledgement in
  [`crates/vm/src/thread.rs`](../../crates/vm/src/thread.rs).
- `HeapGuard`, returned by `Shared::heap`, marks heap ownership per Rust thread for
  `Shared::check_no_locks_held`.
- `crates/interp/src/thread_runtime.rs` implements `Thread.start` and the runnable job;
  [`crates/vm/src/thread_natives.rs`](../../crates/vm/src/thread_natives.rs) owns the
  Thread and Object monitor natives.

## Flow

1. A real thread registers a unique id before it starts executing Java code. The registry
   owns the `Arc<ThreadState>`.
2. `stop_the_world` takes the registry lock, requests a park on every registered thread and
   waits until each has acknowledged.
3. At an instruction boundary the thread calls `park_at_safepoint`. A pending request sets
   `parked`, notifies the collector and blocks until `resume_park` clears the request.
4. Holding the registry lock for the guard's lifetime prevents a thread from registering or
   unregistering between the request and the acknowledgement.
5. Dropping the guard resumes every thread; the registry lock is released after the threads
   are told to continue.
6. `HeapGuard` and the tracked mutex/RwLock guards record their `SharedLock` on the current
   Rust thread and remove it on drop. `check_no_locks_held` reports only the current
   thread's guards.
7. `Thread.start` registers a new `ThreadState`, spawns an OS thread and runs the stored
   `Runnable` (or the Thread subclass's `run`) through the interpreter. Every started
   thread gets a completion signal (a finished flag and a `Condvar`); `join` waits on it,
   with an optional deadline, and only then joins the stored handle. A timed-out join
   leaves the handle in place, so a later `join` still waits correctly, and the signal
   outlives the thread so joining a finished thread returns immediately. `join()` and
   `join(0)` have no deadline; `join(long,int)` adds the nanosecond part. `isAlive` reads
   the live set.
8. `synchronized` uses a `Shared` monitor table: `monitor_enter` blocks while another
   thread owns the object, and `wait` releases it and reacquires after `notify`. Each
   `ThreadState` owns its `ThreadLocal` map and `Thread` object. `wait` records the
   object's notify generation while it still owns the monitor, releases the monitor,
   then waits on the generation with an optional timeout (`Condvar::wait_timeout`); a
   notification increments the generation, so a notify that races the timeout is not
   lost. On wake or timeout the waiter reacquires the monitor with its saved recursion
   count. A timed-out wait returns normally; `wait()` and `wait(0)` have no deadline.
9. `Thread.sleep` waits on a per-thread condition variable for its remaining timeout.
   `Thread.interrupt` sets the flag and notifies that variable, so the sleeper wakes
   promptly; the native clears the flag and throws a synthesized
   `java/lang/InterruptedException` through `VmError::Thrown`, which the caller's
   exception table catches.
10. A `Thread` constructor claims the object's identity in `Shared`'s metadata table: an
    id from the global counter, the name from the constructor argument (or the default
    `Thread-<id>`) and priority 5, non-daemon, `NEW`. `start` reuses that id for the
    `ThreadState` registration instead of allocating a second one, moves the record to
    `RUNNABLE` and marks the thread started/alive. The spawned job moves the record to
    `TERMINATED` before it signals completion, so a `join` that returns sees a stable
    `getState`. The table keeps the record after termination: `getId`, `getName`,
    `getPriority`, `getState` and `isDaemon` keep answering. `currentThread` on the main
    thread creates id 1, name `main`, `RUNNABLE`, already started, so `setDaemon` there
    throws `IllegalThreadStateException` as on the JDK.
11. `getState` maps the lifecycle record to the installed `Thread$State` constant.
    `Thread$State` itself declares no `toString`, so an explicit call resolves to
    `Enum.toString` (the constant name). `String.valueOf(Object)` and string
    concatenation take the object-text path instead; `object_text::resolve_text` treats
    an enum constant as its declaring class, so the same `Enum.toString` answers and the
    text is the constant name rather than the `ClassName@hex` structural shape.
12. The constructor also snapshots the constructing parent's `ThreadLocal` entries whose
    key class is `java/lang/InheritableThreadLocal` or a subclass (the walk uses
    `Shared::resolution_superclass`). For each key it calls `childValue(Object)`
    virtually, so a subclass transforms the value, and stores the `(key, value)` list in
    the child's metadata. `start` copies that list into the new `ThreadState` before it
    spawns the OS thread; a parent value changed after construction never reaches the
    child, and a plain `ThreadLocal` key is never copied.
13. When the job returns `VmError::Thrown`, the spawning thread's metadata is read for
    `getUncaughtExceptionHandler`, then `Shared`'s default slot. The chosen handler is
    invoked with the dying `Thread` object and the throwable through the ordinary
    `resolve_virtual` + `run_instance_method` path (or `invoke_sam` for a lambda). No
    metadata or default-handler lock is held across that Java call. With neither handler
    installed the runtime prints its report; a handler that throws is reported without a
    recursive dispatch. `Thread.setUncaughtExceptionHandler(null)` and
    `Thread.setDefaultUncaughtExceptionHandler(null)` clear the slots, and the getter
    returns null.

## Evidence

`cargo test -p rava-vm --test concurrent_foundation` exits 0 with five tests:

- concurrent heap allocation and class definition from four registered threads;
- stop-the-world waits for all three parked threads and resumes all of them;
- registered frame roots are visible and disappear after unregistration;
- a duplicate thread id is rejected until it unregisters;
- another thread holding the heap does not make the current thread's lock probe fail.

`cargo test -p rava-interp --test threads` exits 0 with twenty-four tests:

- parent and child `ThreadLocal` values stay isolated across `join`;
- two threads increment a `synchronized` counter 40,000 times with no lost update;
- `wait`/`notifyAll` wakes a blocked thread;
- `join(20)` against a 300 ms child returns in about 20 ms with `isAlive()` true, then
  `join(0)` completes it; `join(long,int)` plus a no-arg `join` behaves the same;
- `wait(20)` without a notify returns in about 20 ms, and `wait(0)` still blocks until a
  later notify;
- an interrupt flag stops a cooperative `yield` loop;
- an interrupt wakes a sleeping thread, whose `catch (InterruptedException)` runs in
  under 500 ms with `isInterrupted()` false afterwards;
- `Thread.sleep(5)` completes in milliseconds, not seconds;
- a child `currentThread` differs from the parent;
- a child reports `NEW` before `start`, `RUNNABLE` while it sleeps, and `TERMINATED` after
  `join`;
- `Thread.State.NEW.toString()`, `String.valueOf(Thread.State.NEW)` and concatenation all
  render `"NEW"`;
- a named worker keeps its name and id across termination, honours
  `setDaemon(true)`/`setPriority(7)`, and main is id 1 named `"main"` and `RUNNABLE`;
- `setDaemon` after `start` throws `IllegalThreadStateException`, on the child and on main;
- `setPriority(11)` throws `IllegalArgumentException` and leaves the default priority 5;
- a constructed, never-started `new Thread()` reports `NEW`, a default `Thread-` name and an
  id above main's; every public constructor records its name and runnable.
- a Java default handler runs exactly once for a child that throws `RuntimeException("boom")`,
  receives that child's name and the message, and is cleared afterwards;
- an instance handler runs and the default handler does not, for both a lambda handler and a
  named class implementing `Thread.UncaughtExceptionHandler`;
- `getUncaughtExceptionHandler`/`setUncaughtExceptionHandler` and the default pair set,
  replace and clear and return null when absent;
- an `InheritableThreadLocal` value snapshotted at construction reaches the child while the
  parent's later change does not, and a plain `ThreadLocal` is not inherited;
- an `InheritableThreadLocal` subclass that overrides `childValue` transforms the value the
  child sees.

## Boundaries

- M5.1 supplies the registry and cooperative parking seam; M5.2 adds real OS-thread
  execution, the basic Java `Thread` API, monitors and per-thread `ThreadLocal`.
- Every `check_no_locks_held` lock is tracked per Rust thread; side tables outside
  `SharedLock` are not part of the probe.
- A registered thread must poll `park_at_safepoint`; this is cooperative, not preemptive.
- There is no collector yet. `registered_roots` publishes a snapshot; reachability and
  enqueueing are M5.5.
- `interrupt` does not wake a thread blocked in `wait`/`join`; only `sleep` is
  interruptible.
- `getState` has no scheduler state to report: a blocked or waiting thread is `RUNNABLE`,
  and `BLOCKED`/`WAITING`/`TIMED_WAITING` are never produced.
- `setDaemon` records the flag; there is no daemon process-exit policy, so the VM does not
  stop when only daemon threads remain.
- Uncaught dispatch has no `ThreadGroup.uncaughtException` fallback; a handler that throws is
  reported instead of being re-dispatched.
- An inheritable value is snapshotted once per construction; there is no
  `ThreadLocal.ThreadLocalMap` representation, so the snapshot is a metadata list.
- Executors, latches, blocking queues and stack traces are later slices.

## Owners

- Decision: [ADR-0007](../adr/0007-concurrency-and-memory-model.md).
- Status and next slice: [PROJECT.md](../../PROJECT.md).
- Slice record: [M5.1](../slices/M5.md).
