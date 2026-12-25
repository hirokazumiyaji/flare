//! `WriteOp` → SDK `Write` の組み立て・transform・NotFound 整形。

use std::collections::BTreeMap;
use std::error::Error;
use std::time::Duration;

use firestore::FirestoreDb;
use gcloud_sdk::google::firestore::v1::{
    document_transform, precondition, value, write, ArrayValue, CommitRequest, Document,
    DocumentMask, Precondition, Value as SdkValue, Write,
};
use gcloud_sdk::tonic::{Code, Request, Status};
use tokio::runtime::Runtime;

use super::client;
use super::codec::encode_fields_bounded;
use super::path::document_name;
use crate::domain::paths::{quote_field_name, DocumentPath};
use crate::firestore::plan::{Change, WritePlan};
use crate::firestore::{insert_at_field_path, Transform, WriteValues};
use crate::value::{Timestamp, Value};

pub(super) fn commit_writes(
    db: &FirestoreDb,
    runtime: &Runtime,
    operation_timeout: Option<Duration>,
    writes: Vec<Write>,
    transaction: Vec<u8>,
) -> Result<(), Box<dyn Error>> {
    let database = db.get_database_path().clone();
    let not_found_context = exists_precondition_targets(&writes);
    let has_exists_precondition = not_found_context.is_some();
    let result = client::run_operation(runtime, operation_timeout, "commit", async move {
        db.client()
            .get()
            .commit(Request::new(CommitRequest {
                database,
                writes,
                transaction,
                request_options: None,
            }))
            .await
    });
    match result {
        Ok(_) => Ok(()),
        Err(error) if status_is_missing_document(error.as_ref(), has_exists_precondition) => {
            Err(not_found_error(not_found_context.as_deref()).into())
        }
        Err(error) => Err(error),
    }
}

fn status_is_missing_document(
    error: &(dyn Error + 'static),
    has_exists_precondition: bool,
) -> bool {
    error
        .downcast_ref::<Status>()
        .is_some_and(|status| missing_document_status(status, has_exists_precondition))
}

fn missing_document_status(status: &Status, has_exists_precondition: bool) -> bool {
    status.code() == Code::NotFound
        || (status.code() == Code::FailedPrecondition && has_exists_precondition)
}

fn not_found_error(context: Option<&str>) -> String {
    match context {
        Some(context) => format!("document not found: {context}"),
        None => "document not found".to_string(),
    }
}

/// Only writes that assert `exists == true` can trigger a NOT_FOUND; the
/// message lists just their targets so the in-memory and emulator contracts
/// stay identical regardless of other writes in the same batch.
fn exists_precondition_targets(writes: &[Write]) -> Option<String> {
    let mut targets: Vec<String> = writes
        .iter()
        .filter(|write| write_requires_existing_document(write))
        .filter_map(write_target)
        .collect();
    targets.sort();
    targets.dedup();
    match targets.as_slice() {
        [] => None,
        [single] => Some(single.clone()),
        _ => Some(targets.join(", ")),
    }
}

fn write_requires_existing_document(write: &Write) -> bool {
    matches!(
        write
            .current_document
            .as_ref()
            .and_then(|p| p.condition_type),
        Some(precondition::ConditionType::Exists(true))
    )
}

fn write_target(write: &Write) -> Option<String> {
    let name = match write.operation.as_ref()? {
        write::Operation::Update(doc) => &doc.name,
        write::Operation::Delete(name) => name,
        write::Operation::Transform(transform) => &transform.document,
    };
    Some(super::path::relative_document_name(name).unwrap_or_else(|_| name.clone()))
}

/// `update` / merge `set` の dotted field path の中間フィールドが Map でない
/// 場合、in-memory は `cannot update field path: ...` で拒否する。emulator の
/// Firestore は代わりにスカラーの親を Map へ置き換えてしまうため、書き込み前に
/// 対象 document を読んで同じ検証を行う (spec §6)。
///
/// `read` は検証に対象 document が必要になったときだけ呼ばれる。同じ
/// batch / transaction commit 内の後続 write は、先行 write の結果に対して
/// 検証する。
pub(super) fn validate_write_plans<F>(
    plans: &[WritePlan],
    mut read: F,
) -> Result<(), Box<dyn Error>>
where
    F: FnMut(&DocumentPath) -> Result<Option<BTreeMap<String, Value>>, Box<dyn Error>>,
{
    // dotted field path が 1 つもなければ中間 Map の判定は不要なので、
    // 余計な read RPC を発行しない。
    if !plans.iter().any(uses_field_paths) {
        return Ok(());
    }

    // document path → projected state (`None` は存在しない)。
    let mut projected: BTreeMap<&DocumentPath, Option<BTreeMap<String, Value>>> = BTreeMap::new();
    for plan in plans {
        let current = match projected.remove(&plan.path) {
            Some(state) => state,
            None if matches!(plan.change, Change::Merge { .. }) => read(&plan.path)?,
            None => None,
        };
        // The server sets the time. Here it only has to be a Timestamp.
        let next = plan.apply(current.as_ref(), &mut || Ok(Timestamp { seconds: 0 }))?;
        projected.insert(&plan.path, next);
    }
    Ok(())
}

/// 中間フィールドを持つ (dotted) field path を含むか。
fn uses_field_paths(plan: &WritePlan) -> bool {
    match &plan.change {
        Change::Merge { values, .. } => {
            let transformed = values.transforms.iter().map(|(path, _)| path);
            let mut paths = values
                .plain
                .keys()
                .chain(&values.deletes)
                .chain(transformed);
            paths.any(|path| path.contains('.'))
        }
        Change::Replace(_) | Change::Delete => false,
    }
}

pub(super) fn build_write(
    project_id: &str,
    plan: &WritePlan,
    max_value_depth: usize,
) -> Result<Write, Box<dyn Error>> {
    match &plan.change {
        Change::Delete => Ok(Write {
            update_mask: None,
            update_transforms: vec![],
            current_document: None,
            operation: Some(write::Operation::Delete(document_name(
                project_id, &plan.path,
            ))),
        }),
        Change::Replace(values) => {
            // 置換 set: キーはリテラルのフィールド名として保存する。
            // センチネル変換は、非単純名でも Firestore がリテラル名と
            // 解釈できる quoted field path にして送る。
            let transforms: Vec<_> = values
                .transforms
                .iter()
                .map(|(key, value)| (quote_field_name(key), value.clone()))
                .collect();
            let fields = encode_fields_bounded(project_id, &values.plain, 0, max_value_depth)?;
            Ok(Write {
                update_mask: None,
                update_transforms: encode_field_transforms(
                    project_id,
                    &transforms,
                    max_value_depth,
                )?,
                current_document: None,
                operation: Some(write::Operation::Update(Document {
                    name: document_name(project_id, &plan.path),
                    fields,
                    create_time: None,
                    update_time: None,
                })),
            })
        }
        Change::Merge { values, must_exist } => {
            build_masked_write(project_id, &plan.path, values, *must_exist, max_value_depth)
        }
    }
}

/// merge `set` と `update` の共通組み立て。違いは存在事前条件の有無だけ。
/// マスクには plain と delete のキーが入り、payload は plain をネスト化した
/// ものになる。
fn build_masked_write(
    project_id: &str,
    path: &str,
    values: &WriteValues,
    require_existing: bool,
    max_value_depth: usize,
) -> Result<Write, Box<dyn Error>> {
    let mut field_paths: Vec<String> = values.plain.keys().cloned().collect();
    field_paths.extend(values.deletes.iter().cloned());
    let fields = encode_fields_bounded(
        project_id,
        &nest_field_paths(values.plain.clone())?,
        0,
        max_value_depth,
    )?;
    Ok(Write {
        update_mask: Some(DocumentMask { field_paths }),
        update_transforms: encode_field_transforms(
            project_id,
            &values.transforms,
            max_value_depth,
        )?,
        current_document: require_existing.then_some(Precondition {
            condition_type: Some(precondition::ConditionType::Exists(true)),
        }),
        operation: Some(write::Operation::Update(Document {
            name: document_name(project_id, path),
            fields,
            create_time: None,
            update_time: None,
        })),
    })
}

/// フラットなフィールドパスマップをネストしたマップに組み替える。
/// update_mask のパス("profile.name" など)が payload から解決されるように
/// するための変換。
fn nest_field_paths(
    plain: BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, Box<dyn Error>> {
    let mut out = BTreeMap::new();
    for (key, value) in plain {
        let segments: Vec<&str> = key.split('.').collect();
        insert_at_field_path(&mut out, &segments, value)?;
    }
    Ok(out)
}

fn encode_field_transforms(
    project_id: &str,
    transforms: &[(String, Transform)],
    max_value_depth: usize,
) -> Result<Vec<document_transform::FieldTransform>, Box<dyn Error>> {
    let mut out = vec![];
    for (path, transform) in transforms {
        out.push(encode_field_transform(
            project_id,
            path,
            transform,
            max_value_depth,
        )?);
    }
    Ok(out)
}

fn encode_field_transform(
    project_id: &str,
    field_path: &str,
    transform: &Transform,
    max_value_depth: usize,
) -> Result<document_transform::FieldTransform, Box<dyn Error>> {
    let transform_type = match transform {
        Transform::ServerTimestamp => {
            // Keep this as a server transform: Firestore assigns one request
            // time to every ServerTimestamp in the enclosing CommitRequest.
            document_transform::field_transform::TransformType::SetToServerValue(
                document_transform::field_transform::ServerValue::RequestTime.into(),
            )
        }
        Transform::ArrayUnion(items) => {
            document_transform::field_transform::TransformType::AppendMissingElements(ArrayValue {
                values: super::codec::encode_array_items_bounded(
                    project_id,
                    items,
                    1,
                    max_value_depth,
                )?,
            })
        }
        Transform::ArrayRemove(items) => {
            document_transform::field_transform::TransformType::RemoveAllFromArray(ArrayValue {
                values: super::codec::encode_array_items_bounded(
                    project_id,
                    items,
                    1,
                    max_value_depth,
                )?,
            })
        }
        Transform::Increment(n) => {
            document_transform::field_transform::TransformType::Increment(SdkValue {
                value_type: Some(value::ValueType::IntegerValue(*n)),
            })
        }
    };
    Ok(document_transform::FieldTransform {
        field_path: field_path.to_string(),
        transform_type: Some(transform_type),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firestore::WriteOp;
    use crate::limits::DEFAULT_MAX_VALUE_DEPTH;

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
        let plan = WritePlan::new(write).unwrap();
        build_write("p", &plan, DEFAULT_MAX_VALUE_DEPTH).unwrap()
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
            let stored = encode_fields_bounded("p", &stored, 0, DEFAULT_MAX_VALUE_DEPTH).unwrap();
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
            assert_eq!(write_requires_existing_document(&write), must_exist);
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
        for _ in 0..20 {
            value = fields([("n", value)]).into();
        }
        let plan = WritePlan::new(set([("v", value)])).unwrap();
        let error = build_write("p", &plan, 4).unwrap_err().to_string();
        assert!(error.contains("value nesting limit exceeded"), "{error}");
    }

    #[test]
    fn a_missing_document_is_one_that_an_update_is_for() {
        let one = || [("x", Value::Int(1))];
        let only_sets = [encode(set(one())), encode(delete())];
        assert_eq!(exists_precondition_targets(&only_sets), None);
        let missing = |path| encode(update_at(path, one()));
        let writes = [encode(set(one())), missing("c/2"), missing("c/1")];
        let targets = exists_precondition_targets(&writes);
        assert_eq!(targets.as_deref(), Some("c/1, c/2"));
        let error = not_found_error(targets.as_deref());
        assert_eq!(error, "document not found: c/1, c/2");

        for (status, has_update, is_missing) in [
            (Status::not_found("no entity"), false, true),
            (Status::failed_precondition("no document"), true, true),
            (Status::failed_precondition("another one"), false, false),
            (Status::aborted("contention"), true, false),
        ] {
            let missing = missing_document_status(&status, has_update);
            assert_eq!(missing, is_missing, "{status:?}");
        }
    }

    fn document(
        fields: impl IntoIterator<Item = (&'static str, Value)>,
    ) -> BTreeMap<String, Value> {
        fields
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect()
    }

    /// `validate_write_plans` を固定の document で実行する。返した read
    /// 回数も検証に使う。
    fn validate(
        writes: &[WriteOp],
        current: Option<BTreeMap<String, Value>>,
    ) -> (Result<(), Box<dyn Error>>, std::cell::Cell<usize>) {
        let reads = std::cell::Cell::new(0);
        let plans: Result<Vec<_>, _> = writes.iter().cloned().map(WritePlan::new).collect();
        let result = plans.and_then(|plans| {
            validate_write_plans(&plans, |_path| {
                reads.set(reads.get() + 1);
                Ok(current.clone())
            })
        });
        (result, reads)
    }

    #[test]
    fn non_map_intermediate_is_rejected_for_update_merge_and_delete_field() {
        let current = Some(document([("a", Value::Int(1))]));
        let cases = [
            WriteOp::Update {
                path: "users/dot".parse().unwrap(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
            },
            WriteOp::Set {
                path: "users/dot".parse().unwrap(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
                merge: true,
            },
            WriteOp::Update {
                path: "users/dot".parse().unwrap(),
                data: BTreeMap::from([("a.b".to_string(), Value::DeleteField)]),
            },
            WriteOp::Set {
                path: "users/dot".parse().unwrap(),
                data: BTreeMap::from([("a.b".to_string(), Value::DeleteField)]),
                merge: true,
            },
        ];
        for op in cases {
            let (result, reads) = validate(std::slice::from_ref(&op), current.clone());
            assert_eq!(
                result.unwrap_err().to_string(),
                "cannot update field path: field \"a\" is not a map",
                "{op:?}"
            );
            assert_eq!(reads.get(), 1, "{op:?}");
        }
    }

    #[test]
    fn missing_intermediates_and_documents_follow_in_memory_semantics() {
        // 中間が無い update は Map を作る。
        let (result, reads) = validate(
            &[WriteOp::Update {
                path: "users/dot".parse().unwrap(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
            }],
            Some(document([("n", Value::Int(1))])),
        );
        assert!(result.is_ok());
        assert_eq!(reads.get(), 1);

        // update は存在しない document をエラーにする (in-memory と同じ文言)。
        let (result, _) = validate(
            &[WriteOp::Update {
                path: "users/missing".parse().unwrap(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
            }],
            None,
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "document not found: users/missing"
        );

        // merge set は存在しない document を空の Map として作る。
        let (result, reads) = validate(
            &[WriteOp::Set {
                path: "users/missing".parse().unwrap(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
                merge: true,
            }],
            None,
        );
        assert!(result.is_ok());
        assert_eq!(reads.get(), 1);

        // 中間が無い delete_field は no-op。
        let (result, _) = validate(
            &[WriteOp::Update {
                path: "users/dot".parse().unwrap(),
                data: BTreeMap::from([("missing.deep".to_string(), Value::DeleteField)]),
            }],
            Some(document([("a", Value::Int(1))])),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn field_path_free_writes_issue_no_read() {
        for op in [
            WriteOp::Update {
                path: "users/leaf".parse().unwrap(),
                data: BTreeMap::from([("a".to_string(), Value::Int(2))]),
            },
            WriteOp::Set {
                path: "users/leaf".parse().unwrap(),
                data: BTreeMap::from([("a".to_string(), Value::Int(2))]),
                merge: true,
            },
            WriteOp::Set {
                path: "users/leaf".parse().unwrap(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
                merge: false,
            },
            WriteOp::Delete {
                path: "users/leaf".parse().unwrap(),
            },
        ] {
            let (result, reads) = validate(std::slice::from_ref(&op), None);
            assert!(result.is_ok(), "{op:?}");
            assert_eq!(reads.get(), 0, "{op:?}");
        }
    }

    #[test]
    fn commit_projection_matches_in_memory_application_order() {
        // 先行 write が Map を作るため、後続の dotted update は成功する。
        let (result, reads) = validate(
            &[
                WriteOp::Set {
                    path: "users/p".parse().unwrap(),
                    data: BTreeMap::from([("a".to_string(), Value::from(BTreeMap::new()))]),
                    merge: false,
                },
                WriteOp::Update {
                    path: "users/p".parse().unwrap(),
                    data: BTreeMap::from([("a.b".to_string(), Value::Int(1))]),
                },
            ],
            None,
        );
        assert!(result.is_ok());
        // 置換 set の projection だけで足りるため read は発行されない。
        assert_eq!(reads.get(), 0);

        // 先行 write がスカラーを置くため、後続の dotted update は in-memory
        // と同じエラーになる。
        let (result, reads) = validate(
            &[
                WriteOp::Set {
                    path: "users/p".parse().unwrap(),
                    data: BTreeMap::from([("a".to_string(), Value::Int(1))]),
                    merge: false,
                },
                WriteOp::Update {
                    path: "users/p".parse().unwrap(),
                    data: BTreeMap::from([("a.b".to_string(), Value::Int(1))]),
                },
            ],
            None,
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "cannot update field path: field \"a\" is not a map"
        );
        assert_eq!(reads.get(), 0);

        // merge set が Map を作る場合も後続の dotted update は成功する。
        let (result, reads) = validate(
            &[
                WriteOp::Set {
                    path: "users/p".parse().unwrap(),
                    data: BTreeMap::from([("a".to_string(), Value::from(BTreeMap::new()))]),
                    merge: true,
                },
                WriteOp::Update {
                    path: "users/p".parse().unwrap(),
                    data: BTreeMap::from([("a.b".to_string(), Value::Int(1))]),
                },
            ],
            None,
        );
        assert!(result.is_ok());
        assert_eq!(reads.get(), 1);

        // 先行 delete の後の update は in-memory と同じ document not found。
        let (result, _) = validate(
            &[
                WriteOp::Delete {
                    path: "users/p".parse().unwrap(),
                },
                WriteOp::Update {
                    path: "users/p".parse().unwrap(),
                    data: BTreeMap::from([("a.b".to_string(), Value::Int(1))]),
                },
            ],
            Some(document([("a", Value::Int(1))])),
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "document not found: users/p"
        );

        // 先行 delete の後の merge set は空の document から作り直せる。
        let (result, _) = validate(
            &[
                WriteOp::Delete {
                    path: "users/p".parse().unwrap(),
                },
                WriteOp::Set {
                    path: "users/p".parse().unwrap(),
                    data: BTreeMap::from([("a.b".to_string(), Value::Int(1))]),
                    merge: true,
                },
            ],
            Some(document([("a", Value::Int(1))])),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn delete_ancestor_then_transform_is_allowed_like_in_memory() {
        // in-memory の `delete_ancestor_then_increment_on_descendant` と同じ順序。
        // delete がスカラーの a を取り除いてから transform が Map を作る。
        let (result, _) = validate(
            &[WriteOp::Update {
                path: "users/dot".parse().unwrap(),
                data: BTreeMap::from([
                    ("a".to_string(), Value::DeleteField),
                    ("a.b".to_string(), Value::Increment(1)),
                ]),
            }],
            Some(document([("a", Value::Int(1))])),
        );
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn plain_write_then_transform_on_descendant_is_rejected_like_in_memory() {
        let (result, _) = validate(
            &[WriteOp::Update {
                path: "users/dot".parse().unwrap(),
                data: BTreeMap::from([
                    ("a".to_string(), Value::Int(2)),
                    ("a.b".to_string(), Value::Increment(1)),
                ]),
            }],
            Some(document([("a", Value::from(BTreeMap::new()))])),
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "cannot update field path: field \"a\" is not a map"
        );
    }

    #[test]
    fn merge_set_nested_maps_validate_scalar_intermediates() {
        let nested_map = BTreeMap::from([(
            "a".to_string(),
            Value::from(BTreeMap::from([("b".to_string(), Value::Int(2))])),
        )]);
        let op = WriteOp::Set {
            path: "users/dot".parse().unwrap(),
            data: nested_map,
            merge: true,
        };
        let (result, reads) = validate(
            std::slice::from_ref(&op),
            Some(document([("a", Value::Int(1))])),
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "cannot update field path: field \"a\" is not a map"
        );
        assert_eq!(reads.get(), 1);

        // Existing parent is a Map, but its child is scalar.
        let nested_child = BTreeMap::from([(
            "a".to_string(),
            Value::from(BTreeMap::from([(
                "b".to_string(),
                Value::from(BTreeMap::from([("c".to_string(), Value::Int(2))])),
            )])),
        )]);
        let op = WriteOp::Set {
            path: "users/dot".parse().unwrap(),
            data: nested_child,
            merge: true,
        };
        let (result, _) = validate(
            std::slice::from_ref(&op),
            Some(document([(
                "a",
                Value::from(BTreeMap::from([("b".to_string(), Value::Int(5))])),
            )])),
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "cannot update field path: field \"b\" is not a map"
        );
    }

    #[test]
    fn nest_field_paths_handles_twenty_thousand_segments_iteratively() {
        // The shared `validate_field_path` rejects paths over 20 segments
        // before this helper runs, but the nesting loop itself must not
        // recurse into a native stack overflow (#315).
        let key = vec!["a"; 20_000].join(".");
        let plain = BTreeMap::from([(key, Value::Int(1))]);
        let nested = nest_field_paths(plain).unwrap();
        // Leaking the 20,000-deep map keeps a recursive `Drop` out of the
        // test; the path under test is the insertion loop.
        std::mem::forget(nested);
    }
}
