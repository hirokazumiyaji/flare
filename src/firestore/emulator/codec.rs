//! `Value` ⇔ SDK `Value` のコーデック。`__name__` の付与はしない
//! (`__name__` は runtime が両バックエンド共通で付ける)。

use std::collections::{BTreeMap, HashMap};
use std::error::Error;

use gcloud_sdk::google::firestore::v1::{value, ArrayValue, Document, MapValue, Value as SdkValue};
use prost_types::{NullValue, Timestamp as ProtoTimestamp};

use super::path::document_name;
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
pub fn encode_field_value_bounded(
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
                value::ValueType::ReferenceValue(query_reference_name(project_id, doc_ref)?)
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

/// Encodes a value used in a structured query filter.
///
/// Firestore's `ReferenceValue` is a fully qualified resource name, while a
/// `DocRef` in flare contains only a document-relative path. Query
/// construction supplies the project and uses the backend's default database
/// to turn that path into a reference. Unlike [`encode_field_value`], this
/// encoder walks arrays and maps recursively so references nested in either
/// container are encoded as references too.
pub(super) fn encode_query_value(project_id: &str, v: &Value) -> Result<SdkValue, Box<dyn Error>> {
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
            Value::DocRef(doc_ref) => {
                value::ValueType::ReferenceValue(query_reference_name(project_id, doc_ref)?)
            }
            Value::Array(items) => value::ValueType::ArrayValue(ArrayValue {
                values: items
                    .iter()
                    .map(|item| encode_query_value(project_id, item))
                    .collect::<Result<Vec<_>, _>>()?,
            }),
            Value::Map(map) => value::ValueType::MapValue(MapValue {
                fields: map
                    .iter()
                    .map(|(key, value)| {
                        encode_query_value(project_id, value).map(|encoded| (key.clone(), encoded))
                    })
                    .collect::<Result<HashMap<_, _>, _>>()?,
            }),
            _ => return Err(format!("unsupported value in emulator query: {v:?}").into()),
        }),
    })
}

fn query_reference_name(project_id: &str, doc_ref: &DocRef) -> Result<String, Box<dyn Error>> {
    let segments: Vec<&str> = doc_ref.path.split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) || !segments.len().is_multiple_of(2) {
        return Err(format!(
            "invalid document path in emulator query reference: {}",
            doc_ref.path
        )
        .into());
    }
    Ok(document_name(project_id, &doc_ref.path))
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
pub fn decode_field_value_bounded(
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
            Some(path) => Ok(Value::DocRef(DocRef {
                path: path.to_string(),
            })),
            None => Ok(Value::Opaque(format!("Reference({name})"))),
        },
        other => Err(format!("unsupported Firestore field value: {other:?}").into()),
    }
}

/// Return a reference's path only when the complete Firestore resource root
/// matches. Requiring the separator after the root prevents a name such as
/// `.../documents-archive/...` from being accepted as a local reference.
fn local_reference_path<'a>(name: &'a str, resource_root: &str) -> Option<&'a str> {
    let root = resource_root.strip_suffix('/').unwrap_or(resource_root);
    let suffix = name.strip_prefix(root)?;
    let path = suffix.strip_prefix('/')?;
    if path.is_empty() || path.starts_with('/') {
        None
    } else {
        Some(path)
    }
}

#[cfg(test)]
mod tests {
    use super::super::path::relative_document_name;
    use super::*;
    use crate::limits::DEFAULT_MAX_VALUE_DEPTH;

    const RESOURCE_ROOT: &str = "projects/p/databases/(default)/documents";

    /// Convenience wrappers at the shipped default depth so the codec's
    /// behaviour tests stay focused on shape rather than on the budget.
    fn decode_document(doc: &Document, resource_root: &str) -> Result<Value, Box<dyn Error>> {
        decode_document_bounded(doc, resource_root, DEFAULT_MAX_VALUE_DEPTH)
    }

    fn decode_field_value(v: &SdkValue, resource_root: &str) -> Result<Value, Box<dyn Error>> {
        decode_field_value_bounded(v, resource_root, 0, DEFAULT_MAX_VALUE_DEPTH)
    }

    fn encode_field_value(v: &Value) -> Result<SdkValue, Box<dyn Error>> {
        encode_field_value_bounded("p", v, 0, DEFAULT_MAX_VALUE_DEPTH)
    }

    /// Build a value nested `depth` levels: `0` at the root, then `depth - 1`
    /// further array wrappers.
    fn nested(depth: usize) -> Value {
        let mut v = Value::Int(0);
        for _ in 0..depth {
            v = Value::from(vec![v]);
        }
        v
    }

    #[test]
    fn encode_rejects_values_deeper_than_the_budget() {
        // The root is depth 0, so a 4-deep value is legal at max 4.
        assert!(encode_field_value_bounded("p", &nested(4), 0, 4).is_ok());
        let err = encode_field_value_bounded("p", &nested(5), 0, 4).unwrap_err();
        assert!(
            format!("{err}").contains("value nesting limit exceeded"),
            "{err}"
        );
    }

    #[test]
    fn decode_rejects_documents_deeper_than_the_budget() {
        // A 2000-deep stored document must be a controlled error, not a stack
        // overflow. Only the bounded entry point is allowed to see it.
        let mut sdk = SdkValue {
            value_type: Some(value::ValueType::IntegerValue(0)),
        };
        for _ in 0..2_000 {
            sdk = SdkValue {
                value_type: Some(value::ValueType::ArrayValue(ArrayValue {
                    values: vec![sdk],
                })),
            };
        }
        let err = decode_field_value_bounded(&sdk, RESOURCE_ROOT, 0, 64).unwrap_err();
        assert!(
            format!("{err}").contains("value nesting limit exceeded"),
            "{err}"
        );
    }

    fn sdk(value_type: value::ValueType) -> SdkValue {
        SdkValue {
            value_type: Some(value_type),
        }
    }

    fn reference(path: &str) -> SdkValue {
        sdk(value::ValueType::ReferenceValue(format!(
            "{RESOURCE_ROOT}/{path}"
        )))
    }

    #[test]
    fn decode_document_has_no_name_field() {
        // `__name__` の付与は runtime が行う。decode はフィールドのみ返す。
        let doc = Document {
            name: format!("{RESOURCE_ROOT}/users/x"),
            fields: HashMap::new(),
            create_time: None,
            update_time: None,
        };
        let Value::Map(m) = decode_document(&doc, RESOURCE_ROOT).unwrap() else {
            panic!();
        };
        assert!(!m.contains_key("__name__"));
        assert!(m.is_empty());
    }

    #[test]
    fn decode_document_returns_fields_without_name() {
        let doc = Document {
            name: format!("{RESOURCE_ROOT}/users/x"),
            fields: HashMap::from([(
                "a".to_string(),
                sdk(value::ValueType::StringValue("v".to_string())),
            )]),
            create_time: None,
            update_time: None,
        };
        let Value::Map(m) = decode_document(&doc, RESOURCE_ROOT).unwrap() else {
            panic!();
        };
        assert_eq!(m.get("a"), Some(&Value::from("v")));
        assert!(!m.contains_key("__name__"));
    }

    #[test]

    fn decode_document_ignores_nested_documents_in_path() {
        // パス中の "documents" は相対パス化(呼び出し側)で保持される。
        // decode 自体は名前に触らない。
        let doc = Document {
            name: format!("{RESOURCE_ROOT}/teams/t1/documents/x"),
            fields: HashMap::new(),
            create_time: None,
            update_time: None,
        };
        let Value::Map(m) = decode_document(&doc, RESOURCE_ROOT).unwrap() else {
            panic!();
        };
        assert!(m.is_empty());
        assert_eq!(
            relative_document_name(&doc.name).unwrap(),
            "teams/t1/documents/x"
        );
    }

    #[test]
    fn decode_exotic_field_values_as_first_class_or_opaque_values() {
        let sdk = |t| SdkValue {
            value_type: Some(t),
        };

        assert_eq!(
            decode_field_value(&sdk(value::ValueType::DoubleValue(1.5)), RESOURCE_ROOT,).unwrap(),
            Value::Opaque("Double(1.5)".to_string())
        );
        assert_eq!(
            decode_field_value(
                &sdk(value::ValueType::BytesValue(vec![0x00, 0xff])),
                RESOURCE_ROOT,
            )
            .unwrap(),
            Value::Bytes(vec![0x00, 0xff].into())
        );
        assert_eq!(
            decode_field_value(
                &sdk(value::ValueType::GeoPointValue(
                    gcloud_sdk::google::r#type::LatLng {
                        latitude: 35.7,
                        longitude: 139.7,
                    },
                )),
                RESOURCE_ROOT,
            )
            .unwrap(),
            Value::Opaque("GeoPoint(35.7, 139.7)".to_string())
        );
        assert_eq!(
            decode_field_value(&reference("users/1"), RESOURCE_ROOT).unwrap(),
            Value::DocRef(DocRef {
                path: "users/1".to_string()
            })
        );
        assert_eq!(
            decode_field_value(
                &sdk(value::ValueType::ReferenceValue(
                    "projects/other/databases/(default)/documents/users/1".to_string(),
                )),
                RESOURCE_ROOT,
            )
            .unwrap(),
            Value::Opaque(
                "Reference(projects/other/databases/(default)/documents/users/1)".to_string()
            )
        );
    }

    #[test]
    fn references_outside_the_current_resource_root_stay_opaque() {
        let cases = [
            "projects/other-project/databases/(default)/documents/users/1",
            "projects/p/databases/other-database/documents/users/1",
            "projects/p/databases/(default)/documents-archive/users/1",
        ];
        for name in cases {
            assert_eq!(
                decode_field_value(
                    &sdk(value::ValueType::ReferenceValue(name.to_string())),
                    RESOURCE_ROOT,
                )
                .unwrap(),
                Value::Opaque(format!("Reference({name})"))
            );
        }
    }

    #[test]
    fn nested_arrays_and_maps_propagate_the_resource_root() {
        let nested = sdk(value::ValueType::ArrayValue(ArrayValue {
            values: vec![sdk(value::ValueType::MapValue(MapValue {
                fields: HashMap::from([
                    ("local".to_string(), reference("users/1")),
                    (
                        "external_project".to_string(),
                        sdk(value::ValueType::ReferenceValue(
                            "projects/other-project/databases/(default)/documents/users/2"
                                .to_string(),
                        )),
                    ),
                    (
                        "nested".to_string(),
                        sdk(value::ValueType::ArrayValue(ArrayValue {
                            values: vec![sdk(value::ValueType::ReferenceValue(
                                "projects/p/databases/other-database/documents/users/3".to_string(),
                            ))],
                        })),
                    ),
                ]),
            }))],
        }));

        assert_eq!(
            decode_field_value(&nested, RESOURCE_ROOT).unwrap(),
            Value::from(vec![Value::from(BTreeMap::from([
                (
                    "local".to_string(),
                    Value::DocRef(DocRef {
                        path: "users/1".to_string()
                    })
                ),
                (
                    "external_project".to_string(),
                    Value::Opaque(
                        "Reference(projects/other-project/databases/(default)/documents/users/2)"
                            .to_string()
                    )
                ),
                (
                    "nested".to_string(),
                    Value::from(vec![Value::Opaque(
                        "Reference(projects/p/databases/other-database/documents/users/3)"
                            .to_string()
                    )])
                ),
            ]))])
        );
    }

    #[test]
    fn decode_document_with_exotic_fields_does_not_fail() {
        let doc = Document {
            name: format!("{RESOURCE_ROOT}/users/x"),
            fields: HashMap::from([
                (
                    "name".to_string(),
                    sdk(value::ValueType::StringValue("a".to_string())),
                ),
                ("score".to_string(), sdk(value::ValueType::DoubleValue(4.5))),
                ("ref".to_string(), reference("users/1")),
                (
                    "external".to_string(),
                    sdk(value::ValueType::ReferenceValue(
                        "projects/other-project/databases/(default)/documents/users/2".to_string(),
                    )),
                ),
            ]),
            create_time: None,
            update_time: None,
        };
        let Value::Map(m) = decode_document(&doc, RESOURCE_ROOT).unwrap() else {
            panic!();
        };
        assert_eq!(m.get("name"), Some(&Value::from("a")));
        assert_eq!(
            m.get("score"),
            Some(&Value::Opaque("Double(4.5)".to_string()))
        );
        assert_eq!(
            m.get("ref"),
            Some(&Value::DocRef(DocRef {
                path: "users/1".to_string()
            }))
        );
        assert_eq!(
            m.get("external"),
            Some(&Value::Opaque(
                "Reference(projects/other-project/databases/(default)/documents/users/2)"
                    .to_string()
            ))
        );
    }

    #[test]
    fn bytes_encode_and_decode_losslessly_when_nested() {
        let value = Value::from(vec![Value::from(BTreeMap::from([(
            "payload".to_string(),
            Value::Bytes(vec![0x00, 0x7f, 0x80, 0xff].into()),
        )]))]);
        let encoded = encode_field_value(&value).unwrap();
        assert_eq!(decode_field_value(&encoded, RESOURCE_ROOT).unwrap(), value);
    }

    #[test]
    fn shared_validation_rejects_nested_arrays_but_allows_map_boundaries() {
        use crate::firestore::{validate_firestore_fields, validate_firestore_value};

        let nested = Value::from(vec![Value::from(vec![Value::Int(1)])]);
        assert!(validate_firestore_value(&nested).is_err());

        let indirect = Value::from(vec![Value::from(BTreeMap::from([(
            "inner".to_string(),
            Value::from(vec![Value::Int(1)]),
        )]))]);
        assert!(validate_firestore_value(&indirect).is_ok());
        assert!(validate_firestore_fields(&BTreeMap::from([(
            "__name__".to_string(),
            Value::Int(1),
        )]))
        .is_err());
    }

    #[test]
    fn encode_opaque_value_is_rejected_on_write() {
        let err = encode_field_value(&Value::Opaque("Double(1.5)".to_string())).unwrap_err();
        assert!(
            format!("{err}").contains("unsupported value in emulator write"),
            "{err}"
        );
    }

    #[test]
    fn query_encoder_uses_fully_qualified_reference_name() {
        let encoded = encode_query_value(
            "my-project",
            &Value::DocRef(DocRef {
                path: "users/1".to_string(),
            }),
        )
        .unwrap();
        assert_eq!(
            encoded.value_type,
            Some(value::ValueType::ReferenceValue(
                "projects/my-project/databases/(default)/documents/users/1".to_string()
            ))
        );
    }

    #[test]
    fn query_encoder_recurses_through_arrays_and_maps() {
        let value = Value::from(BTreeMap::from([
            (
                "owner".to_string(),
                Value::DocRef(DocRef {
                    path: "users/owner".to_string(),
                }),
            ),
            (
                "nested".to_string(),
                Value::from(vec![
                    Value::Int(7),
                    Value::from(BTreeMap::from([(
                        "watchers".to_string(),
                        Value::from(vec![Value::DocRef(DocRef {
                            path: "users/watcher".to_string(),
                        })]),
                    )])),
                ]),
            ),
        ]));
        let encoded = encode_query_value("my-project", &value).unwrap();
        let Some(value::ValueType::MapValue(map)) = encoded.value_type else {
            panic!("expected map value");
        };
        assert_eq!(
            map.fields["owner"].value_type.as_ref(),
            Some(&value::ValueType::ReferenceValue(
                "projects/my-project/databases/(default)/documents/users/owner".to_string()
            ))
        );
        let Some(value::ValueType::ArrayValue(items)) = map.fields["nested"].value_type.as_ref()
        else {
            panic!("expected nested array");
        };
        let Some(value::ValueType::MapValue(nested_map)) = items.values[1].value_type.as_ref()
        else {
            panic!("expected nested map");
        };
        let Some(value::ValueType::ArrayValue(watchers)) =
            nested_map.fields["watchers"].value_type.as_ref()
        else {
            panic!("expected nested watcher array");
        };
        assert_eq!(
            watchers.values[0].value_type.as_ref(),
            Some(&value::ValueType::ReferenceValue(
                "projects/my-project/databases/(default)/documents/users/watcher".to_string()
            ))
        );
    }

    #[test]
    fn query_encoder_rejects_opaque_external_reference() {
        let err = encode_query_value(
            "my-project",
            &Value::Opaque(
                "Reference(projects/other-project/databases/(default)/documents/users/1)"
                    .to_string(),
            ),
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("unsupported value in emulator query"),
            "{err}"
        );
    }

    #[test]
    fn query_encoder_rejects_external_resource_name_in_doc_ref() {
        let err = encode_query_value(
            "my-project",
            &Value::DocRef(DocRef {
                path: "projects/other-project/databases/(default)/documents/users/1".to_string(),
            }),
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("invalid document path in emulator query reference"),
            "{err}"
        );
    }

    #[test]
    fn write_encoder_emits_fully_qualified_reference_for_doc_ref() {
        let encoded = encode_field_value(&Value::DocRef(DocRef {
            path: "users/1".to_string(),
        }))
        .unwrap();
        assert_eq!(
            encoded.value_type,
            Some(value::ValueType::ReferenceValue(
                "projects/p/databases/(default)/documents/users/1".to_string()
            ))
        );
    }
}
