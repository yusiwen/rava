package demo;

public class ThreadProbe {
    static final ThreadLocal<String> TL = new ThreadLocal<>();
    static final Object LOCK = new Object();
    static int count;

    static void increment() {
        synchronized (LOCK) {
            count++;
        }
    }

    public static String threadLocal() throws Exception {
        TL.set("main");
        Thread child = new Thread(() -> TL.set("child"));
        child.start();
        child.join();
        return TL.get() + ":" + child.isAlive();
    }

    public static int synchronizedCounter() throws Exception {
        count = 0;
        Thread first = new Thread(() -> {
            for (int i = 0; i < 20_000; i++) {
                increment();
            }
        });
        Thread second = new Thread(() -> {
            for (int i = 0; i < 20_000; i++) {
                increment();
            }
        });
        first.start();
        second.start();
        first.join();
        second.join();
        return count;
    }

    public static long sleepMillis() throws Exception {
        long start = System.currentTimeMillis();
        Thread.sleep(5);
        return System.currentTimeMillis() - start;
    }

    static final Object WAIT_LOCK = new Object();
    static boolean ready;
    static String seen;

    public static String waitNotify() throws Exception {
        ready = false;
        seen = null;
        Thread child = new Thread(() -> {
            synchronized (WAIT_LOCK) {
                while (!ready) {
                    try {
                        WAIT_LOCK.wait();
                    } catch (InterruptedException error) {
                        throw new RuntimeException(error);
                    }
                }
                seen = "awake";
            }
        });
        synchronized (WAIT_LOCK) {
            child.start();
        }
        synchronized (WAIT_LOCK) {
            ready = true;
            WAIT_LOCK.notifyAll();
        }
        child.join();
        return seen;
    }

    public static String interruptFlag() throws Exception {
        seen = null;
        Thread child = new Thread(() -> {
            while (!Thread.currentThread().isInterrupted()) {
                Thread.yield();
            }
            seen = "done";
        });
        child.start();
        child.interrupt();
        child.join();
        return seen;
    }

    public static String sleepInterrupt() throws Exception {
        String[] outcome = new String[1];
        long[] elapsed = new long[1];
        Thread child = new Thread(() -> {
            long start = System.currentTimeMillis();
            try {
                Thread.sleep(1_000);
                outcome[0] = "slept";
            } catch (InterruptedException error) {
                elapsed[0] = System.currentTimeMillis() - start;
                outcome[0] = "caught";
            }
            outcome[0] = outcome[0] + ":" + Thread.currentThread().isInterrupted();
        });
        child.start();
        Thread.sleep(50);
        child.interrupt();
        child.join();
        return outcome[0] + ":" + (elapsed[0] < 500 ? "fast" : "slow");
    }

    public static String currentThread() throws Exception {
        Thread main = Thread.currentThread();
        String[] result = new String[1];
        Thread child = new Thread(() -> result[0] =
                Thread.currentThread() == main ? "same" : "different");
        child.start();
        child.join();
        return result[0];
    }

    public static String timedJoin() throws Exception {
        Thread child = new Thread(() -> {
            try {
                Thread.sleep(300);
            } catch (InterruptedException error) {
                throw new RuntimeException(error);
            }
        });
        child.start();
        long start = System.currentTimeMillis();
        child.join(20);
        long elapsed = System.currentTimeMillis() - start;
        boolean alive = child.isAlive();
        child.join(0);
        return elapsed + ":" + alive + ":" + child.isAlive();
    }

    public static String timedJoinNanos() throws Exception {
        Thread child = new Thread(() -> {
            try {
                Thread.sleep(300);
            } catch (InterruptedException error) {
                throw new RuntimeException(error);
            }
        });
        child.start();
        long start = System.currentTimeMillis();
        child.join(20, 500_000);
        long elapsed = System.currentTimeMillis() - start;
        boolean alive = child.isAlive();
        child.join();
        return elapsed + ":" + alive + ":" + child.isAlive();
    }

    static final Object TIMED_LOCK = new Object();
    static final Object BLOCK_LOCK = new Object();
    static long timedWaitElapsed;
    static boolean timedWaitWithoutNotify;
    static boolean waitBlocking;
    static long blockNotifyAt;
    static long wakeAt;
    static boolean lateNotified;

    public static String timedWait() throws Exception {
        timedWaitElapsed = -1;
        timedWaitWithoutNotify = false;
        waitBlocking = false;
        blockNotifyAt = -1;
        wakeAt = -1;
        lateNotified = false;
        Thread child = new Thread(() -> {
            synchronized (TIMED_LOCK) {
                long start = System.currentTimeMillis();
                try {
                    TIMED_LOCK.wait(20);
                } catch (InterruptedException error) {
                    throw new RuntimeException(error);
                }
                timedWaitElapsed = System.currentTimeMillis() - start;
                timedWaitWithoutNotify = !lateNotified;
            }
            synchronized (BLOCK_LOCK) {
                waitBlocking = true;
                BLOCK_LOCK.notifyAll();
                try {
                    BLOCK_LOCK.wait(0);
                } catch (InterruptedException error) {
                    throw new RuntimeException(error);
                }
                wakeAt = System.currentTimeMillis();
            }
        });
        child.start();
        // The late notify is a safety net: a regression that ignores the wait timeout
        // fails with a measurement instead of hanging. Its flag also proves this notify
        // had not happened when wait(20) returned.
        Thread.sleep(300);
        synchronized (TIMED_LOCK) {
            lateNotified = true;
            TIMED_LOCK.notifyAll();
        }
        synchronized (BLOCK_LOCK) {
            while (!waitBlocking) {
                BLOCK_LOCK.wait(0);
            }
            blockNotifyAt = System.currentTimeMillis();
            BLOCK_LOCK.notifyAll();
        }
        child.join();
        return timedWaitElapsed + ":" + timedWaitWithoutNotify + ":"
                + (wakeAt >= blockNotifyAt);
    }

    public static String lifecycle() throws Exception {
        Thread child = new Thread(() -> {
            try {
                Thread.sleep(500);
            } catch (InterruptedException error) {
                throw new RuntimeException(error);
            }
        });
        String before = child.getState().toString();
        child.start();
        String running = null;
        long deadline = System.currentTimeMillis() + 2_000;
        while (System.currentTimeMillis() < deadline) {
            String state = child.getState().toString();
            if ("RUNNABLE".equals(state)) {
                running = state;
                break;
            }
            Thread.yield();
        }
        child.join();
        return before + ":" + running + ":" + child.getState().toString();
    }

    public static String stateText() {
        Thread.State state = Thread.State.NEW;
        return state.toString() + ":" + String.valueOf(state) + ":" + ("" + state);
    }

    public static String identity() throws Exception {
        Thread child = new Thread(() -> {
            try {
                Thread.sleep(100);
            } catch (InterruptedException error) {
                throw new RuntimeException(error);
            }
        }, "worker");
        String nameBefore = child.getName();
        boolean daemonBefore = child.isDaemon();
        child.setDaemon(true);
        boolean daemonAfter = child.isDaemon();
        child.setPriority(7);
        int priority = child.getPriority();
        long idBefore = child.getId();
        child.start();
        child.join();
        long idAfter = child.getId();
        String nameAfter = child.getName();
        Thread main = Thread.currentThread();
        return nameBefore + ":" + daemonBefore + ":" + daemonAfter + ":" + priority + ":"
                + idBefore + ":" + idAfter + ":" + nameAfter + ":" + main.getName() + ":"
                + main.getId() + ":" + main.getState();
    }

    public static String daemonAfterStart() throws Exception {
        Thread child = new Thread(() -> {
            try {
                Thread.sleep(50);
            } catch (InterruptedException error) {
                throw new RuntimeException(error);
            }
        });
        child.start();
        String outcome;
        try {
            child.setDaemon(true);
            outcome = "no-throw";
        } catch (IllegalThreadStateException error) {
            outcome = "threw";
        }
        child.join();
        return outcome;
    }

    public static String mainDaemon() {
        try {
            Thread.currentThread().setDaemon(true);
            return "no-throw";
        } catch (IllegalThreadStateException error) {
            return "threw";
        }
    }

    public static String priorityRange() {
        Thread child = new Thread(() -> { });
        try {
            child.setPriority(11);
            return "no-throw";
        } catch (IllegalArgumentException error) {
            return child.getPriority() == 5 ? "threw" : "priority=" + child.getPriority();
        }
    }

    public static String constructed() {
        Thread child = new Thread();
        return child.getState().toString() + ":" + child.getName().startsWith("Thread-") + ":"
                + (child.getId() > 1);
    }

    public static String constructors() {
        ThreadGroup group = new ThreadGroup("workers");
        Thread none = new Thread();
        Thread runnable = new Thread(() -> { });
        Thread runnableNamed = new Thread(() -> { }, "runnable");
        Thread named = new Thread("named");
        Thread groupRunnable = new Thread(group, () -> { });
        Thread groupNamed = new Thread(group, "group-named");
        Thread groupRunnableNamed = new Thread(group, () -> { }, "group-runnable");
        return none.getState().toString() + ":" + runnable.getState().toString() + ":"
                + runnableNamed.getName() + ":" + named.getName() + ":"
                + groupRunnable.getState().toString() + ":" + groupNamed.getName() + ":"
                + groupRunnableNamed.getName();
    }

    static int defaultHandlerRuns;
    static String defaultHandlerMessage;
    static String defaultHandlerThread;

    public static String defaultUncaughtHandler() throws Exception {
        defaultHandlerRuns = 0;
        defaultHandlerMessage = null;
        defaultHandlerThread = null;
        Thread.UncaughtExceptionHandler handler = (thread, error) -> {
            defaultHandlerRuns++;
            defaultHandlerMessage = error.getMessage();
            defaultHandlerThread = thread.getName();
        };
        Thread.setDefaultUncaughtExceptionHandler(handler);
        try {
            Thread child = new Thread(() -> {
                throw new RuntimeException("boom");
            }, "boom-worker");
            child.start();
            child.join();
        } finally {
            Thread.setDefaultUncaughtExceptionHandler(null);
        }
        return defaultHandlerRuns + ":" + defaultHandlerMessage + ":" + defaultHandlerThread
                + ":" + (Thread.getDefaultUncaughtExceptionHandler() == null);
    }

    static int instanceHandlerRuns;
    static int defaultHandlerRunsDuringInstance;
    static boolean instanceSawMessage;

    public static String instanceHandlerPrecedence() throws Exception {
        instanceHandlerRuns = 0;
        defaultHandlerRunsDuringInstance = 0;
        instanceSawMessage = false;
        Thread.setDefaultUncaughtExceptionHandler(
                (thread, error) -> defaultHandlerRunsDuringInstance++);
        try {
            Thread child = new Thread(() -> {
                throw new RuntimeException("instance-boom");
            });
            child.setUncaughtExceptionHandler((thread, error) -> {
                instanceHandlerRuns++;
                instanceSawMessage = "instance-boom".equals(error.getMessage());
            });
            child.start();
            child.join();
        } finally {
            Thread.setDefaultUncaughtExceptionHandler(null);
        }
        return instanceHandlerRuns + ":" + defaultHandlerRunsDuringInstance + ":"
                + instanceSawMessage;
    }

    public static String handlerGetSetClear() {
        Thread main = Thread.currentThread();
        Thread.UncaughtExceptionHandler first = (thread, error) -> { };
        Thread.UncaughtExceptionHandler second = (thread, error) -> { };
        boolean absent = main.getUncaughtExceptionHandler() == null;
        main.setUncaughtExceptionHandler(first);
        boolean set = main.getUncaughtExceptionHandler() == first;
        main.setUncaughtExceptionHandler(second);
        boolean replaced = main.getUncaughtExceptionHandler() == second;
        main.setUncaughtExceptionHandler(null);
        boolean cleared = main.getUncaughtExceptionHandler() == null;
        boolean defaultAbsent = Thread.getDefaultUncaughtExceptionHandler() == null;
        Thread.setDefaultUncaughtExceptionHandler(first);
        boolean defaultSet = Thread.getDefaultUncaughtExceptionHandler() == first;
        Thread.setDefaultUncaughtExceptionHandler(null);
        boolean defaultCleared = Thread.getDefaultUncaughtExceptionHandler() == null;
        return absent + ":" + set + ":" + replaced + ":" + cleared + ":" + defaultAbsent
                + ":" + defaultSet + ":" + defaultCleared;
    }

    static class RecordingHandler implements Thread.UncaughtExceptionHandler {
        int runs;
        String message;

        @Override
        public void uncaughtException(Thread thread, Throwable error) {
            runs++;
            message = error.getMessage();
        }
    }

    public static String objectHandler() throws Exception {
        RecordingHandler handler = new RecordingHandler();
        Thread child = new Thread(() -> {
            throw new RuntimeException("object-boom");
        }, "object-worker");
        child.setUncaughtExceptionHandler(handler);
        child.start();
        child.join();
        return handler.runs + ":" + handler.message;
    }

    static final InheritableThreadLocal<String> ITL = new InheritableThreadLocal<>();
    static final ThreadLocal<String> PLAIN = new ThreadLocal<>();

    public static String inheritedValue() throws Exception {
        ITL.set("initial");
        PLAIN.set("plain");
        String[] child = new String[1];
        Thread thread = new Thread(() -> {
            child[0] = ITL.get() + ":" + (PLAIN.get() == null);
        });
        // The snapshot is construction time: this change must not reach the child.
        ITL.set("changed");
        thread.start();
        thread.join();
        return child[0] + ":" + ITL.get();
    }

    static class PrefixedInheritable extends InheritableThreadLocal<String> {
        @Override
        protected String childValue(String parentValue) {
            return "child-" + parentValue;
        }
    }

    static final PrefixedInheritable PREFIXED = new PrefixedInheritable();

    public static String childValueOverride() throws Exception {
        PREFIXED.set("base");
        String[] seen = new String[1];
        Thread thread = new Thread(() -> seen[0] = PREFIXED.get());
        PREFIXED.set("late");
        thread.start();
        thread.join();
        return seen[0] + ":" + PREFIXED.get();
    }

    public static String startTwice() throws Exception {
        Thread child = new Thread(() -> { });
        child.start();
        child.join();
        try {
            child.start();
            return "no-throw";
        } catch (IllegalThreadStateException error) {
            return "threw";
        }
    }
}
