//! M5.1 acceptance: the thread registry, shared heap/class-table access and the
//! stop-the-world safepoint handshake.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};

use rava_classfile::ClassBuilder;
use rava_vm::{DirectorySource, LoaderId, Shared};

fn empty_shared() -> Shared {
    let dir = std::env::temp_dir().join(format!("rava-m51-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    Shared::with_bootstrap(Arc::new(DirectorySource::new(dir)))
}

#[test]
fn registered_threads_allocate_and_define_classes_concurrently() {
    let shared = Arc::new(empty_shared());
    let mut handles = Vec::new();

    for worker in 0..4u64 {
        let shared = Arc::clone(&shared);
        handles.push(std::thread::spawn(move || {
            let thread = shared.register_thread(1000 + worker).unwrap();
            let mut roots = Vec::new();
            for value in 0..25 {
                roots.push(
                    shared
                        .heap()
                        .allocate_string(format!("worker-{worker}-value-{value}")),
                );
            }

            let name = format!("Concurrent{worker}");
            let bytes = ClassBuilder::new(&name, "java/lang/Object", 52).build();
            shared
                .define_class(LoaderId::BOOTSTRAP, &name, &bytes)
                .unwrap();

            let frame = thread.enter_frame();
            frame.publish(&roots);
            assert!(!thread.frame_roots().is_empty());
            drop(frame);

            assert!(shared.unregister_thread(&thread));
        }));
    }

    for handle in handles {
        handle.join().unwrap();
    }
    assert!(shared.heap().live_count() >= 100);
    assert!(shared.registered_threads().is_empty());
}

#[test]
fn stop_the_world_waits_for_every_registered_thread_and_resumes_them() {
    let shared = Arc::new(empty_shared());
    let barrier = Arc::new(Barrier::new(4));
    let resumed = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();

    for worker in 0..3u64 {
        let shared = Arc::clone(&shared);
        let barrier = Arc::clone(&barrier);
        let resumed = Arc::clone(&resumed);
        handles.push(std::thread::spawn(move || {
            let thread = shared.register_thread(2000 + worker).unwrap();
            barrier.wait();
            while !thread.park_at_safepoint() {
                std::thread::yield_now();
            }
            resumed.fetch_add(1, Ordering::SeqCst);
            assert!(shared.unregister_thread(&thread));
        }));
    }

    barrier.wait();
    let guard = shared.stop_the_world();
    assert_eq!(guard.threads().len(), 3);
    assert!(
        guard.threads().iter().all(|thread| thread.is_parked()),
        "stop-the-world must return only after every thread is parked"
    );

    drop(guard);
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(resumed.load(Ordering::SeqCst), 3);
}

#[test]
fn registered_thread_roots_are_visible_and_unregistering_removes_them() {
    let shared = empty_shared();
    let thread = shared.register_thread(7).unwrap();
    let object = shared.heap().allocate_string("root");

    let frame = thread.enter_frame();
    frame.publish(&[object]);
    assert!(shared.registered_roots().contains(&object));
    drop(frame);
    assert!(shared.registered_roots().is_empty());

    assert!(shared.unregister_thread(&thread));
    assert!(shared.registered_threads().is_empty());
}

#[test]
fn the_heap_probe_does_not_blame_a_thread_for_another_threads_guard() {
    let shared = Arc::new(empty_shared());
    let (started, started_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let holder = {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let _heap = shared.heap();
            started.send(()).unwrap();
            release_rx.recv().unwrap();
        })
    };

    started_rx.recv().unwrap();
    assert!(
        shared.check_no_locks_held().is_ok(),
        "another thread holding the heap is not this thread's violation"
    );
    release.send(()).unwrap();
    holder.join().unwrap();
    assert!(shared.check_no_locks_held().is_ok());
}

#[test]
fn a_duplicate_thread_id_is_rejected_until_it_unregisters() {
    let shared = empty_shared();
    let first = shared.register_thread(9).unwrap();
    assert!(shared.register_thread(9).is_err());
    assert!(shared.unregister_thread(&first));
    let second = shared.register_thread(9).unwrap();
    assert!(shared.unregister_thread(&second));
}
