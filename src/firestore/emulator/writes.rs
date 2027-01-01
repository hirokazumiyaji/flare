//! `WriteOp` → Firestore API `Write` の組み立て・transform・NotFound 整形。

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

use tonic::{Code, Status};

use super::codec::Codec;
use super::proto::google::firestore::v1::{
    document_transform, precondition, value, write, Document, DocumentMask, Precondition,
    Value as SdkValue, Write,
};
use crate::domain::paths::{DocumentPath, UpdateFieldPath};
use crate::domain::writes::{Change, Transform};
use crate::firestore::WriteOp;
use crate::value::{Timestamp, Value};

/// The server may omit the path that failed a precondition.
pub(super) fn commit_error(error: Box<dyn Error>, writes: &[WriteOp]) -> Box<dyn Error> {
    let (required, message) = match error.downcast_ref::<Status>().map(Status::code) {
        Some(Code::NotFound | Code::FailedPrecondition) => (true, "document not found"),
        Some(Code::AlreadyExists) => (false, "document already exists"),
        _ => return error,
    };
    let paths: BTreeSet<_> = writes
        .iter()
        .filter(|write| write.required_existence() == Some(required))
        .map(|write| write.path.as_str())
        .collect();
    if paths.is_empty() {
        return error;
    }
    let paths = Vec::from_iter(paths).join(", ");
    format!("{message}: {paths}").into()
}

/// `update` / merge `set` の dotted field path の中間フィールドが Map でない
/// 場合、in-memory は `cannot update field path: ...` で拒否する。emulator の
/// Firestore は代わりにスカラーの親を Map へ置き換えてしまうため、書き込み前に
/// 対象 document を読んで同じ検証を行う (spec §6)。
///
/// `read` は検証に対象 document が必要になったときだけ呼ばれる。同じ
/// batch / transaction commit 内の後続 write は、先行 write の結果に対して
/// 検証する。
pub(super) fn check_intermediate_fields<'a, F>(
    writes: &'a [WriteOp],
    mut read: F,
) -> Result<(), Box<dyn Error>>
where
    F: FnMut(&DocumentPath) -> Result<Option<BTreeMap<String, Value>>, Box<dyn Error>>,
{
    // The emulator can reject conflicting writes as invalid arguments before checking their order.
    let mut exists_after = BTreeMap::new();
    let documents: BTreeSet<_> = writes
        .iter()
        .filter(|write| {
            let previous =
                exists_after.insert(&write.path, !matches!(write.change, Change::Delete));
            uses_field_paths(write)
                || previous
                    .zip(write.required_existence())
                    .is_some_and(|(exists, required)| exists != required)
        })
        .map(|write| &write.path)
        .collect();
    if documents.is_empty() {
        return Ok(());
    }

    // document path → projected state (`None` は存在しない)。
    let mut projected: BTreeMap<&DocumentPath, Option<BTreeMap<String, Value>>> = BTreeMap::new();
    let mut project = |write: &'a WriteOp| -> Result<(), Box<dyn Error>> {
        let current = match projected.remove(&write.path) {
            Some(state) => state,
            None if matches!(write.change, Change::Merge { .. })
                || write.required_existence().is_some() =>
            {
                read(&write.path)?
            }
            None => None,
        };
        // The server sets the time. Here it only has to be a Timestamp.
        let next = write.apply(current.as_ref(), || Ok(Timestamp { seconds: 0 }))?;
        projected.insert(&write.path, next);
        Ok(())
    };
    for (index, write) in writes.iter().enumerate() {
        if !documents.contains(&write.path) {
            continue;
        }
        if let Err(error) = project(write) {
            // A precondition left to the server may fail before this write.
            writes[..index]
                .iter()
                .filter(|earlier| !documents.contains(&earlier.path))
                .try_for_each(project)?;
            return Err(error);
        }
    }
    Ok(())
}

/// 中間フィールドを持つ (dotted) field path を含むか。
fn uses_field_paths(write: &WriteOp) -> bool {
    match &write.change {
        Change::Merge { values, .. } => values.paths().any(|path| path.names().len() > 1),
        Change::Replace { .. } | Change::Delete => false,
    }
}

pub(super) fn build_write(codec: &Codec, write: &WriteOp) -> Result<Write, Box<dyn Error>> {
    let name = codec.document_name(&write.path);
    let (values, update_mask) = match &write.change {
        Change::Delete => {
            return Ok(Write {
                operation: Some(write::Operation::Delete(name)),
                ..Write::default()
            })
        }
        Change::Replace { values, .. } => (values, None),
        Change::Merge { values, .. } => {
            // The server deletes a field that only the mask has.
            let field_paths = values.written_paths().map(ToString::to_string).collect();
            (values, Some(DocumentMask { field_paths }))
        }
    };
    let current_document = write.required_existence().map(|exists| Precondition {
        condition_type: Some(precondition::ConditionType::Exists(exists)),
    });
    let mut fields = BTreeMap::new();
    for (path, value) in &values.plain {
        path.write(&mut fields, Some(value.clone()))?;
    }
    let document = Document {
        name,
        fields: codec.encode_fields(&fields, 0)?,
        create_time: None,
        update_time: None,
    };
    let transforms = values.transforms.iter();
    let transforms = transforms.map(|(path, sent)| encode_field_transform(codec, path, sent));
    Ok(Write {
        update_mask,
        update_transforms: transforms.collect::<Result<_, _>>()?,
        current_document,
        operation: Some(write::Operation::Update(document)),
    })
}

fn encode_field_transform(
    codec: &Codec,
    path: &UpdateFieldPath,
    transform: &Transform,
) -> Result<document_transform::FieldTransform, Box<dyn Error>> {
    use document_transform::field_transform::{ServerValue, TransformType};

    let transform_type = match transform {
        // The server takes the same time for the whole commit.
        Transform::ServerTimestamp => {
            TransformType::SetToServerValue(ServerValue::RequestTime.into())
        }
        Transform::Increment(n) => TransformType::Increment(SdkValue {
            value_type: Some(value::ValueType::IntegerValue(*n)),
        }),
        Transform::ArrayUnion(items) => {
            TransformType::AppendMissingElements(codec.encode_items(items, 1)?)
        }
        Transform::ArrayRemove(items) => {
            TransformType::RemoveAllFromArray(codec.encode_items(items, 1)?)
        }
    };
    Ok(document_transform::FieldTransform {
        field_path: path.to_string(),
        transform_type: Some(transform_type),
    })
}

#[cfg(test)]
mod tests {
    use super::super::proto::google::firestore::v1::ArrayValue;
    use super::*;

    const CODEC: Codec = Codec {
        root: "projects/p/databases/(default)/documents",
        max_depth: 4,
    };

    type Fields = BTreeMap<String, Value>;

    fn fields<const N: usize>(fields: [(&str, Value); N]) -> Fields {
        fields.map(|(name, value)| (name.to_string(), value)).into()
    }

    fn set<const N: usize>(data: [(&str, Value); N]) -> WriteOp {
        WriteOp::set("users/a".parse().unwrap(), fields(data)).unwrap()
    }

    fn merge<const N: usize>(data: [(&str, Value); N]) -> WriteOp {
        WriteOp::merge("users/a".parse().unwrap(), fields(data)).unwrap()
    }

    fn update<const N: usize>(data: [(&str, Value); N]) -> WriteOp {
        update_at("users/a", data)
    }

    fn update_at<const N: usize>(path: &str, data: [(&str, Value); N]) -> WriteOp {
        WriteOp::update(path.parse().unwrap(), fields(data)).unwrap()
    }

    fn delete() -> WriteOp {
        WriteOp::delete("users/a".parse().unwrap())
    }

    fn encode(write: WriteOp) -> Write {
        build_write(&CODEC, &write).unwrap()
    }

    #[test]
    fn a_write_sends_fields_a_mask_and_transforms() {
        let one = || Value::Int(1);
        let empty = || Value::from(Fields::new());
        let nested = || Value::from(fields([("b", one()), ("c", empty())]));
        let paths = |write: &Write| -> Vec<String> {
            let transforms = write.update_transforms.iter();
            transforms.map(|field| field.field_path.clone()).collect()
        };
        for (write, stored, mask, transforms, must_exist) in [
            // A replacement has names, but Firestore reads the names of its
            // transforms as paths.
            (
                set([("a.b", one()), ("c.d", Value::Increment(1))]),
                fields([("a.b", one())]),
                None,
                vec!["`c.d`"],
                false,
            ),
            (
                merge([("a", nested()), ("d.e", one())]),
                fields([("a", nested()), ("d", fields([("e", one())]).into())]),
                Some(vec!["a.b", "a.c", "d.e"]),
                vec![],
                false,
            ),
            (
                update([("a", nested()), ("d.e", one())]),
                fields([("a", nested()), ("d", fields([("e", one())]).into())]),
                Some(vec!["a", "d.e"]),
                vec![],
                true,
            ),
            // The server deletes what only the mask has.
            (
                update([
                    ("z.child", one()),
                    ("c", Value::Increment(42)),
                    ("b", Value::DeleteField),
                    ("a.n", one()),
                    ("a0", one()),
                    ("m", Value::ServerTimestamp),
                    ("x", Value::DeleteField),
                ]),
                fields([
                    ("a", fields([("n", one())]).into()),
                    ("a0", one()),
                    ("z", fields([("child", one())]).into()),
                ]),
                Some(vec!["a.n", "a0", "z.child", "b", "x"]),
                vec!["c", "m"],
                true,
            ),
            (
                merge([("a", Value::DeleteField), ("b.c", Value::Increment(1))]),
                Fields::new(),
                Some(vec!["a"]),
                vec!["b.c"],
                false,
            ),
            (
                update([("a", Value::DeleteField), ("b.c", Value::Increment(1))]),
                Fields::new(),
                Some(vec!["a"]),
                vec!["b.c"],
                true,
            ),
        ] {
            let write = encode(write);
            let stored = CODEC.encode_fields(&stored, 0).unwrap();
            let Some(write::Operation::Update(document)) = &write.operation else {
                panic!("{write:?}");
            };
            let name = "projects/p/databases/(default)/documents/users/a";
            assert_eq!((document.name.as_str(), &document.fields), (name, &stored));
            let mask = mask.map(|paths| paths.into_iter().map(String::from).collect());
            assert_eq!(
                write.update_mask.as_ref().map(|m| m.field_paths.clone()),
                mask
            );
            assert_eq!(paths(&write), transforms);
            let exists = Precondition {
                condition_type: Some(precondition::ConditionType::Exists(true)),
            };
            assert_eq!(write.current_document, must_exist.then_some(exists));
        }
        let name = "projects/p/databases/(default)/documents/users/a".to_string();
        let deleted = Some(write::Operation::Delete(name));
        assert_eq!(encode(delete()).operation, deleted);
    }

    #[test]
    fn a_name_that_is_no_path_is_quoted_in_a_transform() {
        for (name, quoted) in [
            ("simple_2", "simple_2"),
            ("1start_digit", "`1start_digit`"),
            ("a-b", "`a-b`"),
            ("a.b", "`a.b`"),
            ("a`b", r"`a\`b`"),
            (r"a\b", r"`a\\b`"),
        ] {
            let write = encode(set([(name, Value::Increment(1))]));
            assert_eq!(write.update_transforms[0].field_path, quoted);
        }
    }

    #[test]
    fn a_sentinel_is_a_transform_of_the_server() {
        use document_transform::field_transform::{ServerValue, TransformType};

        let one = || SdkValue {
            value_type: Some(value::ValueType::IntegerValue(1)),
        };
        let items = || vec![Value::Int(1)].into();
        let sent = || ArrayValue {
            values: vec![one()],
        };
        for (sentinel, expected) in [
            (
                Value::ServerTimestamp,
                TransformType::SetToServerValue(ServerValue::RequestTime.into()),
            ),
            (Value::Increment(1), TransformType::Increment(one())),
            (
                Value::ArrayUnion(items()),
                TransformType::AppendMissingElements(sent()),
            ),
            (
                Value::ArrayRemove(items()),
                TransformType::RemoveAllFromArray(sent()),
            ),
        ] {
            let write = encode(update([("f", sentinel)]));
            let sent = write.update_transforms[0].transform_type.as_ref();
            assert_eq!(sent, Some(&expected));
        }
    }

    #[test]
    fn a_value_that_is_too_deep_is_not_encoded() {
        let mut value = Value::Int(1);
        for _ in 0..5 {
            value = fields([("n", value)]).into();
        }
        let write = set([("v", value)]);
        let error = build_write(&CODEC, &write).unwrap_err().to_string();
        assert!(error.contains("value nesting limit exceeded"), "{error}");
    }

    #[test]
    fn create_is_an_atomic_replacement_with_an_absence_precondition() {
        let path = "users/a".parse().unwrap();
        let data = fields([("a.b", Value::Increment(3)), ("name", Value::from("Ada"))]);
        let mut replacement = encode(WriteOp::set(path, data.clone()).unwrap());
        let created = WriteOp::create("users/a".parse().unwrap(), data).unwrap();
        replacement.current_document = Some(Precondition {
            condition_type: Some(precondition::ConditionType::Exists(false)),
        });
        assert_eq!(encode(created.clone()), replacement);
        assert_eq!(check(vec![created.clone()], None), (Ok(()), 0));
        let error = commit_error(Status::already_exists("of the server").into(), &[created]);
        assert_eq!(error.to_string(), "document already exists: users/a");
    }

    #[test]
    fn a_missing_document_is_one_that_an_update_is_for() {
        let one = || [("x", Value::Int(1))];
        let update = |path| update_at(path, one());
        let others = || vec![set(one()), merge(one()), delete()];
        let both = || [others(), vec![update("c/2"), update("c/1"), update("c/2")]].concat();
        for (writes, code, is_missing) in [
            (both(), Code::NotFound, true),
            (both(), Code::FailedPrecondition, true),
            (both(), Code::Aborted, false),
            (others(), Code::NotFound, false),
            (others(), Code::FailedPrecondition, false),
        ] {
            let refused = Status::new(code, "of the server");
            let expected = match is_missing {
                true => "document not found: c/1, c/2".to_string(),
                false => refused.to_string(),
            };
            let error = commit_error(refused.into(), &writes);
            assert_eq!(error.to_string(), expected);
        }
    }

    /// Checks a commit of `writes` to a document with the fields `current`, and
    /// counts how often it is read.
    fn check(writes: Vec<WriteOp>, current: Option<Fields>) -> (Result<(), String>, usize) {
        let mut reads = 0;
        let result = check_intermediate_fields(&writes, |_| {
            reads += 1;
            Ok(current.clone())
        });
        (result.map_err(|error| error.to_string()), reads)
    }

    #[test]
    fn only_documents_with_nested_updates_need_a_read() {
        let writes = [
            update_at("users/b", [("name", Value::from("Bob"))]),
            update([("active", Value::Bool(true))]),
            update([("profile.name", Value::from("Alice"))]),
            update([("profile.age", Value::Int(30))]),
            WriteOp::merge(
                "users/c".parse().unwrap(),
                fields([("age", Value::Int(20))]),
            )
            .unwrap(),
        ];
        let mut reads = Vec::new();
        check_intermediate_fields(&writes, |path| {
            reads.push(path.to_string());
            Ok(Some(Fields::new()))
        })
        .unwrap();
        assert_eq!(reads, ["users/a"]);
    }

    #[test]
    fn mixed_writes_report_the_first_error_in_commit_order() {
        let missing = || update_at("users/b", []);
        let nested = || {
            merge([
                ("y", Value::Array(vec![].into())),
                ("y.x", Value::ArrayUnion(vec![].into())),
            ])
        };
        let not_found = || Err("document not found: users/b".to_string());
        let no_map = || Err("cannot update field path: field \"y\" is not a map".to_string());
        let path = || "users/b".parse().unwrap();
        let create = || WriteOp::create(path(), Fields::new()).unwrap();
        let exists = || Err("document already exists: users/b".to_string());
        for (writes, expected) in [
            (vec![create(), create(), nested()], (exists(), 1)),
            (
                vec![
                    WriteOp::set(path(), Fields::new()).unwrap(),
                    create(),
                    nested(),
                ],
                (exists(), 0),
            ),
            (vec![nested(), create(), create()], (no_map(), 1)),
            (vec![missing(), nested()], (not_found(), 2)),
            (vec![nested(), missing()], (no_map(), 1)),
            (
                vec![
                    WriteOp::set(path(), Fields::new()).unwrap(),
                    missing(),
                    nested(),
                ],
                (no_map(), 1),
            ),
            (
                vec![WriteOp::delete(path()), missing(), nested()],
                (not_found(), 0),
            ),
            (vec![WriteOp::delete(path()), missing()], (not_found(), 0)),
            (
                vec![WriteOp::delete(path()), create(), missing()],
                (Ok(()), 0),
            ),
        ] {
            assert_eq!(check(writes, None), expected);
        }
    }

    #[test]
    fn a_path_through_a_field_that_is_no_map_is_refused() {
        let one = || Value::Int(1);
        let map = |name, value| Value::from(fields([(name, value)]));
        let empty = || Value::from(Fields::new());
        let scalar = || Some(fields([("a", one())]));
        let no_map = |name| format!("cannot update field path: field {name:?} is not a map");
        let missing = || "document not found: users/a".to_string();
        for (writes, current, expected) in [
            (
                vec![update([("a.b", one())])],
                scalar(),
                (Err(no_map("a")), 1),
            ),
            (
                vec![merge([("a.b", one())])],
                scalar(),
                (Err(no_map("a")), 1),
            ),
            (
                vec![update([("a.b", Value::DeleteField)])],
                scalar(),
                (Err(no_map("a")), 1),
            ),
            (
                vec![merge([("a", map("b", one()))])],
                scalar(),
                (Err(no_map("a")), 1),
            ),
            (
                vec![merge([("a", map("b", map("c", one())))])],
                Some(fields([("a", map("b", one()))])),
                (Err(no_map("b")), 1),
            ),
            // What is missing is made, or needs no deletion.
            (vec![update([("b.c", one())])], scalar(), (Ok(()), 1)),
            (
                vec![update([("b.c", Value::DeleteField)])],
                scalar(),
                (Ok(()), 1),
            ),
            (vec![merge([("a.b", one())])], None, (Ok(()), 1)),
            (vec![update([("a.b", one())])], None, (Err(missing()), 1)),
            // Without a path of several names there is nothing to look for.
            (vec![update([("a", one())])], None, (Ok(()), 0)),
            (vec![merge([("a", one())])], None, (Ok(()), 0)),
            (vec![set([("a.b", one())])], None, (Ok(()), 0)),
            (vec![delete()], None, (Ok(()), 0)),
            // A write sees what those before it leave.
            (
                vec![set([("a", empty())]), update([("a.b", one())])],
                None,
                (Ok(()), 0),
            ),
            (
                vec![set([("a", one())]), update([("a.b", one())])],
                None,
                (Err(no_map("a")), 0),
            ),
            (
                vec![merge([("a", empty())]), update([("a.b", one())])],
                None,
                (Ok(()), 1),
            ),
            (
                vec![delete(), update([("a.b", one())])],
                scalar(),
                (Err(missing()), 0),
            ),
            (
                vec![delete(), merge([("a.b", one())])],
                scalar(),
                (Ok(()), 0),
            ),
            // Deletions come first, and transforms last.
            (
                vec![update([
                    ("a", Value::DeleteField),
                    ("a.b", Value::Increment(1)),
                ])],
                scalar(),
                (Ok(()), 1),
            ),
            (
                vec![update([("a", one()), ("a.b", Value::Increment(1))])],
                Some(fields([("a", empty())])),
                (Err(no_map("a")), 1),
            ),
        ] {
            let shown = format!("{writes:?}");
            assert_eq!(check(writes, current), expected, "{shown}");
        }
    }
}
