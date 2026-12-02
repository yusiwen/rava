//! Real `java.lang.Thread.start` for M5.2.
//!
//! The VM's Thread natives still own the object state (`currentThread`, ids, `ThreadLocal`);
//! this module replaces the constructors and the start/join/isAlive methods that need to
//! run a `Runnable` on a new OS thread. The spawned task uses the same interpreter entry
//! point as any other Java call, with its own registered [`ThreadState`].

use std::sync::Arc;
use std::time::Duration;

use rava_vm::{HeapObject, LoaderId, ObjRef, Shared, ThreadState, Value, VmError};

use crate::collection_equality::interp_to_vm;
use crate::lambda::invoke_sam;
use crate::{resolve_virtual, run_instance_method};

const THREAD_CLASS: &str = "java/lang/Thread";

pub fn register_natives(shared: &Shared) {
    shared.register_native(
        THREAD_CLASS,
        "<init>",
        "(Ljava/lang/Runnable;)V",
        thread_construct,
    );
    shared.register_native(
        THREAD_CLASS,
        "<init>",
        "(Ljava/lang/Runnable;Ljava/lang/String;)V",
        thread_construct,
    );
    shared.register_native(
        THREAD_CLASS,
        "<init>",
        "(Ljava/lang/ThreadGroup;Ljava/lang/Runnable;)V",
        thread_construct_group,
    );
    shared.register_native(THREAD_CLASS, "start", "()V", thread_start);
    shared.register_native(THREAD_CLASS, "join", "()V", thread_join);
    shared.register_native(THREAD_CLASS, "join", "(J)V", thread_join);
    shared.register_native(THREAD_CLASS, "join", "(JI)V", thread_join);
    shared.register_native(THREAD_CLASS, "isAlive", "()Z", thread_is_alive);
}

fn thread_construct(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    if let Some(runnable) = args.first().copied() {
        shared.set_thread_runnable(receiver, runnable);
    }
    Ok(None)
}

fn thread_construct_group(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    if let Some(runnable) = args.get(1).copied() {
        shared.set_thread_runnable(receiver, runnable);
    }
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
    let shared = shared.self_arc().ok_or_else(|| {
        VmError::Native("Thread.start requires an Arc<Shared> runtime".to_owned())
    })?;
    let thread = shared.register_thread(shared.next_thread_id())?;
    thread.set_thread_object(receiver);
    shared.set_thread_state(receiver, Arc::clone(&thread));
    shared.mark_thread_started(receiver);

    let runnable = shared.thread_runnable(receiver);
    let job_shared = Arc::clone(&shared);
    let job_thread = Arc::clone(&thread);
    let job_receiver = receiver;
    let handle = std::thread::spawn(move || {
        if let Err(error) = run_job(&job_shared, &job_thread, job_receiver, runnable) {
            eprintln!("rava: uncaught thread exception: {error}");
        }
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
