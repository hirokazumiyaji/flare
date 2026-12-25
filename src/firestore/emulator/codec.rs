//! `Value` ⇔ SDK `Value` のコーデック。`__name__` の付与はしない
//! (`__name__` は runtime が両バックエンド共通で付ける)。

use std::collections::{BTreeMap, HashMap};
use std::error::Error;

use gcloud_sdk::google::firestore::v1::{value, ArrayValue, Document, MapValue, Value as SdkValue};
use prost_types::{NullValue, Timestamp as ProtoTimestamp};

use super::path::document_name;
use crate::domain::paths::DocumentPath;
use crate::error::BudgetError;
use crate::value::{DocRef, Timestamp, Value};

/// Codec recursion is bounded so a deeply nested value cannot overflow the
/// native stack. The root field is depth 0, matching `max_value_depth`.
fn too_deep(max_depth: usize) -> Box<dyn Error> {
    BudgetError::exceeded("value nesting", max_depth).into()
}

pub(super) fn encode_array_items_bounded(
    project_id: &str,
    items: &[Value],
    depth: usize,
    max_depth: usize,
) -> Result<Vec<SdkValue>, Box<dyn Error>> {
    items
        .iter()
        .map(|item| encode_field_value_bounded(project_id, item, depth, max_depth))
        .collect()
}

pub(super) fn encode_fields_bounded(
    project_id: &str,
    map: &BTreeMap<String, Value>,
    depth: usize,
    max_depth: usize,
) -> Result<HashMap<String, SdkValue>, Box<dyn Error>> {
    let mut out = HashMap::new();
    for (k, v) in map {
        out.insert(
            k.clone(),
            encode_field_value_bounded(project_id, v, depth, max_depth)?,
        );
    }
    Ok(out)
}

/// Encodes a value for a document write, refusing to recurse past `max_depth`.
///
/// `DocRef` values are encoded as fully qualified `ReferenceValue`s so both
/// backends can round-trip documents that store references. The shared
/// write validator already lists them as writable values (spec §6).
fn encode_field_value_bounded(
    project_id: &str,
    v: &Value,
    depth: usize,
    max_depth: usize,
) -> Result<SdkValue, Box<dyn Error>> {
    if depth > max_depth {
        return Err(too_deep(max_depth));
    }
    Ok(SdkValue {
        value_type: Some(match v {
            Value::Str(s) => value::ValueType::StringValue(s.to_string()),
            Value::Int(i) => value::ValueType::IntegerValue(*i),
            Value::Bool(b) => value::ValueType::BooleanValue(*b),
            Value::Nil => value::ValueType::NullValue(NullValue::NullValue.into()),
            Value::Timestamp(ts) => value::ValueType::TimestampValue(ProtoTimestamp {
                seconds: ts.seconds,
                nanos: 0,
            }),
            Value::Bytes(bytes) => value::ValueType::BytesValue(bytes.to_vec()),
            Value::DocRef(doc_ref) => {
                value::ValueType::ReferenceValue(document_name(project_id, &doc_ref.path))
            }
            Value::Array(items) => value::ValueType::ArrayValue(ArrayValue {
                values: encode_array_items_bounded(project_id, items, depth + 1, max_depth)?,
            }),
            Value::Map(m) => value::ValueType::MapValue(MapValue {
                fields: encode_fields_bounded(project_id, m, depth + 1, max_depth)?,
            }),
            _ => return Err(format!("unsupported value in emulator write: {v:?}").into()),
        }),
    })
}

/// Decode a document using the resource root of the Firestore client that
/// returned it. References outside that root stay `Opaque` instead of being
/// mistaken for paths in the current database.
pub(super) fn decode_document_bounded(
    doc: &Document,
    resource_root: &str,
    max_depth: usize,
) -> Result<Value, Box<dyn Error>> {
    let mut out = BTreeMap::new();
    for (k, fv) in &doc.fields {
        out.insert(
            k.clone(),
            decode_field_value_bounded(fv, resource_root, 0, max_depth)?,
        );
    }
    Ok(Value::from(out))
}

/// Decode one stored value, refusing to recurse past `max_depth`.
///
/// A stored document can be nested far deeper than the runtime's own budget
/// allows, so the decoder has to stop with an error instead of overflowing the
/// native stack before any later validation could run.
fn decode_field_value_bounded(
    v: &SdkValue,
    resource_root: &str,
    depth: usize,
    max_depth: usize,
) -> Result<Value, Box<dyn Error>> {
    if depth > max_depth {
        return Err(too_deep(max_depth));
    }
    match v
        .value_type
        .as_ref()
        .ok_or("missing Firestore value type")?
    {
        value::ValueType::StringValue(s) => Ok(Value::from(s.as_str())),
        value::ValueType::IntegerValue(n) => Ok(Value::Int(*n)),
        value::ValueType::BooleanValue(b) => Ok(Value::Bool(*b)),
        value::ValueType::NullValue(_) => Ok(Value::Nil),
        value::ValueType::TimestampValue(ts) => Ok(Value::Timestamp(Timestamp {
            seconds: ts.seconds,
        })),
        value::ValueType::BytesValue(bytes) => Ok(Value::Bytes(bytes.as_slice().into())),
        value::ValueType::ArrayValue(arr) => {
            let mut out = vec![];
            for x in &arr.values {
                out.push(decode_field_value_bounded(
                    x,
                    resource_root,
                    depth + 1,
                    max_depth,
                )?);
            }
            Ok(Value::from(out))
        }
        value::ValueType::MapValue(map) => {
            let mut out = BTreeMap::new();
            for (k, fv) in &map.fields {
                out.insert(
                    k.clone(),
                    decode_field_value_bounded(fv, resource_root, depth + 1, max_depth)?,
                );
            }
            Ok(Value::from(out))
        }
        // flare が持たない型は読めることだけを目標にする。double・
        // geo_point は表示専用の Opaque にし、bytes は第一級値として
        // 扱い、reference は現在の resource root と完全一致する場合だけ
        // 相対パスの DocRef にする。別 project/database の reference は
        // 元の resource name を保持する。書き戻しは unsupported のまま(§3)。
        value::ValueType::DoubleValue(f) => Ok(Value::Opaque(format!("Double({f})"))),
        value::ValueType::GeoPointValue(p) => Ok(Value::Opaque(format!(
            "GeoPoint({}, {})",
            p.latitude, p.longitude
        ))),
        value::ValueType::ReferenceValue(name) => match local_reference_path(name, resource_root) {
            Some(path) => Ok(Value::DocRef(DocRef { path })),
            None => Ok(Value::Opaque(format!("Reference({name})"))),
        },
        other => Err(format!("unsupported Firestore field value: {other:?}").into()),
    }
}

/// Return a reference's path only when the complete Firestore resource root
/// matches. Requiring the separator after the root prevents a name such as
/// `.../documents-archive/...` from being accepted as a local reference.
fn local_reference_path(name: &str, resource_root: &str) -> Option<DocumentPath> {
    let root = resource_root.strip_suffix('/').unwrap_or(resource_root);
    name.strip_prefix(root)?.strip_prefix('/')?.parse().ok()
}

#[cfg(test)]
mod tests {
    use gcloud_sdk::google::r#type::LatLng;
    use proptest::collection::{btree_map, vec};
    use proptest::prelude::*;
    use value::ValueType;

    use super::*;

    const ROOT: &str = "projects/p/databases/(default)/documents";

    fn encode(value: &Value, max_depth: usize) -> Result<SdkValue, String> {
        let encoded = encode_field_value_bounded("p", value, 0, max_depth);
        encoded.map_err(|error| error.to_string())
    }

    fn decode(stored: &SdkValue, max_depth: usize) -> Result<Value, String> {
        let decoded = decode_field_value_bounded(stored, ROOT, 0, max_depth);
        decoded.map_err(|error| error.to_string())
    }

    fn sdk(value_type: ValueType) -> SdkValue {
        SdkValue {
            value_type: Some(value_type),
        }
    }

    fn array(values: Vec<SdkValue>) -> ValueType {
        ValueType::ArrayValue(ArrayValue { values })
    }

    fn map(name: &str, value: SdkValue) -> ValueType {
        let fields = HashMap::from([(name.to_string(), value)]);
        ValueType::MapValue(MapValue { fields })
    }

    fn user() -> Value {
        let path = "users/1".parse().unwrap();
        Value::DocRef(DocRef { path })
    }

    #[test]
    fn a_value_has_a_counterpart_on_the_server() {
        let one = || sdk(ValueType::IntegerValue(1));
        for (value, stored) in [
            (
                Value::Nil,
                ValueType::NullValue(NullValue::NullValue.into()),
            ),
            (Value::Bool(true), ValueType::BooleanValue(true)),
            (Value::Int(-1), ValueType::IntegerValue(-1)),
            (Value::from("é"), ValueType::StringValue("é".to_string())),
            (
                Value::Bytes(vec![0, 0xff].into()),
                ValueType::BytesValue(vec![0, 0xff]),
            ),
            (
                Value::Timestamp(Timestamp { seconds: -5 }),
                ValueType::TimestampValue(ProtoTimestamp {
                    seconds: -5,
                    nanos: 0,
                }),
            ),
            (user(), ValueType::ReferenceValue(format!("{ROOT}/users/1"))),
            (Value::from(vec![Value::Int(1)]), array(vec![one()])),
            (
                BTreeMap::from([("a.b".to_string(), Value::Int(1))]).into(),
                map("a.b", one()),
            ),
        ] {
            let stored = sdk(stored);
            assert_eq!(encode(&value, 1).as_ref(), Ok(&stored));
            assert_eq!(decode(&stored, 1), Ok(value));
        }
    }

    #[test]
    fn a_value_that_scripts_do_not_have_is_opaque() {
        let reference = |name: &str| {
            let stored = ValueType::ReferenceValue(name.to_string());
            (stored, format!("Reference({name})"))
        };
        for (stored, shown) in [
            (ValueType::DoubleValue(1.5), "Double(1.5)".to_string()),
            (
                ValueType::GeoPointValue(LatLng {
                    latitude: 35.7,
                    longitude: 139.7,
                }),
                "GeoPoint(35.7, 139.7)".to_string(),
            ),
            // A path is only enough for the documents of this database.
            reference("projects/other/databases/(default)/documents/users/1"),
            reference("projects/p/databases/other/documents/users/1"),
            reference("projects/p/databases/(default)/documents-archive/1"),
        ] {
            let opaque = Value::Opaque(shown);
            let nested = sdk(array(vec![sdk(map("f", sdk(stored)))]));
            let fields = BTreeMap::from([("f".to_string(), opaque.clone())]);
            assert_eq!(decode(&nested, 2), Ok(vec![fields.into()].into()));
            let error = encode(&opaque, 2).unwrap_err();
            assert!(error.contains("unsupported value in emulator write"));
        }
    }

    #[test]
    fn a_value_is_nested_as_deep_as_the_budget_allows() {
        let nested = |depth| {
            (0..depth).fold(Value::Nil, |value, level| match level % 2 {
                0 => vec![value].into(),
                _ => BTreeMap::from([("f".to_string(), value)]).into(),
            })
        };
        let stored = |depth| {
            let nil = sdk(ValueType::NullValue(NullValue::NullValue.into()));
            (0..depth).fold(nil, |value, level| match level % 2 {
                0 => sdk(array(vec![value])),
                _ => sdk(map("f", value)),
            })
        };
        assert_eq!(encode(&nested(4), 4), Ok(stored(4)));
        assert_eq!(decode(&stored(4), 4), Ok(nested(4)));
        for error in [
            encode(&nested(5), 4).unwrap_err(),
            decode(&stored(5), 4).unwrap_err(),
            // No script made this one. The native stack must hold.
            decode(&stored(2_000), 4).unwrap_err(),
        ] {
            assert!(error.contains("value nesting limit exceeded"), "{error}");
        }
    }

    #[test]
    fn a_document_is_its_fields() {
        let one = sdk(ValueType::IntegerValue(1));
        let document = Document {
            name: format!("{ROOT}/users/1"),
            fields: HashMap::from([("a".to_string(), one)]),
            ..Document::default()
        };
        let fields = BTreeMap::from([("a".to_string(), Value::Int(1))]);
        let decoded = decode_document_bounded(&document, ROOT, 0).unwrap();
        assert_eq!(decoded, Value::from(fields));
    }

    fn arb_value() -> impl Strategy<Value = Value> {
        let scalar = prop_oneof![
            Just(Value::Nil),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::Int),
            any::<String>().prop_map(Value::from),
            vec(any::<u8>(), 0..8).prop_map(|bytes| Value::Bytes(bytes.into())),
            any::<i64>().prop_map(|seconds| Value::Timestamp(Timestamp { seconds })),
            Just(user()),
        ];
        scalar.prop_recursive(4, 64, 8, |inner| {
            prop_oneof![
                vec(inner.clone(), 0..8).prop_map(Value::from),
                btree_map(any::<String>(), inner, 0..8).prop_map(Value::from),
            ]
        })
    }

    proptest! {
        #[test]
        fn a_value_comes_back_as_it_was(value in arb_value()) {
            let stored = encode(&value, 4).unwrap();
            prop_assert_eq!(decode(&stored, 4), Ok(value));
        }
    }
}
