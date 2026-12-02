//! Real `java.lang.Thread.start` for M5.2.
//!
//! The VM's Thread natives still own the object state (`currentThread`, ids, `ThreadLocal`);
//! this module owns every public constructor and the start/join/isAlive methods that need
//! to run a `Runnable` on a new OS thread. A constructor claims the thread's id and
//! default name in `Shared`'s metadata table, and `start` reuses that id instead of
//! allocating a second one. The spawned task uses the same interpreter entry point as any
//! other Java call, with its own registered [`ThreadState`].

use std::sync::Arc;
use std::time::Duration;

use rava_vm::{HeapObject, LoaderId, ObjRef, Shared, ThreadLifecycle, ThreadState, Value, VmError};

use crate::collection_equality::interp_to_vm;
use crate::lambda::invoke_sam;
use crate::{resolve_virtual, run_instance_method};

const THREAD_CLASS: &str = "java/lang/Thread";

pub fn register_natives(shared: &Shared) {
    // Every public `Thread` constructor claims the id and records the name (and the
    // `Runnable`, when the descriptor has one) before the object is observable.
    for (descriptor, function) in [
        ("()V", thread_construct as rava_vm::NativeFn),
        ("(Ljava/lang/Runnable;)V", thread_construct_runnable),
        ("(Ljava/lang/String;)V", thread_construct_named),
        (
            "(Ljava/lang/Runnable;Ljava/lang/String;)V",
            thread_construct_runnable_named,
        ),
        (
            "(Ljava/lang/ThreadGroup;Ljava/lang/Runnable;)V",
            thread_construct_group_runnable,
        ),
        (
            "(Ljava/lang/ThreadGroup;Ljava/lang/String;)V",
            thread_construct_group_named,
        ),
        (
            "(Ljava/lang/ThreadGroup;Ljava/lang/Runnable;Ljava/lang/String;)V",
            thread_construct_group_runnable_named,
        ),
    ] {
        shared.register_native(THREAD_CLASS, "<init>", descriptor, function);
    }
    shared.register_native(THREAD_CLASS, "start", "()V", thread_start);
    shared.register_native(THREAD_CLASS, "join", "()V", thread_join);
    shared.register_native(THREAD_CLASS, "join", "(J)V", thread_join);
    shared.register_native(THREAD_CLASS, "join", "(JI)V", thread_join);
    shared.register_native(THREAD_CLASS, "isAlive", "()Z", thread_is_alive);
}

/// Record a constructor's runnable (if any) and claim the thread's identity.
fn init_thread(shared: &Shared, receiver: ObjRef, runnable: Option<Value>, name: Option<String>) {
    if let Some(runnable) = runnable {
        shared.set_thread_runnable(receiver, runnable);
    }
    shared.init_thread_metadata(receiver, name);
}

/// The `String` constructor argument at `index`, copied out of the heap.
fn argument_name(shared: &Shared, args: &[Value], index: usize) -> Option<String> {
    match args.get(index).copied() {
        Some(Value::Ref(reference)) if !reference.is_null() => {
            let heap = shared.heap();
            heap.string(reference).ok().map(str::to_owned)
        }
        _ => None,
    }
}

fn thread_construct(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(shared, receiver, None, None);
    Ok(None)
}

fn thread_construct_runnable(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(shared, receiver, args.first().copied(), None);
    Ok(None)
}

fn thread_construct_named(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(shared, receiver, None, argument_name(shared, args, 0));
    Ok(None)
}

fn thread_construct_runnable_named(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(
        shared,
        receiver,
        args.first().copied(),
        argument_name(shared, args, 1),
    );
    Ok(None)
}

fn thread_construct_group_runnable(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(shared, receiver, args.get(1).copied(), None);
    Ok(None)
}

fn thread_construct_group_named(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(shared, receiver, None, argument_name(shared, args, 1));
    Ok(None)
}

fn thread_construct_group_runnable_named(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(
        shared,
        receiver,
        args.get(1).copied(),
        argument_name(shared, args, 2),
    );
    Ok(None)
}

fn thread_start(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    if shared.is_thread_started(receiver) {
        return Err(VmError::Native(
            "Thread.start called on an already started thread".to_owned(),
        ));
    }
    // The id was claimed by the constructor; a direct allocation (the `currentThread`
    // path aside) still gets a record rather than a second id.
    let metadata = shared
        .thread_metadata(receiver)
        .unwrap_or_else(|| shared.init_thread_metadata(receiver, None));
    let shared = shared.self_arc().ok_or_else(|| {
        VmError::Native("Thread.start requires an Arc<Shared> runtime".to_owned())
    })?;
    let thread = shared.register_thread(metadata.id())?;
    thread.set_thread_object(receiver);
    shared.set_thread_state(receiver, Arc::clone(&thread));
    shared.set_thread_lifecycle(receiver, ThreadLifecycle::Runnable);
    shared.mark_thread_started(receiver);

    let runnable = shared.thread_runnable(receiver);
    let job_shared = Arc::clone(&shared);
    let job_thread = Arc::clone(&thread);
    let job_receiver = receiver;
    let handle = std::thread::spawn(move || {
        if let Err(error) = run_job(&job_shared, &job_thread, job_receiver, runnable) {
            eprintln!("rava: uncaught thread exception: {error}");
        }
        // The state is set before the completion signal so a `join` that returns has a
        // `getState` of TERMINATED, not a racing RUNNABLE.
        job_shared.set_thread_lifecycle(job_receiver, ThreadLifecycle::Terminated);
        job_shared.mark_thread_finished(job_receiver);
        job_shared.remove_thread_state(job_receiver);
        job_shared.unregister_thread(&job_thread);
    });
    shared.set_thread_handle(receiver, handle);
    Ok(None)
}

fn run_job(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
    runnable: Option<Value>,
) -> Result<(), VmError> {
    if let Some(Value::Ref(reference)) = runnable {
        if !reference.is_null() {
            return invoke_runnable(shared, thread, reference);
        }
    }
    let class = shared
        .heap()
        .class(receiver)
        .map_err(|error| VmError::Native(error.to_string()))?;
    let (entry, _) = resolve_virtual(shared, class, "run", "()V").map_err(interp_to_vm)?;
    run_instance_method(shared, thread, entry.id, "run", "()V", receiver, Vec::new())
        .map(|_| ())
        .map_err(interp_to_vm)
}

fn invoke_runnable(
    shared: &Shared,
    thread: &ThreadState,
    reference: ObjRef,
) -> Result<(), VmError> {
    let lambda = {
        let heap = shared.heap();
        match heap.get(reference) {
            Ok(HeapObject::Lambda(lambda)) => Some(lambda.clone()),
            _ => None,
        }
    };
    if let Some(lambda) = lambda {
        return invoke_sam(shared, thread, &lambda, Vec::new())
            .map(|_| ())
            .map_err(interp_to_vm);
    }
    let class = shared
        .heap()
        .class(reference)
        .map_err(|error| VmError::Native(error.to_string()))?;
    let (entry, _) = resolve_virtual(shared, class, "run", "()V").map_err(interp_to_vm)?;
    run_instance_method(
        shared,
        thread,
        entry.id,
        "run",
        "()V",
        reference,
        Vec::new(),
    )
    .map(|_| ())
    .map_err(interp_to_vm)
}

fn thread_join(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    shared.join_thread(receiver, timeout(shared, args)?);
    Ok(None)
}

/// The `Thread.join` timeout encoded by `args`.
///
/// An empty argument list, or a zero millisecond/nanosecond pair, waits indefinitely.
/// Negative or out-of-range values throw `IllegalArgumentException`, as the JDK does.
fn timeout(shared: &Shared, args: &[Value]) -> Result<Option<Duration>, VmError> {
    let millis = match args.first().copied() {
        None => return Ok(None),
        Some(Value::Long(value)) => value,
        _ => {
            return Err(VmError::Native(
                "Thread.join expects a millisecond argument".to_owned(),
            ));
        }
    };
    let nanos = match args.get(1).copied() {
        Some(Value::Int(value)) => value,
        None => 0,
        _ => {
            return Err(VmError::Native(
                "Thread.join expects a nanosecond argument".to_owned(),
            ));
        }
    };
    if millis < 0 || !(0..=999_999).contains(&nanos) {
        return Err(VmError::Thrown(rava_vm::exceptions::new_throwable(
            shared,
            "java/lang/IllegalArgumentException",
            format!("timeout is negative: {millis} ms {nanos} ns"),
        )?));
    }
    if millis == 0 && nanos == 0 {
        return Ok(None);
    }
    Ok(Some(
        Duration::from_millis(millis as u64).saturating_add(Duration::from_nanos(nanos as u64)),
    ))
}

fn thread_is_alive(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Int(i32::from(
        shared.is_thread_alive(receiver),
    ))))
}
