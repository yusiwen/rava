//! The shared runtime state.
//!
//! `Shared` is split into independently lockable parts: the class table, the heap,
//! the native registry and stdout. Per-thread state lives in [`crate::ThreadState`];
//! a Java call never holds one of these locks. [`Shared::check_no_locks_held`] is the
//! probe the interpreter uses to enforce that invariant at call boundaries.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use crate::VmError;
use crate::heap::{
    AnnotationObject, ArrayClass, BoxedPrimitive, ClassRef, FieldLayout, Heap, HeapObject,
    MemberKind, ObjRef, PrimitiveKind, ReflectMember, TypeObject,
};
use crate::hooks::Hooks;
use crate::loader::{ClassEntry, ClassId, ClassState, ClassTable, LoaderId};
use crate::source::{ClassSource, DirectorySource};
use crate::thread::ThreadState;
use crate::value::Value;

use rava_classfile::ClassMetadata;

pub type NativeFn =
    fn(&Shared, &ThreadState, LoaderId, ObjRef, &[Value]) -> Result<Option<Value>, VmError>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NativeKey {
    pub owner: String,
    pub name: String,
    pub descriptor: String,
}

/// The independently lockable parts of [`Shared`] the no-lock probe covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedLock {
    ClassTable,
    Heap,
    ClassObjects,
    PrimitiveClasses,
    ArrayClasses,
    ReflectMembers,
    TypeObjects,
    EnumConstants,
    InternedStrings,
    ProxyClasses,
    LoaderObjects,
    ObjectLoaders,
    NativeRegistry,
    Stdout,
    Stderr,
    /// The `Unsafe` U0 call log. A native appends one entry per call and releases the
    /// lock before returning, so it is never held across a Java call.
    UnsafeCalls,
    /// The URL, URL-connection and input-stream side table (M4.1).
    Resources,
    /// The `java.util.ServiceLoader` and service-iterator side table (M4.2). It holds
    /// class and loader identities, never heap handles, so it contributes no roots.
    ServiceLoaders,
}

impl fmt::Display for SharedLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClassTable => write!(f, "class table"),
            Self::Heap => write!(f, "heap"),
            Self::ClassObjects => write!(f, "class-object cache"),
            Self::PrimitiveClasses => write!(f, "primitive-class cache"),
            Self::ArrayClasses => write!(f, "array-class cache"),
            Self::ReflectMembers => write!(f, "reflected-member cache"),
            Self::TypeObjects => write!(f, "generic-type cache"),
            Self::EnumConstants => write!(f, "enum-constant cache"),
            Self::InternedStrings => write!(f, "interned-string table"),
            Self::ProxyClasses => write!(f, "generated-proxy cache"),
            Self::LoaderObjects => write!(f, "loader-object cache"),
            Self::ObjectLoaders => write!(f, "object-to-loader map"),
            Self::NativeRegistry => write!(f, "native registry"),
            Self::Stdout => write!(f, "stdout"),
            Self::Stderr => write!(f, "stderr"),
            Self::UnsafeCalls => write!(f, "Unsafe call log"),
            Self::Resources => write!(f, "resource side table"),
            Self::ServiceLoaders => write!(f, "service-loader side table"),
        }
    }
}

/// A [`SharedLock`] that was held when a Java call boundary was probed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockHeld {
    pub lock: SharedLock,
}

impl fmt::Display for LockHeld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the {} lock is held across a Java call", self.lock)
    }
}

impl std::error::Error for LockHeld {}

/// Opt-in native census for debug builds: `RAVA_NATIVE_CENSUS=<path>` appends one
/// tab-separated line per registration and native lookup.
///
/// This is measurement tooling, not runtime behaviour: release builds do not contain it,
/// and a debug build with the variable unset pays one `OnceLock` read per lookup.
/// `scripts/native-census.sh` runs the Boot gate under it and summarises the result.
#[cfg(debug_assertions)]
fn census_log(line: &str) {
    use std::io::Write as _;
    use std::sync::OnceLock;

    static LOG: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    let log = LOG.get_or_init(|| {
        std::env::var_os("RAVA_NATIVE_CENSUS").and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
                .map(Mutex::new)
        })
    });
    if let Some(log) = log {
        if let Ok(mut file) = log.lock() {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// The source of a `TreeSet` view: another set, or a `TreeMap`'s keys.
#[derive(Debug, Clone)]
pub enum SortedSetSource {
    Set(ObjRef),
    MapKeys(ObjRef),
}

/// A read-only backed `TreeSet` view (`subSet`/`headSet`/`tailSet`/`descendingSet`).
#[derive(Debug, Clone)]
pub struct SortedSetView {
    pub source: SortedSetSource,
    pub lower: Option<(Value, bool)>,
    pub upper: Option<(Value, bool)>,
    /// Whether view order is reversed relative to natural order.
    pub descending: bool,
    /// Whether the parent's element order must be reversed when building this view.
    pub reverse_parent: bool,
}

/// A read-only backed `TreeMap` view (`subMap`/`headMap`/`tailMap`/`descendingMap`).
#[derive(Debug, Clone)]
pub struct SortedMapView {
    pub parent: ObjRef,
    pub lower: Option<(Value, bool)>,
    pub upper: Option<(Value, bool)>,
    pub descending: bool,
    pub reverse_parent: bool,
}

#[derive(Debug, Clone, Copy)]
struct MonitorOwner {
    owner: u64,
    count: usize,
}

/// The completion signal of one started `java.lang.Thread`.
///
/// The entry is created by [`Shared::mark_thread_started`] and stays in the table after
/// the thread finishes, so a timed-out `join` can wait on it again.
struct ThreadCompletion {
    finished: Mutex<bool>,
    signal: std::sync::Condvar,
}

/// The `Thread.State` value a Java thread observes in this VM.
///
/// There is no scheduler state to report: a running thread is `RUNNABLE`, and the two
/// edges the Java API can observe are `NEW` before `start` and `TERMINATED` after the
/// job returns. `BLOCKED` and the waiting states are never produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadLifecycle {
    New,
    Runnable,
    Terminated,
}

impl ThreadLifecycle {
    /// The `java.lang.Thread$State` constant name this lifecycle reports.
    pub fn java_name(self) -> &'static str {
        match self {
            ThreadLifecycle::New => "NEW",
            ThreadLifecycle::Runnable => "RUNNABLE",
            ThreadLifecycle::Terminated => "TERMINATED",
        }
    }
}

/// The identity and lifecycle of one `java.lang.Thread` object.
///
/// A `Thread` constructor (or `currentThread` for main) creates the entry, and it stays
/// in the table after termination: `getId`, `getName`, `getPriority` and `getState` keep
/// answering, exactly as the JDK does. The id is claimed at construction, so a thread
/// that never starts still owns one.
///
/// The name, daemon flag, priority and lifecycle are Rust values, but the uncaught
/// handler and the inheritable-thread-local snapshot are Java references. The snapshot
/// is taken by the constructor and applied by `Thread.start`, so the table is a root
/// source: [`Shared::roots`] reports both.
#[derive(Debug, Clone)]
pub struct ThreadMetadata {
    id: u64,
    name: String,
    daemon: bool,
    priority: i32,
    state: ThreadLifecycle,
    uncaught_handler: Option<ObjRef>,
    inherited_thread_locals: Vec<(ObjRef, Value)>,
}

impl ThreadMetadata {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn daemon(&self) -> bool {
        self.daemon
    }

    pub fn priority(&self) -> i32 {
        self.priority
    }

    pub fn state(&self) -> ThreadLifecycle {
        self.state
    }

    pub fn uncaught_handler(&self) -> Option<ObjRef> {
        self.uncaught_handler
    }

    /// The `(key, value)` pairs a constructor snapshotted for the new child.
    pub fn inherited_thread_locals(&self) -> &[(ObjRef, Value)] {
        &self.inherited_thread_locals
    }
}

pub struct Shared {
    classes: TrackedRwLock<ClassTable>,
    heap: Mutex<Heap>,
    /// One class object per `ClassId`, the `(loader, name)` identity. The cache is the
    /// owner of those objects: they are never freed while `Shared` lives, and
    /// [`Shared::roots`] reports them as roots.
    class_objects: TrackedMutex<HashMap<ClassId, ObjRef>>,
    /// One primitive class object per [`PrimitiveKind`]. The cache owns the objects, which
    /// are never freed while `Shared` lives and are reported as roots by
    /// [`Shared::roots`].
    primitive_classes: TrackedMutex<HashMap<PrimitiveKind, ObjRef>>,
    /// One array class object per component [`ClassRef`]. The cache owns the objects,
    /// which are never freed while `Shared` lives and are reported as roots by
    /// [`Shared::roots`]. The component is the whole identity of an array class.
    array_classes: TrackedMutex<HashMap<ClassRef, ObjRef>>,
    /// One reflected-member object per `(class, kind, name, descriptor)`. The cache owns
    /// the objects, which are never freed while `Shared` lives and are reported as roots
    /// by [`Shared::roots`].
    reflect_members: TrackedMutex<HashMap<(ClassId, MemberKind, String, String), ObjRef>>,
    /// One `java.lang.reflect.Type` object per structural type. The cache owns the
    /// objects, which are never freed while `Shared` lives and are reported as roots by
    /// [`Shared::roots`]. A raw class type is not here: it is the class object itself.
    type_objects: TrackedMutex<HashMap<TypeObject, ObjRef>>,
    /// One enum-constant object per `(enum class, constant name)`. The cache owns the
    /// objects, which are never freed while `Shared` lives and are reported as roots by
    /// [`Shared::roots`].
    enum_constants: TrackedMutex<HashMap<(ClassId, String), ObjRef>>,
    /// One canonical string object per interned text. The table owns the objects, which
    /// are never freed while `Shared` lives and are reported as roots by
    /// [`Shared::roots`].
    interned_strings: TrackedMutex<HashMap<String, ObjRef>>,
    /// One generated `java.lang.reflect.Proxy` class per `(defining loader, interfaces)`
    /// tuple. The cache stores [`ClassId`]s rather than heap roots, because a generated
    /// proxy class is an ordinary class-table entry; its class object is owned by
    /// [`Shared::class_object`] and reported as a root there.
    proxy_classes: TrackedMutex<HashMap<(LoaderId, Vec<ClassId>), ClassId>>,
    natives: TrackedRwLock<HashMap<NativeKey, NativeFn>>,
    stdout: TrackedMutex<Vec<u8>>,
    stderr: TrackedMutex<Vec<u8>>,
    /// `PrintStream` objects installed as `System.err`, so their bytes go to the error
    /// capture instead of `System.out`.
    error_streams: Mutex<HashSet<ObjRef>>,
    /// When set, output is written through to the host's stdout/stderr as it happens
    /// instead of buffering for the runner's final flush.
    stream_output: AtomicBool,
    /// When the VM was created, for `RuntimeMXBean.getUptime`.
    start_instant: std::time::Instant,
    /// The wall-clock start time in epoch milliseconds, for `getStartTime`.
    start_epoch_millis: i64,
    /// One entry per `sun.misc.Unsafe` / `jdk.internal.misc.Unsafe` call the VM served.
    ///
    /// ADR-0005's acceptance requires a runtime log that contains only the open tier's
    /// methods. The log is diagnostic state, not roots: it holds text, never references.
    /// The lock is released before a native returns, so it is never held across a Java
    /// call.
    unsafe_calls: TrackedMutex<Vec<String>>,
    /// The minimal `java.util.logging` state: the one `Logger` per name and the fields of
    /// every live `LogRecord`.
    jul: Mutex<crate::jul::JulState>,
    /// The system property table. `System.getProperty` reads it and
    /// `StandardEnvironment` copies it into its property sources.
    properties: Mutex<HashMap<String, String>>,
    /// The name and ordinal of every ordinary enum instance a constructor created.
    enums: Mutex<HashMap<ObjRef, (String, i32)>>,
    /// Lock state for a lock object that is an ordinary instance, such as Spring's
    /// `ConcurrentReferenceHashMap$Segment`, which extends `ReentrantLock` and adds its own
    /// fields. A plain `ReentrantLock` keeps its state in [`crate::HeapObject::Lock`].
    locks: Mutex<HashMap<ObjRef, crate::heap::LockState>>,
    /// The remaining count of each `java.util.concurrent.CountDownLatch`. The value is a
    /// Rust number, so the table owns no Java reference; [`Shared::roots`] reports the
    /// keys for a future collector. A wait cannot block until M5 has a real thread model.
    latches: Mutex<HashMap<ObjRef, usize>>,
    /// The `i128` value of each `java.math.BigInteger`. The value is a Rust number, so the
    /// table owns no Java reference; [`Shared::roots`] reports the keys.
    big_numbers: Mutex<crate::big_numbers::BigNumberState>,
    /// The PRNG state of each `java.util.Random`/`java.security.SecureRandom`. The state is
    /// a Rust number, so the table owns no Java reference; [`Shared::roots`] reports the
    /// keys.
    random: Mutex<crate::random::RandomState>,
    /// The parsed components of every `java.net.URI`. The values are Rust text, so the
    /// table owns no Java reference; [`Shared::roots`] reports the keys.
    uris: Mutex<crate::uri::UriState>,
    /// The path of every `java.io.File`. The values are Rust paths, so the table owns no
    /// Java reference; [`Shared::roots`] reports the keys.
    files: Mutex<crate::io_file::FileState>,
    /// The canonical name of every `java.nio.charset.Charset`. The values are Rust text, so
    /// the table owns no Java reference; [`Shared::roots`] reports the keys.
    charsets: Mutex<crate::charset::CharsetState>,
    /// The accessor methods behind each `java.beans.PropertyDescriptor`. The values hold
    /// Java references (the reflected `Method` objects), so [`Shared::roots`] reports both
    /// the descriptors and the accessors.
    beans: Mutex<crate::beans::BeanState>,
    /// The `(executable, index)` behind each `java.lang.reflect.Parameter`.
    parameters: Mutex<HashMap<ObjRef, (ObjRef, usize)>>,
    /// The referent of every `java.lang.ref.Reference` instance. There is no collector yet
    /// (M5), so a reference never clears on its own; `get`/`clear`/`enqueue` still work.
    references: Mutex<HashMap<ObjRef, ObjRef>>,
    /// The live `ThreadState`s that a stop-the-world request must include.
    threads: Mutex<HashMap<u64, Arc<ThreadState>>>,
    /// Monitors held by Java `synchronized` blocks, keyed by the locked object.
    monitors: Mutex<HashMap<ObjRef, MonitorOwner>>,
    monitor_signal: std::sync::Condvar,
    /// Generation per object for `Object.wait`/`notify`.
    monitor_wait_generations: Mutex<HashMap<ObjRef, u64>>,
    monitor_wait_signal: std::sync::Condvar,
    /// The `Runnable` supplied to a `java.lang.Thread` constructor.
    thread_runnables: Mutex<HashMap<ObjRef, Value>>,
    /// The join handle of a started `java.lang.Thread`.
    thread_handles: Mutex<HashMap<ObjRef, std::thread::JoinHandle<()>>>,
    /// The completion signal of a started `java.lang.Thread`, kept after it finishes.
    thread_completions: Mutex<HashMap<ObjRef, Arc<ThreadCompletion>>>,
    /// The VM state behind each started `java.lang.Thread`.
    thread_states: Mutex<HashMap<ObjRef, Arc<ThreadState>>>,
    /// Whether a started `java.lang.Thread` is still running.
    thread_alive: Mutex<HashSet<ObjRef>>,
    /// Threads that have ever been started, so `start` cannot run twice.
    thread_started: Mutex<HashSet<ObjRef>>,
    /// The identity and lifecycle of every `java.lang.Thread` object. The table outlives
    /// termination, so `getId`/`getName`/`getState` stay stable. It also owns the
    /// per-thread uncaught handler and the inheritable-thread-local snapshot, so
    /// [`Shared::roots`] reports those Java references.
    thread_metadata: Mutex<HashMap<ObjRef, ThreadMetadata>>,
    /// The `Thread.defaultUncaughtExceptionHandler`, shared by every thread.
    default_uncaught_handler: Mutex<Option<ObjRef>>,
    /// The next id assigned to a real Java thread.
    next_thread_id: AtomicU64,
    /// A weak self-reference, attached by the runtime owner so a native can spawn a thread
    /// that outlives the current Java call.
    self_arc: OnceLock<Weak<Shared>>,
    /// One `java.lang.ClassLoader` object per [`LoaderId`]. The cache owns the objects,
    /// which are never freed while `Shared` lives and are reported as roots by
    /// [`Shared::roots`]. A user `ClassLoader` subclass instance is the object for the
    /// child loader [`Shared::loader_id_for`] created for it.
    loader_objects: TrackedMutex<HashMap<LoaderId, ObjRef>>,
    /// The inverse of [`Shared::loader_objects`]: the loader an object represents. Both
    /// maps are needed because a `Class.getClassLoader` lookup is object-to-loader and a
    /// `ClassLoader` native starts from its receiver object.
    object_loaders: TrackedMutex<HashMap<ObjRef, LoaderId>>,
    /// Members whose `AccessibleObject.setAccessible(true)` was called.
    ///
    /// The VM performs no access-control check, so this flag only answers
    /// `isAccessible`; `setAccessible(false)` removes the member again. The members
    /// themselves are already permanent roots through `reflect_members`.
    accessible: Mutex<HashSet<ObjRef>>,
    /// The detail message of each throwable a constructor created.
    throwable_messages: Mutex<HashMap<ObjRef, String>>,
    /// `java.lang.Package` objects' dotted names, keyed by the package object.
    package_names: Mutex<HashMap<ObjRef, String>>,
    /// Manifest/Attributes attribute maps, keyed by the object that owns them.
    manifest_attributes: Mutex<HashMap<ObjRef, std::collections::BTreeMap<String, String>>>,
    /// The comparator of a `TreeSet`/`TreeMap` object, when it is not natural ordering.
    sorted_comparators: Mutex<HashMap<ObjRef, ObjRef>>,
    /// Maps returned by `Map.copyOf`: mutation throws `UnsupportedOperationException`.
    unmodifiable_maps: Mutex<HashSet<ObjRef>>,
    /// Read-only `TreeSet` views, keyed by the view object.
    sorted_set_views: Mutex<HashMap<ObjRef, SortedSetView>>,
    /// Read-only `TreeMap` views, keyed by the view object.
    sorted_map_views: Mutex<HashMap<ObjRef, SortedMapView>>,
    /// `Throwable.addSuppressed` targets, in declaration order.
    throwable_suppressed: Mutex<HashMap<ObjRef, Vec<ObjRef>>>,
    /// The cause of each throwable a constructor or `initCause` recorded.
    throwable_causes: Mutex<HashMap<ObjRef, ObjRef>>,
    /// The Rust text and bytes attached to the `java.net.URL`, `java.net.URLConnection`
    /// and `java.io.InputStream` objects this VM allocates. The data is not a Java
    /// reference, so it is a side table keyed by [`ObjRef`] rather than a new
    /// [`HeapObject`] variant. [`Shared::roots`] reports the keys, so the attachment is
    /// a strong owner until a collector defines its lifetime.
    resources: TrackedMutex<crate::resources::ResourceState>,
    /// The Rust state attached to `java.time` objects (M4.5): an instant's epoch
    /// milliseconds, a zone's id and captured offset, a formatter's pattern and zone,
    /// and a locale's tag. Like the resource table it is keyed by [`ObjRef`], so the
    /// objects stay ordinary class instances and [`Shared::roots`] reports the keys.
    time: Mutex<crate::java_time::TimeState>,
    /// The service type, defining loader, provider classes and iteration cursor behind
    /// each `java.util.ServiceLoader` and service iterator. Like the resource table it is
    /// keyed by [`ObjRef`] rather than a new [`HeapObject`] variant, so both objects stay
    /// ordinary class instances. The values name classes and loaders only, so the table
    /// owns no Java references and contributes no roots.
    services: TrackedMutex<crate::services::ServiceState>,
    hooks: Hooks,
}

/// A stopped world held by [`Shared::stop_the_world`].
///
/// The registry guard stays held for the guard's lifetime, so no thread can register or
/// unregister while its roots are being inspected. Dropping the guard resumes every thread
/// and releases the registry.
pub struct SafepointGuard<'a> {
    _registry: MutexGuard<'a, HashMap<u64, Arc<ThreadState>>>,
    threads: Vec<Arc<ThreadState>>,
}

impl SafepointGuard<'_> {
    /// The threads that acknowledged the stop.
    pub fn threads(&self) -> &[Arc<ThreadState>] {
        &self.threads
    }
}

impl Drop for SafepointGuard<'_> {
    fn drop(&mut self) {
        for thread in &self.threads {
            thread.resume_park();
        }
    }
}

thread_local! {
    /// Guards held by the current Rust thread. The probe is thread-local, so another
    /// thread holding a lock is not mistaken for this thread's violation.
    static HELD_LOCKS: RefCell<Vec<(SharedLock, usize)>> = const { RefCell::new(Vec::new()) };
}

fn mark_held(lock: SharedLock) {
    HELD_LOCKS.with(|held| {
        let mut held = held.borrow_mut();
        if let Some((_, count)) = held.iter_mut().find(|(name, _)| *name == lock) {
            *count += 1;
        } else {
            held.push((lock, 1));
        }
    });
}

fn unmark_held(lock: SharedLock) {
    HELD_LOCKS.with(|held| {
        let mut held = held.borrow_mut();
        if let Some(position) = held.iter().position(|(name, _)| *name == lock) {
            if held[position].1 > 1 {
                held[position].1 -= 1;
            } else {
                held.remove(position);
            }
        }
    });
}

fn held_lock() -> Option<SharedLock> {
    HELD_LOCKS.with(|held| {
        held.borrow()
            .iter()
            .find(|(_, count)| *count > 0)
            .map(|(lock, _)| *lock)
    })
}

/// A mutex whose guard records lock ownership on the current Rust thread.
struct TrackedMutex<T> {
    kind: SharedLock,
    inner: Mutex<T>,
}

impl<T> TrackedMutex<T> {
    fn new(kind: SharedLock, value: T) -> Self {
        Self {
            kind,
            inner: Mutex::new(value),
        }
    }

    fn lock(&self) -> TrackedMutexGuard<'_, T> {
        let guard = self.inner.lock().expect("tracked mutex poisoned");
        mark_held(self.kind);
        TrackedMutexGuard {
            kind: self.kind,
            guard,
        }
    }
}

pub struct TrackedMutexGuard<'a, T> {
    kind: SharedLock,
    guard: MutexGuard<'a, T>,
}

impl<T> TrackedMutexGuard<'_, T> {
    /// Compatibility with call sites that already unwrap a poisoned standard guard.
    fn expect(self, _message: &str) -> Self {
        self
    }
}

impl<T> Deref for TrackedMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for TrackedMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<T> Drop for TrackedMutexGuard<'_, T> {
    fn drop(&mut self) {
        unmark_held(self.kind);
    }
}

/// A read-write lock whose guards record lock ownership on the current Rust thread.
struct TrackedRwLock<T> {
    kind: SharedLock,
    inner: RwLock<T>,
}

impl<T> TrackedRwLock<T> {
    fn new(kind: SharedLock, value: T) -> Self {
        Self {
            kind,
            inner: RwLock::new(value),
        }
    }

    fn read(&self) -> TrackedRwReadGuard<'_, T> {
        let guard = self.inner.read().expect("tracked rwlock poisoned");
        mark_held(self.kind);
        TrackedRwReadGuard {
            kind: self.kind,
            guard,
        }
    }

    fn write(&self) -> TrackedRwWriteGuard<'_, T> {
        let guard = self.inner.write().expect("tracked rwlock poisoned");
        mark_held(self.kind);
        TrackedRwWriteGuard {
            kind: self.kind,
            guard,
        }
    }
}

struct TrackedRwReadGuard<'a, T> {
    kind: SharedLock,
    guard: RwLockReadGuard<'a, T>,
}

impl<T> TrackedRwReadGuard<'_, T> {
    fn expect(self, _message: &str) -> Self {
        self
    }
}

impl<T> Deref for TrackedRwReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> Drop for TrackedRwReadGuard<'_, T> {
    fn drop(&mut self) {
        unmark_held(self.kind);
    }
}

struct TrackedRwWriteGuard<'a, T> {
    kind: SharedLock,
    guard: RwLockWriteGuard<'a, T>,
}

impl<T> TrackedRwWriteGuard<'_, T> {
    fn expect(self, _message: &str) -> Self {
        self
    }
}

impl<T> Deref for TrackedRwWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for TrackedRwWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<T> Drop for TrackedRwWriteGuard<'_, T> {
    fn drop(&mut self) {
        unmark_held(self.kind);
    }
}

/// A scoped heap guard that also marks the heap as held by the current thread.
pub struct HeapGuard<'a> {
    guard: MutexGuard<'a, Heap>,
}

impl Deref for HeapGuard<'_> {
    type Target = Heap;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl DerefMut for HeapGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for HeapGuard<'_> {
    fn drop(&mut self) {
        unmark_held(SharedLock::Heap);
    }
}

/// The system properties the runtime starts with.
///
/// These are the values Spring reads by name (`java.version`, `java.home`,
/// `line.separator`, ...), not a copy of a host JVM's table.
fn default_properties() -> HashMap<String, String> {
    let mut properties = HashMap::new();
    for (name, value) in [
        ("java.version", "17"),
        ("java.specification.version", "17"),
        ("java.vendor", "rava"),
        ("java.vm.name", "rava"),
        ("java.home", ""),
        ("java.class.path", ""),
        ("file.encoding", "UTF-8"),
        ("line.separator", "\n"),
        ("os.name", std::env::consts::OS),
        ("os.arch", std::env::consts::ARCH),
        ("user.dir", ""),
    ] {
        properties.insert(name.to_owned(), value.to_owned());
    }
    properties
}

/// The VM-level container shape a class is or extends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VmContainerKind {
    List,
    Set,
    Map,
}

impl Shared {
    pub fn with_bootstrap(source: Arc<dyn ClassSource>) -> Self {
        Self {
            classes: TrackedRwLock::new(SharedLock::ClassTable, ClassTable::with_bootstrap(source)),
            heap: Mutex::new(Heap::new()),
            class_objects: TrackedMutex::new(SharedLock::ClassObjects, HashMap::new()),
            primitive_classes: TrackedMutex::new(SharedLock::PrimitiveClasses, HashMap::new()),
            array_classes: TrackedMutex::new(SharedLock::ArrayClasses, HashMap::new()),
            reflect_members: TrackedMutex::new(SharedLock::ReflectMembers, HashMap::new()),
            type_objects: TrackedMutex::new(SharedLock::TypeObjects, HashMap::new()),
            enum_constants: TrackedMutex::new(SharedLock::EnumConstants, HashMap::new()),
            interned_strings: TrackedMutex::new(SharedLock::InternedStrings, HashMap::new()),
            proxy_classes: TrackedMutex::new(SharedLock::ProxyClasses, HashMap::new()),
            natives: TrackedRwLock::new(SharedLock::NativeRegistry, HashMap::new()),
            stdout: TrackedMutex::new(SharedLock::Stdout, Vec::new()),
            stderr: TrackedMutex::new(SharedLock::Stderr, Vec::new()),
            error_streams: Mutex::new(HashSet::new()),
            stream_output: AtomicBool::new(false),
            start_instant: std::time::Instant::now(),
            start_epoch_millis: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis() as i64)
                .unwrap_or(0),
            unsafe_calls: TrackedMutex::new(SharedLock::UnsafeCalls, Vec::new()),
            jul: Mutex::new(crate::jul::JulState::default()),
            properties: Mutex::new(default_properties()),
            enums: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            latches: Mutex::new(HashMap::new()),
            big_numbers: Mutex::new(crate::big_numbers::BigNumberState::default()),
            random: Mutex::new(crate::random::RandomState::default()),
            uris: Mutex::new(crate::uri::UriState::default()),
            files: Mutex::new(crate::io_file::FileState::default()),
            charsets: Mutex::new(crate::charset::CharsetState::default()),
            beans: Mutex::new(crate::beans::BeanState::default()),
            parameters: Mutex::new(HashMap::new()),
            references: Mutex::new(HashMap::new()),
            threads: Mutex::new(HashMap::new()),
            monitors: Mutex::new(HashMap::new()),
            monitor_signal: std::sync::Condvar::new(),
            monitor_wait_generations: Mutex::new(HashMap::new()),
            monitor_wait_signal: std::sync::Condvar::new(),
            thread_runnables: Mutex::new(HashMap::new()),
            thread_handles: Mutex::new(HashMap::new()),
            thread_completions: Mutex::new(HashMap::new()),
            thread_states: Mutex::new(HashMap::new()),
            thread_alive: Mutex::new(HashSet::new()),
            thread_started: Mutex::new(HashSet::new()),
            thread_metadata: Mutex::new(HashMap::new()),
            default_uncaught_handler: Mutex::new(None),
            next_thread_id: AtomicU64::new(2),
            self_arc: OnceLock::new(),
            loader_objects: TrackedMutex::new(SharedLock::LoaderObjects, HashMap::new()),
            object_loaders: TrackedMutex::new(SharedLock::ObjectLoaders, HashMap::new()),
            accessible: Mutex::new(HashSet::new()),
            throwable_messages: Mutex::new(HashMap::new()),
            package_names: Mutex::new(HashMap::new()),
            manifest_attributes: Mutex::new(HashMap::new()),
            sorted_comparators: Mutex::new(HashMap::new()),
            unmodifiable_maps: Mutex::new(HashSet::new()),
            sorted_set_views: Mutex::new(HashMap::new()),
            sorted_map_views: Mutex::new(HashMap::new()),
            throwable_causes: Mutex::new(HashMap::new()),
            throwable_suppressed: Mutex::new(HashMap::new()),
            resources: TrackedMutex::new(
                SharedLock::Resources,
                crate::resources::ResourceState::default(),
            ),
            time: Mutex::new(crate::java_time::TimeState::default()),
            services: TrackedMutex::new(
                SharedLock::ServiceLoaders,
                crate::services::ServiceState::default(),
            ),
            hooks: Hooks::default(),
        }
    }

    /// Build a `Shared` whose bootstrap loader reads a class-library directory.
    ///
    /// This is the class-library entry point: `stdlib/c1/classes` is read through the
    /// ordinary [`DirectorySource`], so classes get the same `(loader, name)` identity as
    /// any other source and no second class table is introduced. The loader does not read
    /// the directory up front; a class is parsed when it is first loaded.
    pub fn with_library_dir(root: impl Into<PathBuf>) -> Self {
        Self::with_bootstrap(Arc::new(DirectorySource::new(root)))
    }

    /// Add a loader parented to `parent` and make it the application loader.
    ///
    /// A runner calls this once for its classpath. The VM's own child loaders (for a user
    /// `ClassLoader` instance) are added through [`Shared::add_child_loader`] and do not
    /// replace the application loader.
    pub fn add_loader(
        &self,
        parent: LoaderId,
        source: Arc<dyn ClassSource>,
    ) -> Result<LoaderId, VmError> {
        self.classes
            .write()
            .expect("class table lock poisoned")
            .add_application_loader(parent, source)
    }

    /// Add a child loader without making it the application loader.
    ///
    /// [`Shared::loader_id_for`] uses this for a `java.lang.ClassLoader` subclass instance
    /// that no native had seen yet. The child has an empty source: it defines only classes
    /// handed to its `defineClass`, and delegates every `loadClass` lookup to its parent.
    pub(crate) fn add_child_loader(
        &self,
        parent: LoaderId,
        source: Arc<dyn ClassSource>,
    ) -> Result<LoaderId, VmError> {
        self.classes
            .write()
            .expect("class table lock poisoned")
            .add_loader(parent, source)
    }

    /// The application loader: the loader a runner added last, or the bootstrap loader
    /// when none was added.
    ///
    /// `Class.forName(String)` needs a loader but its native ABI receives the *declaring*
    /// class's loader (`java.lang.Class` is a bootstrap class), not the caller's. In this
    /// VM there is one application loader, so resolving through it is the same parent-first
    /// lookup the caller's loader would perform.
    pub fn application_loader(&self) -> LoaderId {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .application_loader()
    }

    /// The parent loader of `loader`, if it has one.
    ///
    /// The bootstrap loader has no parent. The application loader's parent is the
    /// bootstrap loader; [`crate::class_loader`] maps that to a null `ClassLoader.getParent`
    /// because this VM has no separate platform loader.
    pub fn loader_parent(&self, loader: LoaderId) -> Option<LoaderId> {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .parent(loader)
    }

    /// A stable display name for a loader.
    ///
    /// The application loader and the bootstrap loader are both `"rava"`: this VM has no
    /// platform loader, and a `ClassLoader` object is only ever allocated for a non-bootstrap
    /// loader. A child loader created for a user `ClassLoader` instance is
    /// `"rava-child-<loader id>"`, which is stable for the life of the `Shared` because a
    /// loader id is never reused.
    pub fn loader_name(&self, loader: LoaderId) -> String {
        if loader == self.application_loader() || loader == LoaderId::BOOTSTRAP {
            "rava".to_owned()
        } else {
            format!("rava-child-{}", loader.0)
        }
    }

    pub fn loader_exists(&self, loader: LoaderId) -> bool {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .has_loader(loader)
    }

    pub fn load_class(&self, loader: LoaderId, name: &str) -> Result<ClassId, VmError> {
        self.classes
            .write()
            .expect("class table lock poisoned")
            .load_class(loader, name)
    }

    /// Load a class from the bootstrap (class-library) loader.
    ///
    /// The class is located through the delegation chain, so a child loader's request for a
    /// library class still defines it in the bootstrap loader.
    pub fn load_library_class(&self, name: &str) -> Result<ClassId, VmError> {
        self.load_class(LoaderId::BOOTSTRAP, name)
    }

    /// Load a library class and decode its C1 metadata in one step.
    ///
    /// Decoding reads attributes only. A signature-only stub with no `Code` attribute
    /// loads and exposes its metadata; nothing is initialized or executed.
    pub fn library_metadata(&self, name: &str) -> Result<ClassMetadata, VmError> {
        let id = self.load_library_class(name)?;
        self.entry(id)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", id.0)))?
            .metadata()
    }

    /// The class object for one class identity, allocated on first use.
    ///
    /// The cache is keyed by [`ClassId`], which is `(defining loader, binary name)`, so
    /// two loaders that define the same name get distinct class objects. The returned
    /// handle is stable for the life of the `Shared`: class objects are never freed.
    ///
    /// Lock order is cache, then heap. No path takes the heap lock before this cache,
    /// which is what keeps the pair deadlock-free at the native boundary.
    pub fn class_object(&self, class: ClassId) -> Result<ObjRef, VmError> {
        if self.entry(class).is_none() {
            return Err(VmError::Loader(format!(
                "class id {} is not loaded",
                class.0
            )));
        }
        let mut cache = self
            .class_objects
            .lock()
            .expect("class-object cache lock poisoned");
        if let Some(reference) = cache.get(&class) {
            return Ok(*reference);
        }
        let reference = self
            .heap
            .lock()
            .expect("heap lock poisoned")
            .allocate_class(class);
        cache.insert(class, reference);
        Ok(reference)
    }

    /// The class object for one primitive kind, allocated on first use.
    ///
    /// A primitive has no defining loader and no class file, so its class object is
    /// keyed by the kind alone: one object per primitive for the life of the `Shared`.
    /// `Class.forName("int")` and `Integer.TYPE` both resolve here, which is what makes
    /// them reference-identical. The returned handle is stable: primitive class objects
    /// are never freed and are reported as roots by [`Shared::roots`].
    ///
    /// Lock order is cache, then heap, matching [`Shared::class_object`].
    pub fn primitive_class(&self, kind: PrimitiveKind) -> ObjRef {
        let mut cache = self
            .primitive_classes
            .lock()
            .expect("primitive-class cache lock poisoned");
        if let Some(reference) = cache.get(&kind) {
            return *reference;
        }
        let reference = self
            .heap
            .lock()
            .expect("heap lock poisoned")
            .allocate_primitive_class(kind);
        cache.insert(kind, reference);
        reference
    }

    /// The array class object for one component, allocated on first use.
    ///
    /// The component is the whole identity of an array class, so `int[]` is keyed by
    /// [`ClassRef::Primitive`]`(Int)` and `int[][]` by the `int[]` ref. A second request
    /// for the same component returns the same handle, which is what makes
    /// `Class.forName("[I")`, `int[].class` and a `new int[...]` receiver's `getClass()`
    /// reference-identical. The returned handle is stable: array class objects are never
    /// freed and are reported as roots by [`Shared::roots`].
    ///
    /// A named component must already be loaded. Lock order is cache, then heap, matching
    /// [`Shared::class_object`].
    pub fn array_class(&self, component: ClassRef) -> Result<ObjRef, VmError> {
        self.validate_class_ref(&component)?;
        let mut cache = self
            .array_classes
            .lock()
            .expect("array-class cache lock poisoned");
        if let Some(reference) = cache.get(&component) {
            return Ok(*reference);
        }
        let reference = self
            .heap
            .lock()
            .expect("heap lock poisoned")
            .allocate_array_class(component.clone());
        cache.insert(component, reference);
        Ok(reference)
    }

    /// The class object a [`ClassRef`] denotes: a loaded class, a primitive or an array.
    pub fn class_object_for_ref(&self, class_ref: &ClassRef) -> Result<ObjRef, VmError> {
        match class_ref {
            ClassRef::Named(class) => self.class_object(*class),
            ClassRef::Primitive(kind) => Ok(self.primitive_class(*kind)),
            ClassRef::Array(array) => self.array_class(array.component.clone()),
        }
    }

    /// The JVM field descriptor of a [`ClassRef`].
    ///
    /// A named class contributes `Linternal/Name;`, a primitive its one-character
    /// descriptor and an array a `[` followed by its component's descriptor. A named
    /// component must be loaded.
    pub fn class_ref_descriptor(&self, class_ref: &ClassRef) -> Result<String, VmError> {
        match class_ref {
            ClassRef::Named(class) => {
                let entry = self.entry(*class).ok_or_else(|| {
                    VmError::Loader(format!("class id {} is not loaded", class.0))
                })?;
                Ok(format!("L{};", entry.name))
            }
            ClassRef::Primitive(kind) => Ok(kind.descriptor().to_owned()),
            ClassRef::Array(array) => self.array_descriptor(array),
        }
    }

    /// The JVM field descriptor of an array class (`[I`, `[Ljava/lang/String;`).
    pub fn array_descriptor(&self, array: &ArrayClass) -> Result<String, VmError> {
        Ok(format!("[{}", self.class_ref_descriptor(&array.component)?))
    }

    /// The name of a [`ClassRef`] as `Class.getName()` reports it.
    ///
    /// A named class reports its dotted binary name, a primitive its Java name and an
    /// array the JDK's descriptor form with dots (`[I`, `[[I`, `[Ljava.lang.String;`).
    pub fn class_ref_name(&self, class_ref: &ClassRef) -> Result<String, VmError> {
        match class_ref {
            ClassRef::Named(class) => {
                let entry = self.entry(*class).ok_or_else(|| {
                    VmError::Loader(format!("class id {} is not loaded", class.0))
                })?;
                Ok(entry.name.replace('/', "."))
            }
            ClassRef::Primitive(kind) => Ok(kind.name().to_owned()),
            ClassRef::Array(array) => self.array_name(array),
        }
    }

    /// The `Class.getName()` of an array class.
    pub fn array_name(&self, array: &ArrayClass) -> Result<String, VmError> {
        Ok(self.array_descriptor(array)?.replace('/', "."))
    }

    /// Parse a field descriptor into a [`ClassRef`].
    ///
    /// A named component is resolved through `loader`, which is the declaring class's
    /// loader for a member type and the bootstrap loader for `Class.forName`. Arrays may
    /// nest (`[[I`, `[[Ljava/lang/String;`); a primitive component is a one-character
    /// descriptor and `void` is not a legal component. A malformed descriptor is a typed
    /// error rather than a guessed class.
    pub fn class_ref_for_descriptor(
        &self,
        loader: LoaderId,
        descriptor: &str,
    ) -> Result<ClassRef, VmError> {
        let bytes = descriptor.as_bytes();
        if bytes.first() == Some(&b'[') {
            let mut dimensions = 0;
            while bytes.get(dimensions) == Some(&b'[') {
                dimensions += 1;
            }
            let element = &descriptor[dimensions..];
            let mut class_ref = match object_descriptor_name(element) {
                Some(internal) => {
                    if internal.is_empty() {
                        return Err(malformed_array_descriptor(descriptor));
                    }
                    ClassRef::Named(self.load_class(loader, internal)?)
                }
                None => match PrimitiveKind::from_descriptor(element) {
                    Some(PrimitiveKind::Void) | None => {
                        return Err(malformed_array_descriptor(descriptor));
                    }
                    Some(kind) => ClassRef::Primitive(kind),
                },
            };
            for _ in 0..dimensions {
                class_ref = ClassRef::array(class_ref);
            }
            return Ok(class_ref);
        }
        if let Some(internal) = object_descriptor_name(descriptor) {
            if internal.is_empty() {
                return Err(malformed_descriptor(descriptor));
            }
            return Ok(ClassRef::Named(self.load_class(loader, internal)?));
        }
        PrimitiveKind::from_descriptor(descriptor)
            .map(ClassRef::Primitive)
            .ok_or_else(|| malformed_descriptor(descriptor))
    }

    fn validate_class_ref(&self, class_ref: &ClassRef) -> Result<(), VmError> {
        match class_ref {
            ClassRef::Named(class) => {
                if self.entry(*class).is_none() {
                    return Err(VmError::Loader(format!(
                        "class id {} is not loaded",
                        class.0
                    )));
                }
                Ok(())
            }
            ClassRef::Primitive(_) => Ok(()),
            ClassRef::Array(array) => self.validate_class_ref(&array.component),
        }
    }

    /// The value of a static field, including the primitive wrapper `TYPE` fields.
    ///
    /// The statics table is the ordinary home of a static field's value, but the C1 stubs
    /// carry no initializer `Code`, so `Integer.TYPE` and the other eight wrapper `TYPE`
    /// fields would read as absent. This resolves them virtually: a missing
    /// `TYPE:Ljava/lang/Class;` on one of the nine wrapper classes returns the cached
    /// primitive class object, which is the same object `Class.forName("int")` returns.
    /// Nothing is written into the statics table, so the value is not duplicated.
    ///
    /// Returns `None` for any other missing field, so the interpreter reports it exactly
    /// as before.
    pub fn static_field_value(
        &self,
        class: ClassId,
        name: &str,
        descriptor: &str,
    ) -> Result<Option<Value>, VmError> {
        let entry = self
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        let stored = entry
            .statics
            .lock()
            .expect("static field lock poisoned")
            .get(&(name.to_owned(), descriptor.to_owned()))
            .copied();
        if stored.is_some() {
            return Ok(stored);
        }
        if name == "TYPE" && descriptor == "Ljava/lang/Class;" {
            if let Some(kind) = PrimitiveKind::from_wrapper_class(&entry.name) {
                return Ok(Some(Value::Ref(self.primitive_class(kind))));
            }
        }
        // The VM does not run an enum class's `<clinit>`, which is where javac stores each
        // constant, so a static field of the enum's own type resolves to the canonical
        // enum-constant object. Compiled code that reads `TimeUnit.MILLISECONDS` (or any
        // other enum constant) therefore sees a real object, and two reads of the same
        // constant are reference-identical.
        if let Some(value) = self.enum_static_constant(&entry, name, descriptor)? {
            return Ok(Some(value));
        }
        // A declared static field that no initializer has written is readable all the
        // same: JVMS §5.4.2 preparation gives it its type's default, and a `static final`
        // takes its `ConstantValue`. The statics table starts empty, so a field such as
        // CGLIB's `ClassEmitter.hookCounter` (no initializer, so no `putstatic`) resolves
        // from its declaration here.
        self.declared_static_value(&entry, name, descriptor)
    }

    /// The value of a declared static field whose statics entry is absent.
    ///
    /// `ConstantValue` is the field's initial value (JVMS §4.7.2); every other type gets
    /// its default. Only a declaration in this class is considered, so a misspelt field
    /// still reports as absent.
    fn declared_static_value(
        &self,
        entry: &crate::loader::ClassEntry,
        name: &str,
        descriptor: &str,
    ) -> Result<Option<Value>, VmError> {
        let file = &entry.file;
        for field in &file.fields {
            if !field.is_static()
                || file.field_name(field)? != name
                || file.field_descriptor(field)? != descriptor
            {
                continue;
            }
            let constant = file.constant_value(field).map_err(VmError::ClassFile)?;
            let value = match constant {
                Some(rava_classfile::Constant::Integer(value)) => Value::Int(*value),
                Some(rava_classfile::Constant::Float(value)) => Value::Float(*value),
                Some(rava_classfile::Constant::Long(value)) => Value::Long(*value),
                Some(rava_classfile::Constant::Double(value)) => Value::Double(*value),
                Some(rava_classfile::Constant::String { string_index }) => {
                    let text = file
                        .constant_pool
                        .utf8(*string_index)
                        .map_err(VmError::ClassFile)?;
                    Value::Ref(self.intern_string(text))
                }
                _ => Value::default_for(descriptor),
            };
            return Ok(Some(value));
        }
        Ok(None)
    }

    /// The static-field keys the VM has written into `class`'s statics table.
    ///
    /// The C1 projection carries only public members, so a VM-installed private static
    /// such as `sun.misc.Unsafe.theUnsafe` has a value but no class-file declaration.
    /// Reflection uses this list to expose those entries as declared fields; a key the
    /// metadata already declares is filtered by the caller, so `System.out` and `err`
    /// appear once. The keys are sorted for a deterministic `getDeclaredFields` order.
    pub fn installed_static_fields(
        &self,
        class: ClassId,
    ) -> Result<Vec<(String, String)>, VmError> {
        let entry = self
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        let mut keys: Vec<(String, String)> = entry
            .statics
            .lock()
            .expect("static field lock poisoned")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        Ok(keys)
    }

    /// Whether `class`'s statics table holds exactly this field key.
    ///
    /// This answers the declaration question for a VM-installed field whose descriptor the
    /// C1 metadata omits, without inventing a value when the key is absent.
    pub fn has_installed_static(
        &self,
        class: ClassId,
        name: &str,
        descriptor: &str,
    ) -> Result<bool, VmError> {
        let entry = self
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        Ok(entry
            .statics
            .lock()
            .expect("static field lock poisoned")
            .contains_key(&(name.to_owned(), descriptor.to_owned())))
    }

    /// Write one static field value into `class`'s statics table.
    ///
    /// This is the write half of [`Shared::static_field_value`] for
    /// `java.lang.reflect.Field.set(null, value)`. It does not run an initializer and does
    /// not validate the descriptor against the class file: the reflected `Field` already
    /// names the declaration or the installed static the caller read.
    pub fn set_static_field(
        &self,
        class: ClassId,
        name: &str,
        descriptor: &str,
        value: Value,
    ) -> Result<(), VmError> {
        let entry = self
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        entry
            .statics
            .lock()
            .expect("static field lock poisoned")
            .insert((name.to_owned(), descriptor.to_owned()), value);
        Ok(())
    }

    /// The canonical enum object for a static constant field of an enum class.
    ///
    /// Only a static field whose descriptor is `L<this class>;` on an `ACC_ENUM` class is
    /// treated as a constant: that is exactly the shape javac emits for one, and any
    /// other absent static stays absent so the missing value is still reported.
    fn enum_static_constant(
        &self,
        entry: &crate::loader::ClassEntry,
        name: &str,
        descriptor: &str,
    ) -> Result<Option<Value>, VmError> {
        let metadata = entry.metadata()?;
        if !metadata.is_enum() {
            return Ok(None);
        }
        let own_descriptor = format!("L{};", entry.name);
        if descriptor != own_descriptor {
            return Ok(None);
        }
        let Some(field) = metadata.field(name) else {
            return Ok(None);
        };
        if !field.is_static() {
            return Ok(None);
        }
        let object = self.enum_constant(entry.id, name)?;
        Ok(Some(Value::Ref(object)))
    }

    /// The `java.lang.reflect.Type` object for one structural type, allocated on first
    /// use.
    ///
    /// The key is the whole structure, so two resolutions of the same signature — the
    /// return type and the parameter type of one generic method, or the same field queried
    /// twice — return the same handle. That is what makes `==` on two reflections of one
    /// declaration true, as it is on the JDK. A raw class type never reaches this cache:
    /// it is a `Class` object, because `java.lang.Class` implements `Type`.
    ///
    /// Lock order is cache, then heap, matching [`Shared::class_object`].
    pub fn type_object(&self, ty: TypeObject) -> ObjRef {
        let mut cache = self
            .type_objects
            .lock()
            .expect("generic-type cache lock poisoned");
        if let Some(reference) = cache.get(&ty) {
            return *reference;
        }
        let reference = self
            .heap
            .lock()
            .expect("heap lock poisoned")
            .allocate_type(ty.clone());
        cache.insert(ty, reference);
        reference
    }

    /// The reflected-member object for one `(class, kind, name, descriptor)`, allocated on
    /// first use.
    ///
    /// The key includes the declaring class identity, so two loaders that define the same
    /// name get distinct member objects, and a field and a method with the same name and
    /// descriptor are distinct. The returned handle is stable for the life of the
    /// `Shared`: member objects are never freed.
    ///
    /// Lock order is cache, then heap, matching [`Shared::class_object`]. No path takes
    /// the heap lock before a cache lock, which keeps the pair deadlock-free.
    pub fn reflect_member(
        &self,
        class: ClassId,
        kind: MemberKind,
        name: &str,
        descriptor: &str,
    ) -> Result<ObjRef, VmError> {
        if self.entry(class).is_none() {
            return Err(VmError::Loader(format!(
                "class id {} is not loaded",
                class.0
            )));
        }
        let mut cache = self
            .reflect_members
            .lock()
            .expect("reflected-member cache lock poisoned");
        let key = (class, kind, name.to_owned(), descriptor.to_owned());
        if let Some(reference) = cache.get(&key) {
            return Ok(*reference);
        }
        let reference = self
            .heap
            .lock()
            .expect("heap lock poisoned")
            .allocate_reflect(ReflectMember {
                kind,
                class,
                name: key.2.clone(),
                descriptor: key.3.clone(),
            });
        cache.insert(key, reference);
        Ok(reference)
    }

    /// The generated proxy class for a defining loader and interface list, if it was
    /// already created.
    ///
    /// The key is the defining loader plus the deduplicated interface identities, so
    /// `Proxy.getProxyClass` returns one class object per interface list and repeated
    /// calls observe the same `Class`. The value is a [`ClassId`], not a heap reference:
    /// the class table owns the entry and [`Shared::class_object`] owns its class object.
    ///
    /// Lock order is this cache alone; no heap lock is taken while it is held.
    pub fn proxy_class(&self, loader: LoaderId, interfaces: &[ClassId]) -> Option<ClassId> {
        self.proxy_classes
            .lock()
            .expect("generated-proxy cache lock poisoned")
            .get(&(loader, interfaces.to_vec()))
            .copied()
    }

    /// Record a generated proxy class for a defining loader and interface list.
    ///
    /// The caller has already defined the class through [`Shared::define_class`], so the
    /// verified class table entry exists before the cache can name it.
    pub fn record_proxy_class(&self, loader: LoaderId, interfaces: Vec<ClassId>, class: ClassId) {
        self.proxy_classes
            .lock()
            .expect("generated-proxy cache lock poisoned")
            .insert((loader, interfaces), class);
    }

    /// Record `AccessibleObject.setAccessible`'s flag for one member.
    ///
    /// There is no access-control check in this VM, so this is the whole meaning of the
    /// flag: `isAccessible` reports it and `setAccessible(false)` clears it.
    pub fn set_accessible(&self, member: ObjRef, accessible: bool) {
        let mut members = self
            .accessible
            .lock()
            .expect("accessible-set lock poisoned");
        if accessible {
            members.insert(member);
        } else {
            members.remove(&member);
        }
    }

    /// `AccessibleObject.isAccessible`: whether `setAccessible(true)` was called.
    pub fn is_accessible(&self, member: ObjRef) -> bool {
        self.accessible
            .lock()
            .expect("accessible-set lock poisoned")
            .contains(&member)
    }

    /// Allocate an annotation instance over its annotation type and encoded values.
    ///
    /// Annotation instances are ordinary heap objects: no cache owns them, so a second
    /// query returns a second object. Two instances of the same encoded annotation
    /// compare equal through `Annotation.equals` (the bytes of their canonical encoding),
    /// which is the observable contract this slice provides; identity is not shared.
    pub fn annotation_object(
        &self,
        class: ClassId,
        loader: LoaderId,
        values: Vec<rava_classfile::AnnotationValue>,
    ) -> Result<ObjRef, VmError> {
        if self.entry(class).is_none() {
            return Err(VmError::Loader(format!(
                "class id {} is not loaded",
                class.0
            )));
        }
        Ok(self.heap().allocate_annotation(class, loader, values))
    }

    /// The annotation instance behind a reference, if it is one.
    ///
    /// A null reference and every other heap object return `None`, so a caller can use
    /// this as a dispatch test without treating a non-annotation receiver as an error.
    pub fn annotation(&self, reference: ObjRef) -> Result<Option<AnnotationObject>, VmError> {
        if reference.is_null() {
            return Ok(None);
        }
        let heap = self.heap();
        match heap.get(reference) {
            Ok(HeapObject::Annotation(annotation)) => Ok(Some(annotation.clone())),
            Ok(_) => Ok(None),
            Err(error) => Err(VmError::Native(error.to_string())),
        }
    }

    /// The canonical enum-constant object for `(class, name)`, allocated on first use.
    ///
    /// The VM does not run the enum's `<clinit>`, so this object is not the enum's static
    /// field value; it names the constant instead. Caching it makes two reads of the same
    /// annotation element reference-identical, which is what Java code that compares
    /// enum constants with `==` expects.
    ///
    /// Lock order is cache, then heap, matching [`Shared::class_object`].
    pub fn enum_constant(&self, class: ClassId, name: &str) -> Result<ObjRef, VmError> {
        if self.entry(class).is_none() {
            return Err(VmError::Loader(format!(
                "class id {} is not loaded",
                class.0
            )));
        }
        let mut cache = self
            .enum_constants
            .lock()
            .expect("enum-constant cache lock poisoned");
        let key = (class, name.to_owned());
        if let Some(reference) = cache.get(&key) {
            return Ok(*reference);
        }
        let reference = self
            .heap
            .lock()
            .expect("heap lock poisoned")
            .allocate_enum_constant(class, name);
        cache.insert(key, reference);
        Ok(reference)
    }

    /// The canonical string object for `text`, allocated on first use.
    ///
    /// `String.intern` promises one object per text, so this is a side table keyed by the
    /// content and holding the canonical [`ObjRef`]. The table owns the objects: they are
    /// never freed while `Shared` lives and [`Shared::roots`] reports them, so an interned
    /// string is a permanent root instead of inferred retention.
    ///
    /// Lock order is table, then heap, matching [`Shared::class_object`]. No path takes
    /// the heap lock before this cache, which keeps the pair deadlock-free.
    pub fn intern_string(&self, text: &str) -> ObjRef {
        let mut table = self
            .interned_strings
            .lock()
            .expect("interned-string table lock poisoned");
        if let Some(reference) = table.get(text) {
            return *reference;
        }
        let reference = self
            .heap
            .lock()
            .expect("heap lock poisoned")
            .allocate_string(text);
        table.insert(text.to_owned(), reference);
        reference
    }

    /// Allocate a lambda object over its interface, target and captured arguments.
    ///
    /// Lambdas are ordinary heap objects, not cached: each `invokedynamic` execution
    /// creates one, as the JDK creates one instance per call site activation. The
    /// interpreter's metafactory path is the only caller.
    pub fn allocate_lambda(&self, lambda: crate::heap::LambdaObject) -> ObjRef {
        self.heap().allocate_lambda(lambda)
    }

    /// Box a primitive value as a fresh wrapper heap object.
    ///
    /// There is no small-value cache: two calls with the same value return two distinct
    /// objects, so `==` on boxes is not the JDK's small-value identity. The box is an
    /// ordinary heap object, not a permanent root.
    pub fn boxed_value(&self, boxed: BoxedPrimitive) -> ObjRef {
        self.heap().allocate_boxed(boxed)
    }

    /// Box an `int` as a fresh `java.lang.Integer` heap object.
    pub fn box_int(&self, value: i32) -> ObjRef {
        self.boxed_value(BoxedPrimitive::Integer(value))
    }

    /// Box a `long` as a fresh `java.lang.Long` heap object.
    pub fn box_long(&self, value: i64) -> ObjRef {
        self.boxed_value(BoxedPrimitive::Long(value))
    }

    /// Box a `double` as a fresh `java.lang.Double` heap object.
    pub fn box_double(&self, value: f64) -> ObjRef {
        self.boxed_value(BoxedPrimitive::Double(value))
    }

    /// The boxed primitive behind a reference.
    ///
    /// A null reference and a non-boxed object are typed errors, so a caller never
    /// silently treats an unrelated reference as a box.
    pub fn boxed(&self, reference: ObjRef) -> Result<BoxedPrimitive, VmError> {
        if reference.is_null() {
            return Err(VmError::Native("cannot unbox a null reference".to_owned()));
        }
        let heap = self.heap();
        match heap.get(reference) {
            Ok(HeapObject::Boxed(boxed)) => Ok(*boxed),
            Ok(_) => Err(VmError::Native(format!(
                "{reference} is not a boxed primitive"
            ))),
            Err(error) => Err(VmError::Native(error.to_string())),
        }
    }

    /// The `int` inside a boxed `Integer`.
    ///
    /// A null reference, a non-boxed object and a box of another primitive kind are typed
    /// errors, so a caller never silently treats an unrelated reference as an `int`.
    pub fn unbox_int(&self, reference: ObjRef) -> Result<i32, VmError> {
        let boxed = self.boxed(reference)?;
        boxed.as_int().ok_or_else(|| {
            VmError::Native(format!(
                "{reference} is a boxed {}, not a boxed Integer",
                boxed.binary_name()
            ))
        })
    }

    /// The class object of a heap object: `Object.getClass` without the dispatch.
    ///
    /// An instance reports its defining class, a string reports `java.lang.String`, a
    /// class object (a loaded class or a primitive) reports `java.lang.Class`, a
    /// reflected member reports `java.lang.reflect.Field`, `Method` or `Constructor`, a
    /// box reports its boxed class (`java.lang.Integer`), an annotation reports
    /// `java.lang.annotation.Annotation` (its `annotationType()` names the annotation
    /// type), an enum constant reports its enum class, a `StringBuilder` reports
    /// `java.lang.StringBuilder`, an `ArrayList` reports `java.util.ArrayList`, a
    /// `HashMap` reports `java.util.HashMap`, a lambda reports its functional interface, a
    /// `MethodHandles.Lookup`, a `MethodType` and a `MethodHandle` report their
    /// `java.lang.invoke` class, and an array reports its cached array class (`int[]`,
    /// `String[][]`); those VM-level objects use the bootstrap class library as their
    /// identity.
    pub fn get_class(&self, reference: ObjRef) -> Result<ObjRef, VmError> {
        enum Kind {
            Instance(ClassId),
            Str,
            Class,
            Reflect(MemberKind),
            Boxed(BoxedPrimitive),
            Annotation,
            Enum(ClassId),
            StringBuilder,
            StringBuffer,
            MessageFormat,
            Named(ClassId),
            Array(ClassRef),
            Lambda(ClassId),
            Type(&'static str),
            LogLevel,
            Atomic(&'static str),
            Lock,
            Condition,
            Pattern,
            Matcher,
            Enumeration,
            Stream,
            Spliterator,
            Collector,
            Optional,
            Sink,
            Lookup,
            MethodType,
            MethodHandle,
        }

        let kind = {
            let heap = self.heap();
            match heap
                .get(reference)
                .map_err(|error| VmError::Native(error.to_string()))?
            {
                HeapObject::Instance(instance) => Kind::Instance(instance.class),
                HeapObject::Str(_) => Kind::Str,
                HeapObject::Class(_) => Kind::Class,
                HeapObject::PrimitiveClass(_) => Kind::Class,
                HeapObject::ArrayClass(_) => Kind::Class,
                HeapObject::Reflect(member) => Kind::Reflect(member.kind),
                HeapObject::Boxed(boxed) => Kind::Boxed(*boxed),
                HeapObject::Annotation(_) => Kind::Annotation,
                HeapObject::Enum(constant) => Kind::Enum(constant.class),
                HeapObject::StringBuilder(_) => Kind::StringBuilder,
                HeapObject::StringBuffer(_) => Kind::StringBuffer,
                HeapObject::MessageFormat(_) => Kind::MessageFormat,
                HeapObject::List(list) => Kind::Named(list.class),
                HeapObject::Set(set) => Kind::Named(set.class),
                HeapObject::Map(map) => Kind::Named(map.class),
                HeapObject::Iterator(iterator) => Kind::Named(iterator.class),
                HeapObject::MapEntry(_) => {
                    Kind::Named(self.load_library_class(crate::maps::MAP_ENTRY_CLASS)?)
                }
                HeapObject::LogLevel(_) => Kind::LogLevel,
                HeapObject::Atomic(cell) => Kind::Atomic(cell.class_name()),
                HeapObject::Lock(_) => Kind::Lock,
                HeapObject::FutureTask(_) => {
                    Kind::Named(self.load_library_class(crate::futures::FUTURE_TASK_CLASS)?)
                }
                HeapObject::BitSet(_) => {
                    Kind::Named(self.load_library_class(crate::bitset::BIT_SET_CLASS)?)
                }
                HeapObject::Condition(_) => Kind::Condition,
                HeapObject::Pattern(_) => Kind::Pattern,
                HeapObject::Matcher(_) => Kind::Matcher,
                HeapObject::Enumeration(_) => Kind::Enumeration,
                HeapObject::Stream(stream) => match stream.class {
                    Some(class) => Kind::Named(class),
                    None => Kind::Stream,
                },
                HeapObject::Spliterator(_) => Kind::Spliterator,
                HeapObject::Collector(_) => Kind::Collector,
                HeapObject::Optional(_) => Kind::Optional,
                HeapObject::Sink(_) => Kind::Sink,
                HeapObject::Array(array) => Kind::Array(array.component.clone()),
                HeapObject::Lambda(lambda) => Kind::Lambda(lambda.interface),
                HeapObject::Type(ty) => Kind::Type(ty.class_name()),
                HeapObject::Lookup(_) => Kind::Lookup,
                HeapObject::MethodType(_) => Kind::MethodType,
                HeapObject::MethodHandle(_) => Kind::MethodHandle,
            }
        };

        match kind {
            Kind::Instance(class) => self.class_object(class),
            Kind::Lambda(interface) => self.class_object(interface),
            Kind::Str => {
                let class = self.load_library_class("java/lang/String")?;
                self.class_object(class)
            }
            Kind::Class => {
                let class = self.load_library_class("java/lang/Class")?;
                self.class_object(class)
            }
            Kind::Reflect(kind) => {
                let class = self.load_library_class(kind.class_name())?;
                self.class_object(class)
            }
            Kind::Boxed(boxed) => {
                let class = self.load_library_class(boxed.class_name())?;
                self.class_object(class)
            }
            Kind::Annotation => {
                let class = self.load_library_class("java/lang/annotation/Annotation")?;
                self.class_object(class)
            }
            Kind::Enum(class) => self.class_object(class),
            Kind::StringBuilder => {
                let class = self.load_library_class(crate::collections::STRING_BUILDER_CLASS)?;
                self.class_object(class)
            }
            Kind::StringBuffer => {
                let class = self.load_library_class(crate::format::STRING_BUFFER_CLASS)?;
                self.class_object(class)
            }
            Kind::MessageFormat => {
                let class = self.load_library_class(crate::format::MESSAGE_FORMAT_CLASS)?;
                self.class_object(class)
            }
            Kind::Named(class) => self.class_object(class),
            Kind::Array(component) => self.array_class(component),
            Kind::Type(name) => {
                let class = self.load_library_class(name)?;
                self.class_object(class)
            }
            Kind::LogLevel => {
                let class = self.load_library_class("java/util/logging/Level")?;
                self.class_object(class)
            }
            Kind::Atomic(name) => {
                let class = self.load_library_class(name)?;
                self.class_object(class)
            }
            Kind::Lock => {
                let class = self.load_library_class(crate::locks::REENTRANT_LOCK_CLASS)?;
                self.class_object(class)
            }
            Kind::Condition => {
                let class = self.load_library_class(crate::locks::CONDITION_CLASS)?;
                self.class_object(class)
            }
            Kind::Pattern => {
                let class = self.load_library_class(crate::regex::PATTERN_CLASS)?;
                self.class_object(class)
            }
            Kind::Matcher => {
                let class = self.load_library_class(crate::regex::MATCHER_CLASS)?;
                self.class_object(class)
            }
            Kind::Enumeration => {
                let class = self.load_library_class("java/util/Enumeration")?;
                self.class_object(class)
            }
            Kind::Stream => {
                let class = self.load_library_class("java/util/stream/Stream")?;
                self.class_object(class)
            }
            Kind::Spliterator => {
                let class = self.load_library_class("java/util/Spliterator")?;
                self.class_object(class)
            }
            Kind::Collector => {
                let class = self.load_library_class("java/util/stream/Collector")?;
                self.class_object(class)
            }
            Kind::Optional => {
                let class = self.load_library_class("java/util/Optional")?;
                self.class_object(class)
            }
            Kind::Sink => {
                let class = self.load_library_class("java/util/function/Consumer")?;
                self.class_object(class)
            }
            Kind::Lookup => {
                let class = self.load_library_class("java/lang/invoke/MethodHandles$Lookup")?;
                self.class_object(class)
            }
            Kind::MethodType => {
                let class = self.load_library_class("java/lang/invoke/MethodType")?;
                self.class_object(class)
            }
            Kind::MethodHandle => {
                let class = self.load_library_class("java/lang/invoke/MethodHandle")?;
                self.class_object(class)
            }
        }
    }

    /// The instance-field layout of a class: superclass slots first, then this class's
    /// non-static fields in class-file order.
    ///
    /// This is the layout [`crate::Heap::allocate_instance`] fills with defaults and the
    /// one `getfield`/`putfield` index into, so a field resolved in a superclass keeps its
    /// index in every subclass. Static fields are excluded: the layout describes object
    /// state only. The superclass chain is walked through the defining loader, so the
    /// layout is built from the same class identities as the rest of the VM.
    pub fn field_layout(&self, class: ClassId) -> Result<FieldLayout, VmError> {
        let mut layout = FieldLayout::new();
        self.collect_instance_fields(class, &mut layout)?;
        Ok(layout)
    }

    /// The superclass a class-file walk should continue at.
    ///
    /// `java.lang.StringBuilder` extends the package-private
    /// `java.lang.AbstractStringBuilder`, which `ct.sym` omits, so the committed C1 stub
    /// tree has no class file for it. The VM's class library has no members there, so the
    /// walk continues at `java.lang.Object` instead of failing to load a class the library
    /// does not ship. Every other class resolves the superclass its class file names, and
    /// a genuinely missing superclass is still a loader error.
    pub fn resolution_superclass(&self, class: ClassId) -> Result<Option<ClassId>, VmError> {
        let entry = self
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        let Some(super_name) = entry.file.super_class_name()? else {
            return Ok(None);
        };
        let super_name = super_name.to_owned();
        let super_name = if (entry.name == crate::collections::STRING_BUILDER_CLASS
            || entry.name == crate::format::STRING_BUFFER_CLASS)
            && super_name == "java/lang/AbstractStringBuilder"
        {
            "java/lang/Object".to_owned()
        } else if super_name == "java/util/Dictionary" {
            // `ct.sym`'s release-17 view omits `java.util.Dictionary` even though
            // `Hashtable` extends it. `Dictionary` declares no instance fields and only
            // abstract methods, so the walk continues at `Object`; `Hashtable` itself
            // carries the fields and concrete members the VM uses.
            "java/lang/Object".to_owned()
        } else {
            super_name
        };
        Ok(Some(self.load_class(entry.loader, &super_name)?))
    }

    fn collect_instance_fields(
        &self,
        class: ClassId,
        layout: &mut FieldLayout,
    ) -> Result<(), VmError> {
        let entry = self
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        // Load the superclass before pushing this class's fields, so the parent prefix
        // stays at the front of the layout.
        if let Some(super_class) = self.resolution_superclass(class)? {
            self.collect_instance_fields(super_class, layout)?;
        }
        for field in &entry.file.fields {
            if !field.is_static() {
                layout.push(
                    entry.file.field_name(field)?,
                    entry.file.field_descriptor(field)?,
                );
            }
        }
        Ok(())
    }

    /// Allocate an instance of `class`, with defaults for every field in its layout.
    ///
    /// `java.lang.StringBuilder` and `java.util.ArrayList` are VM-level objects rather
    /// than `HeapObject::Instance`s, so their class identities select a dedicated heap
    /// representation. Their constructors are normally the first thing to run, and they
    /// fill the empty object. Every other class gets the ordinary instance layout.
    pub fn allocate_instance(&self, class: ClassId) -> Result<ObjRef, VmError> {
        let entry = self
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        let class = entry.id;
        let name = entry.name.clone();
        match name.as_str() {
            crate::collections::STRING_BUILDER_CLASS => {
                return Ok(self.heap().allocate_string_builder());
            }
            crate::format::STRING_BUFFER_CLASS => {
                return Ok(self.heap().allocate_string_buffer());
            }
            crate::format::MESSAGE_FORMAT_CLASS => {
                return Ok(self.heap().allocate_message_format(String::new()));
            }
            "java/lang/String" => {
                return Ok(self.heap().allocate_string(String::new()));
            }
            crate::locks::REENTRANT_LOCK_CLASS => {
                return Ok(self.heap().allocate_lock());
            }
            crate::futures::FUTURE_TASK_CLASS => {
                return Ok(self.heap().allocate_future_task(ObjRef::NULL));
            }
            crate::bitset::BIT_SET_CLASS => {
                return Ok(self.heap().allocate_bit_set());
            }
            crate::atomic::ATOMIC_BOOLEAN_CLASS
            | crate::atomic::ATOMIC_INTEGER_CLASS
            | crate::atomic::ATOMIC_LONG_CLASS
            | crate::atomic::ATOMIC_REFERENCE_CLASS => {
                return Ok(self
                    .heap()
                    .allocate_atomic(crate::atomic::initial_cell(&name)));
            }
            _ => {}
        }
        // A Spring class may extend a VM container shape and add fields (for example
        // `AbstractBeanFactory$BeanPostProcessorCacheAwareList` extends
        // `CopyOnWriteArrayList` and adds `this$0`). The shape is still selected from the
        // superclass chain, and the subclass's own field layout starts at its defaults.
        if let Some(kind) = self.container_kind(class)? {
            // A container base class keeps its state in the heap shape, not in instance
            // fields, so its layout is empty and its superclass chain is not consulted.
            // `LinkedList`'s superclass is `AbstractSequentialList`, which the C1 tree
            // does not project (it is not a manifest owner); allocating a linked list must
            // not fail because of a field layout it never uses.
            let fields = if Self::is_container_base(&name) {
                Vec::new()
            } else {
                self.field_layout(class)?.defaults()
            };
            return Ok(match kind {
                VmContainerKind::List => self.heap().allocate_list_with_fields(class, fields),
                VmContainerKind::Set => self.heap().allocate_set_with_fields(class, fields),
                VmContainerKind::Map => self.heap().allocate_map_with_fields(class, fields),
            });
        }
        let layout = self.field_layout(class)?;
        Ok(self.heap().allocate_instance(class, &layout))
    }

    /// The VM container shape a class is or extends, if any.
    fn container_kind(&self, class: ClassId) -> Result<Option<VmContainerKind>, VmError> {
        let mut current = Some(class);
        while let Some(id) = current {
            let entry = self
                .entry(id)
                .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", id.0)))?;
            match entry.name.as_str() {
                crate::collections::ARRAY_LIST_CLASS
                | crate::collections::LINKED_LIST_CLASS
                | crate::collections::COPY_ON_WRITE_ARRAY_LIST_CLASS
                | crate::collections::ARRAY_DEQUE_CLASS
                | crate::collections::LINKED_BLOCKING_QUEUE_CLASS
                | crate::collections::CONCURRENT_LINKED_DEQUE_CLASS
                | crate::collections::CONCURRENT_LINKED_QUEUE_CLASS
                | crate::collections::STACK_CLASS => {
                    return Ok(Some(VmContainerKind::List));
                }
                crate::collections::LINKED_HASH_SET_CLASS
                | crate::collections::HASH_SET_CLASS
                | crate::collections::TREE_SET_CLASS
                | crate::collections::COPY_ON_WRITE_ARRAY_SET_CLASS => {
                    return Ok(Some(VmContainerKind::Set));
                }
                crate::maps::HASH_MAP_CLASS
                | crate::maps::LINKED_HASH_MAP_CLASS
                | crate::maps::HASHTABLE_CLASS
                | crate::maps::PROPERTIES_CLASS
                | crate::maps::TREE_MAP_CLASS
                | crate::maps::WEAK_HASH_MAP_CLASS
                | crate::maps::IDENTITY_HASH_MAP_CLASS
                | crate::maps::CONCURRENT_HASH_MAP_CLASS
                | crate::maps::ENUM_MAP_CLASS => return Ok(Some(VmContainerKind::Map)),
                _ => {}
            }
            current = self.resolution_superclass(id)?;
        }
        Ok(None)
    }

    /// Whether `name` is one of the VM container base classes.
    ///
    /// A container's state lives in its heap shape ([`crate::heap::HeapObject::List`], `Set`
    /// or `Map`), so its class-file fields are not part of an instance layout.
    fn is_container_base(name: &str) -> bool {
        matches!(
            name,
            crate::collections::ARRAY_LIST_CLASS
                | crate::collections::LINKED_LIST_CLASS
                | crate::collections::COPY_ON_WRITE_ARRAY_LIST_CLASS
                | crate::collections::ARRAY_DEQUE_CLASS
                | crate::collections::LINKED_BLOCKING_QUEUE_CLASS
                | crate::collections::CONCURRENT_LINKED_DEQUE_CLASS
                | crate::collections::CONCURRENT_LINKED_QUEUE_CLASS
                | crate::collections::STACK_CLASS
                | crate::collections::LINKED_HASH_SET_CLASS
                | crate::collections::HASH_SET_CLASS
                | crate::collections::TREE_SET_CLASS
                | crate::collections::COPY_ON_WRITE_ARRAY_SET_CLASS
                | crate::maps::HASH_MAP_CLASS
                | crate::maps::LINKED_HASH_MAP_CLASS
                | crate::maps::HASHTABLE_CLASS
                | crate::maps::PROPERTIES_CLASS
                | crate::maps::TREE_MAP_CLASS
                | crate::maps::WEAK_HASH_MAP_CLASS
                | crate::maps::IDENTITY_HASH_MAP_CLASS
                | crate::maps::CONCURRENT_HASH_MAP_CLASS
                | crate::maps::ENUM_MAP_CLASS
        )
    }

    pub fn define_class(
        &self,
        loader: LoaderId,
        name: &str,
        bytes: &[u8],
    ) -> Result<ClassId, VmError> {
        self.classes
            .write()
            .expect("class table lock poisoned")
            .define_class(loader, name, bytes)
    }

    pub fn lookup(&self, loader: LoaderId, name: &str) -> Option<ClassId> {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .lookup(loader, name)
    }

    pub fn entry(&self, id: ClassId) -> Option<Arc<ClassEntry>> {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .entry(id)
            .cloned()
    }

    pub fn class_count(&self) -> usize {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .class_count()
    }

    /// Every loaded class entry, in class-table order.
    ///
    /// A class generated while a program runs has no name to look up in advance, so a
    /// caller that wants to inspect it scans the table instead. The returned entries are
    /// cheap `Arc` clones; the table lock is released before the caller reads them.
    pub fn class_entries(&self) -> Vec<Arc<ClassEntry>> {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .entries()
    }

    /// Lock the heap for a short, scoped operation. Never hold this guard across a
    /// Java call.
    pub fn heap(&self) -> HeapGuard<'_> {
        let guard = self.heap.lock().expect("heap lock poisoned");
        mark_held(SharedLock::Heap);
        HeapGuard { guard }
    }

    /// Lock the resource side table for a short, scoped operation.
    ///
    /// The guard must be released before a Java call or an allocation that loads a class;
    /// every native in [`crate::resources`] does that.
    pub(crate) fn resource_state(&self) -> TrackedMutexGuard<'_, crate::resources::ResourceState> {
        self.resources.lock()
    }

    /// Lock the `java.time` side table for a short, scoped operation.
    ///
    /// The values are Rust text and numbers only, so a caller may hold the guard while it
    /// reads a value; it must drop the guard before allocating or running Java code.
    pub(crate) fn time_state(&self) -> MutexGuard<'_, crate::java_time::TimeState> {
        self.time
            .lock()
            .expect("java.time side-table lock poisoned")
    }

    /// Lock the `CountDownLatch` count table for a short, scoped operation.
    pub(crate) fn latch_state(&self) -> MutexGuard<'_, HashMap<ObjRef, usize>> {
        self.latches.lock().expect("latch-state lock poisoned")
    }

    /// Lock the `BigInteger` value table for a short, scoped operation.
    pub(crate) fn big_number_state(&self) -> MutexGuard<'_, crate::big_numbers::BigNumberState> {
        self.big_numbers
            .lock()
            .expect("big-number state lock poisoned")
    }

    /// Lock the random-generator state table for a short, scoped operation.
    pub(crate) fn random_state(&self) -> MutexGuard<'_, crate::random::RandomState> {
        self.random.lock().expect("random state lock poisoned")
    }

    /// Lock the URI state table for a short, scoped operation.
    pub(crate) fn uri_state(&self) -> MutexGuard<'_, crate::uri::UriState> {
        self.uris.lock().expect("URI state lock poisoned")
    }

    /// Lock the `File` path table for a short, scoped operation.
    pub(crate) fn file_state(&self) -> MutexGuard<'_, crate::io_file::FileState> {
        self.files.lock().expect("file state lock poisoned")
    }

    /// Lock the charset state table for a short, scoped operation.
    pub(crate) fn charset_state(&self) -> MutexGuard<'_, crate::charset::CharsetState> {
        self.charsets.lock().expect("charset state lock poisoned")
    }

    /// Lock the `java.beans` state table for a short, scoped operation.
    pub fn bean_state(&self) -> MutexGuard<'_, crate::beans::BeanState> {
        self.beans.lock().expect("bean state lock poisoned")
    }

    /// Lock the reflected-parameter state table for a short, scoped operation.
    pub(crate) fn parameter_state(&self) -> MutexGuard<'_, HashMap<ObjRef, (ObjRef, usize)>> {
        self.parameters
            .lock()
            .expect("parameter state lock poisoned")
    }

    /// Lock the `ServiceLoader` side table for a short, scoped operation.
    ///
    /// The guard must be released before a Java call: instantiating a provider re-enters
    /// the interpreter, which probes this lock. `rava_interp::service_loader` clones the
    /// state it needs and drops the guard before running a constructor.
    pub fn service_state(&self) -> TrackedMutexGuard<'_, crate::services::ServiceState> {
        self.services.lock()
    }

    /// Every URL for a resource, parent-first through the loader chain.
    ///
    /// The bootstrap source is consulted first, then the application or child loader; the
    /// order inside one source is the source's own classpath order. A child loader with an
    /// empty source contributes nothing, which is the Java delegation contract.
    pub fn resource_urls(&self, loader: LoaderId, name: &str) -> Result<Vec<String>, VmError> {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .resource_urls(loader, name)
    }

    /// The bytes of the first resource, parent-first, or `None` when no source has it.
    pub fn read_resource(&self, loader: LoaderId, name: &str) -> Result<Option<Vec<u8>>, VmError> {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .read_resource(loader, name)
    }

    /// Every copy of one resource, parent-first and then in each source's own order.
    ///
    /// `ClassLoader.getResource` stops at the first copy; `ServiceLoader` must not. A
    /// bootstrap source, a directory and a jar can each supply the same name, so the
    /// order here is the bootstrap source first and then the application/child chain.
    pub fn read_resources(&self, loader: LoaderId, name: &str) -> Result<Vec<Vec<u8>>, VmError> {
        self.classes
            .read()
            .expect("class table lock poisoned")
            .read_resources(loader, name)
    }

    pub fn thread_state(&self, id: u64) -> ThreadState {
        ThreadState::new(id)
    }

    /// Attach the runtime's `Arc<Shared>` so `Thread.start` can outlive the current call.
    ///
    /// The CLI and any test that starts a real Java thread must call this once after
    /// creating the `Arc`. A stack-owned `Shared` cannot spawn a thread.
    pub fn attach_self(&self, shared: &Arc<Shared>) {
        let _ = self.self_arc.set(Arc::downgrade(shared));
    }

    /// The runtime's `Arc<Shared>`, when the owner attached it.
    pub fn self_arc(&self) -> Option<Arc<Shared>> {
        self.self_arc.get().and_then(Weak::upgrade)
    }

    /// The id to assign to the next real Java thread.
    pub fn next_thread_id(&self) -> u64 {
        self.next_thread_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Record the identity of a `Thread` object at construction time.
    ///
    /// The id is claimed here, not in `start`, so a constructed-but-not-started thread
    /// already has the id `getId` reports and `start` reuses it. A `None` name becomes
    /// the JDK-shaped default `Thread-<id>`. A second constructor call on the same
    /// object keeps the first record, which is the identity the object was created with.
    pub fn init_thread_metadata(&self, thread: ObjRef, name: Option<String>) -> ThreadMetadata {
        let mut metadata = self
            .thread_metadata
            .lock()
            .expect("thread metadata lock poisoned");
        if let Some(existing) = metadata.get(&thread) {
            return existing.clone();
        }
        let id = self.next_thread_id();
        let entry = ThreadMetadata {
            id,
            name: name.unwrap_or_else(|| format!("Thread-{id}")),
            daemon: false,
            priority: 5,
            state: ThreadLifecycle::New,
            uncaught_handler: None,
            inherited_thread_locals: Vec::new(),
        };
        metadata.insert(thread, entry.clone());
        entry
    }

    /// Record the main thread the first time `currentThread` allocates its `Thread`
    /// object.
    ///
    /// Main is id 1, named `main`, non-daemon, priority 5 and `RUNNABLE`. It is marked
    /// started and alive so `setDaemon` after start throws like it does on the JDK's
    /// main thread, and `isAlive` answers true.
    pub fn ensure_main_thread_metadata(&self, thread: ObjRef) -> ThreadMetadata {
        let entry = {
            let mut metadata = self
                .thread_metadata
                .lock()
                .expect("thread metadata lock poisoned");
            metadata
                .entry(thread)
                .or_insert_with(|| ThreadMetadata {
                    id: 1,
                    name: "main".to_owned(),
                    daemon: false,
                    priority: 5,
                    state: ThreadLifecycle::Runnable,
                    uncaught_handler: None,
                    inherited_thread_locals: Vec::new(),
                })
                .clone()
        };
        if !self.is_thread_started(thread) {
            self.mark_thread_started(thread);
        }
        entry
    }

    /// The identity record of a `Thread`, or `None` for an object this VM did not
    /// create.
    pub fn thread_metadata(&self, thread: ObjRef) -> Option<ThreadMetadata> {
        self.thread_metadata
            .lock()
            .expect("thread metadata lock poisoned")
            .get(&thread)
            .cloned()
    }

    /// Replace a `Thread`'s name. A missing record is left missing.
    pub fn set_thread_name(&self, thread: ObjRef, name: String) {
        if let Some(entry) = self
            .thread_metadata
            .lock()
            .expect("thread metadata lock poisoned")
            .get_mut(&thread)
        {
            entry.name = name;
        }
    }

    /// Replace a `Thread`'s daemon flag. `Thread.setDaemon` checks the started set
    /// before it calls this.
    pub fn set_thread_daemon(&self, thread: ObjRef, daemon: bool) {
        if let Some(entry) = self
            .thread_metadata
            .lock()
            .expect("thread metadata lock poisoned")
            .get_mut(&thread)
        {
            entry.daemon = daemon;
        }
    }

    /// Replace a `Thread`'s priority. `Thread.setPriority` validates the range.
    pub fn set_thread_priority(&self, thread: ObjRef, priority: i32) {
        if let Some(entry) = self
            .thread_metadata
            .lock()
            .expect("thread metadata lock poisoned")
            .get_mut(&thread)
        {
            entry.priority = priority;
        }
    }

    /// Move a `Thread` to a new lifecycle state.
    pub fn set_thread_lifecycle(&self, thread: ObjRef, state: ThreadLifecycle) {
        if let Some(entry) = self
            .thread_metadata
            .lock()
            .expect("thread metadata lock poisoned")
            .get_mut(&thread)
        {
            entry.state = state;
        }
    }

    /// Record a thread's own uncaught-exception handler. `None` clears it.
    ///
    /// A `Thread` constructor always creates the metadata record first, so this leaves
    /// an object the VM did not construct untouched, like the other metadata setters.
    pub fn set_thread_uncaught_handler(&self, thread: ObjRef, handler: Option<ObjRef>) {
        if let Some(entry) = self
            .thread_metadata
            .lock()
            .expect("thread metadata lock poisoned")
            .get_mut(&thread)
        {
            entry.uncaught_handler = handler;
        }
    }

    /// A thread's own uncaught-exception handler, or `None` when it has none.
    pub fn thread_uncaught_handler(&self, thread: ObjRef) -> Option<ObjRef> {
        self.thread_metadata
            .lock()
            .expect("thread metadata lock poisoned")
            .get(&thread)
            .and_then(ThreadMetadata::uncaught_handler)
    }

    /// Install the process-wide default uncaught-exception handler. `None` clears it.
    pub fn set_default_uncaught_handler(&self, handler: Option<ObjRef>) {
        *self
            .default_uncaught_handler
            .lock()
            .expect("default uncaught handler lock poisoned") = handler;
    }

    /// The process-wide default uncaught-exception handler, if one is installed.
    pub fn default_uncaught_handler(&self) -> Option<ObjRef> {
        *self
            .default_uncaught_handler
            .lock()
            .expect("default uncaught handler lock poisoned")
    }

    /// Record the inheritable-thread-local snapshot a constructor took from its parent.
    pub fn set_thread_inherited_locals(&self, thread: ObjRef, entries: Vec<(ObjRef, Value)>) {
        if let Some(entry) = self
            .thread_metadata
            .lock()
            .expect("thread metadata lock poisoned")
            .get_mut(&thread)
        {
            entry.inherited_thread_locals = entries;
        }
    }

    /// Record the `Runnable` supplied to a `Thread` constructor.
    pub fn set_thread_runnable(&self, thread: ObjRef, runnable: Value) {
        self.thread_runnables
            .lock()
            .expect("thread runnable lock poisoned")
            .insert(thread, runnable);
    }

    /// The `Runnable` supplied to a `Thread` constructor, if any.
    pub fn thread_runnable(&self, thread: ObjRef) -> Option<Value> {
        self.thread_runnables
            .lock()
            .expect("thread runnable lock poisoned")
            .get(&thread)
            .copied()
    }

    /// Mark a `Thread` as started and running.
    pub fn mark_thread_started(&self, thread: ObjRef) {
        self.thread_completions
            .lock()
            .expect("thread completion lock poisoned")
            .insert(
                thread,
                Arc::new(ThreadCompletion {
                    finished: Mutex::new(false),
                    signal: std::sync::Condvar::new(),
                }),
            );
        self.thread_started
            .lock()
            .expect("thread started lock poisoned")
            .insert(thread);
        self.thread_alive
            .lock()
            .expect("thread liveness lock poisoned")
            .insert(thread);
    }

    /// Mark a `Thread` as finished.
    pub fn mark_thread_finished(&self, thread: ObjRef) {
        self.thread_alive
            .lock()
            .expect("thread liveness lock poisoned")
            .remove(&thread);
        let completion = self
            .thread_completions
            .lock()
            .expect("thread completion lock poisoned")
            .get(&thread)
            .cloned();
        if let Some(completion) = completion {
            *completion
                .finished
                .lock()
                .expect("thread completion lock poisoned") = true;
            completion.signal.notify_all();
        }
    }

    /// Whether a `Thread` is currently running.
    pub fn is_thread_alive(&self, thread: ObjRef) -> bool {
        self.thread_alive
            .lock()
            .expect("thread liveness lock poisoned")
            .contains(&thread)
    }

    /// Whether a `Thread` has ever been started.
    pub fn is_thread_started(&self, thread: ObjRef) -> bool {
        self.thread_started
            .lock()
            .expect("thread started lock poisoned")
            .contains(&thread)
    }

    /// Install the join handle of a started `Thread`.
    pub fn set_thread_handle(&self, thread: ObjRef, handle: std::thread::JoinHandle<()>) {
        self.thread_handles
            .lock()
            .expect("thread handle lock poisoned")
            .insert(thread, handle);
    }

    /// Associate a started `Thread` object with its VM state.
    pub fn set_thread_state(&self, thread: ObjRef, state: Arc<ThreadState>) {
        self.thread_states
            .lock()
            .expect("thread state lock poisoned")
            .insert(thread, state);
    }

    /// The VM state behind a started `Thread`, if it is still running.
    pub fn thread_state_for(&self, thread: ObjRef) -> Option<Arc<ThreadState>> {
        self.thread_states
            .lock()
            .expect("thread state lock poisoned")
            .get(&thread)
            .cloned()
    }

    /// Forget a finished thread's VM state.
    pub fn remove_thread_state(&self, thread: ObjRef) {
        self.thread_states
            .lock()
            .expect("thread state lock poisoned")
            .remove(&thread);
    }

    /// Join a started `Thread`, waiting at most `timeout` for it to finish.
    ///
    /// `None` waits indefinitely; `Some` returns `false` without consuming the join
    /// handle when the deadline passes first, so a later `join` still waits correctly.
    /// The completion signal outlives the thread, so joining a finished thread returns
    /// immediately.
    pub fn join_thread(&self, thread: ObjRef, timeout: Option<Duration>) -> bool {
        let completion = self
            .thread_completions
            .lock()
            .expect("thread completion lock poisoned")
            .get(&thread)
            .cloned();
        let Some(completion) = completion else {
            return false;
        };
        let mut finished = completion
            .finished
            .lock()
            .expect("thread completion lock poisoned");
        match timeout {
            None => {
                while !*finished {
                    finished = completion
                        .signal
                        .wait(finished)
                        .expect("thread completion lock poisoned");
                }
            }
            Some(timeout) => {
                let start = Instant::now();
                let mut remaining = timeout;
                while !*finished && !remaining.is_zero() {
                    let (guard, _) = completion
                        .signal
                        .wait_timeout(finished, remaining)
                        .expect("thread completion lock poisoned");
                    finished = guard;
                    let Some(left) = timeout.checked_sub(start.elapsed()) else {
                        break;
                    };
                    remaining = left;
                }
                if !*finished {
                    return false;
                }
            }
        }
        drop(finished);
        let handle = self
            .thread_handles
            .lock()
            .expect("thread handle lock poisoned")
            .remove(&thread);
        let joined = handle.is_some();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        self.mark_thread_finished(thread);
        joined
    }

    /// Enter a Java monitor, blocking while another VM thread owns it.
    pub fn monitor_enter(
        &self,
        owner: u64,
        reference: ObjRef,
    ) -> Result<(), crate::thread::MonitorError> {
        if reference.is_null() {
            return Err(crate::thread::MonitorError::Null);
        }
        let mut monitors = self.monitors.lock().expect("monitor table lock poisoned");
        loop {
            match monitors.get_mut(&reference) {
                Some(entry) if entry.owner == owner => {
                    entry.count += 1;
                    return Ok(());
                }
                Some(_) => {
                    monitors = self
                        .monitor_signal
                        .wait(monitors)
                        .expect("monitor table lock poisoned");
                }
                None => {
                    monitors.insert(reference, MonitorOwner { owner, count: 1 });
                    return Ok(());
                }
            }
        }
    }

    /// Exit a Java monitor owned by `owner`.
    pub fn monitor_exit(
        &self,
        owner: u64,
        reference: ObjRef,
    ) -> Result<(), crate::thread::MonitorError> {
        if reference.is_null() {
            return Err(crate::thread::MonitorError::Null);
        }
        let mut monitors = self.monitors.lock().expect("monitor table lock poisoned");
        let Some(entry) = monitors.get_mut(&reference) else {
            return Err(crate::thread::MonitorError::NotOwned);
        };
        if entry.owner != owner {
            return Err(crate::thread::MonitorError::NotOwned);
        }
        if entry.count > 1 {
            entry.count -= 1;
        } else {
            monitors.remove(&reference);
        }
        drop(monitors);
        self.monitor_signal.notify_all();
        Ok(())
    }

    /// Release a monitor and wait for `Object.notify`/`notifyAll`.
    ///
    /// `None` waits indefinitely. `Some` reacquires the monitor with the saved recursion
    /// count and returns normally when the deadline passes without a notification.
    pub fn monitor_wait(
        &self,
        owner: u64,
        reference: ObjRef,
        timeout: Option<Duration>,
    ) -> Result<(), crate::thread::MonitorError> {
        if reference.is_null() {
            return Err(crate::thread::MonitorError::Null);
        }
        let mut monitors = self.monitors.lock().expect("monitor table lock poisoned");
        let Some(entry) = monitors.get(&reference) else {
            return Err(crate::thread::MonitorError::NotOwned);
        };
        if entry.owner != owner {
            return Err(crate::thread::MonitorError::NotOwned);
        }
        let saved = entry.count;
        let generation = {
            let mut generations = self
                .monitor_wait_generations
                .lock()
                .expect("monitor wait lock poisoned");
            *generations.entry(reference).or_insert(0)
        };
        monitors.remove(&reference);
        drop(monitors);
        self.monitor_signal.notify_all();

        let mut generations = self
            .monitor_wait_generations
            .lock()
            .expect("monitor wait lock poisoned");
        match timeout {
            None => {
                while generations.get(&reference).copied().unwrap_or(0) == generation {
                    generations = self
                        .monitor_wait_signal
                        .wait(generations)
                        .expect("monitor wait lock poisoned");
                }
            }
            Some(timeout) => {
                let start = Instant::now();
                let mut remaining = timeout;
                while generations.get(&reference).copied().unwrap_or(0) == generation
                    && !remaining.is_zero()
                {
                    let (guard, _) = self
                        .monitor_wait_signal
                        .wait_timeout(generations, remaining)
                        .expect("monitor wait lock poisoned");
                    generations = guard;
                    let Some(left) = timeout.checked_sub(start.elapsed()) else {
                        break;
                    };
                    remaining = left;
                }
            }
        }
        drop(generations);

        let mut monitors = self.monitors.lock().expect("monitor table lock poisoned");
        loop {
            match monitors.get_mut(&reference) {
                Some(entry) if entry.owner == owner => {
                    entry.count += saved;
                    return Ok(());
                }
                Some(_) => {
                    monitors = self
                        .monitor_signal
                        .wait(monitors)
                        .expect("monitor table lock poisoned");
                }
                None => {
                    monitors.insert(
                        reference,
                        MonitorOwner {
                            owner,
                            count: saved,
                        },
                    );
                    return Ok(());
                }
            }
        }
    }

    /// Notify one or all waiters on a monitor owned by `owner`.
    pub fn monitor_notify(
        &self,
        owner: u64,
        reference: ObjRef,
        all: bool,
    ) -> Result<(), crate::thread::MonitorError> {
        if reference.is_null() {
            return Err(crate::thread::MonitorError::Null);
        }
        let monitors = self.monitors.lock().expect("monitor table lock poisoned");
        let Some(entry) = monitors.get(&reference) else {
            return Err(crate::thread::MonitorError::NotOwned);
        };
        if entry.owner != owner {
            return Err(crate::thread::MonitorError::NotOwned);
        }
        {
            let mut generations = self
                .monitor_wait_generations
                .lock()
                .expect("monitor wait lock poisoned");
            *generations.entry(reference).or_insert(0) += 1;
        }
        drop(monitors);
        if all {
            self.monitor_wait_signal.notify_all();
        } else {
            self.monitor_wait_signal.notify_one();
        }
        Ok(())
    }

    /// The objects whose monitors a running Java thread holds.
    pub fn monitor_roots(&self) -> Vec<ObjRef> {
        self.monitors
            .lock()
            .expect("monitor table lock poisoned")
            .keys()
            .copied()
            .collect()
    }

    /// Register a thread for safepoint coordination.
    ///
    /// The id must be unique for the lifetime of the registry entry. A caller that already
    /// owns a [`ThreadState`] can keep using [`Shared::thread_state`]; this method is the
    /// registration seam a real OS thread uses before it starts executing Java code.
    pub fn register_thread(&self, id: u64) -> Result<Arc<ThreadState>, VmError> {
        let mut threads = self.threads.lock().expect("thread registry lock poisoned");
        if threads.contains_key(&id) {
            return Err(VmError::Native(format!(
                "thread id {id} is already registered"
            )));
        }
        let thread = Arc::new(ThreadState::new(id));
        threads.insert(id, Arc::clone(&thread));
        Ok(thread)
    }

    /// Remove a registered thread, if it is still the registry's entry for its id.
    pub fn unregister_thread(&self, thread: &Arc<ThreadState>) -> bool {
        let mut threads = self.threads.lock().expect("thread registry lock poisoned");
        let id = thread.id();
        if threads
            .get(&id)
            .is_some_and(|registered| Arc::ptr_eq(registered, thread))
        {
            threads.remove(&id);
            true
        } else {
            false
        }
    }

    /// A snapshot of the registered threads, in registry order.
    pub fn registered_threads(&self) -> Vec<Arc<ThreadState>> {
        self.threads
            .lock()
            .expect("thread registry lock poisoned")
            .values()
            .cloned()
            .collect()
    }

    /// The roots published by every registered thread's active frames.
    pub fn registered_roots(&self) -> Vec<ObjRef> {
        let threads = self.registered_threads();
        let borrowed: Vec<&ThreadState> = threads.iter().map(|thread| thread.as_ref()).collect();
        self.roots(&borrowed)
    }

    /// Stop every registered thread at a safepoint and hold the registry open until the
    /// returned guard is dropped.
    ///
    /// Registration and unregistration block while the guard lives, so a thread cannot
    /// disappear between the request and the acknowledgement. The caller must not itself
    /// be registered: waiting for the world would wait for the caller.
    pub fn stop_the_world(&self) -> SafepointGuard<'_> {
        let registry = self.threads.lock().expect("thread registry lock poisoned");
        let threads: Vec<Arc<ThreadState>> = registry.values().cloned().collect();
        for thread in &threads {
            thread.request_park();
        }
        for thread in &threads {
            thread.wait_until_parked();
        }
        SafepointGuard {
            _registry: registry,
            threads,
        }
    }

    /// The reference and class-unloading hook registry. M0 registers callbacks only;
    /// there is no collector and no unloading yet.
    pub fn hooks(&self) -> &Hooks {
        &self.hooks
    }

    /// Collect the VM roots: every non-null class static field, every cached class object
    /// (a loaded class, a primitive or an array class), every reflected member, the
    /// references held by a heap list or map, plus the roots the given threads' active
    /// frames published.
    ///
    /// The class table is snapshotted before any per-class statics lock is taken, and
    /// each statics lock is released before the next class is visited, so this never
    /// holds one shared lock while another is acquired. The class and member objects are
    /// permanent (their caches never free them) and are listed so a future collector sees
    /// the retention instead of inferring it. This returns the roots only, not their
    /// transitive closure; M0 has no collector.
    pub fn roots(&self, threads: &[&ThreadState]) -> Vec<ObjRef> {
        let entries: Vec<Arc<ClassEntry>> = {
            let classes = self.classes.read().expect("class table lock poisoned");
            classes.entries()
        };

        let mut roots = Vec::new();
        let mut seen = HashSet::new();
        for entry in entries {
            let statics = entry.statics.lock().expect("static field lock poisoned");
            for value in statics.values() {
                let Value::Ref(reference) = *value else {
                    continue;
                };
                if !reference.is_null() && seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            let class_objects = self
                .class_objects
                .lock()
                .expect("class-object cache lock poisoned");
            for reference in class_objects.values() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            let primitive_classes = self
                .primitive_classes
                .lock()
                .expect("primitive-class cache lock poisoned");
            for reference in primitive_classes.values() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            let array_classes = self
                .array_classes
                .lock()
                .expect("array-class cache lock poisoned");
            for reference in array_classes.values() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            let reflect_members = self
                .reflect_members
                .lock()
                .expect("reflected-member cache lock poisoned");
            for reference in reflect_members.values() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            let type_objects = self
                .type_objects
                .lock()
                .expect("generic-type cache lock poisoned");
            for (ty, reference) in type_objects.iter() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
                for nested in ty.references() {
                    if !nested.is_null() && seen.insert(nested) {
                        roots.push(nested);
                    }
                }
            }
        }

        {
            let enum_constants = self
                .enum_constants
                .lock()
                .expect("enum-constant cache lock poisoned");
            for reference in enum_constants.values() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            let interned_strings = self
                .interned_strings
                .lock()
                .expect("interned-string table lock poisoned");
            for reference in interned_strings.values() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            // A sorted collection keeps its comparator alive with it.
            let comparators = self
                .sorted_comparators
                .lock()
                .expect("sorted comparator lock poisoned");
            for (object, comparator) in comparators.iter() {
                for reference in [*object, *comparator] {
                    if !reference.is_null() && seen.insert(reference) {
                        roots.push(reference);
                    }
                }
            }
        }

        {
            // A tree view keeps its parent, bounds and comparator reachable.
            let set_views = self
                .sorted_set_views
                .lock()
                .expect("sorted set view lock poisoned");
            for (view, state) in set_views.iter() {
                if seen.insert(*view) {
                    roots.push(*view);
                }
                let mut references = vec![*view];
                match &state.source {
                    SortedSetSource::Set(parent) => references.push(*parent),
                    SortedSetSource::MapKeys(parent) => references.push(*parent),
                }
                for (value, _) in state.lower.iter().chain(state.upper.iter()) {
                    if let Value::Ref(reference) = value {
                        references.push(*reference);
                    }
                }
                for reference in references {
                    if !reference.is_null() && seen.insert(reference) {
                        roots.push(reference);
                    }
                }
            }
            let map_views = self
                .sorted_map_views
                .lock()
                .expect("sorted map view lock poisoned");
            for (view, state) in map_views.iter() {
                if seen.insert(*view) {
                    roots.push(*view);
                }
                let mut references = vec![*view, state.parent];
                for (value, _) in state.lower.iter().chain(state.upper.iter()) {
                    if let Value::Ref(reference) = value {
                        references.push(*reference);
                    }
                }
                for reference in references {
                    if !reference.is_null() && seen.insert(reference) {
                        roots.push(reference);
                    }
                }
            }
        }

        {
            // A `Map.copyOf` result stays a strong root while its flag is recorded.
            let maps = self
                .unmodifiable_maps
                .lock()
                .expect("unmodifiable map lock poisoned");
            for reference in maps.iter() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            // A URL, connection or input stream owns Rust text/bytes in the side table;
            // reporting the keys here keeps that attachment a strong owner until M5.
            let resources = self
                .resources
                .lock()
                .expect("resource side-table lock poisoned");
            for reference in resources.references() {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            // A reflected parameter keeps its executable as a root.
            let parameters = self
                .parameters
                .lock()
                .expect("parameter state lock poisoned");
            for (parameter, (executable, _)) in parameters.iter() {
                for reference in [*parameter, *executable] {
                    if seen.insert(reference) {
                        roots.push(reference);
                    }
                }
            }
        }

        {
            // A descriptor keeps its reflected accessor methods as roots.
            let beans = self.beans.lock().expect("bean state lock poisoned");
            for reference in beans.references() {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            // A charset's name is Rust text, not a Java reference; the keys are the objects
            // the name belongs to.
            let charsets = self.charsets.lock().expect("charset state lock poisoned");
            for reference in charsets.references() {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            // A file's path is Rust text, not a Java reference; the keys are the objects the
            // path belongs to.
            let files = self.files.lock().expect("file state lock poisoned");
            for reference in files.references() {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            // A URI's components are Rust text, not Java references; the keys are the
            // objects the components belong to.
            let uris = self.uris.lock().expect("URI state lock poisoned");
            for reference in uris.references() {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            // A generator's state is a Rust number, not a Java reference; the keys are the
            // objects the state belongs to.
            let random = self.random.lock().expect("random state lock poisoned");
            for reference in random.references() {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            // A big integer's value is a Rust number, not a Java reference; the keys are
            // the objects the value belongs to.
            let big_numbers = self
                .big_numbers
                .lock()
                .expect("big-number state lock poisoned");
            for reference in big_numbers.references() {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            // A latch count is a Rust number, not a Java reference; the keys are the
            // objects the count belongs to, so a future collector treats them as strong.
            let latches = self.latches.lock().expect("latch-state lock poisoned");
            for reference in latches.keys() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            // A `java.time` object's state is Rust text and numbers, not a Java reference;
            // reporting the keys keeps the attachment a strong owner until M5 defines a
            // collector's reachability story.
            let time = self
                .time
                .lock()
                .expect("java.time side-table lock poisoned");
            for reference in time.references() {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            let loader_objects = self
                .loader_objects
                .lock()
                .expect("loader-object cache lock poisoned");
            for reference in loader_objects.values() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
        }

        {
            // Spring keeps one logger per class name and a `LogRecord` may carry a
            // throwable; both are permanent roots.
            let jul = self.jul.lock().expect("jul lock poisoned");
            for reference in jul.loggers.values() {
                if seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
            let runnables = self
                .thread_runnables
                .lock()
                .expect("thread runnable lock poisoned");
            for value in runnables.values() {
                push_container_root(&mut roots, &mut seen, *value);
            }
            for (thread, state) in self
                .thread_states
                .lock()
                .expect("thread state lock poisoned")
                .iter()
            {
                if !thread.is_null() && seen.insert(*thread) {
                    roots.push(*thread);
                }
                for reference in state.thread_local_roots() {
                    if seen.insert(reference) {
                        roots.push(reference);
                    }
                }
            }
            // A thread's own uncaught handler and the inheritable-thread-local snapshot
            // its constructor took are Java references the metadata table owns.
            for entry in self
                .thread_metadata
                .lock()
                .expect("thread metadata lock poisoned")
                .values()
            {
                let handler = entry.uncaught_handler();
                let inherited = entry.inherited_thread_locals();
                let references = handler
                    .into_iter()
                    .chain(inherited.iter().map(|(key, _)| *key))
                    .chain(inherited.iter().filter_map(|(_, value)| match value {
                        Value::Ref(reference) => Some(*reference),
                        _ => None,
                    }));
                for reference in references {
                    if !reference.is_null() && seen.insert(reference) {
                        roots.push(reference);
                    }
                }
            }
            for reference in self
                .thread_alive
                .lock()
                .expect("thread liveness lock poisoned")
                .iter()
                .chain(
                    self.thread_handles
                        .lock()
                        .expect("thread handle lock poisoned")
                        .keys(),
                )
            {
                if !reference.is_null() && seen.insert(*reference) {
                    roots.push(*reference);
                }
            }
            let references = self.references.lock().expect("reference lock poisoned");
            for referent in references.values() {
                if !referent.is_null() && seen.insert(*referent) {
                    roots.push(*referent);
                }
            }
            for record in jul.records.values() {
                if let Some(reference) = record.thrown {
                    if !reference.is_null() && seen.insert(reference) {
                        roots.push(reference);
                    }
                }
            }
        }

        {
            // A container holds references that are not themselves roots of the class
            // table or a cache. A list's elements and a map's keys and values are
            // enumerated here so a future collector sees them; there is no collector yet,
            // so this over-retains an element whose container is otherwise unreachable,
            // which is the honest state until M5 traverses the object graph. A null
            // key or value is stored by the map but is not a root, exactly as a null
            // element is not one.
            let heap = self.heap.lock().expect("heap lock poisoned");
            for object in heap.live_objects() {
                match object {
                    HeapObject::List(list) => {
                        for value in &list.elements {
                            push_container_root(&mut roots, &mut seen, *value);
                        }
                    }
                    HeapObject::Set(set) => {
                        for value in &set.elements {
                            push_container_root(&mut roots, &mut seen, *value);
                        }
                    }
                    HeapObject::Map(map) => {
                        for (key, value) in &map.entries {
                            push_container_root(&mut roots, &mut seen, *key);
                            push_container_root(&mut roots, &mut seen, *value);
                        }
                    }
                    HeapObject::Iterator(iterator) => {
                        for value in &iterator.items {
                            push_container_root(&mut roots, &mut seen, *value);
                        }
                        if !iterator.source.is_null() && seen.insert(iterator.source) {
                            roots.push(iterator.source);
                        }
                    }
                    HeapObject::MapEntry(entry) => {
                        push_container_root(&mut roots, &mut seen, entry.key);
                        push_container_root(&mut roots, &mut seen, entry.value);
                    }
                    HeapObject::Atomic(crate::heap::AtomicCell::Reference(value)) => {
                        push_container_root(&mut roots, &mut seen, *value);
                    }
                    HeapObject::FutureTask(task) => {
                        if !task.callable.is_null() && seen.insert(task.callable) {
                            roots.push(task.callable);
                        }
                        match &task.outcome {
                            Some(Ok(Some(value))) => {
                                push_container_root(&mut roots, &mut seen, *value)
                            }
                            Some(Err(throwable)) => {
                                push_container_root(&mut roots, &mut seen, Value::Ref(*throwable));
                            }
                            _ => {}
                        }
                    }
                    HeapObject::Condition(condition) => {
                        if !condition.lock.is_null() && seen.insert(condition.lock) {
                            roots.push(condition.lock);
                        }
                    }
                    HeapObject::Lambda(lambda) => {
                        for value in &lambda.captured {
                            push_container_root(&mut roots, &mut seen, *value);
                        }
                    }
                    HeapObject::Stream(stream) => {
                        for value in &stream.elements {
                            push_container_root(&mut roots, &mut seen, *value);
                        }
                    }
                    HeapObject::Spliterator(spliterator) => {
                        for value in &spliterator.elements {
                            push_container_root(&mut roots, &mut seen, *value);
                        }
                    }
                    HeapObject::Collector(collector) => {
                        for reference in collector.references() {
                            if !reference.is_null() && seen.insert(reference) {
                                roots.push(reference);
                            }
                        }
                    }
                    HeapObject::Optional(Some(value)) => {
                        push_container_root(&mut roots, &mut seen, *value);
                    }
                    HeapObject::Sink(sink)
                        if !sink.destination.is_null() && seen.insert(sink.destination) =>
                    {
                        roots.push(sink.destination);
                    }
                    _ => {}
                }
            }
        }

        {
            // The default uncaught handler is process-wide and outlives every thread.
            let default_handler = *self
                .default_uncaught_handler
                .lock()
                .expect("default uncaught handler lock poisoned");
            if let Some(reference) = default_handler {
                if !reference.is_null() && seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }

        {
            // A recorded cause keeps its throwable alive.
            let causes = self
                .throwable_causes
                .lock()
                .expect("throwable cause lock poisoned");
            for (throwable, cause) in causes.iter() {
                for reference in [*throwable, *cause] {
                    if seen.insert(reference) {
                        roots.push(reference);
                    }
                }
            }
        }

        for thread in threads {
            // Frames and held monitors are both roots: a `monitorenter` keeps its object
            // alive for the duration of the critical section.
            for reference in thread
                .frame_roots()
                .into_iter()
                .chain(thread.monitor_roots())
                .chain(thread.thread_local_roots())
            {
                if seen.insert(reference) {
                    roots.push(reference);
                }
            }
        }
        for reference in self.monitor_roots() {
            if !reference.is_null() && seen.insert(reference) {
                roots.push(reference);
            }
        }
        roots
    }

    /// Probe the shared locks before entering a Java or native call. Returns the first
    /// lock that is already held, meaning a VM lock would be held across the call.
    ///
    /// Every tracked guard records its lock on the current Rust thread, so a guard held by
    /// another thread is not reported here.
    pub fn check_no_locks_held(&self) -> Result<(), LockHeld> {
        if let Some(lock) = held_lock() {
            return Err(LockHeld { lock });
        }
        Ok(())
    }

    pub fn register_native(
        &self,
        owner: impl Into<String>,
        name: impl Into<String>,
        descriptor: impl Into<String>,
        function: NativeFn,
    ) {
        let owner = owner.into();
        let name = name.into();
        let descriptor = descriptor.into();
        #[cfg(debug_assertions)]
        census_log(&format!("REG\t{owner}\t{name}\t{descriptor}"));
        self.natives
            .write()
            .expect("native table lock poisoned")
            .insert(
                NativeKey {
                    owner,
                    name,
                    descriptor,
                },
                function,
            );
    }

    pub fn native(&self, owner: &str, name: &str, descriptor: &str) -> Option<NativeFn> {
        let found = self
            .natives
            .read()
            .expect("native table lock poisoned")
            .get(&NativeKey {
                owner: owner.to_owned(),
                name: name.to_owned(),
                descriptor: descriptor.to_owned(),
            })
            .copied();
        #[cfg(debug_assertions)]
        census_log(&format!(
            "CALL\t{owner}\t{name}\t{descriptor}\t{}",
            if found.is_some() { "hit" } else { "miss" }
        ));
        found
    }

    /// Every registered native as `(owner, name, descriptor)`, sorted.
    ///
    /// Read-only introspection for the registry-vs-C1-stub guard test. The runtime never
    /// calls it; the copy is small (a few thousand entries) and only a test pays for it.
    /// Register `name`/`descriptor` only when the C1 stub declares it.
    ///
    /// Constructor families (throwables, collection capacity forms) share one handler
    /// across classes whose stubs declare different constructors. Registering every
    /// descriptor for every class leaves keys that bytecode can never resolve; the class
    /// metadata is the authority, so a dead entry is never installed. Only C1 owners use
    /// this helper.
    pub fn register_native_if_declared(
        &self,
        owner: &str,
        name: &str,
        descriptor: &str,
        function: NativeFn,
    ) {
        let declared = self
            .load_library_class(owner)
            .ok()
            .and_then(|class| self.entry(class))
            .map(|entry| {
                entry
                    .file
                    .find_method(name, descriptor)
                    .ok()
                    .flatten()
                    .is_some()
            })
            .unwrap_or(false);
        if declared {
            self.register_native(owner, name, descriptor, function);
        }
    }

    pub fn registered_natives(&self) -> Vec<(String, String, String)> {
        let mut keys: Vec<(String, String, String)> = self
            .natives
            .read()
            .expect("native table lock poisoned")
            .keys()
            .map(|key| (key.owner.clone(), key.name.clone(), key.descriptor.clone()))
            .collect();
        keys.sort();
        keys
    }

    /// Mark a `PrintStream` object as `System.err`; its writes go to the error capture.
    pub fn register_error_stream(&self, reference: ObjRef) {
        self.error_streams
            .lock()
            .expect("error stream lock poisoned")
            .insert(reference);
    }

    /// Whether `reference` is one of the installed error streams.
    pub fn is_error_stream(&self, reference: ObjRef) -> bool {
        self.error_streams
            .lock()
            .expect("error stream lock poisoned")
            .contains(&reference)
    }

    /// Write through the `PrintStream` the call was made on.
    pub fn write_output(&self, stream: ObjRef, bytes: &[u8]) {
        if self.is_error_stream(stream) {
            self.write_stderr(bytes);
        } else {
            self.write_stdout(bytes);
        }
    }

    /// Write output through to the host process instead of buffering it.
    ///
    /// The runner turns this on so a program that hangs or is killed still has its output:
    /// the buffered path only reaches the host when `main` returns.
    pub fn set_output_streaming(&self, enabled: bool) {
        self.stream_output.store(enabled, Ordering::Relaxed);
    }

    pub fn output_streaming(&self) -> bool {
        self.stream_output.load(Ordering::Relaxed)
    }

    /// Milliseconds since this VM was created (`RuntimeMXBean.getUptime`).
    pub fn uptime_millis(&self) -> i64 {
        i64::try_from(self.start_instant.elapsed().as_millis()).unwrap_or(i64::MAX)
    }

    /// The VM's wall-clock start time in epoch milliseconds (`getStartTime`).
    pub fn start_time_millis(&self) -> i64 {
        self.start_epoch_millis
    }

    pub fn write_stdout(&self, bytes: &[u8]) {
        if self.output_streaming() {
            use std::io::Write as _;
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(bytes).and_then(|()| stdout.flush());
            return;
        }
        self.stdout
            .lock()
            .expect("stdout lock poisoned")
            .extend_from_slice(bytes);
    }

    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout.lock().expect("stdout lock poisoned")).into_owned()
    }

    /// Append one served `Unsafe` call to the U0 log (ADR-0005 acceptance).
    ///
    /// The format is `owner.name descriptor`, for example
    /// `sun/misc/Unsafe.getUnsafe()Lsun/misc/Unsafe;`. The lock is scoped to the push and
    /// is never held across a Java call.
    pub fn record_unsafe_call(&self, call: impl Into<String>) {
        self.unsafe_calls
            .lock()
            .expect("Unsafe call log lock poisoned")
            .push(call.into());
    }

    /// The served `Unsafe` calls, oldest first.
    ///
    /// ADR-0005 uses this as the acceptance probe: at M3 every entry names a U0 method,
    /// and a `U1`+ call leaves no entry because no native serves it.
    pub fn unsafe_calls(&self) -> Vec<String> {
        self.unsafe_calls
            .lock()
            .expect("Unsafe call log lock poisoned")
            .clone()
    }

    /// Declare `class` initialized without running its `<clinit>`.
    ///
    /// The VM's own installation steps use this when the C1 stub's `<clinit>` names
    /// members the open tier does not implement but the fields the VM needs are installed
    /// directly: `java.nio.ByteBuffer`'s initializer reads `Buffer.UNSAFE` and calls a U1
    /// array accessor, and `sun.misc.Unsafe`'s initializer calls
    /// `jdk/internal/reflect/Reflection` and U1/U3 members. This is the same statement
    /// [`crate::Shared::static_field_value`] already makes for an enum, whose constants
    /// are installed instead of running its initializer. A class that genuinely failed
    /// initialization is not overwritten.
    pub fn mark_initialized(&self, class: ClassId) -> Result<(), VmError> {
        let entry = self
            .entry(class)
            .ok_or_else(|| VmError::Loader(format!("class id {} is not loaded", class.0)))?;
        let mut state = entry.state.lock().expect("class state lock poisoned");
        if matches!(*state, ClassState::Erroneous) {
            return Err(VmError::Loader(format!(
                "class {} failed initialization",
                entry.name
            )));
        }
        *state = ClassState::Initialized;
        Ok(())
    }

    /// Record a `java.lang.Package` object's dotted name.
    pub fn set_package_name(&self, reference: ObjRef, name: String) {
        self.package_names
            .lock()
            .expect("package name lock poisoned")
            .insert(reference, name);
    }

    /// A `java.lang.Package` object's dotted name.
    pub fn package_name(&self, reference: ObjRef) -> Option<String> {
        self.package_names
            .lock()
            .expect("package name lock poisoned")
            .get(&reference)
            .cloned()
    }

    /// Record a `TreeSet`/`TreeMap` comparator; a null comparator means natural ordering.
    pub fn set_sorted_comparator(&self, object: ObjRef, comparator: ObjRef) {
        let mut comparators = self
            .sorted_comparators
            .lock()
            .expect("sorted comparator lock poisoned");
        if comparator.is_null() {
            comparators.remove(&object);
        } else {
            comparators.insert(object, comparator);
        }
    }

    /// The comparator of a `TreeSet`/`TreeMap`, or `None` for natural ordering.
    pub fn sorted_comparator(&self, object: ObjRef) -> Option<ObjRef> {
        self.sorted_comparators
            .lock()
            .expect("sorted comparator lock poisoned")
            .get(&object)
            .copied()
    }

    /// Drop the comparator record for an object (construction starts empty).
    pub fn clear_sorted_comparator(&self, object: ObjRef) {
        self.sorted_comparators
            .lock()
            .expect("sorted comparator lock poisoned")
            .remove(&object);
    }

    /// Mark a map as an unmodifiable `Map.copyOf` result.
    pub fn mark_unmodifiable_map(&self, map: ObjRef) {
        self.unmodifiable_maps
            .lock()
            .expect("unmodifiable map lock poisoned")
            .insert(map);
    }

    /// Whether a map was returned by `Map.copyOf`.
    pub fn is_unmodifiable_map(&self, map: ObjRef) -> bool {
        self.unmodifiable_maps
            .lock()
            .expect("unmodifiable map lock poisoned")
            .contains(&map)
    }

    /// Reject a mutation on a `Map.copyOf` result with the JDK's exception.
    pub fn ensure_mutable_map(&self, map: ObjRef, method: &str) -> Result<(), VmError> {
        if self.is_unmodifiable_map(map) {
            return Err(VmError::Thrown(crate::exceptions::new_throwable(
                self,
                "java/lang/UnsupportedOperationException",
                format!("{method}: unmodifiable map"),
            )?));
        }
        Ok(())
    }

    /// Record a `TreeSet` view.
    pub fn set_sorted_set_view(&self, view: ObjRef, state: SortedSetView) {
        self.sorted_set_views
            .lock()
            .expect("sorted set view lock poisoned")
            .insert(view, state);
    }

    /// A `TreeSet` view state, if the object is a view.
    pub fn sorted_set_view(&self, view: ObjRef) -> Option<SortedSetView> {
        self.sorted_set_views
            .lock()
            .expect("sorted set view lock poisoned")
            .get(&view)
            .cloned()
    }

    /// Whether the object is a `TreeSet` view.
    pub fn is_sorted_set_view(&self, view: ObjRef) -> bool {
        self.sorted_set_views
            .lock()
            .expect("sorted set view lock poisoned")
            .contains_key(&view)
    }

    /// Record a `TreeMap` view.
    pub fn set_sorted_map_view(&self, view: ObjRef, state: SortedMapView) {
        self.sorted_map_views
            .lock()
            .expect("sorted map view lock poisoned")
            .insert(view, state);
    }

    /// A `TreeMap` view state, if the object is a view.
    pub fn sorted_map_view(&self, view: ObjRef) -> Option<SortedMapView> {
        self.sorted_map_views
            .lock()
            .expect("sorted map view lock poisoned")
            .get(&view)
            .cloned()
    }

    /// Whether the object is a `TreeMap` view.
    pub fn is_sorted_map_view(&self, view: ObjRef) -> bool {
        self.sorted_map_views
            .lock()
            .expect("sorted map view lock poisoned")
            .contains_key(&view)
    }

    /// Reject a mutation on a `TreeSet` view with `UnsupportedOperationException`.
    pub fn ensure_mutable_set_view(&self, view: ObjRef, method: &str) -> Result<(), VmError> {
        if self.is_sorted_set_view(view) {
            return Err(VmError::Thrown(crate::exceptions::new_throwable(
                self,
                "java/lang/UnsupportedOperationException",
                format!("{method}: unmodifiable view"),
            )?));
        }
        Ok(())
    }

    /// Reject a mutation on a `TreeMap` view with `UnsupportedOperationException`.
    pub fn ensure_mutable_map_view(&self, view: ObjRef, method: &str) -> Result<(), VmError> {
        if self.is_sorted_map_view(view) {
            return Err(VmError::Thrown(crate::exceptions::new_throwable(
                self,
                "java/lang/UnsupportedOperationException",
                format!("{method}: unmodifiable view"),
            )?));
        }
        Ok(())
    }

    /// Record a `Manifest` or `Attributes` object's main attributes.
    pub fn set_manifest_attributes(
        &self,
        reference: ObjRef,
        attributes: std::collections::BTreeMap<String, String>,
    ) {
        self.manifest_attributes
            .lock()
            .expect("manifest attribute lock poisoned")
            .insert(reference, attributes);
    }

    /// A `Manifest`/`Attributes` object's main attributes.
    pub fn manifest_attributes(
        &self,
        reference: ObjRef,
    ) -> Option<std::collections::BTreeMap<String, String>> {
        self.manifest_attributes
            .lock()
            .expect("manifest attribute lock poisoned")
            .get(&reference)
            .cloned()
    }

    /// Record a throwable's detail message.
    pub fn set_throwable_message(&self, reference: ObjRef, message: String) {
        self.throwable_messages
            .lock()
            .expect("throwable lock poisoned")
            .insert(reference, message);
    }

    /// A throwable's detail message, if a constructor recorded one.
    /// Record a throwable's cause.
    pub fn set_throwable_cause(&self, reference: ObjRef, cause: ObjRef) {
        self.throwable_causes
            .lock()
            .expect("throwable cause lock poisoned")
            .insert(reference, cause);
    }

    /// The throwable's cause, if one was recorded.
    pub fn throwable_cause(&self, reference: ObjRef) -> Option<ObjRef> {
        self.throwable_causes
            .lock()
            .expect("throwable cause lock poisoned")
            .get(&reference)
            .copied()
    }

    /// Record one suppressed exception on a throwable.
    pub fn add_throwable_suppressed(&self, reference: ObjRef, suppressed: ObjRef) {
        self.throwable_suppressed
            .lock()
            .expect("throwable suppressed lock poisoned")
            .entry(reference)
            .or_default()
            .push(suppressed);
    }

    /// The throwable's suppressed exceptions, in declaration order.
    pub fn throwable_suppressed(&self, reference: ObjRef) -> Vec<ObjRef> {
        self.throwable_suppressed
            .lock()
            .expect("throwable suppressed lock poisoned")
            .get(&reference)
            .cloned()
            .unwrap_or_default()
    }

    pub fn throwable_message(&self, reference: ObjRef) -> Option<String> {
        self.throwable_messages
            .lock()
            .expect("throwable lock poisoned")
            .get(&reference)
            .cloned()
    }

    /// The `java.lang.ClassLoader` object that represents `loader`, allocated on first use.
    ///
    /// One opaque `java.lang.ClassLoader` instance stands for each non-bootstrap loader, so
    /// `Class.getClassLoader`, `getParent` and `getSystemClassLoader` can compare loader
    /// identity by object identity. The cache is the owner of the objects: they are never
    /// freed while `Shared` lives and [`Shared::roots`] reports them as roots.
    ///
    /// A user `ClassLoader` subclass instance is not replaced by an opaque stand-in:
    /// [`Shared::loader_id_for`] records that instance as the object for the child loader it
    /// creates, so `getClassLoader` returns the actual object the Java program made.
    ///
    /// Lock order is cache, then heap, matching [`Shared::class_object`]. No Java call is
    /// made while the cache lock is held.
    pub fn loader_object(&self, loader: LoaderId) -> Result<ObjRef, VmError> {
        if !self.loader_exists(loader) {
            return Err(VmError::Loader(format!(
                "loader {} does not exist",
                loader.0
            )));
        }
        {
            let cache = self
                .loader_objects
                .lock()
                .expect("loader-object cache lock poisoned");
            if let Some(reference) = cache.get(&loader) {
                return Ok(*reference);
            }
        }
        let class = self.load_library_class("java/lang/ClassLoader")?;
        let mut cache = self
            .loader_objects
            .lock()
            .expect("loader-object cache lock poisoned");
        // A concurrent caller may have allocated the object while this one loaded the
        // class. The VM is single-threaded until M5, but the recheck keeps the cache shape
        // independent of that assumption.
        if let Some(reference) = cache.get(&loader) {
            return Ok(*reference);
        }
        let reference = self.allocate_instance(class)?;
        cache.insert(loader, reference);
        drop(cache);
        self.object_loaders
            .lock()
            .expect("object-to-loader map lock poisoned")
            .insert(reference, loader);
        Ok(reference)
    }

    /// The `ClassLoader` object reported for the application loader.
    ///
    /// This is the object `getSystemClassLoader`/`getPlatformClassLoader` return and the one
    /// `Class.getClassLoader` reports for an application class.
    pub fn class_loader_object(&self) -> Result<ObjRef, VmError> {
        self.loader_object(self.application_loader())
    }

    /// The loader a `java.lang.ClassLoader` receiver denotes.
    ///
    /// A receiver the VM allocated as a loader stand-in is already mapped. A subclass
    /// instance a Java program created with `new` is not: this creates a child loader under
    /// the application loader with an empty class source, binds the instance to it, and
    /// returns it. The child delegates every lookup to its parent and only defines the
    /// classes its `defineClass` calls provide, which is exactly the `ClassLoader` contract
    /// `OverridingClassLoader` and CGLIB's fallback rely on.
    pub fn loader_id_for(&self, receiver: ObjRef) -> Result<LoaderId, VmError> {
        if let Some(loader) = self
            .object_loaders
            .lock()
            .expect("object-to-loader map lock poisoned")
            .get(&receiver)
            .copied()
        {
            return Ok(loader);
        }
        if receiver.is_null() {
            return Err(VmError::Native(
                "a null reference is not a java.lang.ClassLoader".to_owned(),
            ));
        }
        let class = {
            let heap = self.heap();
            heap.object_class(receiver).map_err(|_| {
                VmError::Native(format!("{receiver} is not a java.lang.ClassLoader"))
            })?
        };
        let class_loader = self.load_library_class("java/lang/ClassLoader")?;
        let mut current = Some(class);
        let mut is_class_loader = false;
        while let Some(id) = current {
            if id == class_loader {
                is_class_loader = true;
                break;
            }
            current = self.resolution_superclass(id)?;
        }
        if !is_class_loader {
            return Err(VmError::Native(format!(
                "{receiver} is not a java.lang.ClassLoader"
            )));
        }

        let loader = self.add_child_loader(
            self.application_loader(),
            Arc::new(crate::source::ClassPathSource::empty()),
        )?;
        self.loader_objects
            .lock()
            .expect("loader-object cache lock poisoned")
            .insert(loader, receiver);
        self.object_loaders
            .lock()
            .expect("object-to-loader map lock poisoned")
            .insert(receiver, loader);
        Ok(loader)
    }

    /// Record a reference object's referent.
    pub fn set_referent(&self, reference: ObjRef, referent: ObjRef) {
        self.references
            .lock()
            .expect("reference lock poisoned")
            .insert(reference, referent);
    }

    /// The referent of a reference object, or null when it has been cleared.
    pub fn referent(&self, reference: ObjRef) -> Option<ObjRef> {
        self.references
            .lock()
            .expect("reference lock poisoned")
            .get(&reference)
            .copied()
    }

    /// Clear a reference object's referent.
    pub fn clear_referent(&self, reference: ObjRef) {
        self.references
            .lock()
            .expect("reference lock poisoned")
            .insert(reference, ObjRef::NULL);
    }

    /// The state of a lock object, whether it is the `ReentrantLock` heap shape or an
    /// ordinary instance (a subclass such as Spring's `Segment`).
    pub fn lock_state(&self, reference: ObjRef) -> Option<crate::heap::LockState> {
        if let Ok(crate::HeapObject::Lock(state)) = self.heap().get(reference) {
            return Some(state.clone());
        }
        self.locks
            .lock()
            .expect("lock-state lock poisoned")
            .get(&reference)
            .cloned()
    }

    /// Replace a lock object's state.
    pub fn set_lock_state(&self, reference: ObjRef, state: crate::heap::LockState) {
        self.update_lock(reference, |cell| *cell = state);
    }

    /// Read-modify-write a lock object's state.
    ///
    /// A plain `ReentrantLock` lives in the heap shape; a subclass instance (Spring's
    /// `Segment`) lives in the side table. The closure runs under the owning lock, so the
    /// read and the write cannot interleave.
    pub fn update_lock<T>(
        &self,
        reference: ObjRef,
        update: impl FnOnce(&mut crate::heap::LockState) -> T,
    ) -> T {
        {
            let mut heap = self.heap();
            if let Ok(crate::HeapObject::Lock(state)) = heap.get_mut(reference) {
                return update(state);
            }
        }
        let mut locks = self.locks.lock().expect("lock-state lock poisoned");
        let state = locks.entry(reference).or_default();
        update(state)
    }

    /// Record an enum instance's constant name and ordinal.
    pub fn set_enum(&self, reference: ObjRef, name: String, ordinal: i32) {
        self.enums
            .lock()
            .expect("enum lock poisoned")
            .insert(reference, (name, ordinal));
    }

    /// The constant name of an ordinary enum instance, if its constructor ran.
    pub fn enum_name(&self, reference: ObjRef) -> Option<String> {
        self.enums
            .lock()
            .expect("enum lock poisoned")
            .get(&reference)
            .map(|(name, _)| name.clone())
    }

    /// The ordinal of an ordinary enum instance, if its constructor ran.
    pub fn enum_ordinal(&self, reference: ObjRef) -> Option<i32> {
        if let Some(ordinal) = self
            .enums
            .lock()
            .expect("enum lock poisoned")
            .get(&reference)
            .map(|(_, ordinal)| *ordinal)
        {
            return Some(ordinal);
        }
        // An annotation-decoded enum value is a `HeapObject::Enum` (class + name), not an
        // instance whose constructor ran. Its ordinal is the declaration index of the
        // matching static constant on the enum class, which is the same order the class
        // file lists the constants.
        let (class, name) = {
            let heap = self.heap();
            match heap.get(reference).ok()? {
                crate::HeapObject::Enum(constant) => (constant.class, constant.name.clone()),
                _ => return None,
            }
        };
        let entry = self.entry(class)?;
        let metadata = entry.metadata().ok()?;
        let own_descriptor = format!("L{};", metadata.binary_name);
        let mut ordinal = 0i32;
        for field in &metadata.fields {
            if field.descriptor == own_descriptor {
                if field.name == name {
                    return Some(ordinal);
                }
                ordinal += 1;
            }
        }
        None
    }

    /// Every system property, as a snapshot.
    pub fn system_properties_snapshot(&self) -> Vec<(String, String)> {
        self.properties
            .lock()
            .expect("property lock poisoned")
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    /// The value of one system property, if it is set.
    pub fn property(&self, name: &str) -> Option<String> {
        self.properties
            .lock()
            .expect("property lock poisoned")
            .get(name)
            .cloned()
    }

    /// Set a system property and return the previous value.
    pub fn set_property(&self, name: &str, value: &str) -> Option<String> {
        self.properties
            .lock()
            .expect("property lock poisoned")
            .insert(name.to_owned(), value.to_owned())
    }

    /// Remove a system property and return its previous value.
    pub fn remove_property(&self, name: &str) -> Option<String> {
        self.properties
            .lock()
            .expect("property lock poisoned")
            .remove(name)
    }

    /// The whole system property table.
    pub fn properties(&self) -> Vec<(String, String)> {
        self.properties
            .lock()
            .expect("property lock poisoned")
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    /// The minimal `java.util.logging` state.
    pub(crate) fn jul(&self) -> std::sync::MutexGuard<'_, crate::jul::JulState> {
        self.jul.lock().expect("jul lock poisoned")
    }

    /// Append bytes to the captured error stream.
    ///
    /// `java.util.logging` writes here, so Spring's diagnostics never pollute `System.out`.
    /// The runner flushes the buffer to the process's stderr.
    pub fn write_stderr(&self, bytes: &[u8]) {
        if self.output_streaming() {
            use std::io::Write as _;
            let mut stderr = std::io::stderr();
            let _ = stderr.write_all(bytes).and_then(|()| stderr.flush());
            return;
        }
        self.stderr
            .lock()
            .expect("stderr lock poisoned")
            .extend_from_slice(bytes);
    }

    /// The captured error stream as text.
    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().expect("stderr lock poisoned")).into_owned()
    }
}

/// Add a container element to the root set unless it is null or already present.
///
/// A list element and a map key or value use the same rule: only a non-null reference is a
/// root, and the first occurrence wins so the result is deterministic.
fn push_container_root(roots: &mut Vec<ObjRef>, seen: &mut HashSet<ObjRef>, value: Value) {
    let Value::Ref(reference) = value else {
        return;
    };
    if !reference.is_null() && seen.insert(reference) {
        roots.push(reference);
    }
}

/// The internal name of an object descriptor (`Lname;`), if `descriptor` has that shape.
fn object_descriptor_name(descriptor: &str) -> Option<&str> {
    descriptor
        .strip_prefix('L')
        .and_then(|rest| rest.strip_suffix(';'))
}

fn malformed_descriptor(descriptor: &str) -> VmError {
    VmError::Native(format!("malformed descriptor {descriptor}"))
}

fn malformed_array_descriptor(descriptor: &str) -> VmError {
    VmError::Native(format!("malformed array descriptor {descriptor}"))
}

#[cfg(test)]
mod lock_probe_tests {
    use super::*;
    use crate::source::DirectorySource;
    use std::sync::mpsc;

    fn empty_shared() -> Arc<Shared> {
        let dir = std::env::temp_dir().join(format!("rava-lock-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Arc::new(Shared::with_bootstrap(Arc::new(DirectorySource::new(dir))))
    }

    #[test]
    fn every_tracked_guard_is_reported_for_the_current_thread() {
        let shared = empty_shared();
        macro_rules! check_lock {
            ($expected:expr, $guard:expr) => {{
                let guard = $guard;
                assert_eq!(shared.check_no_locks_held().unwrap_err().lock, $expected);
                drop(guard);
                assert!(shared.check_no_locks_held().is_ok());
            }};
        }

        check_lock!(SharedLock::ClassTable, shared.classes.read());
        check_lock!(SharedLock::ClassTable, shared.classes.write());
        check_lock!(SharedLock::Heap, shared.heap());
        check_lock!(SharedLock::ClassObjects, shared.class_objects.lock());
        check_lock!(
            SharedLock::PrimitiveClasses,
            shared.primitive_classes.lock()
        );
        check_lock!(SharedLock::ArrayClasses, shared.array_classes.lock());
        check_lock!(SharedLock::ReflectMembers, shared.reflect_members.lock());
        check_lock!(SharedLock::TypeObjects, shared.type_objects.lock());
        check_lock!(SharedLock::EnumConstants, shared.enum_constants.lock());
        check_lock!(SharedLock::InternedStrings, shared.interned_strings.lock());
        check_lock!(SharedLock::ProxyClasses, shared.proxy_classes.lock());
        check_lock!(SharedLock::LoaderObjects, shared.loader_objects.lock());
        check_lock!(SharedLock::ObjectLoaders, shared.object_loaders.lock());
        check_lock!(SharedLock::NativeRegistry, shared.natives.write());
        check_lock!(SharedLock::Stdout, shared.stdout.lock());
        check_lock!(SharedLock::Stderr, shared.stderr.lock());
        check_lock!(SharedLock::UnsafeCalls, shared.unsafe_calls.lock());
        check_lock!(SharedLock::Resources, shared.resources.lock());
        check_lock!(SharedLock::ServiceLoaders, shared.services.lock());
    }

    #[test]
    fn a_guard_held_by_another_thread_is_not_reported() {
        let shared = empty_shared();
        let (started, started_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let holder = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let _guard = shared.classes.write();
                started.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        };

        started_rx.recv().unwrap();
        assert!(
            shared.check_no_locks_held().is_ok(),
            "another thread's class-table guard is not this thread's violation"
        );
        release.send(()).unwrap();
        holder.join().unwrap();
    }
}
