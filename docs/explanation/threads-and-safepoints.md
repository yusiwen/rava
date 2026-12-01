# Threads and safepoints

## Question

How does a registered VM thread stop at a safepoint, and what keeps roots and heap
ownership coherent while it is stopped?

## Entry points

- `Shared::register_thread`, `Shared::unregister_thread` and `Shared::registered_threads`
  are the registry seam in [`crates/vm/src/shared.rs`](../../crates/vm/src/shared.rs).
- `Shared::stop_the_world` and `SafepointGuard` request, await and release the stop.
- `ThreadState::park_at_safepoint` is the per-thread acknowledgement in
  [`crates/vm/src/thread.rs`](../../crates/vm/src/thread.rs).
- `HeapGuard`, returned by `Shared::heap`, marks heap ownership per Rust thread for
  `Shared::check_no_locks_held`.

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
6. `HeapGuard` increments a thread-local heap count on acquisition and decrements it on
   drop. `check_no_locks_held` reports the heap only for the current thread.

## Evidence

`cargo test -p rava-vm --test concurrent_foundation` exits 0 with five tests:

- concurrent heap allocation and class definition from four registered threads;
- stop-the-world waits for all three parked threads and resumes all of them;
- registered frame roots are visible and disappear after unregistration;
- a duplicate thread id is rejected until it unregisters;
- another thread holding the heap does not make the current thread's lock probe fail.

## Boundaries

- M5.1 supplies the registry and cooperative parking seam; the real OS-thread execution,
  Java `Thread` API, monitors and `ThreadLocal` are M5.2.
- The heap probe is thread-local; the other `check_no_locks_held` locks still use
  `try_lock`, so their ownership-aware probe lands with the real thread model.
- A registered thread must poll `park_at_safepoint`; this is cooperative, not preemptive.
- There is no collector yet. `registered_roots` publishes a snapshot; reachability and
  enqueueing are M5.5.

## Owners

- Decision: [ADR-0007](../adr/0007-concurrency-and-memory-model.md).
- Status and next slice: [PROJECT.md](../../PROJECT.md).
- Slice record: [M5.1](../slices/M5.md).
