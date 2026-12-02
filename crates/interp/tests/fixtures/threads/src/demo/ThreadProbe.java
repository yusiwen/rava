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
}
