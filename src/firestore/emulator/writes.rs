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
use crate::firestore::{
    insert_at_field_path, plan_update_writes, quote_field_name, remove_at_field_path,
    split_write_values, validate_write_op, Transform, WriteOp,
};
use crate::value::Value;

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
/// batch / transaction commit 内の write は in-memory と同じ順序で document へ
/// projection し、後続 write が先行 write の結果に対して検証されるようにする。
/// これにより「先行 write が Map を作るので後続の dotted write は成功する」
/// という in-memory の挙動を、server の現在値が古くても再現できる。
pub(super) fn validate_write_operations<F>(
    writes: &[WriteOp],
    mut read: F,
) -> Result<(), Box<dyn Error>>
where
    F: FnMut(&str) -> Result<Option<BTreeMap<String, Value>>, Box<dyn Error>>,
{
    // dotted field path が 1 つもなければ中間 Map の判定は不要なので、
    // 余計な read RPC を発行しない。
    if !writes.iter().any(write_uses_field_paths) {
        return Ok(());
    }

    // document path → projected state (`None` は存在しない)。
    let mut projected: BTreeMap<String, Option<BTreeMap<String, Value>>> = BTreeMap::new();
    for op in writes {
        match op {
            // 置換 set は document 全体を置き換える。キーはリテラルの
            // フィールド名なので、ここで field path をたどる必要はない。
            WriteOp::Set {
                path,
                data,
                merge: false,
            } => {
                projected.insert(path.clone(), Some(data.clone()));
            }
            WriteOp::Delete { path } => {
                projected.insert(path.clone(), None);
            }
            WriteOp::Set {
                path,
                data,
                merge: true,
            } => {
                // merge set は存在しない document を空の Map として作る。
                let mut current =
                    projected_state(&mut projected, path, &mut read)?.unwrap_or_default();
                project_update_document(&mut current, data)?;
                projected.insert(path.clone(), Some(current));
            }
            WriteOp::Update { path, data } => {
                let Some(mut current) = projected_state(&mut projected, path, &mut read)? else {
                    // in-memory の update は document の存在を最初に確認する。
                    return Err(format!("document not found: {path}").into());
                };
                project_update_document(&mut current, data)?;
                projected.insert(path.clone(), Some(current));
            }
        }
    }
    Ok(())
}

/// `data` が中間フィールドを持つ (dotted) field path を含むか。
fn write_uses_field_paths(op: &WriteOp) -> bool {
    match op {
        WriteOp::Set {
            data, merge: true, ..
        }
        | WriteOp::Update { data, .. } => data.keys().any(|key| key.contains('.')),
        _ => false,
    }
}

/// 先行 write の projection があればそれを、なければ `read` で現在値を返す。
fn projected_state<F>(
    projected: &mut BTreeMap<String, Option<BTreeMap<String, Value>>>,
    path: &str,
    read: &mut F,
) -> Result<Option<BTreeMap<String, Value>>, Box<dyn Error>>
where
    F: FnMut(&str) -> Result<Option<BTreeMap<String, Value>>, Box<dyn Error>>,
{
    match projected.remove(path) {
        Some(state) => Ok(state),
        None => read(path),
    }
}

/// in-memory の update / merge 適用順 (delete → plain → transform) で `current`
/// へ write を projection する。中間が Map でなければ共有 helper が in-memory と
/// 同じエラーを返す。transform の解決値は必ず Map 以外 (Int / Array /
/// Timestamp)なので、中間 Map の判定用に `Nil` を置いても結果は変わらない。
fn project_update_document(
    current: &mut BTreeMap<String, Value>,
    data: &BTreeMap<String, Value>,
) -> Result<(), Box<dyn Error>> {
    let values = plan_update_writes(data)?;
    for path in &values.deletes {
        let segments: Vec<&str> = path.split('.').collect();
        remove_at_field_path(current, &segments)?;
    }
    for (path, value) in &values.plain {
        let segments: Vec<&str> = path.split('.').collect();
        insert_at_field_path(current, &segments, value.clone())?;
    }
    for (path, _) in &values.transforms {
        let segments: Vec<&str> = path.split('.').collect();
        insert_at_field_path(current, &segments, Value::Nil)?;
    }
    Ok(())
}

pub(super) fn write_ops_to_sdk_writes(
    project_id: &str,
    ops: &[WriteOp],
    max_value_depth: usize,
) -> Result<Vec<Write>, Box<dyn Error>> {
    ops.iter()
        .map(|op| build_write(project_id, op, max_value_depth))
        .collect()
}

/// Apply the #405 nested-Map merge-set expansion to the `WriteOp`s used for
/// pre-write validation.
///
/// The runtime stages the caller's original map; both backends expand it at
/// the write boundary. Validation must see those expanded leaf paths too,
/// otherwise a nested merge such as `{p: {x: 1}}` hides its `p.x` path from
/// `validate_write_operations` and the emulator lets Firestore replace a
/// scalar parent that in-memory rejects.
pub(super) fn expand_merge_set_writes(
    writes: Vec<WriteOp>,
) -> Result<Vec<WriteOp>, Box<dyn Error>> {
    writes
        .into_iter()
        .map(|op| match op {
            WriteOp::Set {
                path,
                data,
                merge: true,
            } => Ok(WriteOp::Set {
                path,
                data: crate::firestore::expand_merge_set_leaves(data)?,
                merge: true,
            }),
            other => Ok(other),
        })
        .collect()
}

fn build_write(
    project_id: &str,
    op: &WriteOp,
    max_value_depth: usize,
) -> Result<Write, Box<dyn Error>> {
    // in-memory と同じ共有 validator を RPC 前に通す。検証に失敗した
    // write は emulator に到達しないため、後続 write も送信されない。
    validate_write_op(op)?;
    match op {
        WriteOp::Set { path, data, merge } => {
            if *merge {
                // Firebase SDK 互換の merge: 入れ子の Map を葉のフィールドパスへ
                // 展開してから mask を組み立てる(#405)。
                let expanded = super::super::expand_merge_set_leaves(data.clone())?;
                build_masked_write(project_id, path, &expanded, false, max_value_depth)
            } else {
                let split = split_write_values(data);
                if !split.deletes.is_empty() {
                    return Err("delete_field() cannot be used with set() without merge".into());
                }
                // 置換 set: キーはリテラルのフィールド名として保存する。
                // センチネル変換は、非単純名でも Firestore がリテラル名と
                // 解釈できる quoted field path にして送る。
                let transforms: Vec<_> = split
                    .transforms
                    .into_iter()
                    .map(|(key, value)| (quote_field_name(&key), value))
                    .collect();
                let fields = encode_fields_bounded(project_id, &split.plain, 0, max_value_depth)?;
                Ok(Write {
                    update_mask: None,
                    update_transforms: encode_field_transforms(
                        project_id,
                        &transforms,
                        max_value_depth,
                    )?,
                    current_document: None,
                    operation: Some(write::Operation::Update(Document {
                        name: document_name(project_id, path),
                        fields,
                        create_time: None,
                        update_time: None,
                    })),
                })
            }
        }
        WriteOp::Update { path, data } => {
            build_masked_write(project_id, path, data, true, max_value_depth)
        }
        WriteOp::Delete { path } => Ok(Write {
            update_mask: None,
            update_transforms: vec![],
            current_document: None,
            operation: Some(write::Operation::Delete(document_name(project_id, path))),
        }),
    }
}

/// merge `set` と `update` の共通組み立て。違いは存在事前条件の有無だけ。
/// マスクには plain と delete のキーが入り、payload は plain をネスト化した
/// ものになる。フィールド path と mask 内の overlap は in-memory と同じ共通
/// helper で、RPC を送る前に検証する。
fn build_masked_write(
    project_id: &str,
    path: &str,
    data: &BTreeMap<String, Value>,
    require_existing: bool,
    max_value_depth: usize,
) -> Result<Write, Box<dyn Error>> {
    let split = plan_update_writes(data)?;
    // DeleteField は update_mask に含めつつ fields から除外する。

    let mut field_paths: Vec<String> = split.plain.keys().cloned().collect();
    field_paths.extend(split.deletes);
    let fields = encode_fields_bounded(
        project_id,
        &nest_field_paths(split.plain)?,
        0,
        max_value_depth,
    )?;
    Ok(Write {
        update_mask: Some(DocumentMask { field_paths }),
        update_transforms: encode_field_transforms(project_id, &split.transforms, max_value_depth)?,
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
            path: "users/deep".to_string(),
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
                path: "users/d1".to_string(),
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
                path: "users/d2".to_string(),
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
                path: "users/overlap".to_string(),
                data: BTreeMap::from([
                    ("a".to_string(), Value::DeleteField),
                    ("a.b".to_string(), Value::Int(1)),
                ]),
            },
            WriteOp::Set {
                path: "users/overlap".to_string(),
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
                path: "users/d3".to_string(),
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
                path: "users/quoted".to_string(),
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
                path: "users/i1".to_string(),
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
                path: "c/d".to_string(),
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
                    path: "users/present".to_string(),
                    data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
                    merge: false,
                },
                WriteOp::Update {
                    path: "users/missing".to_string(),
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
                path: "users/missing".to_string(),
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
                path: "c/d".to_string(),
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
                path: "c/d".to_string(),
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
                path: "c/d".to_string(),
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
                    path: "users/invalid".to_string(),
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
        let write = build_write(
            "p",
            &WriteOp::Delete {
                path: "users/a?b".to_string(),
            },
            crate::limits::DEFAULT_MAX_VALUE_DEPTH,
        )
        .unwrap();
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

    /// `validate_write_operations` を固定の document で実行する。返した read
    /// 回数も検証に使う。
    fn validate(
        writes: &[WriteOp],
        current: Option<BTreeMap<String, Value>>,
    ) -> (Result<(), Box<dyn Error>>, std::cell::Cell<usize>) {
        let reads = std::cell::Cell::new(0);
        let result = validate_write_operations(writes, |_path| {
            reads.set(reads.get() + 1);
            Ok(current.clone())
        });
        (result, reads)
    }

    #[test]
    fn non_map_intermediate_is_rejected_for_update_merge_and_delete_field() {
        let current = Some(document([("a", Value::Int(1))]));
        let cases = [
            WriteOp::Update {
                path: "users/dot".to_string(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
            },
            WriteOp::Set {
                path: "users/dot".to_string(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
                merge: true,
            },
            WriteOp::Update {
                path: "users/dot".to_string(),
                data: BTreeMap::from([("a.b".to_string(), Value::DeleteField)]),
            },
            WriteOp::Set {
                path: "users/dot".to_string(),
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
                path: "users/dot".to_string(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
            }],
            Some(document([("n", Value::Int(1))])),
        );
        assert!(result.is_ok());
        assert_eq!(reads.get(), 1);

        // update は存在しない document をエラーにする (in-memory と同じ文言)。
        let (result, _) = validate(
            &[WriteOp::Update {
                path: "users/missing".to_string(),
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
                path: "users/missing".to_string(),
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
                path: "users/dot".to_string(),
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
                path: "users/leaf".to_string(),
                data: BTreeMap::from([("a".to_string(), Value::Int(2))]),
            },
            WriteOp::Set {
                path: "users/leaf".to_string(),
                data: BTreeMap::from([("a".to_string(), Value::Int(2))]),
                merge: true,
            },
            WriteOp::Set {
                path: "users/leaf".to_string(),
                data: BTreeMap::from([("a.b".to_string(), Value::Int(2))]),
                merge: false,
            },
            WriteOp::Delete {
                path: "users/leaf".to_string(),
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
                    path: "users/p".to_string(),
                    data: BTreeMap::from([("a".to_string(), Value::from(BTreeMap::new()))]),
                    merge: false,
                },
                WriteOp::Update {
                    path: "users/p".to_string(),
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
                    path: "users/p".to_string(),
                    data: BTreeMap::from([("a".to_string(), Value::Int(1))]),
                    merge: false,
                },
                WriteOp::Update {
                    path: "users/p".to_string(),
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
                    path: "users/p".to_string(),
                    data: BTreeMap::from([("a".to_string(), Value::from(BTreeMap::new()))]),
                    merge: true,
                },
                WriteOp::Update {
                    path: "users/p".to_string(),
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
                    path: "users/p".to_string(),
                },
                WriteOp::Update {
                    path: "users/p".to_string(),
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
                    path: "users/p".to_string(),
                },
                WriteOp::Set {
                    path: "users/p".to_string(),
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
                path: "users/dot".to_string(),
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
                path: "users/dot".to_string(),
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
    fn expanded_merge_set_nested_maps_validate_scalar_intermediates() {
        let nested_map = BTreeMap::from([(
            "a".to_string(),
            Value::from(BTreeMap::from([("b".to_string(), Value::Int(2))])),
        )]);
        let expanded = expand_merge_set_writes(vec![WriteOp::Set {
            path: "users/dot".to_string(),
            data: nested_map,
            merge: true,
        }])
        .unwrap();
        let WriteOp::Set { data, .. } = &expanded[0] else {
            panic!("expected merge set");
        };
        assert_eq!(data, &BTreeMap::from([("a.b".to_string(), Value::Int(2))]));
        let (result, reads) = validate(&expanded, Some(document([("a", Value::Int(1))])));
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
        let expanded = expand_merge_set_writes(vec![WriteOp::Set {
            path: "users/dot".to_string(),
            data: nested_child,
            merge: true,
        }])
        .unwrap();
        let (result, _) = validate(
            &expanded,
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
