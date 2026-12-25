//! What Firestore stores in a document.

use std::collections::BTreeMap;
use std::error::Error;

use crate::domain::firestore_limits::{
    MAX_ENTITY_BYTES, MAX_MAP_NESTING_LEVELS, MAX_TIMESTAMP_SECONDS, MAX_VALUE_BYTES,
    MIN_TIMESTAMP_SECONDS,
};
use crate::domain::paths::{check_field_name, InvalidPath, UpdateFieldPath};
use crate::value::{Timestamp, Value};

/// Refuses data that Firestore does not write. `parse` says what the keys are.
pub(super) fn check_fields(
    data: BTreeMap<String, Value>,
    parse: fn(&str) -> Result<UpdateFieldPath, InvalidPath>,
) -> Result<BTreeMap<UpdateFieldPath, Value>, Box<dyn Error>> {
    let size = check_document_size(&data);
    let mut fields = BTreeMap::new();
    for (mut key, value) in data {
        let path = parse(&key)?;
        let (root, map_depth) = (&path.names()[0], path.names().len() - 1);
        match &value {
            Value::ServerTimestamp | Value::Increment(_) | Value::DeleteField => {}
            Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
                check_items(items, map_depth, root, &mut key)?;
            }
            value => check_value(value, false, map_depth, root, &mut key)?,
        }
        fields.insert(path, value);
    }
    size?;
    Ok(fields)
}

/// Refuses what Firestore does not store below a field of a document.
///
/// `map_depth` is how many Maps the value is in, `root` the field of the
/// document, and `path` leads to the value. The path is one text that grows and
/// shrinks, because most values are fine and need none.
fn check_value(
    value: &Value,
    in_array: bool,
    map_depth: usize,
    root: &str,
    path: &mut String,
) -> Result<(), Box<dyn Error>> {
    match value {
        // The emulator would refuse a value of any other type only while it
        // encodes it, and the in-memory backend would store it.
        Value::Nil | Value::Bool(_) | Value::Int(_) | Value::DocRef(_) => Ok(()),
        Value::Str(text) => check_length(text.len(), path),
        Value::Bytes(bytes) => check_length(bytes.len(), path),
        Value::Timestamp(time) => check_timestamp(time, path),
        Value::Array(_) if in_array => Err("Nested arrays are not allowed".into()),
        Value::Array(items) => check_items(items, map_depth, root, path),
        // Firestore names the field of the document here, not the path.
        Value::Map(_) if map_depth >= MAX_MAP_NESTING_LEVELS => {
            Err(format!("Property {root} contains an invalid nested entity.").into())
        }
        Value::Map(fields) => {
            for (name, value) in fields {
                check_field_name(name)?;
                let length = path.len();
                path.push('.');
                path.push_str(name);
                // An array in a Map may be in another array.
                check_value(value, false, map_depth + 1, root, path)?;
                path.truncate(length);
            }
            Ok(())
        }
        Value::ServerTimestamp
        | Value::Increment(_)
        | Value::ArrayUnion(_)
        | Value::ArrayRemove(_)
        | Value::DeleteField => Err("field transforms cannot be nested".into()),
        _ => Err(format!("unsupported value in write: {}", value.inspect()).into()),
    }
}

fn check_items(
    items: &[Value],
    map_depth: usize,
    root: &str,
    path: &mut String,
) -> Result<(), Box<dyn Error>> {
    let length = path.len();
    path.push_str("[]");
    for item in items {
        check_value(item, true, map_depth, root, path)?;
    }
    path.truncate(length);
    Ok(())
}

fn check_length(bytes: usize, path: &str) -> Result<(), Box<dyn Error>> {
    if bytes > MAX_VALUE_BYTES {
        let refused = format!("The value of property {path:?} is longer than");
        return Err(format!("{refused} {MAX_VALUE_BYTES} bytes.").into());
    }
    Ok(())
}

pub(crate) fn check_timestamp(time: &Timestamp, path: &str) -> Result<(), Box<dyn Error>> {
    if !(MIN_TIMESTAMP_SECONDS..=MAX_TIMESTAMP_SECONDS).contains(&time.seconds) {
        return Err(format!("Timestamp seconds exceeds limit for field {path:?}.").into());
    }
    Ok(())
}

pub(super) fn check_document_size(fields: &BTreeMap<String, Value>) -> Result<(), Box<dyn Error>> {
    if fields_size(fields) > MAX_ENTITY_BYTES {
        return Err(format!("maximum entity size is {MAX_ENTITY_BYTES} bytes").into());
    }
    Ok(())
}

/// The bytes of the names and of the values. The server adds a few to each, so
/// it can still refuse a document that is just within the limit (spec §6).
fn fields_size(fields: &BTreeMap<String, Value>) -> usize {
    let sizes = fields.iter().map(|(name, value)| name.len() + size(value));
    sizes.sum()
}

fn size(value: &Value) -> usize {
    match value {
        Value::Nil | Value::DeleteField => 0,
        Value::Bool(_) => 1,
        Value::Str(text) => text.len(),
        Value::Bytes(bytes) => bytes.len(),
        Value::DocRef(reference) => reference.path.len(),
        Value::Map(fields) => fields_size(fields),
        Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
            items.iter().map(size).sum()
        }
        // Numbers and times, and what the emulator has besides: most of it is
        // doubles.
        _ => 8,
    }
}
