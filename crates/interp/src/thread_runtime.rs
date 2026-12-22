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
const INHERITABLE_THREAD_LOCAL_CLASS: &str = "java/lang/InheritableThreadLocal";
const CHILD_VALUE_DESCRIPTOR: &str = "(Ljava/lang/Object;)Ljava/lang/Object;";
const UNCAUGHT_EXCEPTION_DESCRIPTOR: &str = "(Ljava/lang/Thread;Ljava/lang/Throwable;)V";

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

/// Record a constructor's runnable (if any), claim the thread's identity and snapshot
/// the inheritable thread-local values of the constructing parent.
fn init_thread(
    shared: &Shared,
    parent: &ThreadState,
    receiver: ObjRef,
    runnable: Option<Value>,
    name: Option<String>,
) -> Result<(), VmError> {
    if let Some(runnable) = runnable {
        shared.set_thread_runnable(receiver, runnable);
    }
    // A second constructor invocation reuses the identity record; only the first one
    // owns the construction-time snapshot.
    let fresh = shared.thread_metadata(receiver).is_none();
    shared.init_thread_metadata(receiver, name);
    if fresh {
        snapshot_inheritable(shared, parent, receiver)?;
    }
    Ok(())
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

/// Snapshot the parent's inheritable thread-local values into a new child's metadata.
///
/// The snapshot happens here, in the constructor, not in `start`: a parent value changed
/// after the `Thread` was constructed must not reach the child. `childValue` is a real
/// virtual call on each key's class, so an `InheritableThreadLocal` subclass can
/// transform the value the child receives.
fn snapshot_inheritable(
    shared: &Shared,
    parent: &ThreadState,
    receiver: ObjRef,
) -> Result<(), VmError> {
    let mut inherited = Vec::new();
    for (key, value) in parent.thread_local_entries() {
        if !key_is_inheritable(shared, key)? {
            continue;
        }
        let class = class_of(shared, key)?;
        let (entry, _) = resolve_virtual(shared, class, "childValue", CHILD_VALUE_DESCRIPTOR)
            .map_err(interp_to_vm)?;
        let child_value = run_instance_method(
            shared,
            parent,
            entry.id,
            "childValue",
            CHILD_VALUE_DESCRIPTOR,
            key,
            vec![value],
        )
        .map_err(interp_to_vm)?
        .unwrap_or(Value::Ref(ObjRef::NULL));
        inherited.push((key, child_value));
    }
    shared.set_thread_inherited_locals(receiver, inherited);
    Ok(())
}

/// Whether a thread-local key's class is `java.lang.InheritableThreadLocal` or extends it.
fn key_is_inheritable(shared: &Shared, key: ObjRef) -> Result<bool, VmError> {
    let mut class = class_of(shared, key)?;
    loop {
        let entry = shared
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        if entry.name == INHERITABLE_THREAD_LOCAL_CLASS {
            return Ok(true);
        }
        match shared.resolution_superclass(class)? {
            Some(super_class) => class = super_class,
            None => return Ok(false),
        }
    }
}

/// The `ClassId` of an object reference.
///
/// `Shared::get_class` maps an instance to its class *object*, whose `HeapObject::Class`
/// payload is that defining class, so `Heap::class` on the returned object yields the
/// instance's own id. Calling `Heap::class` on the instance itself would fail: that method
/// only accepts a class object.
fn class_of(shared: &Shared, reference: ObjRef) -> Result<rava_vm::ClassId, VmError> {
    let object = shared.get_class(reference)?;
    shared
        .heap()
        .class(object)
        .map_err(|error| VmError::Native(error.to_string()))
}

fn thread_construct(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(shared, thread, receiver, None, None)?;
    Ok(None)
}

fn thread_construct_runnable(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(shared, thread, receiver, args.first().copied(), None)?;
    Ok(None)
}

fn thread_construct_named(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(
        shared,
        thread,
        receiver,
        None,
        argument_name(shared, args, 0),
    )?;
    Ok(None)
}

fn thread_construct_runnable_named(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(
        shared,
        thread,
        receiver,
        args.first().copied(),
        argument_name(shared, args, 1),
    )?;
    Ok(None)
}

fn thread_construct_group_runnable(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(shared, thread, receiver, args.get(1).copied(), None)?;
    Ok(None)
}

fn thread_construct_group_named(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(
        shared,
        thread,
        receiver,
        None,
        argument_name(shared, args, 1),
    )?;
    Ok(None)
}

fn thread_construct_group_runnable_named(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    init_thread(
        shared,
        thread,
        receiver,
        args.get(1).copied(),
        argument_name(shared, args, 2),
    )?;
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
        return Err(VmError::Thrown(rava_vm::exceptions::new_throwable(
            shared,
            "java/lang/IllegalThreadStateException",
            "Thread.start called on an already started thread".to_owned(),
        )?));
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
    // The constructor snapshotted the parent's inheritable values; the child starts
    // with that snapshot, not with whatever the parent holds now.
    for (key, value) in metadata.inherited_thread_locals() {
        thread.set_thread_local(*key, *value);
    }
    shared.set_thread_state(receiver, Arc::clone(&thread));
    shared.set_thread_lifecycle(receiver, ThreadLifecycle::Runnable);
    shared.mark_thread_started(receiver);

    let runnable = shared.thread_runnable(receiver);
    let job_shared = Arc::clone(&shared);
    let job_thread = Arc::clone(&thread);
    let job_receiver = receiver;
    let handle = std::thread::spawn(move || {
        match run_job(&job_shared, &job_thread, job_receiver, runnable) {
            Ok(()) => {}
            Err(VmError::Thrown(throwable)) => {
                dispatch_uncaught(&job_shared, &job_thread, job_receiver, throwable);
            }
            Err(error) => eprintln!("rava: uncaught thread exception: {error}"),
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

/// Deliver a failed job to the thread's handler, then the default handler.
///
/// The handlers are read out of `Shared` before any Java call, so no metadata lock is
/// held while `uncaughtException` runs. With neither handler installed the runtime keeps
/// its report. A handler that throws is reported too; it is never dispatched again.
fn dispatch_uncaught(shared: &Shared, thread: &ThreadState, receiver: ObjRef, throwable: ObjRef) {
    let handler = shared
        .thread_uncaught_handler(receiver)
        .or_else(|| shared.default_uncaught_handler());
    let Some(handler) = handler else {
        eprintln!(
            "rava: uncaught thread exception: {}",
            VmError::Thrown(throwable)
        );
        return;
    };
    if let Err(error) = invoke_uncaught_handler(shared, thread, handler, receiver, throwable) {
        eprintln!("rava: uncaught exception handler failed: {error}");
    }
}

fn invoke_uncaught_handler(
    shared: &Shared,
    thread: &ThreadState,
    handler: ObjRef,
    receiver: ObjRef,
    throwable: ObjRef,
) -> Result<(), VmError> {
    let args = vec![Value::Ref(receiver), Value::Ref(throwable)];
    let lambda = {
        let heap = shared.heap();
        match heap.get(handler) {
            Ok(HeapObject::Lambda(lambda)) => Some(lambda.clone()),
            _ => None,
        }
    };
    if let Some(lambda) = lambda {
        return invoke_sam(shared, thread, &lambda, args)
            .map(|_| ())
            .map_err(interp_to_vm);
    }
    let class = class_of(shared, handler)?;
    let (entry, _) = resolve_virtual(
        shared,
        class,
        "uncaughtException",
        UNCAUGHT_EXCEPTION_DESCRIPTOR,
    )
    .map_err(interp_to_vm)?;
    run_instance_method(
        shared,
        thread,
        entry.id,
        "uncaughtException",
        UNCAUGHT_EXCEPTION_DESCRIPTOR,
        handler,
        args,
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
