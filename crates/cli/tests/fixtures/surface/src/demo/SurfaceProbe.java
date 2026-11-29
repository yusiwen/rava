package demo;

import java.beans.PropertyDescriptor;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Comparator;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Hashtable;
import java.util.IdentityHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.NavigableMap;
import java.util.NavigableSet;
import java.util.Objects;
import java.util.Set;
import java.util.Spliterator;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.concurrent.CopyOnWriteArraySet;
import java.util.function.BiPredicate;
import java.util.function.Predicate;

/**
 * The M4.5 interpreter-side surface probes: the modules with no direct test before #76.
 *
 * <p>Every method returns the JDK's answer; the Rust test compares it. The fixture is
 * ordinary Java compiled with {@code javac --release 17} and committed, so the test needs
 * no JDK.
 */
public final class SurfaceProbe {

    private SurfaceProbe() {
    }

    /** A value key: equality and hashCode are overridden so a reference comparison fails. */
    static final class Key implements Comparable<Key> {
        final int value;

        Key(int value) {
            this.value = value;
        }

        @Override
        public boolean equals(Object other) {
            return other instanceof Key && ((Key) other).value == value;
        }

        @Override
        public int hashCode() {
            return 7;
        }

        @Override
        public int compareTo(Key other) {
            return Integer.compare(value, other.value);
        }
    }

    /** A {@link CharSequence} whose only length is the interface default's input. */
    static final class Empty implements CharSequence {
        @Override
        public int length() {
            return 0;
        }

        @Override
        public char charAt(int index) {
            throw new IndexOutOfBoundsException();
        }

        @Override
        public CharSequence subSequence(int start, int end) {
            return this;
        }

        @Override
        public String toString() {
            return "";
        }
    }

    public static final class Bean {
        private String name = "n";

        public String getName() {
            return name;
        }

        public void setName(String name) {
            this.name = name;
        }
    }

    private static List<Object> twoEqualKeys() {
        List<Object> list = new ArrayList<>();
        list.add(new Key(1));
        list.add(new Key(1));
        return list;
    }

    /** `HashSet(Collection)` dedupes with Java `equals` (#88). */
    public static int setCopyDedupes() {
        return new HashSet<>(twoEqualKeys()).size();
    }

    /** `LinkedHashSet(Collection)` dedupes with Java `equals` (#88). */
    public static int linkedSetCopyDedupes() {
        return new LinkedHashSet<>(twoEqualKeys()).size();
    }

    /** `CopyOnWriteArraySet(Collection)` dedupes with Java `equals` (#88). */
    public static int copyOnWriteSetCopyDedupes() {
        return new CopyOnWriteArraySet<>(twoEqualKeys()).size();
    }

    /** `TreeSet(Collection)` dedupes with its ordering; the key implements it (#88). */
    public static int treeSetCopyDedupes() {
        return new TreeSet<>(twoEqualKeys()).size();
    }

    /** `Set.addAll` skips an element Java-`equals` to a present one (#88). */
    public static String setAddAllDedupes() {
        Set<Object> set = new HashSet<>();
        set.add(new Key(1));
        List<Object> source = new ArrayList<>();
        source.add(new Key(1));
        source.add(new Key(2));
        return set.addAll(source) + ":" + set.size();
    }

    /** `Set.containsAll` matches equal elements (#88). */
    public static boolean setContainsAllEqual() {
        Set<Object> set = new HashSet<>();
        set.add(new Key(1));
        set.add(new Key(2));
        List<Object> source = new ArrayList<>();
        source.add(new Key(1));
        source.add(new Key(2));
        return set.containsAll(source);
    }

    /** `Set.removeAll` removes elements Java-`equals` to the source (#88). */
    public static String setRemoveAllEqual() {
        Set<Object> set = new HashSet<>();
        set.add(new Key(1));
        set.add(new Key(2));
        List<Object> source = new ArrayList<>();
        source.add(new Key(1));
        return set.removeAll(source) + ":" + set.size();
    }

    /** `Set.retainAll` keeps elements Java-`equals` to the source (#88). */
    public static String setRetainAllEqual() {
        Set<Object> set = new HashSet<>();
        set.add(new Key(1));
        set.add(new Key(2));
        List<Object> source = new ArrayList<>();
        source.add(new Key(2));
        return set.retainAll(source) + ":" + set.size();
    }

    /** `List.containsAll`/`removeAll` use the same Java-`equals` rule (#88). */
    public static String listBulkEqual() {
        List<Object> list = new ArrayList<>();
        list.add(new Key(1));
        list.add(new Key(2));
        List<Object> source = new ArrayList<>();
        source.add(new Key(1));
        boolean contained = list.containsAll(source);
        source.clear();
        source.add(new Key(2));
        return contained + ":" + list.removeAll(source);
    }

    private static String join(java.util.Collection<?> values) {
        StringBuilder text = new StringBuilder();
        for (Object value : values) {
            text.append(value).append(' ');
        }
        return text.toString().trim();
    }

    /** `TreeSet(Comparator)` sorts by the comparator (#104). */
    public static String treeSetComparatorOrder() {
        Set<Integer> set = new TreeSet<>(Comparator.reverseOrder());
        set.add(1);
        set.add(3);
        set.add(2);
        return join(set);
    }

    /** `TreeSet(Collection)` uses natural ordering (#104). */
    public static String treeSetNaturalCopy() {
        List<Integer> source = new ArrayList<>();
        source.add(3);
        source.add(1);
        source.add(2);
        return join(new TreeSet<>(source));
    }

    /** `TreeSet.first/last/comparator` (#104). */
    public static String treeSetFirstLastComparator() {
        TreeSet<Integer> set = new TreeSet<>(Comparator.reverseOrder());
        set.add(1);
        set.add(3);
        return set.first() + ":" + set.last() + ":" + (set.comparator() != null);
    }

    /** `TreeSet(SortedSet)` inherits the comparator (#104). */
    public static String treeSetSortedCopy() {
        TreeSet<Integer> source = new TreeSet<>(Comparator.reverseOrder());
        source.add(3);
        source.add(1);
        TreeSet<Integer> copy = new TreeSet<>(source);
        return join(copy) + ":" + (copy.comparator() != null);
    }

    /** `TreeSet.addAll` inserts in comparator order (#104). */
    public static String treeSetAddAllComparator() {
        TreeSet<Integer> set = new TreeSet<>(Comparator.reverseOrder());
        set.add(1);
        List<Integer> source = new ArrayList<>();
        source.add(3);
        source.add(2);
        set.addAll(source);
        return join(set);
    }

    /** A non-`Comparable` first element is the JDK's `ClassCastException` (#104). */
    public static String treeSetRejectsNonComparable() {
        try {
            new TreeSet<Object>().add(new Object());
            return "no";
        } catch (ClassCastException exception) {
            return "CCE";
        }
    }

    /** An empty `first()` is the JDK's `NoSuchElementException` (#104). */
    public static String treeSetEmptyFirst() {
        try {
            new TreeSet<Object>().first();
            return "no";
        } catch (java.util.NoSuchElementException exception) {
            return "NSEE";
        }
    }

    /** `TreeMap(Comparator)` sorts its keys (#104). */
    public static String treeMapComparatorOrder() {
        Map<Integer, String> map = new TreeMap<>(Comparator.reverseOrder());
        map.put(1, "a");
        map.put(3, "c");
        map.put(2, "b");
        return join(map.keySet());
    }

    /** `TreeMap.firstKey/lastKey/comparator` (#104). */
    public static String treeMapFirstLastComparator() {
        TreeMap<Integer, String> map = new TreeMap<>(Comparator.reverseOrder());
        map.put(1, "a");
        map.put(3, "c");
        return map.firstKey() + ":" + map.lastKey() + ":" + (map.comparator() != null);
    }

    /** `TreeMap(Map)` uses natural ordering (#104). */
    public static String treeMapNaturalCopy() {
        TreeMap<Integer, String> source = new TreeMap<>();
        source.put(3, "c");
        source.put(1, "a");
        TreeMap<Integer, String> copy = new TreeMap<>(source);
        return join(copy.keySet());
    }

    /** `TreeMap(SortedMap)` inherits the comparator (#104). */
    public static String treeMapInheritsComparator() {
        TreeMap<Integer, String> source = new TreeMap<>(Comparator.reverseOrder());
        source.put(3, "c");
        source.put(1, "a");
        TreeMap<Integer, String> copy = new TreeMap<>(source);
        return join(copy.keySet()) + ":" + (copy.comparator() != null);
    }

    /** `TreeMap.putAll` uses the comparator (#104). */
    public static String treeMapPutAllComparator() {
        TreeMap<Integer, String> map = new TreeMap<>(Comparator.reverseOrder());
        map.put(1, "a");
        Map<Integer, String> source = new HashMap<>();
        source.put(2, "b");
        source.put(3, "c");
        map.putAll(source);
        return join(map.keySet());
    }

    /** A natural-order `TreeMap` rejects a null key (#104). */
    public static String treeMapNullKey() {
        try {
            new TreeMap<String, String>().put(null, "x");
            return "no";
        } catch (NullPointerException exception) {
            return "NPE";
        }
    }

    /** `HashMap(Map)` dedupes equal keys with Java `equals` (#104). */
    public static int hashMapCopyDedupes() {
        IdentityHashMap<Key, String> source = new IdentityHashMap<>();
        source.put(new Key(1), "a");
        source.put(new Key(1), "b");
        return new HashMap<>(source).size();
    }

    /** `LinkedHashMap(Map)` dedupes equal keys with Java `equals` (#104). */
    public static int linkedHashMapCopyDedupes() {
        IdentityHashMap<Key, String> source = new IdentityHashMap<>();
        source.put(new Key(1), "a");
        source.put(new Key(1), "b");
        return new java.util.LinkedHashMap<>(source).size();
    }

    /** `Hashtable(Map)` dedupes equal keys with Java `equals` (#104). */
    public static int hashtableCopyDedupes() {
        IdentityHashMap<Key, String> source = new IdentityHashMap<>();
        source.put(new Key(1), "a");
        source.put(new Key(1), "b");
        return new Hashtable<>(source).size();
    }

    /** `AbstractCollection.toString`: comma-separated, null as `"null"` (#108). */
    public static String listToString() {
        List<Object> list = new ArrayList<>();
        list.add(1);
        list.add(null);
        list.add("x");
        return list.toString();
    }

    /** A collection that contains itself prints `(this Collection)` (#108). */
    public static String selfReferentialListToString() {
        List<Object> list = new ArrayList<>();
        list.add(1);
        list.add(list);
        return list.toString();
    }

    /** `String.valueOf(Collection)` uses the same text (#108). */
    public static String listToStringViaValueOf() {
        List<Object> list = new ArrayList<>();
        list.add(1);
        list.add(2);
        return String.valueOf(list);
    }

    /** `AbstractMap.toString`: `{key=value}` with null key/value as `"null"` (#108). */
    public static String mapToString() {
        Map<Object, Object> map = new java.util.LinkedHashMap<>();
        map.put(1, "a");
        map.put(null, "n");
        map.put("k", null);
        return map.toString();
    }

    /** A map that contains itself prints `(this Map)` (#108). */
    public static String selfReferentialMapToString() {
        Map<Object, Object> map = new java.util.LinkedHashMap<>();
        map.put("self", map);
        return map.toString();
    }

    /** Concatenation of a map uses the same text (#108). */
    public static String mapToStringViaConcat() {
        Map<Integer, String> map = new java.util.LinkedHashMap<>();
        map.put(1, "a");
        return "map=" + map;
    }

    /** `Map.Entry.toString` is `key=value` (#108). */
    public static String mapEntryToString() {
        Map<String, String> map = new java.util.LinkedHashMap<>();
        map.put("k", "v");
        Map.Entry<String, String> entry = map.entrySet().iterator().next();
        return entry.toString() + ":" + String.valueOf(entry);
    }

    /** `TreeSet.toString` uses the sorted collection text (#108). */
    public static String treeSetToString() {
        TreeSet<Integer> set = new TreeSet<>();
        set.add(2);
        set.add(1);
        return set.toString();
    }

    /** `TreeMap.toString` uses the sorted map text (#108). */
    public static String treeMapToString() {
        TreeMap<Integer, String> map = new TreeMap<>();
        map.put(2, "b");
        map.put(1, "a");
        return map.toString();
    }

    /** A backed `subSet` observes parent mutation (#108 S1). */
    public static String treeSetViewReads() {
        TreeSet<Integer> set = new TreeSet<>();
        for (int i = 1; i <= 5; i++) {
            set.add(i);
        }
        NavigableSet<Integer> sub = set.subSet(2, true, 5, false);
        String before = join(sub) + ":" + sub.size() + ":" + sub.contains(3);
        set.add(4);
        set.remove(3);
        return before + "|" + join(sub) + ":" + sub.size() + ":" + sub.contains(3)
                + "|" + sub.first() + ":" + sub.last() + ":" + sub.floor(3) + ":"
                + sub.ceiling(3) + ":" + sub.higher(3) + ":" + sub.lower(3);
    }

    /** Nested views and the out-of-parent-range check (#108 S1). */
    public static String treeSetViewNestedAndInvalid() {
        TreeSet<Integer> set = new TreeSet<>();
        for (int i = 1; i <= 6; i++) {
            set.add(i);
        }
        NavigableSet<Integer> sub = set.subSet(2, true, 5, false);
        NavigableSet<Integer> nested = sub.subSet(3, true, 4, true);
        return join(nested) + ":" + caught(() -> sub.subSet(3, true, 5, true));
    }

    /** Descending views keep the view order for bounds and navigation (#108 S1). */
    public static String treeSetViewDescending() {
        TreeSet<Integer> set = new TreeSet<>();
        for (int i = 1; i <= 6; i++) {
            set.add(i);
        }
        NavigableSet<Integer> desc = set.descendingSet();
        return join(desc) + "|" + join(desc.subSet(5, true, 2, false))
                + "|" + join(desc.headSet(4, true)) + "|" + join(desc.tailSet(4, false))
                + "|" + desc.floor(4) + ":" + desc.ceiling(4) + ":" + desc.higher(4)
                + ":" + desc.lower(4);
    }

    /** A view is read-only in this slice (#108 S1 boundary). */
    public static String treeSetViewMutation() {
        TreeSet<Integer> set = new TreeSet<>();
        for (int i = 1; i <= 5; i++) {
            set.add(i);
        }
        NavigableSet<Integer> sub = set.subSet(2, true, 4, true);
        return caught(() -> sub.add(9)) + ":" + caught(() -> sub.remove(2))
                + ":" + caught(() -> sub.clear());
    }

    /** A backed `subMap` observes parent mutation (#108 S1). */
    public static String treeMapViewReads() {
        TreeMap<Integer, String> map = new TreeMap<>();
        for (int i = 1; i <= 5; i++) {
            map.put(i, "v" + i);
        }
        NavigableMap<Integer, String> sub = map.subMap(2, true, 5, false);
        String before = join(sub.keySet()) + ":" + sub.size() + ":" + sub.get(3)
                + ":" + sub.containsKey(3);
        map.put(4, "x");
        map.remove(3);
        return before + "|" + join(sub.keySet()) + ":" + sub.size() + ":" + sub.get(3)
                + "|" + join(sub.values()) + "|"
                + sub.entrySet().iterator().next();
    }

    /** Descending map views keep the view order for bounds and navigation (#108 S1). */
    public static String treeMapViewDescending() {
        TreeMap<Integer, String> map = new TreeMap<>();
        for (int i = 1; i <= 6; i++) {
            map.put(i, "v" + i);
        }
        NavigableMap<Integer, String> desc = map.descendingMap();
        return join(desc.keySet()) + "|" + join(desc.subMap(5, true, 2, false).keySet())
                + "|" + join(desc.headMap(4, true).keySet()) + "|"
                + join(desc.tailMap(4, false).keySet()) + "|"
                + desc.floorKey(4) + ":" + desc.ceilingKey(4) + ":" + desc.higherKey(4)
                + ":" + desc.lowerKey(4) + "|" + join(map.descendingKeySet());
    }

    /** A map view is read-only in this slice (#108 S1 boundary). */
    public static String treeMapViewMutation() {
        TreeMap<Integer, String> map = new TreeMap<>();
        for (int i = 1; i <= 5; i++) {
            map.put(i, "v" + i);
        }
        NavigableMap<Integer, String> sub = map.subMap(2, true, 4, true);
        return caught(() -> sub.put(9, "x")) + ":" + caught(() -> sub.remove(2))
                + ":" + caught(() -> sub.clear()) + ":" + caught(() -> sub.putAll(map));
    }

    private static String caught(Runnable action) {
        try {
            action.run();
            return "no";
        } catch (Throwable throwable) {
            return throwable.getClass().getSimpleName();
        }
    }

    /** `Map.copyOf` rejects duplicate equal keys with the JDK's exception (#108). */
    public static String mapCopyOfDuplicate() {
        IdentityHashMap<Key, String> source = new IdentityHashMap<>();
        source.put(new Key(1), "a");
        source.put(new Key(1), "b");
        return caught(() -> Map.copyOf(source));
    }

    /** `Map.copyOf` rejects a null key (#108). */
    public static String mapCopyOfNullKey() {
        Map<String, String> source = new HashMap<>();
        source.put(null, "x");
        return caught(() -> Map.copyOf(source));
    }

    /** `Map.copyOf` rejects a null value (#108). */
    public static String mapCopyOfNullValue() {
        Map<String, String> source = new HashMap<>();
        source.put("x", null);
        return caught(() -> Map.copyOf(source));
    }

    /** A `Map.copyOf` result rejects every mutation (#108). */
    public static String mapCopyOfUnmodifiable() {
        Map<String, String> source = new HashMap<>();
        source.put("a", "b");
        Map<String, String> copy = Map.copyOf(source);
        return caught(() -> copy.put("x", "y"))
                + ":" + caught(() -> copy.remove("a"))
                + ":" + caught(() -> copy.clear())
                + ":" + caught(() -> copy.putAll(source));
    }

    /** A `Map.copyOf` result is independent of later source changes (#108). */
    public static int mapCopyOfIndependent() {
        Map<String, String> source = new HashMap<>();
        source.put("a", "b");
        Map<String, String> copy = Map.copyOf(source);
        source.put("c", "d");
        return copy.size();
    }

    /** `List.contains` calls the element's Java `equals` (collection_equality). */
    public static boolean listContainsUsesEquals() {
        List<Object> list = new ArrayList<>();
        list.add(new Key(1));
        return list.contains(new Key(1));
    }

    /** `Set.contains` calls the element's Java `equals` (collection_equality). */
    public static boolean setContainsUsesEquals() {
        Set<Object> set = new HashSet<>();
        set.add(new Key(2));
        return set.contains(new Key(2));
    }

    /** `Objects.hash` runs each element's Java `hashCode` (objects). */
    public static int objectsHash() {
        return Objects.hash(1, 2);
    }

    /** `Objects.hashCode` runs the argument's Java `hashCode` (objects). */
    public static int objectsHashCode() {
        return Objects.hashCode(new Key(3));
    }

    /** `CharSequence.isEmpty()` dispatches the receiver's `length()` (interface_defaults). */
    public static boolean charSequenceEmpty() {
        CharSequence sequence = new Empty();
        return sequence.isEmpty();
    }

    /** `Map.getOrDefault` calls the receiver's own `get`/`containsKey` (interface_defaults). */
    public static String mapGetOrDefault() {
        Map<String, String> map = new HashMap<>();
        return map.getOrDefault("missing", "default");
    }

    /** `BiPredicate.or` composes two Java lambdas (functional). */
    public static boolean biPredicateOr() {
        BiPredicate<Integer, Integer> positive = (left, right) -> left > 0;
        return positive.or((left, right) -> right > 0).test(0, 1);
    }

    /** `Predicate.and` composes two Java lambdas (functional). */
    public static boolean predicateAnd() {
        Predicate<Integer> positive = value -> value > 0;
        return positive.and(value -> value < 10).test(5);
    }

    /** `Iterable.spliterator()` drains the receiver's iterator (iterables). */
    public static long iterableSpliteratorCount() {
        List<Object> list = new ArrayList<>();
        list.add("a");
        list.add("b");
        Iterable<Object> iterable = list;
        long[] count = {0};
        Spliterator<Object> spliterator = iterable.spliterator();
        while (spliterator.tryAdvance(value -> count[0]++)) {
            // The native snapshot has two elements; the consumer counts them.
        }
        return count[0];
    }

    /** `Map.get` calls the probe key's Java `equals` (collection_equality). */
    public static boolean mapGetUsesEquals() {
        Map<Object, Object> map = new HashMap<>();
        map.put(new Key(3), "x");
        return "x".equals(map.get(new Key(3)));
    }

    /** `Map.containsKey` calls the probe key's Java `equals`. */
    public static boolean mapContainsKeyUsesEquals() {
        Map<Object, Object> map = new HashMap<>();
        map.put(new Key(4), "x");
        return map.containsKey(new Key(4));
    }

    /** A second equal-key `put` replaces the value and keeps one entry. */
    public static boolean mapPutReplacesEqualKey() {
        Map<Object, Object> map = new HashMap<>();
        map.put(new Key(5), "a");
        map.put(new Key(5), "b");
        return map.size() == 1 && "b".equals(map.get(new Key(5)));
    }

    /** `Map.getOrDefault` finds an equal key and returns its value. */
    public static boolean mapGetOrDefaultUsesEquals() {
        Map<Object, Object> map = new HashMap<>();
        map.put(new Key(6), "value");
        return "value".equals(map.getOrDefault(new Key(6), "default"));
    }

    /** `Map.remove(Object)` calls the probe key's Java `equals`. */
    public static boolean mapRemoveUsesEquals() {
        Map<Object, Object> map = new HashMap<>();
        map.put(new Key(7), "value");
        return "value".equals(map.remove(new Key(7))) && map.isEmpty();
    }

    /** `Map.remove(Object, Object)` compares both the key and the value. */
    public static boolean mapRemovePairUsesEquals() {
        Map<Object, Object> map = new HashMap<>();
        map.put(new Key(8), "value");
        return map.remove(new Key(8), "value") && map.isEmpty();
    }

    /** `Map.containsValue` calls the probe value's Java `equals`. */
    public static boolean mapContainsValueUsesEquals() {
        Map<String, Object> map = new HashMap<>();
        map.put("k", new Key(9));
        return map.containsValue(new Key(9));
    }

    /** `Map.putIfAbsent` keeps an existing value for an equal key. */
    public static boolean mapPutIfAbsentUsesEquals() {
        Map<Object, Object> map = new HashMap<>();
        map.put(new Key(10), "a");
        Object previous = map.putIfAbsent(new Key(10), "b");
        return "a".equals(previous) && "a".equals(map.get(new Key(10))) && map.size() == 1;
    }

    /** `Map.computeIfAbsent` computes once for an equal key. */
    public static int mapComputeIfAbsent() {
        Map<String, Integer> map = new HashMap<>();
        int computed = map.computeIfAbsent("k", key -> 42);
        return computed + map.get("k");
    }

    /** `IdentityHashMap` stays reference-based and stores both equal keys. */
    public static int identityMapStoresBoth() {
        IdentityHashMap<Object, Object> map = new IdentityHashMap<>();
        map.put(new Key(11), "a");
        map.put(new Key(11), "b");
        return map.size();
    }

    /** A `Map`-typed call on an `IdentityHashMap` still compares by identity. */
    public static boolean identityMapInterfaceCall() {
        Map<Object, Object> map = new IdentityHashMap<>();
        map.put(new Key(12), "a");
        return map.get(new Key(12)) == null && map.size() == 1;
    }

    /** The `Map` default (`computeIfAbsent`) keeps identity keys apart. */
    public static boolean identityMapComputeIfAbsent() {
        Map<Object, Object> map = new IdentityHashMap<>();
        map.put(new Key(13), "a");
        Object computed = map.computeIfAbsent(new Key(13), key -> "b");
        return "b".equals(computed) && map.size() == 2;
    }

    /** The `Map` default (`remove(k, v)`) does not remove a distinct equal key. */
    public static boolean identityMapRemovePair() {
        Map<Object, Object> map = new IdentityHashMap<>();
        map.put(new Key(14), "a");
        return !map.remove(new Key(14), "a") && map.size() == 1;
    }

    /** `IdentityHashMap.equals` is identity-based and only accepts another identity map. */
    public static boolean identityMapEquals() {
        IdentityHashMap<Object, Object> left = new IdentityHashMap<>();
        IdentityHashMap<Object, Object> right = new IdentityHashMap<>();
        Object key = new Key(15);
        left.put(key, "value");
        right.put(key, "value");
        boolean same = left.equals(right);
        right.clear();
        right.put(new Key(15), "value");
        boolean distinct = left.equals(right);
        Map<Object, Object> hashMap = new HashMap<>();
        hashMap.put(new Key(15), "value");
        boolean cross = left.equals(hashMap);
        return same && !distinct && !cross;
    }

    /** A class with its own `toString`, so the text path must dispatch it. */
    static final class Plain {
        @Override
        public String toString() {
            return "plain!";
        }
    }

    /** `String.valueOf(Object)` calls the receiver's `toString`. */
    public static boolean stringValueOfUsesToString() {
        Object value = new Plain();
        return "plain!".equals(String.valueOf(value));
    }

    /** String concatenation renders an object through its `toString`. */
    public static boolean concatUsesToString() {
        return "1:plain!".equals("1:" + new Plain());
    }

    /** `String.format("%s")` calls the receiver's `toString`. */
    public static boolean formatUsesToString() {
        return "plain!".equals(String.format("%s", new Plain()));
    }

    /** `StringBuilder.append(Object)` calls the receiver's `toString`. */
    public static boolean builderAppendUsesToString() {
        StringBuilder builder = new StringBuilder();
        builder.append((Object) new Plain());
        return "plain!".equals(builder.toString());
    }

    /** `StringBuffer.append(Object)` calls the receiver's `toString`. */
    public static boolean bufferAppendUsesToString() {
        StringBuffer buffer = new StringBuffer();
        buffer.append((Object) new Plain());
        return "plain!".equals(buffer.toString());
    }

    /** `Objects.toString` calls the receiver's `toString`. */
    public static boolean objectsToStringUsesToString() {
        return "plain!".equals(Objects.toString(new Plain()));
    }

    /** `Arrays.toString` renders an object element through its `toString`. */
    public static boolean arraysToStringUsesToString() {
        return "[plain!]".equals(Arrays.toString(new Object[] {new Plain()}));
    }

    /** A class without a `toString` override keeps the structural `ClassName@hex` text. */
    public static boolean defaultToStringStaysStructural() {
        String text = String.valueOf(new Object());
        return text.startsWith("java.lang.Object@");
    }

    /** The three-argument `PropertyDescriptor` constructor (bean_support). */
    public static boolean propertyDescriptor() throws Exception {
        PropertyDescriptor descriptor = new PropertyDescriptor(
                "name",
                Bean.class.getMethod("getName"),
                Bean.class.getMethod("setName", String.class));
        return descriptor.getReadMethod() != null
                && descriptor.getWriteMethod() != null
                && descriptor.getPropertyType() == String.class;
    }
}
