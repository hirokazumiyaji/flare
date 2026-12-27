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
) -> Result<Vec<(UpdateFieldPath, Value)>, Box<dyn Error>> {
    let size = check_document_size(&data);
    let mut fields = Vec::with_capacity(data.len());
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
        fields.push((path, value));
    }
    size?;
    fields.sort_unstable_by(|a, b| a.0.cmp(&b.0));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::DocRef;

    fn fields<const N: usize>(fields: [(&str, Value); N]) -> BTreeMap<String, Value> {
        fields.map(|(name, value)| (name.to_string(), value)).into()
    }

    fn map<const N: usize>(content: [(&str, Value); N]) -> Value {
        fields(content).into()
    }

    fn nested_map(levels: usize) -> Value {
        (0..levels).fold(Value::Int(1), |value, _| map([("a", value)]))
    }

    /// Checks a document that has these fields.
    fn check_all<const N: usize>(content: [(&str, Value); N]) -> Result<(), String> {
        let checked = check_fields(fields(content), UpdateFieldPath::from_name);
        checked.map(drop).map_err(|error| error.to_string())
    }

    fn check(value: Value) -> Result<(), String> {
        check_all([("v", value)])
    }

    #[test]
    fn a_field_holds_only_what_firestore_stores() {
        let one = || Value::Int(1);
        let list = |value| Value::from(vec![value]);
        let union = |value| Value::ArrayUnion(vec![value].into());
        let remove = |value| Value::ArrayRemove(vec![value].into());
        let text = |bytes| Value::from("x".repeat(bytes));
        let time = |seconds| Value::Timestamp(Timestamp { seconds });
        let reference = "users/1".parse().unwrap();
        let reference = Value::DocRef(DocRef { path: reference });
        let bytes = |length| Value::Bytes(vec![0; length].into());
        let max = MAX_VALUE_BYTES;

        for value in [
            Value::Nil,
            Value::Bool(true),
            reference.clone(),
            union(reference),
            union(bytes(2)),
            text(max),
            bytes(max),
            time(0),
            time(MIN_TIMESTAMP_SECONDS),
            time(MAX_TIMESTAMP_SECONDS),
            // A Map between two arrays: they are not nested.
            list(map([("a", list(one()))])),
            union(map([("a", list(one()))])),
            map([("a", list(map([("b", list(one()))])))]),
            map([("__id123__", one())]),
            nested_map(MAX_MAP_NESTING_LEVELS),
            // An array is not a level.
            list(nested_map(MAX_MAP_NESTING_LEVELS)),
        ] {
            assert_eq!(check(value), Ok(()));
        }

        let double = || Value::Opaque("Double(1.5)".to_string());
        let too_long = |field: &str| {
            format!("The value of property {field:?} is longer than {MAX_VALUE_BYTES} bytes.")
        };
        let no_time = |field: &str| format!("Timestamp seconds exceeds limit for field {field:?}.");
        let unsupported = || format!("unsupported value in write: {}", double().inspect());
        let nested_array = || "Nested arrays are not allowed".to_string();
        let nested_transform = || "field transforms cannot be nested".to_string();
        let too_deep = || "Property v contains an invalid nested entity.".to_string();
        let reserved = |name: &str| format!("field name {name} is reserved");
        let no_name = || "The property.name is the empty string.".to_string();
        for (value, error) in [
            (list(list(one())), nested_array()),
            (union(list(one())), nested_array()),
            (double(), unsupported()),
            (map([("a", double())]), unsupported()),
            (remove(double()), unsupported()),
            (list(Value::ServerTimestamp), nested_transform()),
            (list(union(one())), nested_transform()),
            (remove(Value::DeleteField), nested_transform()),
            (map([("a", Value::Increment(1))]), nested_transform()),
            (map([("", one())]), no_name()),
            (map([("__name__", one())]), reserved("__name__")),
            (list(map([("__a__", one())])), reserved("__a__")),
            (nested_map(MAX_MAP_NESTING_LEVELS + 1), too_deep()),
            (text(max + 1), too_long("v")),
            (bytes(max + 1), too_long("v")),
            // The length is in bytes, not in characters.
            (Value::from("界".repeat(max / 3 + 1)), too_long("v")),
            (union(text(max + 1)), too_long("v[]")),
            (list(map([("a", text(max + 1))])), too_long("v[].a")),
            // The path to the value has nothing of the one before it.
            (
                map([("a", list(one())), ("b", time(i64::MAX))]),
                no_time("v.b"),
            ),
            (time(MIN_TIMESTAMP_SECONDS - 1), no_time("v")),
            (time(MAX_TIMESTAMP_SECONDS + 1), no_time("v")),
            (time(i64::MIN), no_time("v")),
        ] {
            assert_eq!(check(value), Err(error));
        }
    }

    #[test]
    fn a_document_has_a_maximum_size() {
        let two = || vec![Value::Int(1), Value::Bool(true)].into();
        let reference = "users/1".parse().unwrap();
        for (value, size) in [
            (Value::Nil, 0),
            (Value::DeleteField, 0),
            (Value::Bool(true), 1),
            (Value::Int(1), 8),
            (Value::Increment(1), 8),
            (Value::ServerTimestamp, 8),
            (Value::Timestamp(Timestamp { seconds: 1 }), 8),
            (Value::from("é"), 2),
            (Value::Bytes(vec![0; 3].into()), 3),
            (Value::DocRef(DocRef { path: reference }), 7),
            (map([("ab", Value::Int(1))]), 10),
            (Value::Array(two()), 9),
            (Value::ArrayUnion(two()), 9),
            (Value::ArrayRemove(two()), 9),
        ] {
            // One text cannot have all bytes that are left.
            let rest = MAX_ENTITY_BYTES - "vab".len() - 600_000 - size;
            let with = |rest| {
                let texts = [600_000, rest].map(|bytes| Value::from("x".repeat(bytes)));
                let [a, b] = texts;
                check_all([("v", value.clone()), ("a", a), ("b", b)])
            };
            assert_eq!(with(rest), Ok(()), "{value:?}");
            let error = "maximum entity size is 1048576 bytes".to_string();
            assert_eq!(with(rest + 1), Err(error), "{value:?}");
        }
    }
}
