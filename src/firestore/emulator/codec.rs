//! Values and names of documents, as the server has them. The codec does not add
//! `__name__` to a document: the runtime does so for every backend.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;

use prost_types::{NullValue, Timestamp as ProtoTimestamp};

use super::proto::google::firestore::v1::value::ValueType;
use super::proto::google::firestore::v1::{ArrayValue, Document, MapValue, Value as SdkValue};
use crate::domain::paths::DocumentPath;
use crate::error::check_limit;
use crate::value::{DocRef, Timestamp, Value};

pub(super) struct Codec<'a> {
    /// The start of the name of every document in the database:
    /// `projects/p/databases/(default)/documents`.
    pub(super) root: &'a str,
    /// How deep a value may be nested, so that it cannot overflow the native
    /// stack. A field of a document has the depth 0.
    pub(super) max_depth: usize,
}

impl Codec<'_> {
    pub(super) fn document_name(&self, path: &str) -> String {
        format!("{}/{path}", self.root)
    }

    /// The path of a document, unless it is in another database.
    pub(super) fn document_path(&self, name: &str) -> Option<DocumentPath> {
        let path = name.strip_prefix(self.root)?.strip_prefix('/')?;
        path.parse().ok()
    }

    pub(super) fn encode_items(
        &self,
        items: &[Value],
        depth: usize,
    ) -> Result<ArrayValue, Box<dyn Error>> {
        let values = items.iter().map(|item| self.encode(item, depth));
        let values = values.collect::<Result<_, _>>()?;
        Ok(ArrayValue { values })
    }

    pub(super) fn encode_fields(
        &self,
        fields: &BTreeMap<String, Value>,
        depth: usize,
    ) -> Result<HashMap<String, SdkValue>, Box<dyn Error>> {
        let encoded = fields.iter().map(|(name, value)| {
            let value = self.encode(value, depth)?;
            Ok((name.clone(), value))
        });
        encoded.collect()
    }

    fn encode(&self, value: &Value, depth: usize) -> Result<SdkValue, Box<dyn Error>> {
        check_limit("value nesting", depth, Some(self.max_depth))?;
        let value_type = match value {
            Value::Nil => ValueType::NullValue(NullValue::NullValue.into()),
            Value::Bool(b) => ValueType::BooleanValue(*b),
            Value::Int(n) => ValueType::IntegerValue(*n),
            Value::Str(text) => ValueType::StringValue(text.to_string()),
            Value::Bytes(bytes) => ValueType::BytesValue(bytes.to_vec()),
            Value::Timestamp(Timestamp { seconds }) => ValueType::TimestampValue(ProtoTimestamp {
                seconds: *seconds,
                nanos: 0,
            }),
            Value::DocRef(DocRef { path }) => ValueType::ReferenceValue(self.document_name(path)),
            Value::Array(items) => ValueType::ArrayValue(self.encode_items(items, depth + 1)?),
            Value::Map(fields) => ValueType::MapValue(MapValue {
                fields: self.encode_fields(fields, depth + 1)?,
            }),
            _ => return Err(format!("unsupported value in emulator write: {value:?}").into()),
        };
        Ok(SdkValue {
            value_type: Some(value_type),
        })
    }

    pub(super) fn decode_document(
        &self,
        document: &Document,
    ) -> Result<BTreeMap<String, Value>, Box<dyn Error>> {
        self.decode_fields(&document.fields, 0)
    }

    fn decode_fields(
        &self,
        fields: &HashMap<String, SdkValue>,
        depth: usize,
    ) -> Result<BTreeMap<String, Value>, Box<dyn Error>> {
        let decoded = fields.iter().map(|(name, value)| {
            let value = self.decode(value, depth)?;
            Ok((name.clone(), value))
        });
        decoded.collect()
    }

    fn decode(&self, value: &SdkValue, depth: usize) -> Result<Value, Box<dyn Error>> {
        check_limit("value nesting", depth, Some(self.max_depth))?;
        let value_type = value.value_type.as_ref();
        Ok(match value_type.ok_or("missing Firestore value type")? {
            ValueType::NullValue(_) => Value::Nil,
            ValueType::BooleanValue(b) => Value::Bool(*b),
            ValueType::IntegerValue(n) => Value::Int(*n),
            ValueType::StringValue(text) => Value::from(text.as_str()),
            ValueType::BytesValue(bytes) => Value::Bytes(bytes.as_slice().into()),
            ValueType::TimestampValue(ProtoTimestamp { seconds, .. }) => {
                Value::Timestamp(Timestamp { seconds: *seconds })
            }
            ValueType::ReferenceValue(name) => match self.document_path(name) {
                Some(path) => Value::DocRef(DocRef { path }),
                None => Value::Opaque(format!("Reference({name})")),
            },
            ValueType::ArrayValue(array) => {
                let items = array.values.iter().map(|item| self.decode(item, depth + 1));
                Value::from(items.collect::<Result<Vec<_>, _>>()?)
            }
            ValueType::MapValue(map) => self.decode_fields(&map.fields, depth + 1)?.into(),
            // Scripts can show these two, but not write them again (spec §3).
            ValueType::DoubleValue(n) => Value::Opaque(format!("Double({n})")),
            ValueType::GeoPointValue(point) => {
                Value::Opaque(format!("GeoPoint({}, {})", point.latitude, point.longitude))
            }
            other => return Err(format!("unsupported Firestore field value: {other:?}").into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::collection::{btree_map, vec};
    use proptest::prelude::*;

    use super::super::proto::google::r#type::LatLng;
    use super::*;

    const ROOT: &str = "projects/p/databases/(default)/documents";

    fn codec(max_depth: usize) -> Codec<'static> {
        let root = ROOT;
        Codec { root, max_depth }
    }

    fn encode(value: &Value, max_depth: usize) -> Result<SdkValue, String> {
        let encoded = codec(max_depth).encode(value, 0);
        encoded.map_err(|error| error.to_string())
    }

    fn decode(stored: &SdkValue, max_depth: usize) -> Result<Value, String> {
        let decoded = codec(max_depth).decode(stored, 0);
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
        assert_eq!(codec(0).decode_document(&document).unwrap(), fields);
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
