use std::error::Error;

use crate::domain::paths::QueryFieldPath;
use crate::error::BudgetError;
use crate::firestore::{validate_query_filter, QueryCandidates, QueryResultLimitExceeded};
use crate::runtime::contract::CallContract;
use crate::runtime::evaluator::Evaluator;
use crate::runtime::{backend_err, expect_int, expect_string, reject_non_document_value, wrap_doc};
use crate::value::{Direction, QueryFilter, QueryOp, QueryRef, Value};

use super::MethodTable;

pub const QUERY_METHODS: &MethodTable = &[
    ("where", CallContract::exact(3)),
    ("order_by", CallContract::range(1, 2)),
    ("limit", CallContract::exact(1)),
    ("offset", CallContract::exact(1)),
    ("count", CallContract::exact(0)),
    ("get", CallContract::exact(0)),
];

pub fn eval_query_method(
    rt: &mut Evaluator<'_>,
    mut query: QueryRef,
    name: &str,
    args: Vec<Value>,
) -> Result<Value, Box<dyn Error>> {
    match name {
        "where" => {
            let value = args[2].clone();
            // Field path は正規化してから保存する。in-memory の lookup と
            // emulator の wire 表現が同じ spelling を共有する。
            let field: QueryFieldPath = expect_string(args.first())?.parse()?;
            let field = field.as_str().to_string();
            let op = QueryOp::parse(expect_string(args.get(1))?)?;
            reject_non_document_value(&field, &value)?;
            validate_query_filter(&field, op, &value)?;
            query.filters.push(QueryFilter { field, op, value });
            Ok(Value::QueryRef(query.into()))
        }
        "limit" => {
            let n = expect_int(args.first())?;
            let n = usize::try_from(n).map_err(|_| "limit must be >= 0")?;
            query.limit = Some(n);
            Ok(Value::QueryRef(query.into()))
        }
        "offset" => {
            let n = expect_int(args.first())?;
            let n = usize::try_from(n).map_err(|_| "offset must be >= 0")?;
            query.offset = Some(n);
            Ok(Value::QueryRef(query.into()))
        }
        "order_by" => {
            let field: QueryFieldPath = expect_string(args.first())?.parse()?;
            let dir = match args.get(1) {
                Some(val) => Direction::parse(expect_string(Some(val))?)?,
                None => Direction::Asc,
            };
            query.order_by.push((field.to_string(), dir));
            Ok(Value::QueryRef(query.into()))
        }
        "count" => {
            // `order_by` は Firestore では暗黙の存在フィルタで、`get()` と
            // 同様に `count()` もそれに従う。offset / limit だけを外す。
            let mut unpaged = query.clone();
            unpaged.offset = None;
            unpaged.limit = None;
            // `count` returns a number, not rows. Counting still walks
            // every match, so it must respect the candidate budget too.
            Ok(Value::Int(count_query_with_budget(rt, &unpaged)?))
        }
        "get" => {
            let rows = run_query_with_budget(rt, &query)?;
            let result = Value::Array(
                rows.into_iter()
                    .map(|(path, fields)| wrap_doc(path, fields))
                    .collect(),
            );
            // `run_query_with_budget` checks each document field, but the
            // value handed to the script also contains the row maps, their
            // `__name__` entries, and the enclosing array.
            rt.check_value(&result)?;
            Ok(result)
        }
        _ => unreachable!("no contract for {name}"),
    }
}

/// Count query matches under the result budget.
///
/// The script gets only a number, but counting still walks every match.
pub fn count_query_with_budget(
    rt: &mut Evaluator<'_>,
    query: &QueryRef,
) -> Result<i64, Box<dyn Error>> {
    rt.check_wall_clock()?;
    let count = match rt.limits.max_query_results {
        Some(max) => rt.services.firestore.count_query_bounded(query, max),
        None => rt.services.firestore.count_query(query),
    };
    let count = count.map_err(|error| query_error(rt, error))?;
    let results = usize::try_from(count)
        .map_err(|_| "query result is too large to represent as an integer")?;
    charge_results(rt, results)?;
    Ok(count)
}

/// Run a query page under the result budget.
pub fn run_query_with_budget(
    rt: &mut Evaluator<'_>,
    query: &QueryRef,
) -> Result<QueryCandidates, Box<dyn Error>> {
    rt.check_wall_clock()?;
    let rows = match rt.limits.max_query_results {
        Some(max) => rt.services.firestore.run_query_bounded(query, max),
        None => rt.services.firestore.run_query_page(query),
    };
    let rows = rows.map_err(|error| query_error(rt, error))?;
    charge_results(rt, rows.len())?;
    for (_, fields) in &rows {
        for value in fields.values() {
            rt.check_value(value)?;
        }
    }
    Ok(rows)
}

fn charge_results(rt: &mut Evaluator<'_>, count: usize) -> Result<(), Box<dyn Error>> {
    rt.check_wall_clock()?;
    // A backend that does not know of the limit has returned all results.
    if let Some(max) = rt.limits.max_query_results.filter(|max| count > *max) {
        return Err(results_exceeded(rt, max).into());
    }
    rt.usage.query_results = rt.usage.query_results.saturating_add(count as u64);
    rt.usage.max_query_results = rt.usage.max_query_results.max(count);
    Ok(())
}

fn query_error(rt: &mut Evaluator<'_>, error: Box<dyn Error>) -> Box<dyn Error> {
    match error.downcast_ref::<QueryResultLimitExceeded>() {
        Some(limit) => results_exceeded(rt, limit.max_results).into(),
        None => backend_err(error),
    }
}

fn results_exceeded(rt: &mut Evaluator<'_>, max: usize) -> BudgetError {
    rt.usage.max_query_results = rt.usage.max_query_results.max(max);
    BudgetError::exceeded("query result", max)
}
