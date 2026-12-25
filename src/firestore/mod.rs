//! Firestore backend abstraction.

#[cfg(feature = "emulator")]
mod emulator;
pub(crate) mod limits;
mod memory;
mod unavailable;

#[cfg(feature = "emulator")]
pub use emulator::{
    decode_field_value_bounded, encode_field_value_bounded, parse_timeout_ms, EmulatorAuth,
    EmulatorConfig, EmulatorConnectionError, FirestoreEmulator, FirestoreEmulatorOptions,
    DEFAULT_OPERATION_TIMEOUT, OPERATION_TIMEOUT_ENV,
};
pub use memory::{InMemoryFirestore, RequestClock};
pub use unavailable::UnavailableFirestore;

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use crate::value::{Direction, QueryFilter, QueryOp, QueryRef, QuerySource, Timestamp, Value};

use limits::{
    MAX_DOCUMENT_PATH_ELEMENTS, MAX_ENTITY_BYTES, MAX_FIELD_NAME_BYTES, MAX_FIELD_PATH_BYTES,
    MAX_MAP_NESTING_LEVELS, MAX_QUERY_STRING_BYTES, MAX_TIMESTAMP_SECONDS, MAX_VALUE_BYTES,
    MIN_TIMESTAMP_SECONDS,
};

/// Firestore の 1 フィールドパスの最大セグメント数。`update` / merge `set` の
/// キー(と、その中の `delete_field` / transform のキー)はこの上限に従う。
/// 20,000 セグメントのようなパスは、バックエンドがフィールドパスを再帰的に
/// ネストする前にここで拒否する(#315)。
const MAX_FIELD_PATH_SEGMENTS: usize = 20;

/// Firestore に書き込む値の共有検証。
///
/// Firestore の `ArrayValue` は直接別の `ArrayValue` を含められない。ただし
/// Array の要素が Map で、その Map の値が Array になる間接的な入れ子は許可
/// される。Map を跨いだときは「配列の中にいる」状態を解除する。
///
/// サイズ・Map ネスト・Timestamp の Firestore 制限も同じ walker で検査する。
/// 制限値は [`limits`] に集約し、in-memory と emulator が同じ文言を返す。
/// フィールド名を伴わない単体の `Value` を検証するテスト用の入口。
#[cfg(test)]
pub(crate) fn validate_firestore_value(value: &Value) -> Result<(), Box<dyn Error>> {
    let mut path = String::from("value");
    validate_firestore_value_at(value, false, 0, "value", &mut path)
}

/// `items` を Array の要素として検証する。`inside_array` を常に true に
/// することで、直接の配列入れ子を検出する。
fn validate_firestore_array_items_at(
    items: &[Value],
    map_depth: usize,
    root: &str,
    path: &mut String,
) -> Result<(), Box<dyn Error>> {
    let len = path.len();
    path.push_str("[]");
    for item in items {
        validate_firestore_value_at(item, true, map_depth, root, path)?;
    }
    path.truncate(len);
    Ok(())
}

/// `map_depth` は配置位置を 0 とした Map のネスト段数、`root` はエラー文言に
/// 含める document 直下のフィールド名、`path` はサイズ・Timestamp のエラー
/// 文言に含めるフィールドパス。
///
/// `path` は呼び出し元が 1 つ確保して使い回す。フィールドごとの `format!` を
/// 避けるため、子へ降りるときだけ push / truncate する。
fn validate_firestore_value_at(
    value: &Value,
    inside_array: bool,
    map_depth: usize,
    root: &str,
    path: &mut String,
) -> Result<(), Box<dyn Error>> {
    match value {
        Value::Str(s) => validate_value_size(path, s.len()),
        Value::Bytes(b) => validate_value_size(path, b.len()),
        Value::Timestamp(ts) => validate_firestore_timestamp(ts, path),
        Value::Array(items) => {
            if inside_array {
                return Err("Nested arrays are not allowed".into());
            }
            validate_firestore_array_items_at(items, map_depth, root, path)
        }
        Value::Map(fields) => {
            let depth = map_depth + 1;
            if depth > MAX_MAP_NESTING_LEVELS {
                // emulator は問題を含む document 直下のフィールド名を報告する
                // (`Property x contains an invalid nested entity.`)。深い path
                // 全体を文言にすると server と意味がずれるため、root field を
                // 使う。
                return Err(format!("Property {root} contains an invalid nested entity.").into());
            }
            for (name, value) in fields {
                validate_firestore_field_name(name)?;
                // Map は配列と配列の間に入る境界なので、配列内の Map に
                // 含まれる配列は直接入れ子ではなく許可する。
                let len = path.len();
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(name);
                validate_firestore_value_at(value, false, depth, root, path)?;
                path.truncate(len);
            }
            Ok(())
        }
        // transform の引数も、適用後の Array の要素として検証する。
        Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
            if inside_array {
                return Err("Nested arrays are not allowed".into());
            }
            validate_firestore_array_items_at(items, map_depth, root, path)
        }
        _ => Ok(()),
    }
}

/// キーが field path かどうかに応じて、値の配置位置(`map_depth`)と、エラー
/// 文言に使う document 直下のフィールド名(`root`)を返す。
///
/// `update` / merge `set` の `"p.q"` は document の 2 段目に値を置く。
/// 値自身の Map はその次段から数えるので、開始 depth はセグメント数 - 1。
/// これを 0 のままにすると、dotted key 経由で 20 段制限を迂回できる。
fn field_path_root_and_depth(key: &str, keys_are_paths: bool) -> (&str, usize) {
    if !keys_are_paths {
        return (key, 0);
    }
    let mut segments = key.split('.');
    let root = segments.next().unwrap_or(key);
    let depth = key.split('.').count().saturating_sub(1);
    (root, depth)
}

/// 1 値のサイズ上限。Firestore は文字数ではなく UTF-8 バイト数で判定する。
fn validate_value_size(path: &str, bytes: usize) -> Result<(), Box<dyn Error>> {
    if bytes > MAX_VALUE_BYTES {
        return Err(format!(
            "The value of property {path:?} is longer than {MAX_VALUE_BYTES} bytes."
        )
        .into());
    }
    Ok(())
}

/// Firestore の Timestamp 範囲(0001-01-01〜9999-12-31 UTC)を検証する。
///
/// `Timestamp::to_rfc3339` は出力時に同じ範囲を検査するが、write 境界では
/// それより前に拒否する必要がある。in-memory は秒をそのまま保存できて
/// しまう一方、emulator は server が `Timestamp seconds exceeds limit for
/// field.` で拒否するため、両 backend で同じ位置のエラーにする。
pub(crate) fn validate_firestore_timestamp(
    timestamp: &Timestamp,
    field: &str,
) -> Result<(), Box<dyn Error>> {
    if !(MIN_TIMESTAMP_SECONDS..=MAX_TIMESTAMP_SECONDS).contains(&timestamp.seconds) {
        return Err(format!("Timestamp seconds exceeds limit for field {field:?}.").into());
    }
    Ok(())
}

/// 1 entity(document)のサイズ上限を検証する。
///
/// 数え方はフィールド名の UTF-8 バイト数と、値の再帰的なバイト数の合計:
/// `Str` / `Bytes` はその長さ、`Int` / `Timestamp` などのスカラーは 8、
/// `Bool` は 1、`Nil` は 0、`Map` は子の名前と値、`Array` は要素の合計、
/// `DocRef` は path の長さ。Firestore 内部の encoding そのものではなく、
/// 「明らかに 1 MiB を超える書き込み」を両 backend で同じ判定にするための
/// 予算である。
pub(crate) fn validate_firestore_entity_size(
    fields: &BTreeMap<String, Value>,
) -> Result<(), Box<dyn Error>> {
    if entity_bytes(fields) > MAX_ENTITY_BYTES {
        return Err(format!("maximum entity size is {MAX_ENTITY_BYTES} bytes").into());
    }
    Ok(())
}

fn entity_bytes(fields: &BTreeMap<String, Value>) -> usize {
    fields.iter().fold(0usize, |total, (name, value)| {
        total
            .saturating_add(name.len())
            .saturating_add(value_bytes(value))
    })
}

fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Str(s) => s.len(),
        Value::Bytes(b) => b.len(),
        Value::Map(fields) => entity_bytes(fields),
        Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
            items.iter().fold(0usize, |total, item| {
                total.saturating_add(value_bytes(item))
            })
        }
        Value::DocRef(reference) => reference.path.len(),
        Value::Int(_) | Value::Timestamp(_) | Value::Increment(_) | Value::ServerTimestamp => 8,
        Value::Bool(_) => 1,
        Value::Nil | Value::DeleteField => 0,
        other => other.inspect().len(),
    }
}

/// 保存後の document 全体に対して Map のネスト段数を再検査する。
///
/// `update` / merge `set` は payload の検証(キーのセグメント数から depth を
/// 開始する)と、既存 document とマージした後の構造が同じとは限らない。
/// in-memory は entity サイズと同じく、確定した document に対しても
/// defense in depth の検査を行う。エラー文言は payload 検証と同一。
pub(crate) fn validate_firestore_document_depth(
    fields: &BTreeMap<String, Value>,
) -> Result<(), Box<dyn Error>> {
    for (name, value) in fields {
        validate_map_depth(value, 0, name)?;
    }
    Ok(())
}

/// Map のネスト段数だけを再帰的に検査する。document 直下の field が持つ Map
/// を 1 段目とし、Array は段数を増やさない。エラーは root field 名を使う。
fn validate_map_depth(value: &Value, map_depth: usize, root: &str) -> Result<(), Box<dyn Error>> {
    match value {
        Value::Map(fields) => {
            let depth = map_depth + 1;
            if depth > MAX_MAP_NESTING_LEVELS {
                return Err(format!("Property {root} contains an invalid nested entity.").into());
            }
            for value in fields.values() {
                validate_map_depth(value, depth, root)?;
            }
            Ok(())
        }
        Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
            for item in items {
                validate_map_depth(item, map_depth, root)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Firestore に保存できる値の型を検証する。query の filter operand と
/// write data は同じ Value 型を使うため、書き込み専用の型制約はここへ分ける。
pub(crate) fn validate_firestore_writable_value(value: &Value) -> Result<(), Box<dyn Error>> {
    match value {
        Value::Str(_)
        | Value::Int(_)
        | Value::Bool(_)
        | Value::Nil
        | Value::Timestamp(_)
        | Value::Bytes(_)
        // Both backends store references as native values: in-memory keeps
        // the `DocRef` directly, the emulator codec writes it as a
        // `ReferenceValue` using the enclosing project's default database.
        | Value::DocRef(_)
        | Value::ServerTimestamp
        | Value::Increment(_)
        | Value::DeleteField => Ok(()),
        // transform の要素も保存対象になるため、Array と同じく再帰検証する。
        // 検証しないと in-memory が保存できた値を emulator が encode 時に
        // 拒否し、両バックエンドで挙動が割れる。
        Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
            for item in items {
                validate_firestore_writable_value(item)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                validate_firestore_writable_value(item)?;
            }
            Ok(())
        }
        Value::Map(fields) => {
            for (name, value) in fields {
                validate_firestore_field_name(name)?;
                validate_firestore_writable_value(value)?;
            }
            Ok(())
        }
        _ => Err(format!("unsupported value in write: {}", value.inspect()).into()),
    }
}

/// ドキュメント / Map の全フィールドを、バックエンド共通で検証する。
/// フィールド名と値の両方を再帰的に検査し、フィールド transform の
/// ネストもここで両バックエンドに同じ規則を適用する。
#[cfg(test)]
pub(crate) fn validate_firestore_fields(
    fields: &BTreeMap<String, Value>,
) -> Result<(), Box<dyn Error>> {
    validate_firestore_fields_with_keys(fields, false)
}

fn validate_firestore_fields_with_keys(
    fields: &BTreeMap<String, Value>,
    keys_are_paths: bool,
) -> Result<(), Box<dyn Error>> {
    let mut path = String::new();
    for (name, value) in fields {
        if keys_are_paths {
            validate_field_path(name)?;
        } else {
            validate_firestore_field_name(name)?;
        }
        reject_nested_sentinels(value, false)?;
        let (root, map_depth) = field_path_root_and_depth(name, keys_are_paths);
        path.clear();
        path.push_str(name);
        validate_firestore_value_at(value, false, map_depth, root, &mut path)?;
        validate_firestore_writable_value(value)?;
    }
    validate_firestore_entity_size(fields)?;
    Ok(())
}

/// 1 つの `WriteOp` に対する検証 dispatch。in-memory と emulator は
/// 同じ helper を使い、variant を追加したときの検証漏れを防ぐ。
pub(crate) fn validate_write_op(op: &WriteOp) -> Result<(), Box<dyn Error>> {
    let path = match op {
        WriteOp::Set { path, .. } | WriteOp::Update { path, .. } | WriteOp::Delete { path } => path,
    };
    // path は collection/document のペアを最大 100 個。runtime の `doc()` 系
    // 検証と同じ helper を backend 境界でも通し、trait を直接使う呼び出し側にも
    // 同じ制限を適用する。
    validate_document_path_elements(path.split('/').count() / 2)?;
    match op {
        WriteOp::Set { data, merge, .. } => {
            validate_firestore_fields_with_keys(data, *merge)?;
            if *merge {
                // #405: defense in depth — direct Firestore-trait callers
                // skip the runtime pre-flight, so the expansion check also
                // runs at apply time.
                expand_merge_set_leaves(data.clone())?;
            }
        }
        WriteOp::Update { data, .. } => validate_firestore_fields_with_keys(data, true)?,
        WriteOp::Delete { .. } => {}
    }
    Ok(())
}

/// document path の collection/document ペア数上限(100 ペア = 200 セグメント)を
/// 検証する。runtime の `validate_doc_path` / `validate_collection_path`、
/// `__name__` フィルタ、backend の write 境界が同じ文言を共有する。
pub(crate) fn validate_document_path_elements(elements: usize) -> Result<(), Box<dyn Error>> {
    if elements > MAX_DOCUMENT_PATH_ELEMENTS {
        return Err(format!(
            "Key path is too long. Cannot exceed {MAX_DOCUMENT_PATH_ELEMENTS} elements."
        )
        .into());
    }
    Ok(())
}

/// Firestore の MapValue / Document.fields のキーとして使える名前か検証する。
/// 予約名は `__.*__`、空文字列は禁止。フィールド名は UTF-8 1,500 バイトまで。
pub(crate) fn validate_firestore_field_name(name: &str) -> Result<(), Box<dyn Error>> {
    if name.is_empty() {
        return Err("The property.name is the empty string.".into());
    }
    if name.len() > MAX_FIELD_NAME_BYTES {
        return Err(format!(
            "invalid field name: {name:?} is too large (maximum {MAX_FIELD_NAME_BYTES} UTF-8 bytes)"
        )
        .into());
    }
    // Firestore の予約正規表現 `__.*__`。`__name__` も含め、Map の
    // すべてのネストレベルで拒否する。Datastore 由来の数値 ID
    // (`__id[0-9]+__`)は既存参照として例外的に許可する。
    if name.len() >= 4
        && name.starts_with("__")
        && name.ends_with("__")
        && !is_legacy_datastore_numeric_id(name)
    {
        return Err(format!("field name {name} is reserved").into());
    }
    Ok(())
}

/// Firestore の ID 固有の制約。パス上のセグメントと単一 ID 引数で共有する。
///
/// spec §6 の通り、document ID と collection ID で制約は同一。予約パターン
/// `__.*__` の検査も document だけを対象にせず両方に適用する(片方だけだと
/// `col("__meta__")` が通るが `doc("users/__x__")` は弾くというズレが
/// in-memory / emulator の食い違いの原因になる)。
///
/// `__name__` クエリフィルタの document path 検証もここを使うので、
/// `get` / `doc` / write と name フィルタが同じパスを受け入れる。
pub(crate) fn validate_firestore_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() {
        return Err("must not be empty");
    }
    if id.contains('/') {
        return Err("must not contain '/'");
    }
    if id.len() > MAX_FIELD_NAME_BYTES {
        return Err("must be at most 1,500 UTF-8 bytes");
    }
    if id == "." || id == ".." {
        return Err("must not be \".\" or \"..\"");
    }
    if is_reserved_firestore_id(id) {
        return Err("must not match the reserved pattern __.*__");
    }
    Ok(())
}

/// Firestore の予約 ID 正規表現 `^__.*__$` 相当。
///
/// Datastore 由来の数値 ID(`__id123__` 形式)は既存ドキュメントの参照として
/// 扱うため例外とする。クエリや参照フィールドで返されたドキュメントを
/// `get` / `update` / `delete` に渡せなくなるのを避ける。
pub(crate) fn is_reserved_firestore_id(id: &str) -> bool {
    if id.len() >= 4 && id.starts_with("__") && id.ends_with("__") {
        return !is_legacy_datastore_numeric_id(id);
    }
    false
}

/// Datastore 由来の数値エンティティ ID(`__id` + 10進数字 + `__`)かどうか。
/// 予約パターン `__.*__` の例外として、既存参照の読み書きに使う。
pub(crate) fn is_legacy_datastore_numeric_id(id: &str) -> bool {
    let Some(inner) = id.strip_prefix("__id").and_then(|s| s.strip_suffix("__")) else {
        return false;
    };
    !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit())
}

/// 1 つの `set` / `update` data_map を、staging 前に検証する。
///
/// ここで使うのは `validate_write_op` と同じ共有 validator なので、runtime が
/// staging を拒否する条件と各 backend が write 境界で拒否する条件は 1 箇所に
/// 集約されている。`keys_are_paths` は merge `set` / `update` のキーを field
/// path として扱うか(replacement `set` はリテラル名)を示し、Map 深さの起点を
/// `validate_write_op` と同じ規則で決める。キー文法そのものの検証は従来通り
/// backend に委ねる。
///
/// DocRef は両バックエンドで同じ扱いではないため、ここでは許可する。in-memory は
/// 参照を直接保持し、emulator の write codec が `unsupported value in emulator
/// write` で拒否する(§7)。
pub(crate) fn validate_write_data(
    data: &BTreeMap<String, Value>,
    keys_are_paths: bool,
) -> Result<(), Box<dyn Error>> {
    let mut path = String::new();
    for (name, value) in data {
        reject_nested_sentinels(value, false)?;
        let (root, map_depth) = field_path_root_and_depth(name, keys_are_paths);
        path.clear();
        path.push_str(name);
        validate_firestore_value_at(value, false, map_depth, root, &mut path)?;
        validate_firestore_writable_value(value)?;
    }
    validate_firestore_entity_size(data)?;
    Ok(())
}

/// Merge `set` の pre-flight: runtime 層で入れ子の `Map` を leaf path へ
/// 展開した結果が共有 validator の field-path 制限 (長さ・20 セグメント) に
/// 収まるかを確認する。超過は runtime 層のエラーとして報告するため
/// `validate_write_data` の後にここで走らせる(#405)。
pub(crate) fn validate_merge_set_expansion(
    data: &BTreeMap<String, Value>,
) -> Result<(), Box<dyn Error>> {
    expand_merge_set_leaves(data.clone()).map(|_| ())
}

/// `__name__` は保存されたフィールドではなく相対ドキュメントパスを指す
/// 疑似フィールド。
fn is_document_name_field(field: &str) -> bool {
    field == "__name__"
}

/// A parsed query field path.
///
/// Query field paths are user-facing strings, while the emulator sends a
/// Firestore `FieldReference.field_path` string.  Keeping the decoded segments
/// and the canonical wire spelling together prevents the two backends from
/// interpreting quoted names, nested names, and the document-name pseudo-field
/// differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryFieldPath {
    segments: Vec<String>,
    wire: String,
    document_id: bool,
}

impl QueryFieldPath {
    /// Parse a query field path and produce its canonical Firestore spelling.
    ///
    /// A dot always separates path segments.  A segment can be written as a
    /// simple name (`[A-Za-z_][A-Za-z0-9_]*`) or quoted with backticks.  A
    /// non-simple, non-empty unquoted segment is retained as a literal field
    /// name and is quoted in the wire representation.  This is intentional:
    /// `a-b` was already a valid in-memory field lookup, so silently turning it
    /// into a nested/invalid path would be a compatibility break.  Quoting is
    /// required when a segment contains a dot (for example `` `a.b` ``).
    pub(crate) fn parse(input: &str) -> Result<Self, Box<dyn Error>> {
        if input.is_empty() {
            return Err(invalid_query_field_path(input, "empty field path"));
        }

        let chars: Vec<char> = input.chars().collect();
        let mut segments = Vec::new();
        let mut quoted = Vec::new();
        let mut index = 0;

        while index < chars.len() {
            let (segment, was_quoted, next) = if chars[index] == '`' {
                parse_quoted_segment(input, &chars, index)?
            } else {
                let start = index;
                while index < chars.len() && chars[index] != '.' {
                    if chars[index] == '`' {
                        return Err(invalid_query_field_path(
                            input,
                            "backtick must delimit a complete segment",
                        ));
                    }
                    index += 1;
                }
                (chars[start..index].iter().collect::<String>(), false, index)
            };
            index = next;
            if segment.is_empty() {
                return Err(invalid_query_field_path(input, "empty field segment"));
            }
            segments.push(segment);
            quoted.push(was_quoted);

            if index == chars.len() {
                break;
            }
            if chars[index] != '.' {
                return Err(invalid_query_field_path(
                    input,
                    "quoted segment must be followed by '.' or end of path",
                ));
            }
            index += 1;
            if index == chars.len() {
                return Err(invalid_query_field_path(input, "empty field segment"));
            }
        }

        let document_id = segments.len() == 1 && segments[0] == "__name__" && !quoted[0];
        if segments.iter().any(|segment| segment == "__name__") && !document_id {
            return Err(invalid_query_field_path(
                input,
                "__name__ is a document-name pseudo-field and cannot be nested",
            ));
        }
        if !document_id && quoted[0] && segments[0] == "__name__" {
            return Err(invalid_query_field_path(
                input,
                "__name__ is a reserved document-name pseudo-field",
            ));
        }

        let wire = segments
            .iter()
            .map(|segment| quote_wire_segment(segment))
            .collect::<Vec<_>>()
            .join(".");
        // Firestore の `FieldReference.field_path` は 1,500 UTF-8 バイトまで。
        // wire 表現(quoted segment を含む)で判定し、in-memory の lookup と
        // emulator に送る文字列が同じ制限を共有するようにする。
        if wire.len() >= MAX_FIELD_PATH_BYTES {
            return Err(
                format!("property path is longer than {MAX_FIELD_PATH_BYTES} bytes.").into(),
            );
        }
        Ok(Self {
            segments,
            wire,
            document_id,
        })
    }

    pub(crate) fn wire(&self) -> &str {
        &self.wire
    }

    pub(crate) fn is_document_id(&self) -> bool {
        self.document_id
    }

    /// Look up the path in a decoded document. `__name__` is handled by the
    /// caller because its value comes from the candidate path, not the map.
    pub(crate) fn lookup<'a>(&self, doc: &'a BTreeMap<String, Value>) -> Option<&'a Value> {
        let mut current = doc;
        for (index, segment) in self.segments.iter().enumerate() {
            let value = current.get(segment)?;
            if index + 1 == self.segments.len() {
                return Some(value);
            }
            let Value::Map(next) = value else {
                return None;
            };
            current = next;
        }
        None
    }
}

/// Return the canonical spelling used by the Firestore RPC layer.
pub(crate) fn normalize_query_field_path(path: &str) -> Result<String, Box<dyn Error>> {
    Ok(parse_query_field_path(path)?.wire().to_string())
}

/// Parse a query field path while retaining its decoded segments.
pub(crate) fn parse_query_field_path(path: &str) -> Result<QueryFieldPath, Box<dyn Error>> {
    QueryFieldPath::parse(path)
}

/// Normalize a value used for a `__name__` filter to the relative path shape
/// used by the in-memory candidate matcher.  A DocRef is accepted as a
/// convenience and is equivalent to its relative path string.
pub(crate) fn normalize_document_id_filter_value(value: &Value) -> Value {
    match value {
        Value::DocRef(reference) => Value::from(reference.path.as_str()),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(normalize_document_id_filter_value)
                .collect(),
        ),
        Value::Map(map) => Value::Map(
            map.iter()
                .map(|(key, value)| (key.clone(), normalize_document_id_filter_value(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn parse_quoted_segment(
    input: &str,
    chars: &[char],
    mut index: usize,
) -> Result<(String, bool, usize), Box<dyn Error>> {
    // `index` points at the opening backtick.
    index += 1;
    let mut segment = String::new();
    let mut closed = false;
    while index < chars.len() {
        match chars[index] {
            '`' => {
                index += 1;
                closed = true;
                break;
            }
            '\\' if index + 1 < chars.len() => {
                // Firestore quotes use a backslash to escape a backtick.  We
                // also accept an escaped backslash so the decoder is lossless.
                segment.push(chars[index + 1]);
                index += 2;
            }
            other => {
                segment.push(other);
                index += 1;
            }
        }
    }
    if !closed {
        return Err(invalid_query_field_path(
            input,
            "unterminated quoted field segment",
        ));
    }
    Ok((segment, true, index))
}

fn quote_wire_segment(segment: &str) -> String {
    if is_simple_query_segment(segment) {
        return segment.to_string();
    }
    let mut quoted = String::with_capacity(segment.len() + 2);
    quoted.push('`');
    for ch in segment.chars() {
        if ch == '`' || ch == '\\' {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('`');
    quoted
}

fn is_simple_query_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn invalid_query_field_path(path: &str, reason: &str) -> Box<dyn Error> {
    format!("invalid field path: {path} ({reason})").into()
}

/// クエリフィルタ値の共有検証。in-memory / emulator のクエリ実行前に
/// 両バックエンドが呼び、同じエラーを同じメッセージで返す。
/// - 文字列フィルタ値は 1,500 UTF-8 バイト未満(Firestore 準拠。Map / Array
///   の中にネストされた文字列も含めて再帰的に検証する)
/// - `in` / `not-in` / `array_contains_any` の値は Array で要素は最大 10 個
pub(crate) fn validate_query_filters(filters: &[QueryFilter]) -> Result<(), Box<dyn Error>> {
    for f in filters {
        validate_query_filter(&f.field, f.op, &f.value)?;
    }
    Ok(())
}

/// Validate one `where` operand. `where()` runs this at construction so an
/// operand no query could use fails there instead of when the query runs.
pub(crate) fn validate_query_filter(
    field: &str,
    op: QueryOp,
    value: &Value,
) -> Result<(), Box<dyn Error>> {
    if is_document_name_field(field) {
        // `__name__` は reference 型で配列を保持しない。Firestore も
        // `documentId()` に対する `array_contains` / `array_contains_any` を
        // 拒否するため、クエリ実行前に同じエラーで止める。
        if matches!(op, QueryOp::ArrayContains | QueryOp::ArrayContainsAny) {
            let op_name = match op {
                QueryOp::ArrayContains => "array_contains",
                _ => "array_contains_any",
            };
            return Err(format!("{op_name} filter is not supported on {field}").into());
        }
        validate_document_id_filter_value(field, value)?;
    } else {
        check_query_value_size(field, value)?;
    }
    match op {
        QueryOp::In | QueryOp::NotIn | QueryOp::ArrayContainsAny => {
            let op_name = match op {
                QueryOp::In => "in",
                QueryOp::NotIn => "not-in",
                _ => "array_contains_any",
            };
            let Value::Array(items) = value else {
                return Err(format!("{op_name} filter requires an array value").into());
            };
            if items.len() > 10 {
                return Err(format!("{op_name} filters support at most 10 elements").into());
            }
        }
        _ => {}
    }
    Ok(())
}

/// `__name__` フィルタ値が document reference として妥当か検証する。
///
/// `__name__` は wire 上では reference なので、値は文字列 path か `doc()`
/// で作った DocRef しか受け付けない。整数や `nil` を渡すと in-memory は
/// 「一致なし」で終わる一方、emulator は Firestore が document-key フィルタを
/// 丸ごと拒否するため、両バックエンドがずれる。よって実行前に弾く。
fn validate_document_id_filter_value(field: &str, value: &Value) -> Result<(), Box<dyn Error>> {
    match value {
        Value::Str(path) => validate_document_filter_path(field, path),
        Value::DocRef(reference) => validate_document_filter_path(field, &reference.path),
        // `in` / `not-in` / `array_contains_any` の配列は中身まで同じ規則を
        // 適用する(要素が 1 つでも reference でなければ拒否)。
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| validate_document_id_filter_value(field, item)),
        other => Err(format!(
            "__name__ filter requires a document path string or doc(), got {}",
            other.inspect()
        )
        .into()),
    }
}

/// document path の形と、各 document ID のサイズを検証する。
///
/// `__name__` のフィルタ値は indexed string ではないので 1,500 バイトの
/// 文字列上限を当てない(パス全体が 1,499 バイトを超えていても、各 ID が
/// Firestore の制限内なら有効な reference になる)。代わりに Firestore の
/// document / collection ID と同じ 1,500 UTF-8 バイト制限を ID 単位で課す。
fn validate_document_filter_path(field: &str, path: &str) -> Result<(), Box<dyn Error>> {
    let segments: Vec<&str> = path.split('/').collect();
    // `doc()` / `get()` / write と同じ document path 規則を使う。collection
    // セグメントも検査する(片側だけ検査すると `doc()` では通らない path が
    // name フィルタだけ通ってしまう)ので、index で分ける処理はしない。
    if segments.is_empty() || !segments.len().is_multiple_of(2) {
        return Err(format!("invalid document path in {field} filter: {path}").into());
    }
    // document path の長さ制限も `doc()` / write と共有する。
    validate_document_path_elements(segments.len() / 2)?;
    for segment in &segments {
        validate_firestore_id(segment).map_err(|reason| {
            format!(
                "invalid document path in {field} filter: {path} (segment {segment:?}: {reason})"
            )
        })?;
    }
    Ok(())
}

/// 値の中の文字列・バイト列を葉としてたどり、各値がクエリの上限未満で
/// あることを確認する。Firestore の制限は文字数ではなくバイト数で判定
/// される。`Str` だけでなく `Bytes` にも同じ上限を課す。Firestore の順序
/// 比較は比較対象の先頭しか見ないため、上限なしの値を渡すと emulator と
/// in-memory の結果がずれる(in-memory は全文比較するため)。
/// Timestamp も write と同じ範囲を共有し、範囲外の filter 値で server だけが
/// 失敗する状態を避ける。
fn check_query_value_size(field: &str, value: &Value) -> Result<(), Box<dyn Error>> {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::Str(s) if s.len() >= MAX_QUERY_STRING_BYTES => {
                return Err(format!("value for {field} is too large to be used in a query").into());
            }
            Value::Bytes(b) if b.len() >= MAX_QUERY_STRING_BYTES => {
                return Err(format!("value for {field} is too large to be used in a query").into());
            }
            Value::Timestamp(timestamp) => validate_firestore_timestamp(timestamp, field)?,
            Value::Array(items) => pending.extend(items.iter()),
            Value::Map(fields) => pending.extend(fields.values()),
            _ => {}
        }
    }
    Ok(())
}

/// `where` の最終判定。in-memory と emulator がこの関数を共有し、
/// Firestore server の型順序や Opaque 値の扱いに依存しない。
///
/// 比較演算子は `Value::cmp_for_where` が規定する同型比較だけを受け付ける。
/// `order_by` の全順序 (`Value::cmp_for_order`) とは別の契約である。
/// parse 済みの field path と、`__name__` フィルタ値の正規化結果。
#[cfg(feature = "emulator")]
pub(crate) type PreparedFilters = (Vec<QueryFieldPath>, Vec<Option<Value>>);

/// `__name__` を含むクエリの前処理。field path を 1 回だけ parse し、
/// `__name__` のフィルタ値を相対パス表現に正規化する。
///
/// parse に失敗した field path は両バックエンドが同じエラーで弾く(呼び出し
/// 側が parse の失敗を返す)。クエリごとに 1 度だけ呼べばよい。
#[cfg(feature = "emulator")]
pub(crate) fn prepare_query_filters(
    filters: &[QueryFilter],
) -> Result<PreparedFilters, Box<dyn Error>> {
    let field_paths = filters
        .iter()
        .map(|filter| parse_query_field_path(&filter.field))
        .collect::<Result<Vec<_>, _>>()?;
    let normalized_values = filters
        .iter()
        .zip(&field_paths)
        .map(|(filter, field_path)| {
            field_path
                .is_document_id()
                .then(|| normalize_document_id_filter_value(&filter.value))
        })
        .collect();
    Ok((field_paths, normalized_values))
}

/// 共有 matcher。`prepared` は [`prepare_query_filters`] の戻り値。
#[cfg(feature = "emulator")]
pub(crate) fn matches_filters(
    path: &str,
    doc: &BTreeMap<String, Value>,
    filters: &[QueryFilter],
    field_paths: &[QueryFieldPath],
    normalized_values: &[Option<Value>],
) -> bool {
    filters.iter().zip(field_paths).zip(normalized_values).all(
        |((filter, field_path), normalized_value)| {
            // `__name__` は保存された field ではなく相対ドキュメントパス。
            if field_path.is_document_id() {
                return matches_document_name_filter(path, filter, normalized_value);
            }
            let actual = field_path.lookup(doc);
            match filter.op {
                QueryOp::Eq => actual == Some(&filter.value),
                QueryOp::Ne => actual.is_some_and(|value| value != &filter.value),
                QueryOp::Gt => compare_where_values(actual, &filter.value, Ordering::is_gt),
                QueryOp::Ge => compare_where_values(actual, &filter.value, Ordering::is_ge),
                QueryOp::Lt => compare_where_values(actual, &filter.value, Ordering::is_lt),
                QueryOp::Le => compare_where_values(actual, &filter.value, Ordering::is_le),
                QueryOp::In => match (&filter.value, actual) {
                    (Value::Array(list), Some(value)) => list.contains(value),
                    _ => false,
                },
                QueryOp::NotIn => match (&filter.value, actual) {
                    (Value::Array(list), Some(value))
                        if !list.iter().any(|item| matches!(item, Value::Nil)) =>
                    {
                        !list.contains(value)
                    }
                    _ => false,
                },
                QueryOp::ArrayContains => match actual {
                    Some(Value::Array(items)) => items.contains(&filter.value),
                    _ => false,
                },
                QueryOp::ArrayContainsAny => match (&filter.value, actual) {
                    (Value::Array(candidates), Some(Value::Array(items))) => {
                        items.iter().any(|item| candidates.contains(item))
                    }
                    _ => false,
                },
            }
        },
    )
}

#[cfg(feature = "emulator")]
fn matches_document_name_filter(
    path: &str,
    filter: &QueryFilter,
    normalized_value: &Option<Value>,
) -> bool {
    // `__name__` のフィルタ値は `doc()` で渡された DocRef と文字列 path の
    // どちらでも同じ意味になるよう、正規化済みの値だけを使う。
    let value = normalized_value.as_ref().unwrap_or(&filter.value);
    let is_path = |value: &Value| matches!(value, Value::Str(actual) if actual.as_str() == path);
    // 範囲演算子は `order_by("__name__")` と同じ順序で相対パス文字列を比較する。
    let compare = |predicate: fn(Ordering) -> bool| match value {
        Value::Str(expected) => predicate(path.cmp(expected.as_str())),
        _ => false,
    };
    use Ordering::{Equal, Greater, Less};
    match filter.op {
        QueryOp::Eq => is_path(value),
        QueryOp::Ne => !is_path(value),
        QueryOp::In => match value {
            Value::Array(values) => values.iter().any(is_path),
            _ => false,
        },
        QueryOp::NotIn => match value {
            Value::Array(values) if !values.iter().any(|value| matches!(value, Value::Nil)) => {
                !values.iter().any(is_path)
            }
            _ => false,
        },
        QueryOp::ArrayContains | QueryOp::ArrayContainsAny => false,
        QueryOp::Gt => compare(|o| matches!(o, Greater)),
        QueryOp::Ge => compare(|o| matches!(o, Greater | Equal)),
        QueryOp::Lt => compare(|o| matches!(o, Less)),
        QueryOp::Le => compare(|o| matches!(o, Less | Equal)),
    }
}

#[cfg(feature = "emulator")]
fn compare_where_values(
    actual: Option<&Value>,
    filter: &Value,
    predicate: fn(std::cmp::Ordering) -> bool,
) -> bool {
    actual
        .and_then(|value| value.cmp_for_where(filter))
        .is_some_and(predicate)
}

pub(crate) fn paths_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if let Some(rest) = b.strip_prefix(a) {
        if rest.starts_with('.') {
            return true;
        }
    }
    if let Some(rest) = a.strip_prefix(b) {
        if rest.starts_with('.') {
            return true;
        }
    }
    false
}

pub(crate) fn validate_no_overlapping_paths<'a>(
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<(), Box<dyn Error>> {
    // フィールドパスの各セグメントは `[A-Za-z0-9_]` で、
    // セパレータ `.` (0x2E) はこれら全ての文字より小さくソートされるため、
    // ソート後に `P` の子孫パス群は `P` の直後に連続して並ぶ。
    // そのため隣接ペアだけを比較すれば重複と祖先/子孫関係を検出できる。
    let mut vec: Vec<&str> = paths.into_iter().collect();
    vec.sort();
    for pair in vec.windows(2) {
        if paths_overlap(pair[0], pair[1]) {
            return Err(format!("overlapping field paths: {} and {}", pair[0], pair[1]).into());
        }
    }
    Ok(())
}

/// Firestore の 1 セグメントの単純フィールド名
/// (`[A-Za-z_][A-Za-z0-9_]*`)かどうかを返す。
fn is_simple_field_name(field: &str) -> bool {
    let mut chars = field.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// フィールド名を Firestore API の field path 表現へ変換する。単純名だけを
/// quote せず、それ以外はバッククォートで囲み、内部のバッククォートと
/// バックスラッシュをエスケープする。
/// emulator でのみ使うため、通常ビルドの dead_code 警告を避ける。
/// 単体テストでも検証できるよう test でも有効化する。
#[cfg(any(test, feature = "emulator"))]
pub(crate) fn quote_field_name(field: &str) -> String {
    if is_simple_field_name(field) {
        return field.to_string();
    }

    let mut quoted = String::with_capacity(field.len() + 2);
    quoted.push('`');
    for ch in field.chars() {
        if matches!(ch, '`' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('`');
    quoted
}

/// write data を通常の値・transform・削除に分ける。update / merge では
/// Firestore と同じく「削除 → 通常値 → transform」の順に適用する。
#[derive(Debug)]
pub(crate) struct WriteValues {
    pub(crate) plain: BTreeMap<String, Value>,
    pub(crate) transforms: Vec<(String, Value)>,
    pub(crate) deletes: Vec<String>,
}

pub(crate) fn split_write_values(data: &BTreeMap<String, Value>) -> WriteValues {
    let mut plain = BTreeMap::new();
    let mut transforms = vec![];
    let mut deletes = vec![];
    for (key, value) in data {
        match value {
            Value::ArrayUnion(_)
            | Value::ArrayRemove(_)
            | Value::ServerTimestamp
            | Value::Increment(_) => transforms.push((key.clone(), value.clone())),
            Value::DeleteField => deletes.push(key.clone()),
            _ => {
                plain.insert(key.clone(), value.clone());
            }
        }
    }
    WriteValues {
        plain,
        transforms,
        deletes,
    }
}

/// センチネルは data_map の直下にだけ置ける。値の中の Map / Array を
/// 再帰的にたどり、ネストされた transform を両バックエンドで拒否する。
pub(crate) fn reject_nested_sentinels(value: &Value, nested: bool) -> Result<(), Box<dyn Error>> {
    if nested
        && matches!(
            value,
            Value::ArrayUnion(_)
                | Value::ArrayRemove(_)
                | Value::ServerTimestamp
                | Value::Increment(_)
                | Value::DeleteField
        )
    {
        return Err("field transforms cannot be nested".into());
    }
    match value {
        Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
            for item in items {
                reject_nested_sentinels(item, true)?;
            }
        }
        Value::Map(map) => {
            for item in map.values() {
                reject_nested_sentinels(item, true)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Firebase SDK 互換の merge `set` セマンティクスに合わせ、プレーンな入れ子
/// `Map` 値をリーフのフィールドパスへ展開する(#405)。トップレベル値が transform
/// / `DeleteField` / `Array` / 非 `Map` のときはそのまま残し、空の `Map` も
/// リーフとして保持する(その位置を `{}` に置き換える)。入れ子キーは単純名でなけれ
/// ばならず、違反した場合は `validate_field_path` と同じ形式のエラーを返す。
pub(crate) fn expand_merge_set_leaves(
    data: BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, Box<dyn Error>> {
    let mut out = BTreeMap::new();
    for (key, value) in data {
        expand_merge_set_into(&mut out, &key, value)?;
    }
    Ok(out)
}

fn expand_merge_set_into(
    out: &mut BTreeMap<String, Value>,
    path: &str,
    value: Value,
) -> Result<(), Box<dyn Error>> {
    match value {
        Value::Map(ref map) if !map.is_empty() => {
            // Transform sentinels inside a Map are rejected later by
            // `reject_nested_sentinels`; here we only expand plain Maps.
            let map = match value {
                Value::Map(m) => m,
                _ => unreachable!(),
            };
            for (child_key, child_value) in map.into_inner() {
                if !is_simple_field_name(&child_key) {
                    return Err(format!(
                        "invalid field path: {path}.{child_key} (segment {child_key:?} must match [A-Za-z_][A-Za-z0-9_]*)"
                    )
                    .into());
                }
                let child_path = format!("{path}.{child_key}");
                // Validate the expanded path at each step so it still fits
                // the shared field-path limits (length + 20-segment cap).
                // Reporting it here keeps the error inside the shared
                // validator path, where it is classified as a Runtime error.
                validate_field_path(&child_path)?;
                expand_merge_set_into(out, &child_path, child_value)?;
            }
        }
        other => {
            if out.insert(path.to_string(), other).is_some() {
                return Err(format!("merge set produced duplicate field path \"{path}\"").into());
            }
        }
    }
    Ok(())
}

/// update / merge set 共通の plan。plain と delete は mask に入るため互いに
/// overlap してはいけない。transform 同士も targets が曖昧になるため
/// overlap を拒否する。transform と mask の重なりは仕様 §6 の順序
/// (delete → plain → transform)を両 backend で適用するため許可し、
/// emulator 互換の parity テストで結果を確認する。
pub(crate) fn plan_update_writes(
    data: &BTreeMap<String, Value>,
) -> Result<WriteValues, Box<dyn Error>> {
    for key in data.keys() {
        validate_field_path(key)?;
    }

    let values = split_write_values(data);
    validate_no_overlapping_paths(
        values
            .deletes
            .iter()
            .map(String::as_str)
            .chain(values.plain.keys().map(String::as_str)),
    )?;
    validate_no_overlapping_paths(values.transforms.iter().map(|(path, _)| path.as_str()))?;
    // Keep the nested-sentinel rule in the shared plan so the emulator and
    // in-memory backend reject the same payload with the same message.
    for value in data.values() {
        reject_nested_sentinels(value, false)?;
    }
    Ok(values)
}

/// update / merge set のキーは `.` 区切りのフィールドパス(Firestore 準拠)。
/// 各セグメントは Firestore の単純フィールドパス文法
/// (`[A-Za-z_][A-Za-z0-9_]*`)に従うこと。バッククォートによるエスケープは
/// 非対応なので、バッククォートや空セグメントを含むキーはエラーにする。
/// セグメント数は Firestore と同じく最大 20 で、21 以上は両バックエンド共通の
/// エラーになる(#315)。
pub(crate) fn validate_field_path(key: &str) -> Result<(), Box<dyn Error>> {
    // Firestore の field path 上限は 1,500 UTF-8 バイト(クエリの field path と
    // update mask で共通)。セグメント単位の 1,500 バイト制限とは別に、`.`
    // 区切りのパス全体にも同じ上限を課す。
    if key.len() >= MAX_FIELD_PATH_BYTES {
        return Err(format!("property path is longer than {MAX_FIELD_PATH_BYTES} bytes.").into());
    }
    for (index, segment) in key.split('.').enumerate() {
        if index >= MAX_FIELD_PATH_SEGMENTS {
            return Err(format!(
                "invalid field path: {key} (field path must have at most {MAX_FIELD_PATH_SEGMENTS} segments)"
            )
            .into());
        }
        if !is_simple_field_name(segment) {
            return Err(format!(
                "invalid field path: {key} (segment {segment:?} must match [A-Za-z_][A-Za-z0-9_]*)"
            )
            .into());
        }
        // 単純フィールド名でも、Firestore の予約名(`__.*__`)やサイズ制限は
        // 適用される。update / merge set のパスではここでも検証する。
        validate_firestore_field_name(segment)?;
    }
    Ok(())
}

/// フィールドパスに沿って `map` に値を挿入する。中間の Map は必要なら作成し、
/// 中間が Map でなければエラーにする。
///
/// `validate_field_path` が通常は 20 セグメントに制限するが、検証を経ない
/// 呼び出しでもネイティブスタックを消費しないよう、再帰ではなくループで
/// たどる(#315)。
pub(crate) fn insert_at_field_path(
    map: &mut BTreeMap<String, Value>,
    segments: &[&str],
    value: Value,
) -> Result<(), Box<dyn Error>> {
    let Some((last, parents)) = segments.split_last() else {
        return Err("empty field path".into());
    };
    let mut current = map;
    for segment in parents {
        if !current.contains_key(*segment) {
            current.insert((*segment).to_string(), Value::from(BTreeMap::new()));
        }
        current = match current.get_mut(*segment).expect("just inserted or present") {
            Value::Map(inner) => inner.make_mut(),
            _ => {
                return Err(
                    format!("cannot update field path: field {segment:?} is not a map").into(),
                )
            }
        };
    }
    current.insert((*last).to_string(), value);
    Ok(())
}

/// フィールドパスでネストした値を削除する。パスが存在しなければ何もしない。
/// 中間が存在して Map でなければエラー(insert と同じ厳しさ)。
pub(crate) fn remove_at_field_path(
    map: &mut BTreeMap<String, Value>,
    segments: &[&str],
) -> Result<(), Box<dyn Error>> {
    let Some((first, rest)) = segments.split_first() else {
        return Err("empty field path".into());
    };
    if rest.is_empty() {
        map.remove(*first);
        return Ok(());
    }
    match map.get_mut(*first) {
        None => Ok(()),
        Some(Value::Map(inner)) => remove_at_field_path(inner.make_mut(), rest),
        Some(_) => Err(format!("cannot update field path: field {first:?} is not a map").into()),
    }
}

#[derive(Debug, Clone)]
pub enum WriteOp {
    Set {
        path: String,
        data: BTreeMap<String, Value>,
        merge: bool,
    },
    Update {
        path: String,
        data: BTreeMap<String, Value>,
    },
    Delete {
        path: String,
    },
}

/// クエリ候補: フィルタに一致した (相対ドキュメントパス, フィールド) の列。
/// 順序・offset/limit と結果行への `__name__` 付与は未適用(runtime が行う)。
/// `run_query` は順序付けしない互換パスでもある。ただし `__name__` を対象と
/// する filter 自体は backend の共有 matcher が相対パスに対して評価する。
pub type QueryCandidates = Vec<(String, BTreeMap<String, Value>)>;

/// Marker error used when a backend would materialize more query candidates
/// than the runtime's query budget permits.
///
/// A distinct type (rather than a formatted `String`) lets the runtime tell a
/// budget failure apart from a genuine backend failure, so it can record the
/// budget that was hit and still report the failure as a *runtime* error with a
/// source position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueryResultLimitExceeded {
    pub(crate) max_results: usize,
}

impl fmt::Display for QueryResultLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "query result limit exceeded (max {})", self.max_results)
    }
}

impl Error for QueryResultLimitExceeded {}

/// Error used when a backend would materialize more query candidates than
/// the runtime's query budget permits.
pub(crate) fn query_result_limit_error(max_results: usize) -> Box<dyn Error> {
    Box::new(QueryResultLimitExceeded { max_results })
}

/// Reject a count that exceeds the query-result budget.
///
/// Used by the emulator's aggregation path: when no `order_by` is set and
/// every filter is server-safe, the server returns the filter-match count
/// and this helper applies the budget to it (spec §7 / §13).
#[cfg(feature = "emulator")]
pub(crate) fn bounded_count_result(count: i64, max_results: usize) -> Result<i64, Box<dyn Error>> {
    let scanned = usize::try_from(count).map_err(|_| "query count overflow")?;
    if scanned > max_results {
        return Err(query_result_limit_error(max_results));
    }
    Ok(count)
}

/// クエリの決定的な順序とページングを候補へ適用する。
/// バックエンドが page 全体を処理できない場合の安全なフォールバックでも使う。
pub(crate) fn apply_query_shape(
    mut rows: QueryCandidates,
    query: &QueryRef,
    order_by: &[(QueryFieldPath, Direction)],
) -> QueryCandidates {
    if order_by.is_empty() {
        rows.sort_by(|a, b| a.0.cmp(&b.0));
    } else {
        rows.retain(|(_, doc)| candidate_has_order_fields(doc, order_by));
        rows.sort_by(|a, b| compare_query_candidates(&a.0, &a.1, &b.0, &b.1, order_by));
    }
    let skip = query.offset.unwrap_or(0);
    let mut rows = rows.into_iter().skip(skip).collect::<Vec<_>>();
    if let Some(limit) = query.limit {
        rows.truncate(limit);
    }
    rows
}

/// `order_by` の field path を 1 回だけ parse する。
///
/// 正規化済みの spelling(`` `a-b` `` など)をそのまま document に探すと
/// 見つからない。in-memory の参照解決と emulator の wire 表現を同じ
/// field path 定義で扱うために、parse 済みの path を使う。
pub(crate) fn parse_order_by(
    query: &QueryRef,
) -> Result<Vec<(QueryFieldPath, Direction)>, Box<dyn Error>> {
    query
        .order_by
        .iter()
        .map(|(field, direction)| Ok((parse_query_field_path(field)?, *direction)))
        .collect()
}

/// 注文対象を持つ候補だけを順序付け・ページング対象へ残す。
pub(crate) fn candidate_has_order_fields(
    doc: &BTreeMap<String, Value>,
    order_by: &[(QueryFieldPath, Direction)],
) -> bool {
    order_by
        .iter()
        .all(|(field, _)| field.is_document_id() || field.lookup(doc).is_some())
}

/// 共通比較器で 2 候補を比較する。
/// 値が同じ場合は常に相対ドキュメントパスの昇順で決める。
pub(crate) fn compare_query_candidates(
    a_path: &str,
    a_doc: &BTreeMap<String, Value>,
    b_path: &str,
    b_doc: &BTreeMap<String, Value>,
    order_by: &[(QueryFieldPath, Direction)],
) -> Ordering {
    for (field, direction) in order_by {
        let mut ordering = if field.is_document_id() {
            a_path.cmp(b_path)
        } else {
            let (Some(a), Some(b)) = (field.lookup(a_doc), field.lookup(b_doc)) else {
                debug_assert!(
                    false,
                    "candidates missing order fields are filtered before sorting"
                );
                return a_path.cmp(b_path);
            };
            a.cmp_for_order(b)
        };
        if *direction == Direction::Desc {
            ordering = ordering.reverse();
        }
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    a_path.cmp(b_path)
}

/// A query after its parts have been checked. Every query method starts with
/// one, so all of them refuse the same queries and select the same documents:
/// the rules of the server are not used, they differ for `null`, for values of
/// different types, and for values that Flare cannot represent.
pub(crate) struct PreparedQuery<'a> {
    query: &'a QueryRef,
    filters: Vec<PreparedFilter>,
    order_by: Vec<(QueryFieldPath, Direction)>,
}

struct PreparedFilter {
    field: QueryFieldPath,
    op: QueryOp,
    operand: Value,
}

impl PreparedFilter {
    fn new(filter: &QueryFilter) -> Result<Self, Box<dyn Error>> {
        let field = QueryFieldPath::parse(&filter.field)?;
        let operand = match field.is_document_id() {
            true => normalize_document_id_filter_value(&filter.value),
            false => filter.value.clone(),
        };
        Ok(Self {
            field,
            op: filter.op,
            operand,
        })
    }

    /// Whether the filter selects a document with this `value` in the field.
    /// No filter selects a document without the field.
    fn selects(&self, value: &Value) -> bool {
        fn items(value: &Value) -> &[Value] {
            match value {
                Value::Array(items) => items,
                _ => &[],
            }
        }
        let operand = &self.operand;
        let compares =
            |accept: fn(Ordering) -> bool| value.cmp_for_where(operand).is_some_and(accept);
        match self.op {
            QueryOp::Eq => value == operand,
            QueryOp::Ne => value != operand,
            QueryOp::Gt => compares(Ordering::is_gt),
            QueryOp::Ge => compares(Ordering::is_ge),
            QueryOp::Lt => compares(Ordering::is_lt),
            QueryOp::Le => compares(Ordering::is_le),
            QueryOp::In => items(operand).contains(value),
            QueryOp::NotIn => !items(operand)
                .iter()
                .any(|item| item == value || *item == Value::Nil),
            QueryOp::ArrayContains => items(value).contains(operand),
            QueryOp::ArrayContainsAny => items(value)
                .iter()
                .any(|item| items(operand).contains(item)),
        }
    }
}

impl<'a> PreparedQuery<'a> {
    pub(crate) fn new(query: &'a QueryRef) -> Result<Self, Box<dyn Error>> {
        validate_query_filters(&query.filters)?;
        let filters = query.filters.iter().map(PreparedFilter::new);
        let order_by = query
            .order_by
            .iter()
            .map(|(field, direction)| Ok((QueryFieldPath::parse(field)?, *direction)));
        Ok(Self {
            query,
            filters: filters.collect::<Result<_, _>>()?,
            order_by: order_by.collect::<Result<_, Box<dyn Error>>>()?,
        })
    }

    /// Whether a document with this path is in the collection, or in one of
    /// the collection group.
    pub(crate) fn covers(&self, path: &str) -> bool {
        let (collection, _) = path.rsplit_once('/').unwrap_or_default();
        match &self.query.source {
            QuerySource::Collection(source) => collection == source,
            QuerySource::CollectionGroup(id) => collection.rsplit('/').next() == Some(id),
        }
    }

    /// Whether the filters select a document.
    pub(crate) fn matches(&self, path: &str, fields: &BTreeMap<String, Value>) -> bool {
        self.filters.iter().all(|filter| {
            if filter.field.is_document_id() {
                return filter.selects(&Value::from(path));
            }
            let value = filter.field.lookup(fields);
            value.is_some_and(|value| filter.selects(value))
        })
    }

    /// `order_by` also selects: a document without one of its fields has no
    /// place in the order.
    pub(crate) fn has_order_fields(&self, fields: &BTreeMap<String, Value>) -> bool {
        self.order_by
            .iter()
            .all(|(field, _)| field.is_document_id() || field.lookup(fields).is_some())
    }

    /// Documents that are equal in every field of `order_by` are in the order
    /// of their paths.
    fn compare(
        &self,
        (left_path, left): (&str, &BTreeMap<String, Value>),
        (right_path, right): (&str, &BTreeMap<String, Value>),
    ) -> Ordering {
        let by_path = left_path.cmp(right_path);
        for (field, direction) in &self.order_by {
            let ordering = match (field.lookup(left), field.lookup(right)) {
                _ if field.is_document_id() => by_path,
                (Some(left), Some(right)) => left.cmp_for_order(right),
                _ => unreachable!("a document without the field was not dropped"),
            };
            match direction {
                _ if ordering.is_eq() => {}
                Direction::Asc => return ordering,
                Direction::Desc => return ordering.reverse(),
            }
        }
        by_path
    }

    /// How many of `matches` the script would get without `offset` and
    /// `limit`.
    pub(crate) fn count<'f>(
        &self,
        matches: impl IntoIterator<Item = &'f BTreeMap<String, Value>>,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        within_budget(matches, max_results).try_fold(0, |count, fields| {
            Ok(count + i64::from(self.has_order_fields(fields?)))
        })
    }

    /// The documents of `matches` that the script gets.
    pub(crate) fn page<P, D>(&self, mut matches: Vec<(P, D)>) -> Vec<(P, D)>
    where
        P: Borrow<String>,
        D: Borrow<BTreeMap<String, Value>>,
    {
        matches.retain(|(_, fields)| self.has_order_fields(fields.borrow()));
        matches.sort_by(|left, right| {
            self.compare(
                (left.0.borrow(), left.1.borrow()),
                (right.0.borrow(), right.1.borrow()),
            )
        });
        let page = matches.into_iter().skip(self.query.offset.unwrap_or(0));
        page.take(self.query.limit.unwrap_or(usize::MAX)).collect()
    }
}

/// All of `matches`, unless there are more than `max_results`: the first one
/// too many is an error, and none is asked for after it.
pub(crate) fn within_budget<T>(
    matches: impl IntoIterator<Item = T>,
    max_results: usize,
) -> impl Iterator<Item = Result<T, Box<dyn Error>>> {
    matches
        .into_iter()
        .enumerate()
        .map(move |(index, matched)| match index < max_results {
            true => Ok(matched),
            false => Err(query_result_limit_error(max_results)),
        })
}

pub trait Firestore {
    fn is_available(&self) -> bool {
        true
    }

    fn get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>>;
    /// Apply writes atomically: either all writes persist or none do.
    /// All `ServerTimestamp` sentinels in this call use one request time.
    ///
    /// Ordinary `apply` is independent of an open transaction. A successful
    /// `apply` persists immediately and must survive a later
    /// [`commit_transaction`](Self::commit_transaction) or
    /// [`abort_transaction`](Self::abort_transaction) for that transaction.
    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>>;
    /// Returns filter-matching candidates as (relative path, document fields).
    /// Ordering, offset, and limit are NOT applied here. This method remains the
    /// unshaped compatibility path for Firestore implementations. Ordering,
    /// offset/limit, and insertion of the synthetic `__name__` field are
    /// applied by the runtime; a filter on `__name__` itself is evaluated
    /// against the relative path by the shared backend matcher (spec §7).
    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>>;

    /// Returns only the documents selected by the query's order, offset, and
    /// limit. Backends may implement this without cloning/materializing full
    /// document payloads for rows outside the page. The default is a safe client
    /// fallback over [`Firestore::run_query`].
    fn run_query_page(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        let order_by = parse_order_by(query)?;
        Ok(apply_query_shape(self.run_query(query)?, query, &order_by))
    }

    /// Counts all documents matching the filters, ignoring offset and limit.
    /// Backends may count without returning document payloads. The default is
    /// a safe fallback over [`Firestore::run_query`].
    ///
    /// The returned count only includes documents that also carry every
    /// `order_by` field (its implicit existence filter; spec §7). The built-in
    /// in-memory and emulator backends share this contract so a custom backend
    /// that relies on the default never disagrees with them (#560).
    fn count_query(&self, query: &QueryRef) -> Result<i64, Box<dyn Error>> {
        let rows = self.run_query(query)?;
        let order_by = parse_order_by(query)?;
        let count = rows
            .iter()
            .filter(|(_, doc)| candidate_has_order_fields(doc, &order_by))
            .count();
        i64::try_from(count).map_err(|_| "query count overflow".into())
    }

    /// Counts matching documents without scanning more than `max_results`
    /// candidates.
    ///
    /// The budget is consumed by every filter-matching candidate (before the
    /// `order_by` existence filter), and the returned count is the subset that
    /// also has every `order_by` field. Unpaged `get().len() == count()`
    /// therefore holds whenever both finish within budget (#560).
    ///
    /// The count itself never reaches the script, so the budget bounds the
    /// candidates the backend walks, not the returned value. The default is a
    /// compatibility fallback over [`Firestore::run_query`]: it enforces the
    /// budget on the filter matches before order shaping. Backends that can
    /// bound their own scan (the built-in in-memory and emulator
    /// implementations do) must override this and return the normal
    /// `query result limit exceeded (max N)` error as soon as `max_results + 1`
    /// matching candidates are found, so counting cannot materialize the full
    /// collection.
    fn count_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        let rows = self.run_query(query)?;
        if rows.len() > max_results {
            return Err(query_result_limit_error(max_results));
        }
        let order_by = parse_order_by(query)?;
        let count = rows
            .iter()
            .filter(|(_, doc)| candidate_has_order_fields(doc, &order_by))
            .count();
        i64::try_from(count).map_err(|_| "query count overflow".into())
    }

    /// Run a query while refusing to return more than `max_results` matching
    /// candidates.
    ///
    /// The default is a compatibility fallback: it delegates to `run_query`,
    /// rejects an oversized candidate set, then applies the same order,
    /// offset, and limit shaping as [`Firestore::run_query_page`]. Existing
    /// third-party implementations of [`Firestore`] keep compiling. That
    /// bounds the value handed to the runtime, but *not* peak memory during
    /// collection. A backend that must bound memory has to override this and
    /// stop before the first extra candidate is materialized.
    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        let rows = self.run_query(query)?;
        if rows.len() > max_results {
            return Err(query_result_limit_error(max_results));
        }
        let order_by = parse_order_by(query)?;
        Ok(apply_query_shape(rows, query, &order_by))
    }

    /// Configure a per-call timeout for backends that support one.
    ///
    /// The default is intentionally a no-op so existing third-party
    /// implementations remain source-compatible. Such an implementation
    /// cannot be forcibly interrupted by a synchronous trait call; it should
    /// override this hook when it has a cancellable I/O path. The built-in
    /// emulator overrides it and applies the deadline to every RPC.
    fn set_timeout(&mut self, _timeout: Option<std::time::Duration>) {}

    /// Configure the maximum `Value` nesting depth this backend may recurse
    /// through while encoding or decoding.
    ///
    /// Backends that convert values recursively (the built-in emulator codec)
    /// must bound that recursion, otherwise a deeply nested document overflows
    /// the native stack before the runtime can inspect the result. The default
    /// is a no-op for source compatibility.
    fn set_max_value_depth(&mut self, _max_depth: usize) {}

    /// Count what this backend keeps in memory in `_budget` from now on.
    ///
    /// The runtime attaches one budget to both in-memory stores, so the
    /// documented ceiling covers them together. Remote backends answer to the
    /// server's quota instead and keep this no-op.
    fn set_shared_memory_budget(&mut self, _budget: crate::limits::SharedByteBudget) {}

    /// Whether this backend actually enforces the configured timeout.
    ///
    /// This is a capability query, not another limit. It lets embedders
    /// distinguish the built-in adapter from a legacy synchronous backend
    /// that must retain the compatibility no-op above.
    fn supports_backend_timeout(&self) -> bool {
        false
    }

    /// Open a transaction. [`transaction_get`](Self::transaction_get) reads
    /// the begin-time snapshot. Ordinary [`apply`](Self::apply) may still run
    /// while the transaction is open; accepted ordinary writes are not rolled
    /// back by commit or abort.
    fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>>;
    fn transaction_get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>>;
    /// Commit transaction writes atomically onto the current store. An empty
    /// write list closes the transaction without changing the store. A failed
    /// preparation or commit must leave the transaction available to
    /// `abort_transaction`; a successful commit closes it. All
    /// `ServerTimestamp` sentinels in this call use the one request time of
    /// this commit. Accepted ordinary [`apply`](Self::apply) writes from while
    /// the transaction was open must still be visible after a successful
    /// commit.
    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>>;
    /// Rollback an open transaction. Idempotent: succeeds when no
    /// transaction is open. A failed rollback must leave the transaction
    /// available for a retry; a successful rollback closes it. Failures are
    /// returned so callers can decide; `Runtime` ignores them to preserve
    /// the original block or commit error. Accepted ordinary
    /// [`apply`](Self::apply) writes are not undone.
    fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>>;
}

impl<T: Firestore + ?Sized> Firestore for Box<T> {
    fn is_available(&self) -> bool {
        (**self).is_available()
    }
    fn get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>> {
        (**self).get(path)
    }
    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        (**self).apply(writes)
    }
    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        (**self).run_query(query)
    }
    fn run_query_page(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        (**self).run_query_page(query)
    }
    fn count_query(&self, query: &QueryRef) -> Result<i64, Box<dyn Error>> {
        (**self).count_query(query)
    }
    fn count_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        (**self).count_query_bounded(query, max_results)
    }
    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        (**self).run_query_bounded(query, max_results)
    }
    fn set_timeout(&mut self, timeout: Option<std::time::Duration>) {
        (**self).set_timeout(timeout)
    }
    fn set_max_value_depth(&mut self, max_depth: usize) {
        (**self).set_max_value_depth(max_depth)
    }
    fn set_shared_memory_budget(&mut self, budget: crate::limits::SharedByteBudget) {
        (**self).set_shared_memory_budget(budget)
    }
    fn supports_backend_timeout(&self) -> bool {
        (**self).supports_backend_timeout()
    }
    fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        (**self).begin_transaction()
    }
    fn transaction_get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>> {
        (**self).transaction_get(path)
    }
    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        (**self).commit_transaction(writes)
    }
    fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        (**self).abort_transaction()
    }
}

impl<T: Firestore + ?Sized> Firestore for &mut T {
    fn is_available(&self) -> bool {
        (**self).is_available()
    }
    fn get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>> {
        (**self).get(path)
    }
    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        (**self).apply(writes)
    }
    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        (**self).run_query(query)
    }
    fn run_query_page(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        (**self).run_query_page(query)
    }
    fn count_query(&self, query: &QueryRef) -> Result<i64, Box<dyn Error>> {
        (**self).count_query(query)
    }
    fn count_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        (**self).count_query_bounded(query, max_results)
    }
    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        (**self).run_query_bounded(query, max_results)
    }
    fn set_timeout(&mut self, timeout: Option<std::time::Duration>) {
        (**self).set_timeout(timeout)
    }
    fn set_max_value_depth(&mut self, max_depth: usize) {
        (**self).set_max_value_depth(max_depth)
    }
    fn set_shared_memory_budget(&mut self, budget: crate::limits::SharedByteBudget) {
        (**self).set_shared_memory_budget(budget)
    }
    fn supports_backend_timeout(&self) -> bool {
        (**self).supports_backend_timeout()
    }
    fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        (**self).begin_transaction()
    }
    fn transaction_get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>> {
        (**self).transaction_get(path)
    }
    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        (**self).commit_transaction(writes)
    }
    fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        (**self).abort_transaction()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_field_path_normalizes_simple_quoted_and_nested_segments() {
        assert_eq!(
            normalize_query_field_path("profile.age").unwrap(),
            "profile.age"
        );
        assert_eq!(
            normalize_query_field_path("`profile.name`").unwrap(),
            "`profile.name`"
        );
        assert_eq!(normalize_query_field_path("a-b").unwrap(), "`a-b`");
        assert_eq!(normalize_query_field_path("`a\\`b`").unwrap(), "`a\\`b`");
    }

    #[test]
    fn query_field_path_rejects_empty_and_malformed_segments() {
        for path in ["", ".a", "a.", "a..b", "`a", "a`b", "`a`b"] {
            let err = normalize_query_field_path(path).unwrap_err();
            assert!(
                format!("{err}").contains("invalid field path"),
                "{path}: {err}"
            );
        }
    }

    #[test]
    fn document_name_filters_reject_non_reference_values() {
        // in-memory は「一致なし」で終わるが、emulator は Firestore が
        // document-key フィルタを拒否する。実行前に同じエラーで止める。
        let bad = Value::Int(1);
        for filter in [
            QueryFilter {
                field: "__name__".to_string(),
                op: QueryOp::Eq,
                value: bad.clone(),
            },
            QueryFilter {
                field: "__name__".to_string(),
                op: QueryOp::In,
                value: Value::from(vec![Value::from("users/a"), bad.clone()]),
            },
            QueryFilter {
                field: "__name__".to_string(),
                op: QueryOp::Ne,
                value: Value::Nil,
            },
        ] {
            let err = validate_query_filters(std::slice::from_ref(&filter)).unwrap_err();
            assert!(
                format!("{err}").contains("requires a document path string or doc()"),
                "{err}"
            );
        }
    }

    #[test]
    fn document_name_filter_paths_use_document_id_size_rules() {
        // パス全体が 1,500 バイトを超えていても、各 ID が範囲内なら有効な
        // reference なので、indexed string の上限では拒否しない。
        // 39 collection + 1 document で document path の偶数セグメント要件を満たす。
        let deep = (0..39)
            .map(|index| format!("c{index}"))
            .collect::<Vec<_>>()
            .join("/");
        let long_id = "x".repeat(MAX_FIELD_NAME_BYTES);
        let valid = format!("{deep}/{long_id}");
        assert!(
            valid.len() >= 1500,
            "fixture should exceed the string bound"
        );
        let filter = QueryFilter {
            field: "__name__".to_string(),
            op: QueryOp::Eq,
            value: Value::from(valid),
        };
        validate_query_filters(std::slice::from_ref(&filter)).unwrap();

        // 1 ID だけ上限を超える reference は拒否する。拒否理由は `doc()` /
        // `get()` / write と同じ共有规则的文言になる。
        let filter = QueryFilter {
            field: "__name__".to_string(),
            op: QueryOp::Eq,
            value: Value::from(format!("{deep}/{}", "y".repeat(MAX_FIELD_NAME_BYTES + 1))),
        };
        let err = validate_query_filters(std::slice::from_ref(&filter)).unwrap_err();
        assert!(
            format!("{err}").contains("must be at most 1,500 UTF-8 bytes"),
            "{err}"
        );
    }

    #[test]
    fn document_name_filter_paths_follow_the_shared_path_rules() {
        let accept = |path: &str| {
            let filter = QueryFilter {
                field: "__name__".to_string(),
                op: QueryOp::Eq,
                value: Value::from(path),
            };
            validate_query_filters(std::slice::from_ref(&filter))
        };
        // Datastore 由来の数値 ID は `set` / `get` / `doc()` が受け付ける
        // 既存参照なので、name フィルタも同じく通す。
        accept("users/__id123__").unwrap();
        // collection セグメントも同じ規則で検査する(片側だけ検査すると
        // `doc()` では通らない path が name フィルタだけ通ってしまう)。
        for reserved in [
            "__meta__/1",
            "users/1/__name__",
            "users/1/__id1__",
            "users/1/.",
            "users/1/..",
            "users//1",
            "users",
        ] {
            assert!(
                accept(reserved).is_err(),
                "expected {reserved:?} to be rejected"
            );
        }
    }

    #[test]
    fn document_name_is_a_distinct_query_path() {
        let path = parse_query_field_path("__name__").unwrap();
        assert!(path.is_document_id());
        assert_eq!(path.wire(), "__name__");
        assert!(parse_query_field_path("profile.__name__").is_err());
        assert!(parse_query_field_path("`__name__`").is_err());
    }
    use crate::value::QuerySource;

    struct FallbackFirestore;

    impl Firestore for FallbackFirestore {
        fn get(&self, _path: &str) -> Result<Option<Value>, Box<dyn Error>> {
            Ok(None)
        }

        fn apply(&mut self, _writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
            Ok(())
        }

        fn run_query(&self, _query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
            Ok(vec![
                (
                    "users/b".to_string(),
                    BTreeMap::from([("ord".to_string(), Value::Int(1))]),
                ),
                (
                    "users/c".to_string(),
                    BTreeMap::from([("ord".to_string(), Value::Int(2))]),
                ),
                (
                    "users/a".to_string(),
                    BTreeMap::from([("ord".to_string(), Value::Int(1))]),
                ),
            ])
        }

        fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
            Ok(())
        }

        fn transaction_get(&self, _path: &str) -> Result<Option<Value>, Box<dyn Error>> {
            Ok(None)
        }

        fn commit_transaction(&mut self, _writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
            Ok(())
        }

        fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
    }

    #[test]
    fn value_validator_rejects_only_directly_nested_arrays() {
        let direct = Value::from(vec![Value::from(vec![Value::Int(1)])]);
        let err = validate_firestore_value(&direct).unwrap_err();
        assert!(format!("{err}").contains("Nested arrays"));

        // A map between two arrays makes the second array an indirect child.
        let indirect = Value::from(vec![Value::from(BTreeMap::from([(
            "values".to_string(),
            Value::from(vec![Value::Int(1), Value::Int(2)]),
        )]))]);
        assert!(validate_firestore_value(&indirect).is_ok());
    }

    #[test]
    fn field_name_validator_checks_empty_and_reserved_names_recursively() {
        for (name, expected) in [
            ("", "empty string"),
            ("__name__", "reserved"),
            ("__reserved__", "reserved"),
        ] {
            let value = Value::from(BTreeMap::from([(name.to_string(), Value::Int(1))]));
            let err = validate_firestore_value(&value).unwrap_err();
            assert!(format!("{err}").contains(expected), "{err}");
        }

        let nested = Value::from(BTreeMap::from([(
            "outer".to_string(),
            Value::from(vec![Value::from(BTreeMap::from([(
                "__name__".to_string(),
                Value::Int(1),
            )]))]),
        )]));
        let err = validate_firestore_value(&nested).unwrap_err();
        assert!(format!("{err}").contains("reserved"), "{err}");

        let valid_nested = Value::from(BTreeMap::from([(
            "outer".to_string(),
            Value::from(vec![Value::from(BTreeMap::from([(
                "values".to_string(),
                Value::from(vec![Value::Int(1)]),
            )]))]),
        )]));
        assert!(validate_firestore_value(&valid_nested).is_ok());
    }

    #[test]
    fn writable_check_rejects_non_writable_transform_elements() {
        // array_union / array_remove の要素も保存対象になるため、書き込み
        // 不可な値はここで拒否する。検証しないと in-memory が保存できた値を
        // emulator が encode 時に拒否し、挙動が割れる。DocRef は in-memory が
        // 直接保持するため許可する(emulator の write codec が拒否する)。
        let fields = BTreeMap::from([(
            "values".to_string(),
            Value::ArrayRemove(vec![Value::Opaque("Double(1.5)".to_string())].into()),
        )]);
        let err = validate_firestore_fields(&fields).unwrap_err();
        assert!(
            format!("{err}").contains("unsupported value in write"),
            "{err}"
        );
        let fields = BTreeMap::from([(
            "values".to_string(),
            Value::ArrayUnion(
                vec![Value::DocRef(crate::value::DocRef {
                    path: "users/1".to_string(),
                })]
                .into(),
            ),
        )]);
        assert!(validate_firestore_fields(&fields).is_ok());
        // Bytes は第一級の保存可能値。transform 要素でも許可する。
        let fields = BTreeMap::from([(
            "values".to_string(),
            Value::ArrayUnion(vec![Value::Bytes(vec![1, 2].into())].into()),
        )]);
        assert!(validate_firestore_fields(&fields).is_ok());
    }

    #[test]
    fn legacy_datastore_numeric_field_names_are_accepted() {
        let fields = BTreeMap::from([("__id123__".to_string(), Value::Int(1))]);
        assert!(validate_firestore_fields(&fields).is_ok());
        let fields = BTreeMap::from([("__reserved__".to_string(), Value::Int(1))]);
        let err = validate_firestore_fields(&fields).unwrap_err();
        assert!(format!("{err}").contains("reserved"), "{err}");
    }

    #[test]
    fn transform_arguments_use_array_aware_validation() {
        let fields = BTreeMap::from([(
            "values".to_string(),
            Value::ArrayUnion(vec![Value::from(vec![Value::Int(1)])].into()),
        )]);
        let err = validate_firestore_fields(&fields).unwrap_err();
        assert!(format!("{err}").contains("Nested arrays"), "{err}");

        let valid = BTreeMap::from([(
            "values".to_string(),
            Value::ArrayUnion(
                vec![Value::from(BTreeMap::from([(
                    "items".to_string(),
                    Value::from(vec![Value::Int(1)]),
                )]))]
                .into(),
            ),
        )]);
        assert!(validate_firestore_fields(&valid).is_ok());
    }

    fn nested_map(levels: usize) -> Value {
        let mut value = Value::Int(1);
        for _ in 0..levels {
            value = Value::from(BTreeMap::from([("a".to_string(), value)]));
        }
        value
    }

    #[test]
    fn value_size_limit_is_inclusive_and_byte_based() {
        for value in [
            Value::from("x".repeat(MAX_VALUE_BYTES)),
            Value::Bytes(vec![0; MAX_VALUE_BYTES].into()),
        ] {
            let fields = BTreeMap::from([("payload".to_string(), value)]);
            assert!(validate_firestore_fields(&fields).is_ok());
        }

        for value in [
            Value::from("x".repeat(MAX_VALUE_BYTES + 1)),
            Value::Bytes(vec![0; MAX_VALUE_BYTES + 1].into()),
            // 文字数ではなく UTF-8 バイト数で判定する。
            Value::from("界".repeat(MAX_VALUE_BYTES / 3 + 1)),
        ] {
            let fields = BTreeMap::from([("payload".to_string(), value)]);
            let err = validate_firestore_fields(&fields).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "The value of property \"payload\" is longer than {MAX_VALUE_BYTES} bytes."
                )
            );
        }
    }

    #[test]
    fn entity_size_limit_is_inclusive() {
        // 1 + 600,000 + 1 + 448,574 = 1,048,576 (ちょうど上限)。
        let at_limit = BTreeMap::from([
            ("a".to_string(), Value::from("x".repeat(600_000))),
            (
                "b".to_string(),
                Value::from("y".repeat(MAX_ENTITY_BYTES - 600_000 - 2)),
            ),
        ]);
        assert!(validate_firestore_fields(&at_limit).is_ok());

        let over = BTreeMap::from([
            ("a".to_string(), Value::from("x".repeat(600_000))),
            (
                "b".to_string(),
                Value::from("y".repeat(MAX_ENTITY_BYTES - 600_000 - 1)),
            ),
        ]);
        let err = validate_firestore_fields(&over).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("maximum entity size is {MAX_ENTITY_BYTES} bytes")
        );
    }

    #[test]
    fn map_nesting_limit_is_twenty_levels() {
        let at_limit = BTreeMap::from([("root".to_string(), nested_map(MAX_MAP_NESTING_LEVELS))]);
        assert!(validate_firestore_fields(&at_limit).is_ok());

        let over = BTreeMap::from([("root".to_string(), nested_map(MAX_MAP_NESTING_LEVELS + 1))]);
        let err = validate_firestore_fields(&over).unwrap_err();
        // emulator と同じく document 直下の field 名を報告する。
        assert_eq!(
            err.to_string(),
            "Property root contains an invalid nested entity."
        );

        // Array は Map のネスト段数に数えない(Array -> Map 1 段目)。
        let through_array = Value::from(vec![nested_map(MAX_MAP_NESTING_LEVELS)]);
        assert!(validate_firestore_value(&through_array).is_ok());
    }

    #[test]
    fn dotted_update_and_merge_keys_account_for_target_depth() {
        let data = |levels: usize| BTreeMap::from([("p.q".to_string(), nested_map(levels))]);

        // `update` の "p.q" の値は展開されず document の 2 段目に置かれる。
        // 19 段の値なら最深部はちょうど 20 段目で許可される。
        let update_at_limit = MAX_MAP_NESTING_LEVELS - 1;
        assert!(validate_write_op(&WriteOp::Update {
            path: "users/u".to_string(),
            data: data(update_at_limit),
        })
        .is_ok());

        // merge set は入れ子の Map をリーフの field path へ展開する (#405)。
        // dotted key `p.q` + 18 段 = 20 セグメントが境界で、19 段なら 21
        // セグメントになり validate_field_path が拒否する。
        let merge_at_limit = MAX_MAP_NESTING_LEVELS - 2;
        assert!(validate_write_op(&WriteOp::Set {
            path: "users/u".to_string(),
            data: data(merge_at_limit),
            merge: true,
        })
        .is_ok());
        let err = validate_write_op(&WriteOp::Set {
            path: "users/u".to_string(),
            data: data(merge_at_limit + 1),
            merge: true,
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("field path must have at most"),
            "{err}"
        );

        // 20 段の値は update でも 21 段目になるため dotted key では迂回できない。
        let err = validate_write_op(&WriteOp::Update {
            path: "users/u".to_string(),
            data: data(MAX_MAP_NESTING_LEVELS),
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Property p contains an invalid nested entity."
        );

        // replacement set の "p.q" はリテラルのフィールド名なので、値の Map は
        // document 直下の 1 段目から数える。20 段でも許可される。
        assert!(validate_write_op(&WriteOp::Set {
            path: "users/u".to_string(),
            data: data(MAX_MAP_NESTING_LEVELS),
            merge: false,
        })
        .is_ok());
    }

    #[test]
    fn merged_document_depth_is_rechecked() {
        let at_limit = BTreeMap::from([("p".to_string(), nested_map(MAX_MAP_NESTING_LEVELS))]);
        assert!(validate_firestore_document_depth(&at_limit).is_ok());

        let over = BTreeMap::from([("p".to_string(), nested_map(MAX_MAP_NESTING_LEVELS + 1))]);
        let err = validate_firestore_document_depth(&over).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Property p contains an invalid nested entity."
        );
    }

    #[test]
    fn timestamp_write_range_matches_firestore() {
        for seconds in [MIN_TIMESTAMP_SECONDS, MAX_TIMESTAMP_SECONDS, 0] {
            let fields =
                BTreeMap::from([("t".to_string(), Value::Timestamp(Timestamp { seconds }))]);
            assert!(validate_firestore_fields(&fields).is_ok());
        }

        for seconds in [
            MIN_TIMESTAMP_SECONDS - 1,
            MAX_TIMESTAMP_SECONDS + 1,
            i64::MAX,
            i64::MIN,
        ] {
            let fields =
                BTreeMap::from([("t".to_string(), Value::Timestamp(Timestamp { seconds }))]);
            let err = validate_firestore_fields(&fields).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Timestamp seconds exceeds limit for field \"t\"."
            );
        }
    }

    #[test]
    fn field_path_limit_matches_the_emulator_boundary() {
        // emulator は 1,500 バイトの path も拒否し、1,499 バイトまでは受け付ける。
        assert!(normalize_query_field_path(&"x".repeat(MAX_FIELD_PATH_BYTES - 1)).is_ok());
        for length in [MAX_FIELD_PATH_BYTES, MAX_FIELD_PATH_BYTES + 1] {
            let err = normalize_query_field_path(&"x".repeat(length)).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("property path is longer than {MAX_FIELD_PATH_BYTES} bytes.")
            );
        }

        // update / merge set の field path も同じ上限を共有する。
        assert!(validate_field_path(&"x".repeat(MAX_FIELD_PATH_BYTES - 1)).is_ok());
        for length in [MAX_FIELD_PATH_BYTES, MAX_FIELD_PATH_BYTES + 1] {
            let err = validate_field_path(&"x".repeat(length)).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("property path is longer than {MAX_FIELD_PATH_BYTES} bytes.")
            );
        }
    }

    #[test]
    fn document_path_element_limit_is_100_pairs() {
        assert!(validate_document_path_elements(MAX_DOCUMENT_PATH_ELEMENTS).is_ok());
        let err = validate_document_path_elements(MAX_DOCUMENT_PATH_ELEMENTS + 1).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("Key path is too long. Cannot exceed {MAX_DOCUMENT_PATH_ELEMENTS} elements.")
        );
    }

    #[test]
    fn query_filter_timestamps_use_the_write_range() {
        let filter = QueryFilter {
            field: "t".to_string(),
            op: QueryOp::Eq,
            value: Value::Timestamp(Timestamp { seconds: i64::MAX }),
        };
        let err = validate_query_filters(std::slice::from_ref(&filter)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Timestamp seconds exceeds limit for field \"t\"."
        );

        let filter = QueryFilter {
            field: "t".to_string(),
            op: QueryOp::Eq,
            value: Value::Timestamp(Timestamp {
                seconds: MAX_TIMESTAMP_SECONDS,
            }),
        };
        assert!(validate_query_filters(std::slice::from_ref(&filter)).is_ok());
    }

    fn filter(op: QueryOp, value: Value) -> QueryFilter {
        QueryFilter {
            field: "b".to_string(),
            op,
            value,
        }
    }

    fn map_array(value: &str) -> Value {
        Value::from(BTreeMap::from([(
            "outer".to_string(),
            Value::from(vec![Value::from(BTreeMap::from([(
                "inner".to_string(),
                Value::from(value),
            )]))]),
        )]))
    }

    fn array_map(value: &str) -> Value {
        Value::from(vec![Value::from(BTreeMap::from([(
            "outer".to_string(),
            Value::from(BTreeMap::from([("inner".to_string(), Value::from(value))])),
        )]))])
    }

    #[test]
    fn query_filter_string_limit_is_recursive_and_byte_based() {
        let valid = "界".repeat(499) + "ab";
        let invalid = "界".repeat(500);
        assert_eq!(valid.len(), 1499);
        assert_eq!(invalid.len(), 1500);

        for make_value in [map_array as fn(&str) -> Value, array_map] {
            assert!(validate_query_filters(&[QueryFilter {
                field: "payload".to_string(),
                op: QueryOp::Eq,
                value: make_value(&valid),
            }])
            .is_ok());

            let err = validate_query_filters(&[QueryFilter {
                field: "payload".to_string(),
                op: QueryOp::Eq,
                value: make_value(&invalid),
            }])
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "value for payload is too large to be used in a query"
            );
        }
    }

    fn shaped_page_query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("users".to_string()),
            filters: vec![],
            order_by: vec![("ord".to_string(), Direction::Asc)],
            offset: Some(1),
            limit: Some(1),
        }
    }

    #[test]
    fn default_page_and_count_methods_preserve_unshaped_query_semantics() {
        let firestore = FallbackFirestore;
        let query = shaped_page_query();
        let page = firestore.run_query_page(&query).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].0, "users/b");
        assert_eq!(firestore.count_query(&query).unwrap(), 3);
    }

    #[test]
    fn default_bounded_query_applies_order_offset_and_limit() {
        let firestore = FallbackFirestore;
        let query = shaped_page_query();
        let page = firestore.run_query_bounded(&query, 10).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].0, "users/b");
    }

    #[test]
    fn default_bounded_query_rejects_oversized_candidate_sets() {
        let firestore = FallbackFirestore;
        let query = shaped_page_query();
        let err = firestore.run_query_bounded(&query, 2).unwrap_err();
        let limit = err
            .downcast_ref::<QueryResultLimitExceeded>()
            .expect("budget marker");
        assert_eq!(limit.max_results, 2);
    }

    #[test]
    fn default_bounded_count_enforces_the_budget_on_the_counted_candidates() {
        let firestore = FallbackFirestore;
        let query = shaped_page_query();
        // `count` ignores the query's own limit, so all three candidates count.
        assert_eq!(firestore.count_query_bounded(&query, 3).unwrap(), 3);
        let err = firestore.count_query_bounded(&query, 2).unwrap_err();
        let limit = err
            .downcast_ref::<QueryResultLimitExceeded>()
            .expect("budget marker");
        assert_eq!(limit.max_results, 2);
    }

    struct FallbackWithoutOrderField;

    impl Firestore for FallbackWithoutOrderField {
        fn get(&self, _path: &str) -> Result<Option<Value>, Box<dyn Error>> {
            Ok(None)
        }
        fn apply(&mut self, _writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
        fn run_query(&self, _query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
            // Three filter-matching candidates, none of which carries the
            // `ord` field.  The default `count_query_bounded` must agree with
            // the built-in backends: the budget covers filter matches (3),
            // but the returned count is the subset that also has `ord` (0).
            Ok((0..3)
                .map(|i| {
                    (
                        format!("users/{i}"),
                        BTreeMap::from([("n".to_string(), Value::Int(i))]),
                    )
                })
                .collect())
        }
        fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
        fn transaction_get(&self, _path: &str) -> Result<Option<Value>, Box<dyn Error>> {
            Ok(None)
        }
        fn commit_transaction(&mut self, _writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
        fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
    }

    #[test]
    fn default_counts_bill_and_filter_like_the_built_in_backends() {
        // #560: a custom backend that relies on the trait defaults
        // must bill the budget on filter matches (before the `order_by`
        // existence filter) and return the post-order count, matching both
        // built-in backends.  Here three documents match the (empty) filters
        // but none has the ordered field, so `count()` returns 0, the budget
        // is charged on 3, and budget < 3 fails just like `get()` does.
        let firestore = FallbackWithoutOrderField;
        let query = shaped_page_query();
        assert_eq!(firestore.count_query(&query).unwrap(), 0);
        assert_eq!(firestore.count_query_bounded(&query, 3).unwrap(), 0);
        let err = firestore.count_query_bounded(&query, 2).unwrap_err();
        let limit = err
            .downcast_ref::<QueryResultLimitExceeded>()
            .expect("budget marker");
        assert_eq!(limit.max_results, 2);
        // `get()` must fail at the same budget: the contract is symmetric.
        let err = firestore.run_query_bounded(&query, 2).unwrap_err();
        assert!(err.downcast_ref::<QueryResultLimitExceeded>().is_some());
    }

    #[test]
    fn filter_values_are_bounded_for_str_and_bytes() {
        let big_bytes = Value::Bytes(vec![0u8; MAX_QUERY_STRING_BYTES].into());
        // ちょうど 1,500 バイトの Str / Bytes はどちらも却下する。
        let err = validate_query_filters(&[filter(QueryOp::Eq, Value::from("x".repeat(1500)))])
            .unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
        let err = validate_query_filters(&[filter(QueryOp::Eq, big_bytes)]).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[test]
    fn filter_values_below_the_bound_are_accepted() {
        let just_under = Value::Bytes(vec![0u8; MAX_QUERY_STRING_BYTES - 1].into());
        validate_query_filters(&[filter(QueryOp::Eq, just_under)]).unwrap();
    }

    #[test]
    fn element_size_check_applies_inside_in_operands() {
        // `in` の配列要素も同じ上限の対象になる。
        let operand = Value::from(vec![
            Value::Int(1),
            Value::Bytes(vec![0u8; MAX_QUERY_STRING_BYTES].into()),
        ]);
        let err = validate_query_filters(&[filter(QueryOp::In, operand)]).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[test]
    fn quote_field_name_quotes_every_non_simple_name() {
        assert_eq!(quote_field_name("simple_2"), "simple_2");
        assert_eq!(quote_field_name("a.b"), r#"`a.b`"#);
        assert_eq!(quote_field_name("a-b"), r#"`a-b`"#);
        assert_eq!(quote_field_name("1start_digit"), r#"`1start_digit`"#);
        assert_eq!(quote_field_name("a`b"), r#"`a\`b`"#);
        assert_eq!(quote_field_name(r"a\b"), r#"`a\\b`"#);
    }

    #[test]
    fn expand_merge_set_leaves_expands_nested_maps_but_keeps_empty_as_leaf() {
        // #405: a nested plain `Map` becomes dotted field paths; an empty
        // `Map` stays as a leaf so the subtree is replaced with `{}`.
        let input = BTreeMap::from([
            (
                "p".to_string(),
                Value::from(BTreeMap::from([
                    ("x".to_string(), Value::Int(9)),
                    (
                        "deep".to_string(),
                        Value::from(BTreeMap::from([("y".to_string(), Value::Int(1))])),
                    ),
                ])),
            ),
            ("z".to_string(), Value::from(BTreeMap::new())),
            ("n".to_string(), Value::Int(0)),
            ("arr".to_string(), Value::from(vec![Value::Int(1)])),
            ("t".to_string(), Value::Increment(3)),
        ]);
        let out = expand_merge_set_leaves(input).unwrap();
        assert_eq!(out.get("p.x"), Some(&Value::Int(9)));
        assert_eq!(out.get("p.deep.y"), Some(&Value::Int(1)));
        assert_eq!(out.get("z"), Some(&Value::from(BTreeMap::new())));
        assert_eq!(out.get("n"), Some(&Value::Int(0)));
        assert_eq!(out.get("arr"), Some(&Value::from(vec![Value::Int(1)])));
        assert_eq!(out.get("t"), Some(&Value::Increment(3)));
        assert!(!out.contains_key("p"));
    }

    #[test]
    fn expand_merge_set_leaves_rejects_non_simple_child_key() {
        let input = BTreeMap::from([(
            "p".to_string(),
            Value::from(BTreeMap::from([("a-b".to_string(), Value::Int(1))])),
        )]);
        let err = expand_merge_set_leaves(input).unwrap_err();
        assert!(
            err.to_string().contains("invalid field path: p.a-b"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn update_plan_rejects_mask_path_overlap() {
        let err = plan_update_writes(&BTreeMap::from([
            ("a".to_string(), Value::DeleteField),
            ("a.b".to_string(), Value::Int(1)),
        ]))
        .unwrap_err();
        assert_eq!(err.to_string(), "overlapping field paths: a and a.b");
    }

    #[test]
    fn update_plan_rejects_overlapping_transform_targets() {
        let err = plan_update_writes(&BTreeMap::from([
            ("a".to_string(), Value::Increment(1)),
            ("a.b".to_string(), Value::Increment(1)),
        ]))
        .unwrap_err();
        assert_eq!(err.to_string(), "overlapping field paths: a and a.b");
    }

    #[test]
    fn update_plan_allows_transform_path_overlap_for_ordered_application() {
        let plan = plan_update_writes(&BTreeMap::from([
            ("a".to_string(), Value::Int(100)),
            ("a.b".to_string(), Value::Increment(1)),
        ]))
        .unwrap();
        assert_eq!(plan.plain.get("a"), Some(&Value::Int(100)));
        assert_eq!(
            plan.transforms,
            vec![("a.b".to_string(), Value::Increment(1))]
        );
        assert!(plan.deletes.is_empty());
    }

    #[test]
    fn field_paths_allow_twenty_segments_and_reject_twenty_one() {
        let twenty = vec!["a"; MAX_FIELD_PATH_SEGMENTS].join(".");
        validate_field_path(&twenty).unwrap();

        let twenty_one = vec!["a"; MAX_FIELD_PATH_SEGMENTS + 1].join(".");
        let err = validate_field_path(&twenty_one).unwrap_err();
        assert!(
            err.to_string().contains("must have at most 20 segments"),
            "{err}"
        );
    }

    #[test]
    fn insert_at_field_path_handles_twenty_thousand_segments_iteratively() {
        // `validate_field_path` は通常 20 セグメントで拒否する。それでも
        // 挿入そのものが再帰でスタックを消費しないことを、検証を経ない
        // 直接呼び出しで確認する(#315)。
        let segments = vec!["a"; 20_000];
        let mut map = BTreeMap::new();
        insert_at_field_path(&mut map, &segments, Value::Int(1)).unwrap();
        // 20,000 段の Map を再帰的な Drop で解放すると、このテストの対象外の
        // 理由でスタックを消費するためリークさせる。
        std::mem::forget(map);
    }

    #[test]
    fn validate_no_overlapping_paths_scales_linearly() {
        // 数万キーでも破綻しないことを確認する (旧実装は O(k^2) で
        // 40,000 キーだと wall-clock 5 秒を大きく超過していた)。
        let paths: Vec<String> = (0..40_000).map(|i| format!("k{i}")).collect();
        validate_no_overlapping_paths(paths.iter().map(String::as_str)).unwrap();
    }

    #[test]
    fn validate_no_overlapping_paths_detects_ancestor_with_many_siblings() {
        // ソートすると祖先 `a` の直後に子孫 `a.b` が続くため、隣接比較で
        // 検出できる。間に大量の無関係なキーがあっても見逃さない。
        let mut paths: Vec<String> = (0..1_000).map(|i| format!("k{i}")).collect();
        paths.push("a".to_string());
        paths.push("a.b".to_string());
        let err = validate_no_overlapping_paths(paths.iter().map(String::as_str)).unwrap_err();
        assert!(
            format!("{err}").contains("overlapping field paths: a and a.b"),
            "{err}"
        );
    }
}
