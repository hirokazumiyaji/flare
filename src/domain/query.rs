//! Which filters a query may have, and which documents a script gets of those
//! that match.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::error::Error;

use super::paths::{DocumentPath, QueryFieldPath};
use crate::firestore::limits::{
    MAX_IN_FILTER_VALUES, MAX_NOT_IN_FILTER_VALUES, MAX_QUERY_STRING_BYTES,
};
use crate::firestore::{query_result_limit_error, validate_firestore_timestamp, PreparedQuery};
use crate::value::{QueryFilter, QueryOp, Value};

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

/// クエリフィルタ値の共有検証。in-memory / emulator のクエリ実行前に
/// 両バックエンドが呼び、同じエラーを同じメッセージで返す。
/// - 文字列フィルタ値は 1,500 UTF-8 バイト未満(Firestore 準拠。Map / Array
///   の中にネストされた文字列も含めて再帰的に検証する)
/// - `in` / `array_contains_any` の値は Array で要素は最大 30 個、`not-in` は
///   最大 10 個
pub(crate) fn validate_query_filters(filters: &[QueryFilter]) -> Result<(), Box<dyn Error>> {
    for f in filters {
        validate_query_filter(&f.field, f.op, &f.value)?;
    }
    Ok(())
}

/// Validate one `where` operand. `where()` runs this at construction so an
/// operand no query could use fails there instead of when the query runs.
pub(crate) fn validate_query_filter(
    field: &QueryFieldPath,
    op: QueryOp,
    value: &Value,
) -> Result<(), Box<dyn Error>> {
    if field.is_document_id() {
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
        validate_document_id_filter_value(value)?;
    } else {
        check_query_value_size(field.as_str(), value)?;
    }
    let (op_name, max) = match op {
        QueryOp::In => ("in", MAX_IN_FILTER_VALUES),
        QueryOp::ArrayContainsAny => ("array_contains_any", MAX_IN_FILTER_VALUES),
        QueryOp::NotIn => ("not-in", MAX_NOT_IN_FILTER_VALUES),
        _ => return Ok(()),
    };
    let Value::Array(items) = value else {
        return Err(format!("{op_name} filter requires an array value").into());
    };
    if items.len() > max {
        return Err(format!("{op_name} filters support at most {max} elements").into());
    }
    Ok(())
}

/// `__name__` フィルタ値が document reference として妥当か検証する。
///
/// `__name__` は wire 上では reference なので、値は文字列 path か `doc()`
/// で作った DocRef しか受け付けない。整数や `nil` を渡すと in-memory は
/// 「一致なし」で終わる一方、emulator は Firestore が document-key フィルタを
/// 丸ごと拒否するため、両バックエンドがずれる。よって実行前に弾く。
fn validate_document_id_filter_value(value: &Value) -> Result<(), Box<dyn Error>> {
    match value {
        Value::Str(path) => {
            DocumentPath::try_from(path.clone())?;
            Ok(())
        }
        Value::DocRef(_) => Ok(()),
        // `in` / `not-in` / `array_contains_any` の配列は中身まで同じ規則を
        // 適用する(要素が 1 つでも reference でなければ拒否)。
        Value::Array(items) => items.iter().try_for_each(validate_document_id_filter_value),
        other => Err(format!(
            "__name__ filter requires a document path string or doc(), got {}",
            other.inspect()
        )
        .into()),
    }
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

/// Collects the documents that the script gets while the matches arrive.
///
/// With `limit`, it holds less than twice the documents up to the end of the
/// page: what is certain to come after that is dropped.
pub(crate) struct Page<'a, P, D> {
    query: &'a PreparedQuery<'a>,
    /// `offset` and `limit` together.
    end: usize,
    rows: Vec<(P, D)>,
}

impl<'a, P: Borrow<DocumentPath>, D: Borrow<BTreeMap<String, Value>>> Page<'a, P, D> {
    pub(crate) fn new(query: &'a PreparedQuery<'a>) -> Self {
        let offset = query.query.offset.unwrap_or(0);
        let limit = query.query.limit.unwrap_or(usize::MAX);
        Self {
            query,
            end: offset.saturating_add(limit),
            rows: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, path: P, fields: D) {
        if !self.query.has_order_fields(fields.borrow()) {
            return;
        }
        self.rows.push((path, fields));
        if self.rows.len() >= self.end.saturating_mul(2) {
            let query = self.query;
            self.rows
                .select_nth_unstable_by(self.end, |left, right| query.compare(left, right));
            self.rows.truncate(self.end);
        }
    }

    pub(crate) fn finish(mut self) -> Vec<(P, D)> {
        let query = self.query;
        self.rows.sort_by(|left, right| query.compare(left, right));
        self.rows.truncate(self.end);
        let offset = query.query.offset.unwrap_or(0);
        self.rows.into_iter().skip(offset).collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{Direction, QueryRef, QuerySource};

    #[test]
    fn a_page_drops_what_comes_after_its_end() {
        let query = QueryRef {
            source: QuerySource::Collection("c".parse().unwrap()),
            filters: vec![],
            order_by: vec![("n".parse().unwrap(), Direction::Asc)],
            offset: Some(30),
            limit: Some(50),
        };
        let prepared = PreparedQuery::new(&query).unwrap();
        let mut page = Page::new(&prepared);
        for n in (0..1000).map(|i| i * 617 % 1000) {
            let fields = BTreeMap::from([("n".into(), Value::Int(n))]);
            let path: DocumentPath = format!("c/{n}").parse().unwrap();
            page.push(path, fields);
            assert!(page.rows.len() < 160);
        }
        let paths = page.finish().into_iter().map(|(path, _)| path.to_string());
        let expected = (30..80).map(|n| format!("c/{n}"));
        assert!(paths.eq(expected));
    }
}
