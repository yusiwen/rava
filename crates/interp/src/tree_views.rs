//! Backed `TreeSet`/`TreeMap` views and navigation (#108 S1).
//!
//! A view is an ordinary set/map shape with a `Shared` side-table descriptor: its parent,
//! its inclusive/exclusive bounds, its effective order and whether the parent's order is
//! reversed. The views are read-only at the view itself (a view mutation is an
//! `UnsupportedOperationException`); parent mutations are observed because every read
//! recomputes the filtered elements/entries from the current parent.
//!
//! Comparisons use the comparator machinery from [`crate::sorted_collections`]; a
//! descending view reverses the effective comparator, so bounds and navigation follow the
//! JDK's view order.

use std::cmp::Ordering;

use rava_vm::collections::{ARRAY_LIST_CLASS, LINKED_HASH_SET_CLASS, TREE_SET_CLASS};
use rava_vm::maps::TREE_MAP_CLASS;
use rava_vm::shared::{SortedMapView, SortedSetSource, SortedSetView};
use rava_vm::{HeapObject, LoaderId, ObjRef, Shared, ThreadState, Value, VmError};

use crate::collection_equality::objects_equal;
use crate::sorted_collections::compare_for;

/// Install the TreeSet/TreeMap view and navigation natives.
pub fn register_natives(shared: &Shared) {
    for (name, descriptor, function) in [
        (
            "subSet",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/util/SortedSet;",
            set_sub_set as rava_vm::NativeFn,
        ),
        (
            "subSet",
            "(Ljava/lang/Object;ZLjava/lang/Object;Z)Ljava/util/NavigableSet;",
            set_sub_set,
        ),
        (
            "headSet",
            "(Ljava/lang/Object;)Ljava/util/SortedSet;",
            set_head_set,
        ),
        (
            "headSet",
            "(Ljava/lang/Object;Z)Ljava/util/NavigableSet;",
            set_head_set,
        ),
        (
            "tailSet",
            "(Ljava/lang/Object;)Ljava/util/SortedSet;",
            set_tail_set,
        ),
        (
            "tailSet",
            "(Ljava/lang/Object;Z)Ljava/util/NavigableSet;",
            set_tail_set,
        ),
        (
            "descendingSet",
            "()Ljava/util/NavigableSet;",
            set_descending_set,
        ),
        (
            "descendingIterator",
            "()Ljava/util/Iterator;",
            set_descending_iterator,
        ),
        ("floor", "(Ljava/lang/Object;)Ljava/lang/Object;", set_floor),
        (
            "ceiling",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
            set_ceiling,
        ),
        (
            "higher",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
            set_higher,
        ),
        ("lower", "(Ljava/lang/Object;)Ljava/lang/Object;", set_lower),
        ("size", "()I", set_size),
        ("isEmpty", "()Z", set_is_empty),
        ("iterator", "()Ljava/util/Iterator;", set_iterator),
        ("contains", "(Ljava/lang/Object;)Z", set_contains),
        ("first", "()Ljava/lang/Object;", set_first),
        ("last", "()Ljava/lang/Object;", set_last),
        ("comparator", "()Ljava/util/Comparator;", set_comparator),
        ("toString", "()Ljava/lang/String;", set_to_string),
    ] {
        shared.register_native(TREE_SET_CLASS, name, descriptor, function);
    }

    for (name, descriptor, function) in [
        (
            "subMap",
            "(Ljava/lang/Object;ZLjava/lang/Object;Z)Ljava/util/NavigableMap;",
            map_sub_map as rava_vm::NativeFn,
        ),
        (
            "subMap",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/util/SortedMap;",
            map_sub_map,
        ),
        (
            "headMap",
            "(Ljava/lang/Object;Z)Ljava/util/NavigableMap;",
            map_head_map,
        ),
        (
            "headMap",
            "(Ljava/lang/Object;)Ljava/util/SortedMap;",
            map_head_map,
        ),
        (
            "tailMap",
            "(Ljava/lang/Object;Z)Ljava/util/NavigableMap;",
            map_tail_map,
        ),
        (
            "tailMap",
            "(Ljava/lang/Object;)Ljava/util/SortedMap;",
            map_tail_map,
        ),
        (
            "descendingMap",
            "()Ljava/util/NavigableMap;",
            map_descending_map,
        ),
        (
            "descendingKeySet",
            "()Ljava/util/NavigableSet;",
            map_descending_key_set,
        ),
        (
            "floorKey",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
            map_floor_key,
        ),
        (
            "ceilingKey",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
            map_ceiling_key,
        ),
        (
            "higherKey",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
            map_higher_key,
        ),
        (
            "lowerKey",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
            map_lower_key,
        ),
        ("size", "()I", map_size),
        ("isEmpty", "()Z", map_is_empty),
        ("get", "(Ljava/lang/Object;)Ljava/lang/Object;", map_get),
        ("containsKey", "(Ljava/lang/Object;)Z", map_contains_key),
        ("containsValue", "(Ljava/lang/Object;)Z", map_contains_value),
        ("keySet", "()Ljava/util/Set;", map_key_set),
        ("entrySet", "()Ljava/util/Set;", map_entry_set),
        ("values", "()Ljava/util/Collection;", map_values),
        ("firstKey", "()Ljava/lang/Object;", map_first_key),
        ("lastKey", "()Ljava/lang/Object;", map_last_key),
        ("comparator", "()Ljava/util/Comparator;", map_comparator),
        ("toString", "()Ljava/lang/String;", map_to_string),
    ] {
        shared.register_native(TREE_MAP_CLASS, name, descriptor, function);
    }
}

fn reference(args: &[Value], position: usize, _method: &str) -> Value {
    args.get(position)
        .copied()
        .unwrap_or(Value::Ref(ObjRef::NULL))
}

fn exception(shared: &Shared, class: &str, message: &str) -> Result<VmError, VmError> {
    Ok(VmError::Thrown(rava_vm::exceptions::new_throwable(
        shared,
        class,
        message.to_owned(),
    )?))
}

fn unsupported(shared: &Shared, method: &str) -> Result<VmError, VmError> {
    exception(shared, "java/lang/UnsupportedOperationException", method)
}

fn set_shape(shared: &Shared, receiver: ObjRef, method: &str) -> Result<Vec<Value>, VmError> {
    match shared.heap().get(receiver) {
        Ok(HeapObject::Set(set)) => Ok(set.elements.clone()),
        Ok(_) => Err(VmError::Native(format!(
            "{method} receiver is not a java.util.Set"
        ))),
        Err(error) => Err(VmError::Native(error.to_string())),
    }
}

fn map_shape(
    shared: &Shared,
    receiver: ObjRef,
    method: &str,
) -> Result<Vec<(Value, Value)>, VmError> {
    match shared.heap().get(receiver) {
        Ok(HeapObject::Map(map)) => Ok(map.entries.clone()),
        Ok(_) => Err(VmError::Native(format!(
            "{method} receiver is not a java.util.Map"
        ))),
        Err(error) => Err(VmError::Native(error.to_string())),
    }
}

fn write_set(shared: &Shared, receiver: ObjRef, values: Vec<Value>) -> Result<(), VmError> {
    let mut heap = shared.heap();
    let set = heap
        .set_mut(receiver)
        .map_err(|error| VmError::Native(error.to_string()))?;
    set.clear();
    set.extend(values);
    Ok(())
}

fn write_map(
    shared: &Shared,
    receiver: ObjRef,
    entries: Vec<(Value, Value)>,
) -> Result<(), VmError> {
    let mut heap = shared.heap();
    let map = heap
        .map_mut(receiver)
        .map_err(|error| VmError::Native(error.to_string()))?;
    map.clear();
    map.extend(entries);
    Ok(())
}

fn effective_descending(shared: &Shared, receiver: ObjRef) -> bool {
    shared
        .sorted_set_view(receiver)
        .map(|view| view.descending)
        .or_else(|| shared.sorted_map_view(receiver).map(|view| view.descending))
        .unwrap_or(false)
}

fn view_compare(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
    left: Value,
    right: Value,
) -> Result<Ordering, VmError> {
    let order = compare_for(shared, thread, receiver, left, right)?;
    Ok(if effective_descending(shared, receiver) {
        order.reverse()
    } else {
        order
    })
}

fn within_bounds(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
    value: Value,
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
) -> Result<bool, VmError> {
    if let Some((bound, inclusive)) = lower {
        let order = view_compare(shared, thread, receiver, value, bound)?;
        if order == Ordering::Less || (order == Ordering::Equal && !inclusive) {
            return Ok(false);
        }
    }
    if let Some((bound, inclusive)) = upper {
        let order = view_compare(shared, thread, receiver, value, bound)?;
        if order == Ordering::Greater || (order == Ordering::Equal && !inclusive) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The current elements of a set, view or root, in view order.
fn set_values(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
) -> Result<Vec<Value>, VmError> {
    let Some(view) = shared.sorted_set_view(receiver) else {
        return set_shape(shared, receiver, "TreeSet");
    };
    let mut values = match view.source {
        SortedSetSource::Set(parent) => set_values(shared, thread, parent)?,
        SortedSetSource::MapKeys(map) => map_entries(shared, thread, map)?
            .into_iter()
            .map(|(key, _)| key)
            .collect(),
    };
    if view.reverse_parent {
        values.reverse();
    }
    let mut kept = Vec::with_capacity(values.len());
    for value in values {
        if within_bounds(shared, thread, receiver, value, view.lower, view.upper)? {
            kept.push(value);
        }
    }
    write_set(shared, receiver, kept.clone())?;
    Ok(kept)
}

fn map_entries(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
) -> Result<Vec<(Value, Value)>, VmError> {
    let Some(view) = shared.sorted_map_view(receiver) else {
        return map_shape(shared, receiver, "TreeMap");
    };
    let mut entries = map_entries(shared, thread, view.parent)?;
    if view.reverse_parent {
        entries.reverse();
    }
    let mut kept = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        if within_bounds(shared, thread, receiver, key, view.lower, view.upper)? {
            kept.push((key, value));
        }
    }
    write_map(shared, receiver, kept.clone())?;
    Ok(kept)
}

fn new_set_view(
    shared: &Shared,
    source: SortedSetSource,
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
    descending: bool,
    reverse_parent: bool,
) -> Result<ObjRef, VmError> {
    let parent = match source {
        SortedSetSource::Set(parent) | SortedSetSource::MapKeys(parent) => parent,
    };
    let class = shared.load_library_class(TREE_SET_CLASS)?;
    let view = shared.heap().allocate_set(class);
    shared.set_sorted_comparator(
        view,
        shared.sorted_comparator(parent).unwrap_or(ObjRef::NULL),
    );
    shared.set_sorted_set_view(
        view,
        SortedSetView {
            source,
            lower,
            upper,
            descending,
            reverse_parent,
        },
    );
    Ok(view)
}

fn new_map_view(
    shared: &Shared,
    parent: ObjRef,
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
    descending: bool,
    reverse_parent: bool,
) -> Result<ObjRef, VmError> {
    let class = shared.load_library_class(TREE_MAP_CLASS)?;
    let view = shared.heap().allocate_map(class);
    shared.set_sorted_comparator(
        view,
        shared.sorted_comparator(parent).unwrap_or(ObjRef::NULL),
    );
    shared.set_sorted_map_view(
        view,
        SortedMapView {
            parent,
            lower,
            upper,
            descending,
            reverse_parent,
        },
    );
    Ok(view)
}

fn set_parent_descending(shared: &Shared, receiver: ObjRef) -> bool {
    if shared.is_sorted_set_view(receiver) {
        effective_descending(shared, receiver)
    } else {
        false
    }
}

fn map_parent_descending(shared: &Shared, receiver: ObjRef) -> bool {
    if shared.is_sorted_map_view(receiver) {
        effective_descending(shared, receiver)
    } else {
        false
    }
}

fn check_set_child_bounds(
    shared: &Shared,
    thread: &ThreadState,
    view: ObjRef,
    parent: ObjRef,
) -> Result<(), VmError> {
    let Some(child) = shared.sorted_set_view(view) else {
        return Ok(());
    };
    let Some(parent_view) = shared.sorted_set_view(parent) else {
        return Ok(());
    };
    if let Some((child_bound, child_inclusive)) = child.lower {
        if let Some((parent_bound, parent_inclusive)) = parent_view.lower {
            let order = view_compare(shared, thread, view, child_bound, parent_bound)?;
            if order == Ordering::Less
                || (order == Ordering::Equal && child_inclusive && !parent_inclusive)
            {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "fromKey out of range",
                )?);
            }
        }
        if let Some((parent_upper, _)) = parent_view.upper {
            if view_compare(shared, thread, view, child_bound, parent_upper)? == Ordering::Greater {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "fromKey out of range",
                )?);
            }
        }
    }
    if let Some((child_bound, child_inclusive)) = child.upper {
        if let Some((parent_bound, parent_inclusive)) = parent_view.upper {
            let order = view_compare(shared, thread, view, child_bound, parent_bound)?;
            if order == Ordering::Greater
                || (order == Ordering::Equal && child_inclusive && !parent_inclusive)
            {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "toKey out of range",
                )?);
            }
        }
        if let Some((parent_lower, _)) = parent_view.lower {
            if view_compare(shared, thread, view, child_bound, parent_lower)? == Ordering::Less {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "toKey out of range",
                )?);
            }
        }
    }
    Ok(())
}

fn check_map_child_bounds(
    shared: &Shared,
    thread: &ThreadState,
    view: ObjRef,
    parent: ObjRef,
) -> Result<(), VmError> {
    let Some(child) = shared.sorted_map_view(view) else {
        return Ok(());
    };
    let Some(parent_view) = shared.sorted_map_view(parent) else {
        return Ok(());
    };
    if let Some((child_bound, child_inclusive)) = child.lower {
        if let Some((parent_bound, parent_inclusive)) = parent_view.lower {
            let order = view_compare(shared, thread, view, child_bound, parent_bound)?;
            if order == Ordering::Less
                || (order == Ordering::Equal && child_inclusive && !parent_inclusive)
            {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "fromKey out of range",
                )?);
            }
        }
        if let Some((parent_upper, _)) = parent_view.upper {
            if view_compare(shared, thread, view, child_bound, parent_upper)? == Ordering::Greater {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "fromKey out of range",
                )?);
            }
        }
    }
    if let Some((child_bound, child_inclusive)) = child.upper {
        if let Some((parent_bound, parent_inclusive)) = parent_view.upper {
            let order = view_compare(shared, thread, view, child_bound, parent_bound)?;
            if order == Ordering::Greater
                || (order == Ordering::Equal && child_inclusive && !parent_inclusive)
            {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "toKey out of range",
                )?);
            }
        }
        if let Some((parent_lower, _)) = parent_view.lower {
            if view_compare(shared, thread, view, child_bound, parent_lower)? == Ordering::Less {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "toKey out of range",
                )?);
            }
        }
    }
    Ok(())
}

fn check_set_range(
    shared: &Shared,
    thread: &ThreadState,
    view: ObjRef,
    from: Value,
    to: Value,
) -> Result<(), VmError> {
    if view_compare(shared, thread, view, from, to)? == Ordering::Greater {
        return Err(exception(
            shared,
            "java/lang/IllegalArgumentException",
            "fromKey > toKey",
        )?);
    }
    Ok(())
}

fn check_map_range(
    shared: &Shared,
    thread: &ThreadState,
    view: ObjRef,
    from: Value,
    to: Value,
) -> Result<(), VmError> {
    if view_compare(shared, thread, view, from, to)? == Ordering::Greater {
        return Err(exception(
            shared,
            "java/lang/IllegalArgumentException",
            "fromKey > toKey",
        )?);
    }
    Ok(())
}

fn set_sub_set(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let (from, from_inclusive, to, to_inclusive) = if args.len() >= 4 {
        (
            reference(args, 0, "TreeSet.subSet"),
            matches!(args.get(1), Some(Value::Int(1))),
            reference(args, 2, "TreeSet.subSet"),
            matches!(args.get(3), Some(Value::Int(1))),
        )
    } else {
        (
            reference(args, 0, "TreeSet.subSet"),
            true,
            reference(args, 1, "TreeSet.subSet"),
            false,
        )
    };
    let descending = set_parent_descending(shared, receiver);
    let view = new_set_view(
        shared,
        SortedSetSource::Set(receiver),
        Some((from, from_inclusive)),
        Some((to, to_inclusive)),
        descending,
        false,
    )?;
    check_set_child_bounds(shared, thread, view, receiver)?;
    check_set_range(shared, thread, view, from, to)?;
    Ok(Some(Value::Ref(view)))
}

fn set_head_set(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let to = reference(args, 0, "TreeSet.headSet");
    let inclusive = args.len() >= 2 && matches!(args.get(1), Some(Value::Int(1)));
    let view = new_set_view(
        shared,
        SortedSetSource::Set(receiver),
        None,
        Some((to, inclusive)),
        set_parent_descending(shared, receiver),
        false,
    )?;
    check_set_child_bounds(shared, thread, view, receiver)?;
    Ok(Some(Value::Ref(view)))
}

fn set_tail_set(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let from = reference(args, 0, "TreeSet.tailSet");
    let inclusive = args.len() < 2 || matches!(args.get(1), Some(Value::Int(1)));
    let view = new_set_view(
        shared,
        SortedSetSource::Set(receiver),
        Some((from, inclusive)),
        None,
        set_parent_descending(shared, receiver),
        false,
    )?;
    check_set_child_bounds(shared, thread, view, receiver)?;
    Ok(Some(Value::Ref(view)))
}

fn set_descending_set(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let parent_descending = set_parent_descending(shared, receiver);
    let view = new_set_view(
        shared,
        SortedSetSource::Set(receiver),
        None,
        None,
        !parent_descending,
        true,
    )?;
    Ok(Some(Value::Ref(view)))
}

fn set_descending_iterator(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let mut values = set_values(shared, thread, receiver)?;
    values.reverse();
    let class = shared.load_library_class("java/util/Iterator")?;
    Ok(Some(Value::Ref(
        shared.heap().allocate_iterator(class, values),
    )))
}

fn navigation(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
    values: &[Value],
    probe: Value,
    kind: Navigation,
) -> Result<Option<Value>, VmError> {
    let mut answer = None;
    for value in values {
        let order = view_compare(shared, thread, receiver, *value, probe)?;
        match kind {
            Navigation::Floor if order != Ordering::Greater => answer = Some(*value),
            Navigation::Ceiling if order != Ordering::Less => return Ok(Some(*value)),
            Navigation::Higher if order == Ordering::Greater => return Ok(Some(*value)),
            Navigation::Lower if order == Ordering::Less => answer = Some(*value),
            _ => {}
        }
    }
    Ok(answer)
}

#[derive(Clone, Copy)]
enum Navigation {
    Floor,
    Ceiling,
    Higher,
    Lower,
}

fn set_floor(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let values = set_values(shared, thread, receiver)?;
    Ok(navigation(
        shared,
        thread,
        receiver,
        &values,
        reference(args, 0, "TreeSet.floor"),
        Navigation::Floor,
    )?
    .map_or(Some(Value::Ref(ObjRef::NULL)), Some))
}

fn set_ceiling(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let values = set_values(shared, thread, receiver)?;
    Ok(navigation(
        shared,
        thread,
        receiver,
        &values,
        reference(args, 0, "TreeSet.ceiling"),
        Navigation::Ceiling,
    )?
    .map_or(Some(Value::Ref(ObjRef::NULL)), Some))
}

fn set_higher(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let values = set_values(shared, thread, receiver)?;
    Ok(navigation(
        shared,
        thread,
        receiver,
        &values,
        reference(args, 0, "TreeSet.higher"),
        Navigation::Higher,
    )?
    .map_or(Some(Value::Ref(ObjRef::NULL)), Some))
}

fn set_lower(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let values = set_values(shared, thread, receiver)?;
    Ok(navigation(
        shared,
        thread,
        receiver,
        &values,
        reference(args, 0, "TreeSet.lower"),
        Navigation::Lower,
    )?
    .map_or(Some(Value::Ref(ObjRef::NULL)), Some))
}

fn set_size(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let len = set_values(shared, thread, receiver)?.len();
    Ok(Some(Value::Int(i32::try_from(len).unwrap_or(i32::MAX))))
}

fn set_is_empty(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Int(i32::from(
        set_values(shared, thread, receiver)?.is_empty(),
    ))))
}

fn set_iterator(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let values = set_values(shared, thread, receiver)?;
    let class = shared.load_library_class("java/util/Iterator")?;
    Ok(Some(Value::Ref(
        shared.heap().allocate_iterator(class, values),
    )))
}

fn set_contains(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let probe = reference(args, 0, "TreeSet.contains");
    for value in set_values(shared, thread, receiver)? {
        if view_compare(shared, thread, receiver, probe, value)? == Ordering::Equal {
            return Ok(Some(Value::Int(1)));
        }
    }
    Ok(Some(Value::Int(0)))
}

fn set_first(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    match set_values(shared, thread, receiver)?.first().copied() {
        Some(value) => Ok(Some(value)),
        None => Err(exception(
            shared,
            "java/util/NoSuchElementException",
            "TreeSet.first",
        )?),
    }
}

fn set_last(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    match set_values(shared, thread, receiver)?.last().copied() {
        Some(value) => Ok(Some(value)),
        None => Err(exception(
            shared,
            "java/util/NoSuchElementException",
            "TreeSet.last",
        )?),
    }
}

fn set_comparator(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Ref(
        shared.sorted_comparator(receiver).unwrap_or(ObjRef::NULL),
    )))
}

fn set_to_string(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let values = set_values(shared, thread, receiver)?;
    write_set(shared, receiver, values)?;
    Ok(Some(Value::Ref(shared.heap().allocate_string(
        rava_vm::collection_text::collection_text(shared, thread, receiver)?,
    ))))
}

fn map_sub_map(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let (from, from_inclusive, to, to_inclusive) = if args.len() >= 4 {
        (
            reference(args, 0, "TreeMap.subMap"),
            matches!(args.get(1), Some(Value::Int(1))),
            reference(args, 2, "TreeMap.subMap"),
            matches!(args.get(3), Some(Value::Int(1))),
        )
    } else {
        (
            reference(args, 0, "TreeMap.subMap"),
            true,
            reference(args, 1, "TreeMap.subMap"),
            false,
        )
    };
    let view = new_map_view(
        shared,
        receiver,
        Some((from, from_inclusive)),
        Some((to, to_inclusive)),
        map_parent_descending(shared, receiver),
        false,
    )?;
    check_map_child_bounds(shared, thread, view, receiver)?;
    check_map_range(shared, thread, view, from, to)?;
    Ok(Some(Value::Ref(view)))
}

fn map_head_map(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let to = reference(args, 0, "TreeMap.headMap");
    let inclusive = args.len() >= 2 && matches!(args.get(1), Some(Value::Int(1)));
    let view = new_map_view(
        shared,
        receiver,
        None,
        Some((to, inclusive)),
        map_parent_descending(shared, receiver),
        false,
    )?;
    check_map_child_bounds(shared, thread, view, receiver)?;
    Ok(Some(Value::Ref(view)))
}

fn map_tail_map(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let from = reference(args, 0, "TreeMap.tailMap");
    let inclusive = args.len() < 2 || matches!(args.get(1), Some(Value::Int(1)));
    let view = new_map_view(
        shared,
        receiver,
        Some((from, inclusive)),
        None,
        map_parent_descending(shared, receiver),
        false,
    )?;
    check_map_child_bounds(shared, thread, view, receiver)?;
    Ok(Some(Value::Ref(view)))
}

fn map_descending_map(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let parent_descending = map_parent_descending(shared, receiver);
    let view = new_map_view(shared, receiver, None, None, !parent_descending, true)?;
    Ok(Some(Value::Ref(view)))
}

fn map_descending_key_set(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let parent_descending = map_parent_descending(shared, receiver);
    let view = new_set_view(
        shared,
        SortedSetSource::MapKeys(receiver),
        None,
        None,
        !parent_descending,
        true,
    )?;
    Ok(Some(Value::Ref(view)))
}

fn map_navigation(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
    entries: &[(Value, Value)],
    probe: Value,
    kind: Navigation,
) -> Result<Option<Value>, VmError> {
    let mut answer = None;
    for (key, _) in entries {
        let order = view_compare(shared, thread, receiver, *key, probe)?;
        match kind {
            Navigation::Floor if order != Ordering::Greater => answer = Some(*key),
            Navigation::Ceiling if order != Ordering::Less => return Ok(Some(*key)),
            Navigation::Higher if order == Ordering::Greater => return Ok(Some(*key)),
            Navigation::Lower if order == Ordering::Less => answer = Some(*key),
            _ => {}
        }
    }
    Ok(answer)
}

fn map_floor_key(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let entries = map_entries(shared, thread, receiver)?;
    Ok(map_navigation(
        shared,
        thread,
        receiver,
        &entries,
        reference(args, 0, "TreeMap.floorKey"),
        Navigation::Floor,
    )?
    .map_or(Some(Value::Ref(ObjRef::NULL)), Some))
}

fn map_ceiling_key(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let entries = map_entries(shared, thread, receiver)?;
    Ok(map_navigation(
        shared,
        thread,
        receiver,
        &entries,
        reference(args, 0, "TreeMap.ceilingKey"),
        Navigation::Ceiling,
    )?
    .map_or(Some(Value::Ref(ObjRef::NULL)), Some))
}

fn map_higher_key(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let entries = map_entries(shared, thread, receiver)?;
    Ok(map_navigation(
        shared,
        thread,
        receiver,
        &entries,
        reference(args, 0, "TreeMap.higherKey"),
        Navigation::Higher,
    )?
    .map_or(Some(Value::Ref(ObjRef::NULL)), Some))
}

fn map_lower_key(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let entries = map_entries(shared, thread, receiver)?;
    Ok(map_navigation(
        shared,
        thread,
        receiver,
        &entries,
        reference(args, 0, "TreeMap.lowerKey"),
        Navigation::Lower,
    )?
    .map_or(Some(Value::Ref(ObjRef::NULL)), Some))
}

fn map_size(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let len = map_entries(shared, thread, receiver)?.len();
    Ok(Some(Value::Int(i32::try_from(len).unwrap_or(i32::MAX))))
}

fn map_is_empty(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Int(i32::from(
        map_entries(shared, thread, receiver)?.is_empty(),
    ))))
}

fn map_get(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let probe = reference(args, 0, "TreeMap.get");
    for (key, value) in map_entries(shared, thread, receiver)? {
        if view_compare(shared, thread, receiver, probe, key)? == Ordering::Equal {
            return Ok(Some(value));
        }
    }
    Ok(Some(Value::Ref(ObjRef::NULL)))
}

fn map_contains_key(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let probe = reference(args, 0, "TreeMap.containsKey");
    for (key, _) in map_entries(shared, thread, receiver)? {
        if view_compare(shared, thread, receiver, probe, key)? == Ordering::Equal {
            return Ok(Some(Value::Int(1)));
        }
    }
    Ok(Some(Value::Int(0)))
}

fn map_contains_value(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let probe = reference(args, 0, "TreeMap.containsValue");
    for (_, value) in map_entries(shared, thread, receiver)? {
        if objects_equal(shared, thread, probe, value)
            .map_err(crate::collection_equality::interp_to_vm)?
        {
            return Ok(Some(Value::Int(1)));
        }
    }
    Ok(Some(Value::Int(0)))
}

fn map_key_set(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let view = new_set_view(
        shared,
        SortedSetSource::MapKeys(receiver),
        None,
        None,
        map_parent_descending(shared, receiver),
        false,
    )?;
    Ok(Some(Value::Ref(view)))
}

fn map_entry_set(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let entries = map_entries(shared, thread, receiver)?;
    let class = shared.load_library_class(LINKED_HASH_SET_CLASS)?;
    let set = shared.heap().allocate_set(class);
    let values = entries
        .into_iter()
        .map(|(key, value)| Value::Ref(shared.heap().allocate_map_entry(key, value)))
        .collect();
    write_set(shared, set, values)?;
    Ok(Some(Value::Ref(set)))
}

fn map_values(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let values: Vec<Value> = map_entries(shared, thread, receiver)?
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    let class = shared.load_library_class(ARRAY_LIST_CLASS)?;
    let list = shared.heap().allocate_list(class);
    {
        let mut heap = shared.heap();
        *heap
            .list_mut(list)
            .map_err(|error| VmError::Native(error.to_string()))? = values;
    }
    Ok(Some(Value::Ref(list)))
}

fn map_first_key(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    match map_entries(shared, thread, receiver)?.first().copied() {
        Some((key, _)) => Ok(Some(key)),
        None => Err(exception(
            shared,
            "java/util/NoSuchElementException",
            "TreeMap.firstKey",
        )?),
    }
}

fn map_last_key(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    match map_entries(shared, thread, receiver)?.last().copied() {
        Some((key, _)) => Ok(Some(key)),
        None => Err(exception(
            shared,
            "java/util/NoSuchElementException",
            "TreeMap.lastKey",
        )?),
    }
}

fn map_comparator(
    shared: &Shared,
    _thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(Value::Ref(
        shared.sorted_comparator(receiver).unwrap_or(ObjRef::NULL),
    )))
}

fn map_to_string(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    let entries = map_entries(shared, thread, receiver)?;
    write_map(shared, receiver, entries)?;
    Ok(Some(Value::Ref(shared.heap().allocate_string(
        rava_vm::collection_text::map_text(shared, thread, receiver)?,
    ))))
}

/// Whether a view mutation must be rejected.
pub(crate) fn reject_set_mutation(
    shared: &Shared,
    receiver: ObjRef,
    method: &str,
) -> Result<(), VmError> {
    if shared.is_sorted_set_view(receiver) {
        return Err(unsupported(shared, method)?);
    }
    Ok(())
}

/// Whether a map view mutation must be rejected.
pub(crate) fn reject_map_mutation(
    shared: &Shared,
    receiver: ObjRef,
    method: &str,
) -> Result<(), VmError> {
    if shared.is_sorted_map_view(receiver) {
        return Err(unsupported(shared, method)?);
    }
    Ok(())
}
