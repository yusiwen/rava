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
