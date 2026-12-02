//! `java.lang.Thread` natives for the VM (M2.23).
//!
//! M5.2 moves real `start`/`join`/`isAlive` execution to the interpreter's thread runtime.
//! This module owns the rest of the `Thread` surface: `currentThread` returns this
//! thread's `Thread` object, `sleep` waits on the per-thread sleep signal that
//! `interrupt` wakes, `yield` yields, and the identity methods (`getName`/`setName`,
//! `isDaemon`/`setDaemon`, `getId`, `getPriority`/`setPriority`, `getState`) read and
//! write the per-thread metadata side table. `getState` reports `NEW`, `RUNNABLE` or
//! `TERMINATED`; a blocking or waiting thread still reports `RUNNABLE` because the VM
//! has no scheduler state to observe.
//! Spring's lifecycle code reads `Thread.currentThread()` and compares its state with
//! `Thread.State.WAITING`, so the six enum constants are installed into `Thread$State`'s
//! statics exactly as `java.util.logging.Level` is.
//!
//! The constructors live in `rava_interp::thread_runtime`, because they claim the id and
//! record the name on an object whose `start` the interpreter owns.
//!
//! `ClassLoader` natives live in [`crate::class_loader`] (M3.3); this module only answers
//! `Thread.getContextClassLoader`/`setContextClassLoader` through the application loader
//! object.

use std::time::Duration;

use crate::VmError;
use crate::heap::{EnumConstant, ObjRef};
use crate::loader::LoaderId;
use crate::shared::{Shared, ThreadLifecycle};
use crate::thread::ThreadState;
use crate::value::Value;

const THREAD_CLASS: &str = "java/lang/Thread";
const THREAD_STATE_CLASS: &str = "java/lang/Thread$State";
const THREAD_LOCAL_CLASS: &str = "java/lang/ThreadLocal";
const INHERITABLE_THREAD_LOCAL_CLASS: &str = "java/lang/InheritableThreadLocal";
const DEFAULT_HANDLER_DESCRIPTOR: &str = "()Ljava/lang/Thread$UncaughtExceptionHandler;";
const SET_HANDLER_DESCRIPTOR: &str = "(Ljava/lang/Thread$UncaughtExceptionHandler;)V";

const THREAD_STATES: [&str; 6] = [
    "NEW",
    "RUNNABLE",
    "BLOCKED",
    "WAITING",
    "TIMED_WAITING",
    "TERMINATED",
];

pub fn register_natives(shared: &Shared) {
    // The constructors are registered by `rava_interp::thread_runtime`, which owns the
    // metadata claim and the runnable record alongside `start`.
    shared.register_native(
        THREAD_CLASS,
        "getThreadGroup",
        "()Ljava/lang/ThreadGroup;",
        thread_get_group,
    );
    shared.register_native(
        "java/lang/ThreadGroup",
        "<init>",
        "(Ljava/lang/String;)V",
        thread_group_init,
    );
    shared.register_native(
        "java/lang/ThreadGroup",
        "getName",
        "()Ljava/lang/String;",
        thread_group_name,
    );
    shared.register_native(
        "java/lang/ThreadGroup",
        "toString",
        "()Ljava/lang/String;",
        thread_group_name,
    );
    for descriptor in ["()V", "(J)V", "(JI)V"] {
        shared.register_native("java/lang/Object", "wait", descriptor, object_wait);
    }
    shared.register_native("java/lang/Object", "notify", "()V", object_notify);
    shared.register_native("java/lang/Object", "notifyAll", "()V", object_notify_all);
    shared.register_native(
        "java/lang/ThreadGroup",
        "getParent",
        "()Ljava/lang/ThreadGroup;",
        thread_group_parent,
    );
    shared.register_native(
        THREAD_CLASS,
        "currentThread",
        "()Ljava/lang/Thread;",
        thread_current,
    );
    shared.register_native(
        THREAD_CLASS,
        "getName",
        "()Ljava/lang/String;",
        thread_get_name,
    );
    shared.register_native(
        THREAD_CLASS,
        "setName",
        "(Ljava/lang/String;)V",
        thread_set_name,
    );
    shared.register_native(
        THREAD_CLASS,
        "getState",
        "()Ljava/lang/Thread$State;",
        thread_get_state,
    );
    shared.register_native(
        THREAD_CLASS,
        "setDefaultUncaughtExceptionHandler",
        SET_HANDLER_DESCRIPTOR,
        thread_set_default_uncaught_handler,
    );
    shared.register_native(
        THREAD_CLASS,
        "getDefaultUncaughtExceptionHandler",
        DEFAULT_HANDLER_DESCRIPTOR,
        thread_get_default_uncaught_handler,
    );
    shared.register_native(
        THREAD_CLASS,
        "setUncaughtExceptionHandler",
        SET_HANDLER_DESCRIPTOR,
        thread_set_uncaught_handler,
    );
    shared.register_native(
        THREAD_CLASS,
        "getUncaughtExceptionHandler",
        DEFAULT_HANDLER_DESCRIPTOR,
        thread_get_uncaught_handler,
    );
    shared.register_native(THREAD_CLASS, "getId", "()J", thread_get_id);
    shared.register_native(THREAD_CLASS, "isDaemon", "()Z", thread_is_daemon);
    shared.register_native(THREAD_CLASS, "setDaemon", "(Z)V", thread_set_daemon);
    shared.register_native(THREAD_CLASS, "getPriority", "()I", thread_get_priority);
    shared.register_native(THREAD_CLASS, "setPriority", "(I)V", thread_set_priority);
    shared.register_native(THREAD_CLASS, "sleep", "(J)V", thread_sleep);
    shared.register_native(THREAD_CLASS, "sleep", "(JI)V", thread_sleep);
    shared.register_native(THREAD_CLASS, "yield", "()V", thread_yield);
    shared.register_native(THREAD_CLASS, "interrupt", "()V", thread_interrupt);
    shared.register_native(THREAD_CLASS, "isInterrupted", "()Z", thread_is_interrupted);
    shared.register_native(THREAD_CLASS, "interrupted", "()Z", thread_interrupted);
    shared.register_native(THREAD_CLASS, "isAlive", "()Z", thread_true);
    shared.register_native(THREAD_CLASS, "join", "()V", thread_noop);
    shared.register_native(THREAD_CLASS, "join", "(J)V", thread_noop);
    shared.register_native(THREAD_CLASS, "join", "(JI)V", thread_noop);
    shared.register_native(THREAD_CLASS, "start", "()V", thread_noop);
    shared.register_native(
        THREAD_CLASS,
        "getContextClassLoader",
        "()Ljava/lang/ClassLoader;",
        current_class_loader,
    );
    shared.register_native(
        THREAD_CLASS,
        "setContextClassLoader",
        "(Ljava/lang/ClassLoader;)V",
        thread_noop_reference,
    );

    shared.register_native(THREAD_LOCAL_CLASS, "<init>", "()V", thread_noop);
    shared.register_native(
        THREAD_LOCAL_CLASS,
        "get",
        "()Ljava/lang/Object;",
        thread_local_get,
    );
    shared.register_native(
        THREAD_LOCAL_CLASS,
        "set",
        "(Ljava/lang/Object;)V",
        thread_local_set,
    );
    shared.register_native(THREAD_LOCAL_CLASS, "remove", "()V", thread_local_remove);
    shared.register_native(
        THREAD_LOCAL_CLASS,
        "initialValue",
        "()Ljava/lang/Object;",
        thread_null,
    );

    // `InheritableThreadLocal` declares its own constructor and `childValue` in the C1
    // stub, so those two declarations need their own entries. Its inherited `get`/`set`/
    // `remove` still resolve to the `ThreadLocal` declarations above. Until M5 creates a
    // child thread, an inheritable thread-local stores its value exactly like a plain one.
    shared.register_native(INHERITABLE_THREAD_LOCAL_CLASS, "<init>", "()V", thread_noop);
    shared.register_native(
        INHERITABLE_THREAD_LOCAL_CLASS,
        "childValue",
        "(Ljava/lang/Object;)Ljava/lang/Object;",
        thread_identity,
    );
}

/// Install the six `Thread.State` enum constants into the stub's statics.
pub fn install_thread_states(shared: &Shared) -> Result<(), VmError> {
    let state_class = shared.load_library_class(THREAD_STATE_CLASS)?;
    let mut values = Vec::with_capacity(THREAD_STATES.len());
    for name in THREAD_STATES {
        let object = shared.heap().allocate_enum_constant(
            state_class,
            EnumConstant {
                class: state_class,
                name: name.to_owned(),
            }
            .name,
        );
        values.push((
            name.to_owned(),
            format!("L{THREAD_STATE_CLASS};"),
            Value::Ref(object),
        ));
    }
    let entry = shared
        .entry(state_class)
        .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", state_class.0)))?;
    let mut statics = entry.statics.lock().expect("static field lock poisoned");
    for (name, descriptor, value) in values {
        statics.insert((name, descriptor), value);
    }
    Ok(())
}

fn current_class_loader(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let loader = shared.class_loader_object()?;
    Ok(Some(Value::Ref(loader)))
}

fn thread_local_get(
    _shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(
        thread
            .thread_local(receiver)
            .unwrap_or(Value::Ref(ObjRef::NULL)),
    ))
}

fn thread_local_set(
    _shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let value = args.first().copied().unwrap_or(Value::Ref(ObjRef::NULL));
    thread.set_thread_local(receiver, value);
    Ok(None)
}

fn thread_local_remove(
    _shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    thread.remove_thread_local(receiver);
    Ok(None)
}

fn thread_current(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    if let Some(reference) = thread.thread_object() {
        return Ok(Some(Value::Ref(reference)));
    }
    let class = shared.load_library_class(THREAD_CLASS)?;
    let reference = shared.allocate_instance(class)?;
    // The main thread's record is id 1, name `main`, and already started, so
    // `setDaemon` after start throws exactly as it does on the JDK's main thread.
    shared.ensure_main_thread_metadata(reference);
    thread.set_thread_object(reference);
    Ok(Some(Value::Ref(reference)))
}

fn object_wait(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let timeout = wait_timeout(shared, args)?;
    shared
        .monitor_wait(thread.id(), receiver, timeout)
        .map_err(|error| VmError::Native(format!("IllegalMonitorStateException: {error:?}")))?;
    Ok(None)
}

/// The `Object.wait` timeout encoded by `args`.
///
/// An empty argument list, or a zero millisecond/nanosecond pair, waits indefinitely.
/// Negative or out-of-range values throw `IllegalArgumentException`, as the JDK does.
fn wait_timeout(shared: &Shared, args: &[Value]) -> Result<Option<Duration>, VmError> {
    let millis = match args.first().copied() {
        None => return Ok(None),
        Some(Value::Long(value)) => value,
        _ => {
            return Err(VmError::Native(
                "Object.wait expects a millisecond argument".to_owned(),
            ));
        }
    };
    let nanos = match args.get(1).copied() {
        Some(Value::Int(value)) => value,
        None => 0,
        _ => {
            return Err(VmError::Native(
                "Object.wait expects a nanosecond argument".to_owned(),
            ));
        }
    };
    if millis < 0 || !(0..=999_999).contains(&nanos) {
        return Err(VmError::Thrown(crate::exceptions::new_throwable(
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

fn object_notify(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    shared
        .monitor_notify(thread.id(), receiver, false)
        .map_err(|error| VmError::Native(format!("IllegalMonitorStateException: {error:?}")))?;
    Ok(None)
}

fn object_notify_all(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    shared
        .monitor_notify(thread.id(), receiver, true)
        .map_err(|error| VmError::Native(format!("IllegalMonitorStateException: {error:?}")))?;
    Ok(None)
}

fn thread_get_name(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let name = shared
        .thread_metadata(receiver)
        .map(|metadata| metadata.name().to_owned())
        .unwrap_or_else(|| "main".to_owned());
    let text = shared.intern_string(&name);
    Ok(Some(Value::Ref(text)))
}

fn thread_set_name(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let Some(Value::Ref(reference)) = args.first().copied() else {
        return Err(VmError::Native(
            "Thread.setName expects a String argument".to_owned(),
        ));
    };
    if reference.is_null() {
        return Err(VmError::Thrown(crate::exceptions::new_throwable(
            shared,
            "java/lang/NullPointerException",
            "name cannot be null".to_owned(),
        )?));
    }
    // Copy the text out before the metadata lock: the heap guard must not be held while
    // another side table is locked.
    let name = {
        let heap = shared.heap();
        heap.string(reference)
            .map_err(|error| VmError::Native(error.to_string()))?
            .to_owned()
    };
    shared.set_thread_name(receiver, name);
    Ok(None)
}

fn thread_get_state(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let state = shared
        .thread_metadata(receiver)
        .map(|metadata| metadata.state())
        .unwrap_or(ThreadLifecycle::New);
    thread_state_constant(shared, state.java_name()).map(Some)
}

/// The installed `java.lang.Thread$State` constant named `name`.
fn thread_state_constant(shared: &Shared, name: &str) -> Result<Value, VmError> {
    let class = shared.load_library_class(THREAD_STATE_CLASS)?;
    let entry = shared
        .entry(class)
        .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
    let statics = entry.statics.lock().expect("static field lock poisoned");
    let value = statics
        .get(&(name.to_owned(), format!("L{THREAD_STATE_CLASS};")))
        .copied()
        .ok_or_else(|| VmError::Native(format!("Thread.State.{name} is not installed")))?;
    Ok(value)
}

/// The handler an argument list carries: `None` for the null that clears it.
fn handler_argument(args: &[Value]) -> Result<Option<ObjRef>, VmError> {
    match args.first().copied() {
        Some(Value::Ref(reference)) => Ok(if reference.is_null() {
            None
        } else {
            Some(reference)
        }),
        _ => Err(VmError::Native(
            "Thread expects a Thread$UncaughtExceptionHandler argument".to_owned(),
        )),
    }
}

fn thread_set_default_uncaught_handler(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    shared.set_default_uncaught_handler(handler_argument(args)?);
    Ok(None)
}

fn thread_get_default_uncaught_handler(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Ref(
        shared.default_uncaught_handler().unwrap_or(ObjRef::NULL),
    )))
}

fn thread_set_uncaught_handler(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    shared.set_thread_uncaught_handler(receiver, handler_argument(args)?);
    Ok(None)
}

fn thread_get_uncaught_handler(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Ref(
        shared
            .thread_uncaught_handler(receiver)
            .unwrap_or(ObjRef::NULL),
    )))
}

fn thread_get_id(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let id = shared
        .thread_metadata(receiver)
        .map(|metadata| metadata.id())
        .unwrap_or_else(|| thread.id());
    Ok(Some(Value::Long(id as i64)))
}

fn thread_is_daemon(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let daemon = shared
        .thread_metadata(receiver)
        .map(|metadata| metadata.daemon())
        .unwrap_or(false);
    Ok(Some(Value::Int(i32::from(daemon))))
}

fn thread_set_daemon(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let daemon = match args.first().copied() {
        Some(Value::Int(value)) => value != 0,
        _ => {
            return Err(VmError::Native(
                "Thread.setDaemon expects a boolean argument".to_owned(),
            ));
        }
    };
    // The JDK refuses a daemon change once the thread has started; main is started from
    // the moment `currentThread` creates its record.
    if shared.is_thread_started(receiver) {
        return Err(VmError::Thrown(crate::exceptions::new_throwable(
            shared,
            "java/lang/IllegalThreadStateException",
            "thread already started".to_owned(),
        )?));
    }
    shared.set_thread_daemon(receiver, daemon);
    Ok(None)
}

fn thread_sleep(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let millis = match args.first().copied() {
        Some(Value::Long(value)) => value.max(0) as u64,
        _ => {
            return Err(VmError::Native(
                "Thread.sleep expects a millisecond argument".to_owned(),
            ));
        }
    };
    let nanos = match args.get(1).copied() {
        Some(Value::Int(value)) => value.max(0) as u32,
        _ => 0,
    };
    let duration = std::time::Duration::from_millis(millis)
        .saturating_add(std::time::Duration::from_nanos(u64::from(nanos)));
    // `ThreadState::sleep` yields for a zero duration and returns promptly when the
    // sleeping thread is interrupted; clearing the flag here is what makes
    // `isInterrupted()` false in the catch block.
    if thread.sleep(duration) && thread.take_interrupted() {
        return Err(VmError::Thrown(crate::exceptions::new_throwable(
            shared,
            "java/lang/InterruptedException",
            "sleep interrupted".to_owned(),
        )?));
    }
    Ok(None)
}

fn thread_yield(
    _shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    std::thread::yield_now();
    Ok(None)
}

fn thread_interrupt(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    if let Some(state) = shared.thread_state_for(receiver) {
        state.interrupt();
    } else if thread.thread_object() == Some(receiver) {
        thread.interrupt();
    }
    Ok(None)
}

fn thread_is_interrupted(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let interrupted = shared
        .thread_state_for(receiver)
        .map(|state| state.is_interrupted())
        .unwrap_or_else(|| thread.thread_object() == Some(receiver) && thread.is_interrupted());
    Ok(Some(Value::Int(i32::from(interrupted))))
}

fn thread_interrupted(
    _shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Int(i32::from(thread.take_interrupted()))))
}

fn thread_get_priority(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let priority = shared
        .thread_metadata(receiver)
        .map(|metadata| metadata.priority())
        .unwrap_or(5);
    Ok(Some(Value::Int(priority)))
}

fn thread_set_priority(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let priority = match args.first().copied() {
        Some(Value::Int(value)) => value,
        _ => {
            return Err(VmError::Native(
                "Thread.setPriority expects an int argument".to_owned(),
            ));
        }
    };
    // `Thread.MIN_PRIORITY`..=`Thread.MAX_PRIORITY`; the JDK reports the same range.
    if !(1..=10).contains(&priority) {
        return Err(VmError::Thrown(crate::exceptions::new_throwable(
            shared,
            "java/lang/IllegalArgumentException",
            format!("priority out of range: {priority}"),
        )?));
    }
    shared.set_thread_priority(receiver, priority);
    Ok(None)
}

fn thread_noop(
    _shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(None)
}

fn thread_noop_reference(
    _shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(None)
}

/// Return the only argument unchanged (`InheritableThreadLocal.childValue`).
fn thread_identity(
    _shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    match args.first().copied() {
        Some(value) => Ok(Some(value)),
        None => Err(VmError::Native(
            "InheritableThreadLocal.childValue is missing its argument".to_owned(),
        )),
    }
}

fn thread_true(
    _shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Int(1)))
}

fn thread_null(
    _shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Ref(ObjRef::NULL)))
}

fn thread_get_group(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let class = shared.load_library_class("java/lang/ThreadGroup")?;
    Ok(Some(Value::Ref(shared.allocate_instance(class)?)))
}

fn thread_group_init(
    _shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(None)
}

fn thread_group_name(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Ref(
        shared.heap().allocate_string("main".to_owned()),
    )))
}

fn thread_group_parent(
    _shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Ref(ObjRef::NULL)))
}
