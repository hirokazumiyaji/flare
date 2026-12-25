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

    fn write_ops_to_sdk_writes(
        project_id: &str,
        ops: &[WriteOp],
        max_value_depth: usize,
    ) -> Result<Vec<Write>, Box<dyn Error>> {
        ops.iter()
            .map(|op| build_write(project_id, &WritePlan::new(op.clone())?, max_value_depth))
            .collect()
    }

    /// The shipped default depth, so the write-shape tests below keep focusing
    /// on their own behaviour rather than on the budget.
    fn writes(project_id: &str, ops: &[WriteOp]) -> Result<Vec<Write>, Box<dyn Error>> {
        write_ops_to_sdk_writes(project_id, ops, crate::limits::DEFAULT_MAX_VALUE_DEPTH)
    }

    #[test]
    fn write_encoding_honours_the_configured_depth() {
        // A deeply nested value must be refused by the encoder rather than
        // recursing without bound.
        let mut data = Value::Int(1);
        for _ in 0..20 {
            data = Value::from(BTreeMap::from([("n".to_string(), data)]));
        }
        let op = WriteOp::Set {
            path: "users/deep".parse().unwrap(),
            data: BTreeMap::from([("v".to_string(), data)]),
            merge: false,
        };
        let err = write_ops_to_sdk_writes("p", &[op], 4).unwrap_err();
        assert!(
            format!("{err}").contains("value nesting limit exceeded"),
            "{err}"
        );
    }

    #[test]
    fn build_write_update_treats_delete_field_as_mask_only() {
        let writes = writes(
            "p",
            &[WriteOp::Update {
                path: "users/d1".parse().unwrap(),
                data: BTreeMap::from([
                    ("gone".to_string(), Value::DeleteField),
                    ("kept".to_string(), Value::Int(1)),
                ]),
            }],
        )
        .unwrap();
        let mut mask = writes[0]
            .update_mask
            .clone()
            .expect("update mask")
            .field_paths;
        mask.sort();
        assert_eq!(mask, vec!["gone".to_string(), "kept".to_string()]);
        let write::Operation::Update(doc) = writes[0].operation.as_ref().expect("update op") else {
            panic!("expected update operation");
        };
        assert!(!doc.fields.contains_key("gone"));
        assert!(doc.fields.contains_key("kept"));
    }

    #[test]
    fn build_write_merge_set_masks_deleted_fields() {
        let writes = writes(
            "p",
            &[WriteOp::Set {
                path: "users/d2".parse().unwrap(),
                data: BTreeMap::from([("gone".to_string(), Value::DeleteField)]),
                merge: true,
            }],
        )
        .unwrap();
        assert_eq!(
            writes[0].update_mask.clone().expect("mask").field_paths,
            vec!["gone".to_string()]
        );
        let write::Operation::Update(doc) = writes[0].operation.as_ref().expect("update op") else {
            panic!("expected update operation");
        };
        assert!(doc.fields.is_empty());
    }

    #[test]
    fn masked_writes_reject_overlapping_paths_before_rpc() {
        for op in [
            WriteOp::Update {
                path: "users/overlap".parse().unwrap(),
                data: BTreeMap::from([
                    ("a".to_string(), Value::DeleteField),
                    ("a.b".to_string(), Value::Int(1)),
                ]),
            },
            WriteOp::Set {
                path: "users/overlap".parse().unwrap(),
                merge: true,
                data: BTreeMap::from([
                    ("a".to_string(), Value::Int(1)),
                    ("a.b".to_string(), Value::Int(2)),
                ]),
            },
        ] {
            let err = write_ops_to_sdk_writes("p", &[op], crate::limits::DEFAULT_MAX_VALUE_DEPTH)
                .unwrap_err();
            assert_eq!(err.to_string(), "overlapping field paths: a and a.b");
        }
    }

    #[test]
    fn build_write_replacement_set_rejects_delete_field() {
        let err = writes(
            "p",
            &[WriteOp::Set {
                path: "users/d3".parse().unwrap(),
                data: BTreeMap::from([("gone".to_string(), Value::DeleteField)]),
                merge: false,
            }],
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("delete_field() cannot be used with set() without merge"),
            "{err}"
        );
    }

    #[test]
    fn replacement_set_quotes_non_simple_transform_field_names() {
        let writes = write_ops_to_sdk_writes(
            "p",
            &[WriteOp::Set {
                path: "users/quoted".parse().unwrap(),
                merge: false,
                data: BTreeMap::from([
                    ("1start_digit".to_string(), Value::Increment(1)),
                    ("a-b".to_string(), Value::Increment(1)),
                    ("a.b".to_string(), Value::Increment(1)),
                    ("a`b".to_string(), Value::Increment(1)),
                    (r"a\b".to_string(), Value::Increment(1)),
                    ("simple_2".to_string(), Value::Increment(1)),
                ]),
            }],
            crate::limits::DEFAULT_MAX_VALUE_DEPTH,
        )
        .unwrap();
        let paths: Vec<&str> = writes[0]
            .update_transforms
            .iter()
            .map(|transform| transform.field_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                r#"`1start_digit`"#,
                r#"`a-b`"#,
                r#"`a.b`"#,
                r#"`a\\b`"#,
                r#"`a\`b`"#,
                "simple_2",
            ]
        );
    }

    #[test]
    fn build_write_encodes_increment_as_field_transform() {
        let writes = writes(
            "p",
            &[WriteOp::Update {
                path: "users/i1".parse().unwrap(),
                data: BTreeMap::from([("count".to_string(), Value::Increment(5))]),
            }],
        )
        .unwrap();
        assert_eq!(writes[0].update_transforms.len(), 1);
        assert_eq!(writes[0].update_transforms[0].field_path, "count");
        match writes[0].update_transforms[0]
            .transform_type
            .as_ref()
            .expect("transform type")
        {
            document_transform::field_transform::TransformType::Increment(v) => {
                assert_eq!(v.value_type, Some(value::ValueType::IntegerValue(5)));
            }
            other => panic!("expected increment transform, got {other:?}"),
        }
    }

    #[test]
    fn build_write_update_includes_exists_precondition() {
        let writes = writes(
            "p",
            &[WriteOp::Update {
                path: "c/d".parse().unwrap(),
                data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
            }],
        )
        .unwrap();
        assert_eq!(
            writes[0]
                .current_document
                .as_ref()
                .and_then(|p| p.condition_type),
            Some(precondition::ConditionType::Exists(true))
        );
    }

    #[test]
    fn not_found_error_lists_only_exists_precondition_targets() {
        let writes = writes(
            "p",
            &[
                WriteOp::Set {
                    path: "users/present".parse().unwrap(),
                    data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
                    merge: false,
                },
                WriteOp::Update {
                    path: "users/missing".parse().unwrap(),
                    data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
                },
            ],
        )
        .unwrap();
        let context = exists_precondition_targets(&writes);
        assert_eq!(context.as_deref(), Some("users/missing"));
        assert_eq!(
            not_found_error(context.as_deref()),
            "document not found: users/missing"
        );
    }

    #[test]
    fn failed_precondition_is_missing_document_only_for_exists_precondition() {
        let writes = writes(
            "p",
            &[WriteOp::Update {
                path: "users/missing".parse().unwrap(),
                data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
            }],
        )
        .unwrap();
        assert!(write_requires_existing_document(&writes[0]));
        assert!(missing_document_status(
            &Status::failed_precondition("No document to update"),
            true
        ));
        assert!(!missing_document_status(
            &Status::failed_precondition("other precondition failed"),
            false
        ));
    }

    #[test]
    fn update_mask_excludes_transform_keys() {
        let writes = writes(
            "p",
            &[WriteOp::Update {
                path: "c/d".parse().unwrap(),
                data: BTreeMap::from([
                    ("plain".to_string(), Value::Int(1)),
                    (
                        "tags".to_string(),
                        Value::ArrayUnion(vec![Value::Str("x".into())].into()),
                    ),
                ]),
            }],
        )
        .unwrap();
        let mask = &writes[0].update_mask.as_ref().unwrap().field_paths;
        assert!(mask.iter().any(|v| v == "plain"));
        assert!(!mask.iter().any(|v| v == "tags"));
        assert_eq!(writes[0].update_transforms.len(), 1);
    }

    #[test]
    fn set_merge_mask_excludes_transform_keys() {
        let writes = writes(
            "p",
            &[WriteOp::Set {
                path: "c/d".parse().unwrap(),
                merge: true,
                data: BTreeMap::from([
                    ("plain".to_string(), Value::Int(1)),
                    (
                        "tags".to_string(),
                        Value::ArrayRemove(vec![Value::Str("x".into())].into()),
                    ),
                ]),
            }],
        )
        .unwrap();
        let mask = &writes[0].update_mask.as_ref().unwrap().field_paths;
        assert_eq!(mask, &vec!["plain".to_string()]);
    }

    #[test]
    fn server_timestamp_uses_sdk_transform() {
        let writes = writes(
            "p",
            &[WriteOp::Set {
                path: "c/d".parse().unwrap(),
                merge: true,
                data: BTreeMap::from([("updated_at".to_string(), Value::ServerTimestamp)]),
            }],
        )
        .unwrap();
        let transform = &writes[0].update_transforms[0];
        assert_eq!(transform.field_path, "updated_at");
        assert!(matches!(
            transform.transform_type,
            Some(document_transform::field_transform::TransformType::SetToServerValue(_))
        ));
    }

    #[test]
    fn invalid_write_is_rejected_before_sdk_writes_are_built() {
        let cases = [
            BTreeMap::from([("__name__".to_string(), Value::Int(1))]),
            BTreeMap::from([(
                "items".to_string(),
                Value::from(vec![Value::from(vec![Value::Int(1)])]),
            )]),
        ];
        for data in cases {
            let err = write_ops_to_sdk_writes(
                "p",
                &[WriteOp::Set {
                    path: "users/invalid".parse().unwrap(),
                    data,
                    merge: false,
                }],
                crate::limits::DEFAULT_MAX_VALUE_DEPTH,
            )
            .unwrap_err();
            assert!(!err.to_string().is_empty());
        }
    }

    #[test]
    fn delete_write_uses_sdk_delete_operation() {
        let plan = WritePlan::new(WriteOp::Delete {
            path: "users/a?b".parse().unwrap(),
        })
        .unwrap();
        let write = build_write("p", &plan, crate::limits::DEFAULT_MAX_VALUE_DEPTH).unwrap();
        assert!(matches!(write.operation, Some(write::Operation::Delete(_))));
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
