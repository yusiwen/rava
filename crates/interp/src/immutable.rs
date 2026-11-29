//! `Map.copyOf` and unmodifiable-map mutation guards (#108 S3).
//!
//! The VM's `map_copy_of` built a mutable `HashMap` from the source entries with its own
//! equality rule. The JDK rejects null keys/values, rejects duplicate equal keys with
//! `IllegalArgumentException`, and returns an unmodifiable copy. The duplicate check calls
//! Java `equals`, so the native lives here; the result is marked in `Shared` and the map
//! mutation entry points consult that flag.

use rava_vm::maps::HASH_MAP_CLASS;
use rava_vm::{HeapObject, LoaderId, ObjRef, Shared, ThreadState, Value, VmError};

use crate::collection_equality::{interp_to_vm, objects_equal};

/// Install the `Map.copyOf` override.
pub fn register_natives(shared: &Shared) {
    shared.register_native(
        "java/util/Map",
        "copyOf",
        "(Ljava/util/Map;)Ljava/util/Map;",
        map_copy_of,
    );
}

fn null(value: Value) -> bool {
    matches!(value, Value::Ref(reference) if reference.is_null())
}

fn exception(shared: &Shared, class: &str, message: impl Into<String>) -> Result<VmError, VmError> {
    Ok(VmError::Thrown(rava_vm::exceptions::new_throwable(
        shared,
        class,
        message.into(),
    )?))
}

fn map_copy_of(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    _receiver: ObjRef,
    args: &[Value],
) -> Result<Option<Value>, VmError> {
    let source = match args.first().copied() {
        Some(Value::Ref(reference)) if !reference.is_null() => reference,
        Some(Value::Ref(_)) => {
            return Err(exception(
                shared,
                "java/lang/NullPointerException",
                "Map.copyOf",
            )?);
        }
        _ => {
            return Err(VmError::Native(
                "Map.copyOf expects a java.util.Map argument".to_owned(),
            ));
        }
    };
    let entries = {
        let heap = shared.heap();
        match heap.get(source) {
            Ok(HeapObject::Map(map)) => map.entries.clone(),
            Ok(_) => {
                return Err(VmError::Native(
                    "Map.copyOf expects a java.util.Map argument".to_owned(),
                ));
            }
            Err(error) => return Err(VmError::Native(error.to_string())),
        }
    };
    let mut copy: Vec<(Value, Value)> = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        if null(key) || null(value) {
            return Err(exception(
                shared,
                "java/lang/NullPointerException",
                "Map.copyOf key or value is null",
            )?);
        }
        for (existing, _) in &copy {
            if objects_equal(shared, thread, key, *existing).map_err(interp_to_vm)? {
                return Err(exception(
                    shared,
                    "java/lang/IllegalArgumentException",
                    "duplicate key",
                )?);
            }
        }
        copy.push((key, value));
    }
    let class = shared.load_library_class(HASH_MAP_CLASS)?;
    let map = shared.heap().allocate_map(class);
    shared
        .heap()
        .map_mut(map)
        .map_err(|error| VmError::Native(error.to_string()))?
        .extend(copy);
    shared.mark_unmodifiable_map(map);
    Ok(Some(Value::Ref(map)))
}
