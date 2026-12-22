//! M5.2 acceptance: real Java threads, ThreadLocal isolation and synchronized monitors.

use std::path::PathBuf;
use std::sync::Arc;

use rava_interp::{InterpError, run_static_method};
use rava_vm::{ClassId, DirectorySource, LoaderId, Shared, ThreadState, Value};

const PROBE: &str = "demo/ThreadProbe";

struct Fixture {
    shared: Arc<Shared>,
    thread: ThreadState,
    probe: ClassId,
}

fn fixture() -> Fixture {
    let c1 = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../stdlib/c1/classes");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/threads/classes");
    let shared = Arc::new(Shared::with_library_dir(c1));
    shared.attach_self(&shared);
    rava_vm::library::register_all(&shared).expect("the VM library registers");
    rava_interp::register_all(&shared).expect("the interpreter natives register");
    let loader = shared
        .add_loader(LoaderId::BOOTSTRAP, Arc::new(DirectorySource::new(fixture)))
        .expect("the fixture loader is added");
    let probe = shared
        .load_class(loader, PROBE)
        .expect("demo/ThreadProbe loads");
    Fixture {
        thread: shared.thread_state(1),
        shared,
        probe,
    }
}

fn call(fixture: &Fixture, name: &str, descriptor: &str) -> Result<Option<Value>, InterpError> {
    run_static_method(
        &fixture.shared,
        &fixture.thread,
        fixture.probe,
        name,
        descriptor,
        Vec::new(),
    )
}

fn string_value(fixture: &Fixture, name: &str) -> String {
    let value = call(fixture, name, "()Ljava/lang/String;")
        .unwrap_or_else(|error| panic!("{name} fails: {error}"))
        .expect("a String result");
    let Value::Ref(reference) = value else {
        panic!("{name} should return a reference");
    };
    fixture
        .shared
        .heap()
        .string(reference)
        .expect("a String shape")
        .to_owned()
}

#[test]
fn real_threads_isolate_thread_locals_and_join() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "threadLocal"), "main:false");
}

#[test]
fn synchronized_blocks_lose_no_updates() {
    let fixture = fixture();
    let value = call(&fixture, "synchronizedCounter", "()I")
        .expect("the counter runs")
        .expect("an int result");
    assert_eq!(value, Value::Int(40_000));
}

#[test]
fn sleep_uses_milliseconds_not_seconds() {
    let fixture = fixture();
    let value = call(&fixture, "sleepMillis", "()J")
        .expect("the sleep probe runs")
        .expect("a long result");
    let Value::Long(elapsed) = value else {
        panic!("sleepMillis should return a long");
    };
    assert!(
        (0..1_000).contains(&elapsed),
        "Thread.sleep(5) took {elapsed} ms"
    );
}

#[test]
fn wait_and_notify_wake_a_blocked_thread() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "waitNotify"), "awake");
}

#[test]
fn an_interrupt_flag_stops_a_cooperative_thread() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "interruptFlag"), "done");
}

#[test]
fn an_interrupt_wakes_a_sleeping_thread_with_a_catchable_exception() {
    let fixture = fixture();
    assert_eq!(
        string_value(&fixture, "sleepInterrupt"),
        "caught:false:fast"
    );
}

#[test]
fn current_thread_differs_on_a_child_thread() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "currentThread"), "different");
}

fn elapsed_alive_after(value: &str, probe: &str) -> (i64, String, String) {
    let parts: Vec<&str> = value.split(':').collect();
    assert_eq!(parts.len(), 3, "{probe} returned {value}");
    let elapsed = parts[0]
        .parse::<i64>()
        .unwrap_or_else(|_| panic!("{probe} did not return an elapsed millisecond count: {value}"));
    (elapsed, parts[1].to_owned(), parts[2].to_owned())
}

#[test]
fn timed_join_returns_while_a_slow_child_is_alive() {
    let fixture = fixture();
    let (elapsed, alive, after) =
        elapsed_alive_after(&string_value(&fixture, "timedJoin"), "timedJoin");
    assert!(elapsed < 250, "Thread.join(20) took {elapsed} ms");
    assert_eq!(alive, "true", "join(20) waited for the child to finish");
    assert_eq!(
        after, "false",
        "the indefinite join(0) did not finish the child"
    );
}

#[test]
fn timed_join_with_nanoseconds_returns_while_the_child_is_alive() {
    let fixture = fixture();
    let (elapsed, alive, after) =
        elapsed_alive_after(&string_value(&fixture, "timedJoinNanos"), "timedJoinNanos");
    assert!(elapsed < 250, "Thread.join(20, 500000) took {elapsed} ms");
    assert_eq!(alive, "true", "join(20, 500000) waited for the child");
    assert_eq!(
        after, "false",
        "the indefinite join did not finish the child"
    );
}

#[test]
fn timed_wait_returns_without_a_notify_and_wait_zero_still_blocks() {
    let fixture = fixture();
    let value = string_value(&fixture, "timedWait");
    let parts: Vec<&str> = value.split(':').collect();
    assert_eq!(parts.len(), 3, "timedWait returned {value}");
    let elapsed = parts[0]
        .parse::<i64>()
        .unwrap_or_else(|_| panic!("timedWait did not return an elapsed count: {value}"));
    assert!(elapsed < 250, "Object.wait(20) took {elapsed} ms");
    assert_eq!(
        parts[1], "true",
        "wait(20) returned only after the late notify: {value}"
    );
    assert_eq!(
        parts[2], "true",
        "wait(0) returned before the later notify: {value}"
    );
}

#[test]
fn thread_state_transitions_new_runnable_terminated() {
    let fixture = fixture();
    assert_eq!(
        string_value(&fixture, "lifecycle"),
        "NEW:RUNNABLE:TERMINATED"
    );
}

#[test]
fn thread_state_renders_its_constant_name() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "stateText"), "NEW:NEW:NEW");
}

#[test]
fn thread_identity_survives_termination() {
    let fixture = fixture();
    let value = string_value(&fixture, "identity");
    let parts: Vec<&str> = value.split(':').collect();
    assert_eq!(parts.len(), 10, "identity returned {value}");
    assert_eq!(parts[0], "worker", "the constructor name was not recorded");
    assert_eq!(parts[1], "false", "a new thread is not daemon by default");
    assert_eq!(parts[2], "true", "setDaemon(true) did not change the flag");
    assert_eq!(parts[3], "7", "setPriority(7) did not change the priority");
    let before = parts[4]
        .parse::<i64>()
        .unwrap_or_else(|_| panic!("identity did not return a numeric id: {value}"));
    let after = parts[5]
        .parse::<i64>()
        .unwrap_or_else(|_| panic!("identity did not return a numeric id after join: {value}"));
    assert_eq!(before, after, "getId changed after termination: {value}");
    assert!(before > 1, "a child thread reused the main id: {value}");
    assert_eq!(parts[6], "worker", "getName changed after termination");
    assert_eq!(parts[7], "main", "the main thread name is not main");
    assert_eq!(parts[8], "1", "the main thread id is not 1");
    assert_eq!(parts[9], "RUNNABLE", "the main thread is not RUNNABLE");
}

#[test]
fn setting_daemon_after_start_throws() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "daemonAfterStart"), "threw");
}

#[test]
fn setting_daemon_on_main_throws() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "mainDaemon"), "threw");
}

#[test]
fn an_out_of_range_priority_is_rejected() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "priorityRange"), "threw");
}

#[test]
fn a_constructed_thread_reports_new_default_name_and_id() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "constructed"), "NEW:true:true");
}

#[test]
fn every_public_constructor_records_its_arguments() {
    let fixture = fixture();
    assert_eq!(
        string_value(&fixture, "constructors"),
        "NEW:NEW:runnable:named:NEW:group-named:group-runnable"
    );
}

#[test]
fn a_java_default_handler_receives_the_dying_thread_and_throwable() {
    let fixture = fixture();
    assert_eq!(
        string_value(&fixture, "defaultUncaughtHandler"),
        "1:boom:boom-worker:true"
    );
}

#[test]
fn an_instance_handler_runs_instead_of_the_default_handler() {
    let fixture = fixture();
    assert_eq!(
        string_value(&fixture, "instanceHandlerPrecedence"),
        "1:0:true"
    );
}

#[test]
fn a_named_handler_class_receives_the_throwable() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "objectHandler"), "1:object-boom");
}

#[test]
fn uncaught_handlers_get_set_and_clear() {
    let fixture = fixture();
    assert_eq!(
        string_value(&fixture, "handlerGetSetClear"),
        "true:true:true:true:true:true:true"
    );
}

#[test]
fn an_inheritable_thread_local_is_snapshotted_at_construction() {
    let fixture = fixture();
    assert_eq!(
        string_value(&fixture, "inheritedValue"),
        "initial:true:changed"
    );
}

#[test]
fn a_child_value_override_transforms_the_inherited_value() {
    let fixture = fixture();
    assert_eq!(
        string_value(&fixture, "childValueOverride"),
        "child-base:late"
    );
}

#[test]
fn starting_a_started_thread_throws_illegal_thread_state() {
    let fixture = fixture();
    assert_eq!(string_value(&fixture, "startTwice"), "threw");
}
