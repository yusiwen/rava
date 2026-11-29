//! JDK text for collection objects (#108): `AbstractCollection.toString`,
//! `AbstractMap.toString` and `Map.Entry.toString`.
//!
//! The VM's lists, sets and maps are Rust shapes; the C1 stubs carry no `toString` `Code`.
//! Each element/key/value is rendered through the interpreter's object-text resolver
//! (installed by the runner, #73), so a Java `toString` override is honoured. The two JDK
//! self-reference forms are reproduced verbatim: an element that is the collection itself
//! prints `(this Collection)`, and a key/value that is the map itself prints `(this Map)`.

use crate::VmError;
use crate::heap::HeapObject;
use crate::heap::ObjRef;
use crate::loader::LoaderId;
use crate::shared::Shared;
use crate::thread::ThreadState;
use crate::value::Value;

/// Register the three `toString` natives.
pub fn register_natives(shared: &Shared) {
    shared.register_native(
        "java/util/AbstractCollection",
        "toString",
        "()Ljava/lang/String;",
        collection_to_string,
    );
    shared.register_native(
        "java/util/AbstractMap",
        "toString",
        "()Ljava/lang/String;",
        map_to_string,
    );
    shared.register_native(
        "java/util/Map$Entry",
        "toString",
        "()Ljava/lang/String;",
        entry_to_string,
    );
}

fn new_string(shared: &Shared, text: String) -> Value {
    Value::Ref(shared.heap().allocate_string(text))
}

pub(crate) fn collection_text(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
) -> Result<String, VmError> {
    let values = {
        let heap = shared.heap();
        match heap.get(receiver) {
            Ok(HeapObject::List(list)) => list.elements.clone(),
            Ok(HeapObject::Set(set)) => set.elements.clone(),
            Ok(_) => {
                return Err(VmError::Native(
                    "AbstractCollection.toString receiver is not a collection".to_owned(),
                ));
            }
            Err(error) => return Err(VmError::Native(error.to_string())),
        }
    };
    let mut text = String::from("[");
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        let element = match value {
            Value::Ref(reference) if *reference == receiver => "(this Collection)".to_owned(),
            Value::Ref(reference) => crate::string::object_text(
                shared,
                thread,
                *reference,
                "AbstractCollection.toString",
            )?,
            _ => {
                return Err(VmError::Native(
                    "AbstractCollection.toString holds a non-reference element".to_owned(),
                ));
            }
        };
        text.push_str(&element);
    }
    text.push(']');
    Ok(text)
}

pub(crate) fn map_text(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
) -> Result<String, VmError> {
    let entries = {
        let heap = shared.heap();
        match heap.get(receiver) {
            Ok(HeapObject::Map(map)) => map.entries.clone(),
            Ok(_) => {
                return Err(VmError::Native(
                    "AbstractMap.toString receiver is not a map".to_owned(),
                ));
            }
            Err(error) => return Err(VmError::Native(error.to_string())),
        }
    };
    let mut text = String::from("{");
    for (index, (key, value)) in entries.iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        text.push_str(&map_part(shared, thread, *key, receiver, "key")?);
        text.push('=');
        text.push_str(&map_part(shared, thread, *value, receiver, "value")?);
    }
    text.push('}');
    Ok(text)
}

fn map_part(
    shared: &Shared,
    thread: &ThreadState,
    value: Value,
    receiver: ObjRef,
    part: &str,
) -> Result<String, VmError> {
    match value {
        Value::Ref(reference) if reference == receiver => Ok("(this Map)".to_owned()),
        Value::Ref(reference) => {
            crate::string::object_text(shared, thread, reference, "AbstractMap.toString")
        }
        _ => Err(VmError::Native(format!(
            "AbstractMap.toString {part} is not a reference"
        ))),
    }
}

pub(crate) fn entry_text(
    shared: &Shared,
    thread: &ThreadState,
    receiver: ObjRef,
) -> Result<String, VmError> {
    let (key, value) = {
        let heap = shared.heap();
        match heap.map_entry(receiver) {
            Ok(entry) => (entry.key, entry.value),
            Err(error) => return Err(VmError::Native(error.to_string())),
        }
    };
    let key = match key {
        Value::Ref(reference) => {
            crate::string::object_text(shared, thread, reference, "Map.Entry.toString")?
        }
        _ => {
            return Err(VmError::Native(
                "Map.Entry.toString key is not a reference".to_owned(),
            ));
        }
    };
    let value = match value {
        Value::Ref(reference) => {
            crate::string::object_text(shared, thread, reference, "Map.Entry.toString")?
        }
        _ => {
            return Err(VmError::Native(
                "Map.Entry.toString value is not a reference".to_owned(),
            ));
        }
    };
    Ok(format!("{key}={value}"))
}

fn collection_to_string(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(new_string(
        shared,
        collection_text(shared, thread, receiver)?,
    )))
}

fn map_to_string(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(new_string(
        shared,
        map_text(shared, thread, receiver)?,
    )))
}

fn entry_to_string(
    shared: &Shared,
    thread: &ThreadState,
    _loader: LoaderId,
    receiver: ObjRef,
    _args: &[Value],
) -> Result<Option<Value>, VmError> {
    Ok(Some(new_string(
        shared,
        entry_text(shared, thread, receiver)?,
    )))
}
