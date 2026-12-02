# threads — the M5.2 thread fixture

`demo.ThreadProbe` is ordinary Java compiled with `javac --release 17`. It exercises the
real-thread path: parent/child `ThreadLocal` isolation, a 40,000-increment synchronized
counter, `wait`/`notifyAll`, an interrupt-flag loop, an interrupt that wakes
`Thread.sleep` with a catchable `InterruptedException`, `Thread.currentThread` identity,
timed `join`/`join(long,int)` against a 300 ms child, an indefinite `join(0)`/`join()`,
and a timed `wait` followed by an indefinite `wait(0)`. The `#120` probes cover the
`Thread` identity surface: `NEW`/`RUNNABLE`/`TERMINATED` transitions, `Thread.State` text
through an explicit `toString` and through `String.valueOf`/concatenation, constructor
names and ids on a constructed-but-not-started thread, every public constructor,
`setDaemon`/`isDaemon` (including the post-start `IllegalThreadStateException`),
`setPriority`/`getPriority` with range validation, a stable `getId`/`getName` after
termination, and main's `"main"` name and id 1.

The compiled class is committed so CI needs no JDK.

Rebuild after editing the source (needs a JDK 17 `javac`):

```sh
JAVAC=/path/to/jdk-17/bin/javac
"$JAVAC" --release 17 -d crates/interp/tests/fixtures/threads/classes \
  crates/interp/tests/fixtures/threads/src/demo/ThreadProbe.java
```
