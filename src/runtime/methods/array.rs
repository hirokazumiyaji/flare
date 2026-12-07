use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::error::Error;
use std::hash::{Hash, Hasher};

use crate::ast::Block;
use crate::error::BudgetError;
use crate::runtime::contract::{check_block_arity, CallContract};
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::Value;

/// `sort` / `sort_by` work is CPU-bound but it is not a loop iteration: a
/// comparison (`sort`) or a key evaluation (`sort_by`) is not a pass through a
/// `while` / `each` / `map` body, so it must not consume the loop-iteration
/// budget. The wall clock is the time-based guard instead. Polling it every
/// 1024 units keeps the check cheap while still stopping a pathological
/// comparator at the wall-clock limit.
const SORT_WALL_CLOCK_CHECK_INTERVAL: u64 = 1024;

fn check_sort_wall_clock(rt: &Evaluator<'_>, work: u64) -> Result<(), Box<dyn Error>> {
    if work.is_multiple_of(SORT_WALL_CLOCK_CHECK_INTERVAL) {
        rt.check_wall_clock()?;
    }
    Ok(())
}

/// Hash used only to bucket values for `uniq`.
///
/// Bucket members are still compared with `PartialEq`, so a hash collision can
/// make the scan slower but never changes the result. Equal values always hash
/// equally. Compound variants are walked with an explicit stack so a deeply
/// nested value cannot overflow the native stack.
fn value_hash(value: &Value) -> u64 {
    enum Action<'a> {
        Value(&'a Value),
        Bytes(&'a [u8]),
    }

    let mut hasher = DefaultHasher::new();
    let mut stack = vec![Action::Value(value)];
    while let Some(action) = stack.pop() {
        match action {
            Action::Bytes(bytes) => bytes.hash(&mut hasher),
            Action::Value(value) => match value {
                Value::Int(i) => {
                    0u8.hash(&mut hasher);
                    i.hash(&mut hasher);
                }
                Value::Str(s) => {
                    1u8.hash(&mut hasher);
                    s.hash(&mut hasher);
                }
                Value::Bytes(b) => {
                    2u8.hash(&mut hasher);
                    b.hash(&mut hasher);
                }
                Value::Bool(b) => {
                    3u8.hash(&mut hasher);
                    b.hash(&mut hasher);
                }
                Value::Nil => 4u8.hash(&mut hasher),
                Value::Array(items) | Value::ArrayUnion(items) => {
                    if matches!(value, Value::Array(_)) {
                        5u8.hash(&mut hasher);
                    } else {
                        9u8.hash(&mut hasher);
                    }
                    items.len().hash(&mut hasher);
                    for item in items.iter().rev() {
                        stack.push(Action::Value(item));
                    }
                }
                Value::ArrayRemove(items) => {
                    10u8.hash(&mut hasher);
                    items.len().hash(&mut hasher);
                    for item in items.iter().rev() {
                        stack.push(Action::Value(item));
                    }
                }
                Value::Map(map) => {
                    6u8.hash(&mut hasher);
                    map.len().hash(&mut hasher);
                    for (key, value) in map.iter().rev() {
                        stack.push(Action::Value(value));
                        stack.push(Action::Bytes(key.as_bytes()));
                    }
                }
                Value::Timestamp(ts) => {
                    7u8.hash(&mut hasher);
                    ts.seconds.hash(&mut hasher);
                }
                Value::ServerTimestamp => 8u8.hash(&mut hasher),
                Value::DeleteField => 11u8.hash(&mut hasher),
                Value::Increment(n) => {
                    12u8.hash(&mut hasher);
                    n.hash(&mut hasher);
                }
                Value::Opaque(s) => {
                    13u8.hash(&mut hasher);
                    s.hash(&mut hasher);
                }
                // The remaining variants have no cheap, equality-consistent
                // structural hash. `inspect` is deterministic and derived from
                // the same fields `PartialEq` compares, so equal values hash
                // equally; bucket equality handles any collision.
                other => {
                    14u8.hash(&mut hasher);
                    other.inspect().hash(&mut hasher);
                }
            },
        }
    }
    hasher.finish()
}

pub fn array_method_contract(name: &str) -> Option<CallContract> {
    match name {
        "each" | "map" | "filter" | "select" | "reject" | "find" | "each_with_index"
        | "map_with_index" | "sort_by" | "any" | "all" => {
            Some(CallContract::exact(0).requiring_block())
        }
        "reduce" | "inject" => Some(CallContract::range(0, 1).requiring_block()),
        "len" | "sort" | "reverse" | "first" | "last" | "uniq" | "flatten" => {
            Some(CallContract::exact(0))
        }
        "contains" => Some(CallContract::exact(1)),
        "slice" => Some(CallContract::exact(2)),
        "join" => Some(CallContract::range(0, 1)),
        _ => None,
    }
}

pub fn eval_array_method(
    rt: &mut Evaluator<'_>,
    items: Vec<Value>,
    name: &str,
    args: Vec<Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "each" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("each".to_string()).into());
            };
            // 空配列でも呼び出し側の引数個数違反を検出できるよう、
            // ループの前にブロック引数の個数を検証する。
            check_block_arity(block, 1)?;
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item])? {
                    ExecFlow::Value(_) => {}
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Nil))
        }
        "map" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("map".to_string()).into());
            };
            check_block_arity(block, 1)?;
            let mut out = vec![];
            // The result array is a value tree; charge each result as it is
            // appended so a block that returns an under-budget clone on every
            // iteration cannot accumulate an unbounded array before the final
            // validation.
            let mut bytes = 0usize;
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item])? {
                    ExecFlow::Value(v) => {
                        rt.charge_value_tree(&mut bytes, &v)?;
                        out.push(v);
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Array(out)))
        }
        "filter" | "select" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock(name.to_string()).into());
            };
            check_block_arity(block, 1)?;
            let mut out = vec![];
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item.clone()])? {
                    ExecFlow::Value(v) => {
                        if v.truthy() {
                            out.push(item);
                        }
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Array(out)))
        }
        "reject" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("reject".to_string()).into());
            };
            check_block_arity(block, 1)?;
            let mut out = vec![];
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item.clone()])? {
                    ExecFlow::Value(v) => {
                        if !v.truthy() {
                            out.push(item);
                        }
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Array(out)))
        }
        "each_with_index" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("each_with_index".to_string()).into());
            };
            check_block_arity(block, 2)?;
            for (i, item) in items.into_iter().enumerate() {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item, Value::Int(i as i64)])? {
                    ExecFlow::Value(_) => {}
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Nil))
        }
        "map_with_index" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("map_with_index".to_string()).into());
            };
            check_block_arity(block, 2)?;
            let mut out = Vec::with_capacity(items.len());
            let mut bytes = 0usize;
            for (i, item) in items.into_iter().enumerate() {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item, Value::Int(i as i64)])? {
                    ExecFlow::Value(v) => {
                        rt.charge_value_tree(&mut bytes, &v)?;
                        out.push(v);
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Array(out)))
        }
        "reduce" | "inject" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock(name.to_string()).into());
            };
            check_block_arity(block, 2)?;
            if let Some(init) = args.into_iter().next() {
                let mut acc = init;
                for item in items {
                    rt.consume_loop_iteration()?;
                    match rt.call_block(block, vec![acc, item])? {
                        ExecFlow::Value(v) => acc = v,
                        ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                    }
                }
                Ok(ExecFlow::Value(acc))
            } else {
                let mut iter = items.into_iter();
                let Some(first) = iter.next() else {
                    return Ok(ExecFlow::Value(Value::Nil));
                };
                let mut acc = first;
                for item in iter {
                    rt.consume_loop_iteration()?;
                    match rt.call_block(block, vec![acc, item])? {
                        ExecFlow::Value(v) => acc = v,
                        ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                    }
                }
                Ok(ExecFlow::Value(acc))
            }
        }
        "find" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("find".to_string()).into());
            };
            check_block_arity(block, 1)?;
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item.clone()])? {
                    ExecFlow::Value(v) => {
                        if v.truthy() {
                            return Ok(ExecFlow::Value(item));
                        }
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Nil))
        }
        "contains" => {
            let target = args.first().ok_or("contains requires 1 argument")?;
            let found = items.iter().any(|item| item == target);
            Ok(ExecFlow::Value(Value::Bool(found)))
        }
        "join" => {
            let sep = match args.first() {
                Some(Value::Str(sep)) => sep.as_str(),
                Some(_) => return Err("join separator must be a string".into()),
                None => "",
            };
            // Check the joined length while collecting the pieces instead of
            // building the whole `String` first.  String elements are measured
            // without copying; other values are stringified one at a time and
            // the running total is checked before the next element, so the
            // concatenated result is never allocated until it fits the budget.
            let max = rt.limits.max_string_bytes;
            let mut pieces: Vec<Cow<'_, str>> = Vec::with_capacity(items.len());
            let mut total = 0usize;
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    total = total.saturating_add(sep.len());
                }
                let piece = match item {
                    Value::Str(s) => Cow::Borrowed(s.as_str()),
                    other => Cow::Owned(other.to_string()),
                };
                total = total.saturating_add(piece.len());
                if let Some(limit) = max {
                    if total > limit {
                        return Err(BudgetError::new(format!(
                            "string size limit exceeded (max {limit})"
                        ))
                        .into());
                    }
                }
                pieces.push(piece);
            }
            let out = pieces.join(sep);
            Ok(ExecFlow::Value(Value::Str(out)))
        }
        "len" => Ok(ExecFlow::Value(Value::Int(items.len() as i64))),
        "sort" => {
            let mut sorted = items;
            let mut sort_err: Option<Box<dyn Error>> = None;
            let mut comparisons = 0u64;
            sorted.sort_by(|a, b| {
                if sort_err.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                comparisons = comparisons.saturating_add(1);
                if let Err(e) = check_sort_wall_clock(rt, comparisons) {
                    sort_err = Some(e);
                    return std::cmp::Ordering::Equal;
                }
                Value::cmp_for_order(a, b)
            });
            if let Some(err) = sort_err {
                return Err(err);
            }
            Ok(ExecFlow::Value(Value::Array(sorted)))
        }
        "sort_by" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("sort_by".to_string()).into());
            };
            check_block_arity(block, 1)?;
            let mut keyed = Vec::with_capacity(items.len());
            let mut key_evaluations = 0u64;
            // The sort keys are temporary values, but every one is a clone the
            // script can make the block return; charge them against the same
            // budget so `sort_by { b }` cannot hold one clone per element.
            let mut key_bytes = 0usize;
            for item in items {
                key_evaluations = key_evaluations.saturating_add(1);
                check_sort_wall_clock(rt, key_evaluations)?;
                match rt.call_block(block, vec![item.clone()])? {
                    ExecFlow::Value(k) => {
                        rt.charge_value_tree(&mut key_bytes, &k)?;
                        keyed.push((k, item));
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            let mut sort_err: Option<Box<dyn Error>> = None;
            let mut comparisons = 0u64;
            keyed.sort_by(|(k1, _), (k2, _)| {
                if sort_err.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                comparisons = comparisons.saturating_add(1);
                if let Err(e) = check_sort_wall_clock(rt, comparisons) {
                    sort_err = Some(e);
                    return std::cmp::Ordering::Equal;
                }
                k1.cmp_for_order(k2)
            });
            if let Some(err) = sort_err {
                return Err(err);
            }
            let sorted = keyed.into_iter().map(|(_, item)| item).collect();
            Ok(ExecFlow::Value(Value::Array(sorted)))
        }
        "reverse" => {
            let mut rev = items;
            rev.reverse();
            Ok(ExecFlow::Value(Value::Array(rev)))
        }
        "first" => Ok(ExecFlow::Value(
            items.first().cloned().unwrap_or(Value::Nil),
        )),
        "last" => Ok(ExecFlow::Value(items.last().cloned().unwrap_or(Value::Nil))),
        "slice" => {
            let start = match args.first() {
                Some(Value::Int(start)) => *start,
                _ => return Err("slice start must be an int".into()),
            };
            let len = match args.get(1) {
                Some(Value::Int(len)) => *len,
                _ => return Err("slice len must be an int".into()),
            };
            if start < 0 {
                return Err("slice start must be >= 0".into());
            }
            if len < 0 {
                return Err("slice len must be >= 0".into());
            }
            let start = (start as usize).min(items.len());
            let end = start.saturating_add(len as usize).min(items.len());
            Ok(ExecFlow::Value(Value::Array(items[start..end].to_vec())))
        }
        "uniq" => {
            // Bucket by hash and compare only within a bucket. The previous
            // `out.contains` scan was O(n^2) and hit the wall-clock budget at
            // 40,000 elements even though every count budget allowed it.
            let mut out: Vec<Value> = Vec::new();
            let mut seen: HashMap<u64, Vec<usize>> = HashMap::new();
            for item in items {
                rt.consume_loop_iteration()?;
                let bucket = seen.entry(value_hash(&item)).or_default();
                let duplicate = bucket.iter().any(|&index| out[index] == item);
                if !duplicate {
                    bucket.push(out.len());
                    out.push(item);
                }
            }
            Ok(ExecFlow::Value(Value::Array(out)))
        }
        "flatten" => {
            let mut out = Vec::new();
            for item in items {
                rt.consume_loop_iteration()?;
                match item {
                    Value::Array(nested) => out.extend(nested),
                    other => out.push(other),
                }
            }
            Ok(ExecFlow::Value(Value::Array(out)))
        }
        "any" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("any".to_string()).into());
            };
            check_block_arity(block, 1)?;
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item])? {
                    ExecFlow::Value(v) => {
                        if v.truthy() {
                            return Ok(ExecFlow::Value(Value::Bool(true)));
                        }
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Bool(false)))
        }
        "all" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("all".to_string()).into());
            };
            check_block_arity(block, 1)?;
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item])? {
                    ExecFlow::Value(v) => {
                        if !v.truthy() {
                            return Ok(ExecFlow::Value(Value::Bool(false)));
                        }
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::Bool(true)))
        }
        _ => Err(RuntimeError::UnknownMethod {
            receiver: "array".to_string(),
            name: name.to_string(),
        }
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Expr, ExprKind, Stmt};
    use crate::error::Span;
    use crate::firestore::InMemoryFirestore;
    use crate::limits::RuntimeLimits;
    use crate::runtime::Runtime;
    use std::time::{Duration, Instant};

    fn backdated_runtime() -> Runtime<InMemoryFirestore> {
        let mut runtime = Runtime::with_limits(
            InMemoryFirestore::default(),
            RuntimeLimits::default()
                .with_max_loop_iterations(0)
                .with_max_wall_clock(Duration::from_millis(1)),
        );
        // Backdate the start so the periodic wall-clock poll inside the sort
        // fires deterministically instead of depending on timing.
        runtime.state.started_at = Some(Instant::now() - Duration::from_secs(1));
        runtime
    }

    /// Run one sort method under an already-exhausted wall clock and a zero
    /// loop-iteration budget, returning the error text. The zero loop budget
    /// proves that sort work is not charged as loop iterations: an accidental
    /// charge would fail before the periodic wall-clock check.
    fn sort_work_error(name: &str, items: Vec<Value>, block: Option<&Block>) -> String {
        let mut runtime = backdated_runtime();
        let err = {
            let mut rt = runtime.evaluator();
            match eval_array_method(&mut rt, items, name, Vec::new(), block) {
                Ok(_) => panic!("{name} must stop at the wall-clock limit"),
                Err(err) => err,
            }
        };
        assert_eq!(
            runtime.usage().loop_iterations,
            0,
            "{name} must not consume loop iterations"
        );
        format!("{err}")
    }

    fn assert_wall_clock_error(text: &str) {
        assert!(
            text.contains("wall-clock limit exceeded"),
            "expected a wall-clock budget error, got {text:?}"
        );
        assert!(
            !text.contains("loop iteration"),
            "sort work must not consume loop iterations: {text:?}"
        );
    }

    #[test]
    fn sort_comparisons_stop_at_the_wall_clock_without_charging_loop_iterations() {
        let items: Vec<Value> = (0..10_000)
            .map(|i| Value::Int((i * 7919) % 10_000))
            .collect();
        let text = sort_work_error("sort", items, None);
        assert_wall_clock_error(&text);
    }

    #[test]
    fn sort_by_key_evaluations_stop_at_the_wall_clock_without_charging_loop_iterations() {
        let items: Vec<Value> = (0..10_000).map(Value::Int).collect();
        let block = Block {
            params: vec!["x".to_string()],
            body: vec![Stmt::Expr(Expr::new(
                ExprKind::Var("x".to_string()),
                Span::new(1, 1),
            ))],
        };
        let text = sort_work_error("sort_by", items, Some(&block));
        assert_wall_clock_error(&text);
    }
}
