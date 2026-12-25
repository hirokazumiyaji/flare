use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::error::Error;
use std::hash::{Hash, Hasher};

use crate::ast::Block;
use crate::domain::accounting::TreeBudget;
use crate::error::BudgetError;
use crate::runtime::contract::{check_block_arity, CallContract};
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::Value;

use super::{slice_bounds, MethodTable};

const WALL_CLOCK_POLL_INTERVAL: u64 = 1024;

/// Bounds work that runs no `while` / `each` / `map` body and therefore does
/// not count as loop iterations (§13).
fn poll_wall_clock(rt: &Evaluator<'_>, work: u64) -> Result<(), Box<dyn Error>> {
    if work.is_multiple_of(WALL_CLOCK_POLL_INTERVAL) {
        rt.check_wall_clock()?;
    }
    Ok(())
}

/// Stable sort that calls `poll` with the number of comparisons so far and
/// fails with its first error.
///
/// It still sorts to the end after an error: the standard library panics if
/// the comparisons contradict each other, so none may be cut short.
fn sort_polling<T>(
    items: &mut [T],
    mut poll: impl FnMut(u64) -> Result<(), Box<dyn Error>>,
    order: impl Fn(&T, &T) -> Ordering,
) -> Result<(), Box<dyn Error>> {
    let mut comparisons = 0;
    let mut result = Ok(());
    items.sort_by(|a, b| {
        comparisons += 1;
        if result.is_ok() {
            result = poll(comparisons);
        }
        order(a, b)
    });
    result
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

pub const ARRAY_METHODS: &MethodTable = &[
    ("each", CallContract::exact(0).requiring_block()),
    ("map", CallContract::exact(0).requiring_block()),
    ("filter", CallContract::exact(0).requiring_block()),
    ("select", CallContract::exact(0).requiring_block()),
    ("reject", CallContract::exact(0).requiring_block()),
    ("find", CallContract::exact(0).requiring_block()),
    ("each_with_index", CallContract::exact(0).requiring_block()),
    ("map_with_index", CallContract::exact(0).requiring_block()),
    ("sort_by", CallContract::exact(0).requiring_block()),
    ("any", CallContract::exact(0).requiring_block()),
    ("all", CallContract::exact(0).requiring_block()),
    ("reduce", CallContract::range(0, 1).requiring_block()),
    ("inject", CallContract::range(0, 1).requiring_block()),
    ("len", CallContract::exact(0)),
    ("sort", CallContract::exact(0)),
    ("reverse", CallContract::exact(0)),
    ("first", CallContract::exact(0)),
    ("last", CallContract::exact(0)),
    ("uniq", CallContract::exact(0)),
    ("flatten", CallContract::exact(0)),
    ("contains", CallContract::exact(1)),
    ("slice", CallContract::exact(2)),
    ("join", CallContract::range(0, 1)),
];

pub fn eval_array_method(
    rt: &mut Evaluator<'_>,
    items: &[Value],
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
                match rt.call_block(block, vec![item.clone()])? {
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
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item.clone()])? {
                    ExecFlow::Value(v) => {
                        budget.charge_value(&v)?;
                        out.push(v);
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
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
                            out.push(item.clone());
                        }
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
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
                            out.push(item.clone());
                        }
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "each_with_index" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("each_with_index".to_string()).into());
            };
            check_block_arity(block, 2)?;
            for (i, item) in items.iter().enumerate() {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item.clone(), Value::Int(i as i64)])? {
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
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for (i, item) in items.iter().enumerate() {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item.clone(), Value::Int(i as i64)])? {
                    ExecFlow::Value(v) => {
                        budget.charge_value(&v)?;
                        out.push(v);
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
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
                    match rt.call_block(block, vec![acc, item.clone()])? {
                        ExecFlow::Value(v) => acc = v,
                        ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                    }
                }
                Ok(ExecFlow::Value(acc))
            } else {
                let mut iter = items.iter();
                let Some(first) = iter.next() else {
                    return Ok(ExecFlow::Value(Value::Nil));
                };
                let mut acc = first.clone();
                for item in iter {
                    rt.consume_loop_iteration()?;
                    match rt.call_block(block, vec![acc, item.clone()])? {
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
                            return Ok(ExecFlow::Value(item.clone()));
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
            let max = rt.limits.max_string_bytes.unwrap_or(usize::MAX);
            let mut out = String::new();
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    if out.len().saturating_add(sep.len()) > max {
                        return Err(BudgetError::new(format!(
                            "string size limit exceeded (max {max})"
                        ))
                        .into());
                    }
                    out.push_str(sep);
                }
                item.write_display_bounded(&mut out, max).map_err(|limit| {
                    BudgetError::new(format!("string size limit exceeded (max {limit})"))
                })?;
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "len" => Ok(ExecFlow::Value(Value::Int(items.len() as i64))),
        "sort" => {
            let mut sorted = items.to_vec();
            sort_polling(
                &mut sorted,
                |n| poll_wall_clock(rt, n),
                Value::cmp_for_order,
            )?;
            Ok(ExecFlow::Value(Value::from(sorted)))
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
            let mut key_budget = TreeBudget::new(rt.limits.value_cost());
            for item in items {
                key_evaluations = key_evaluations.saturating_add(1);
                poll_wall_clock(rt, key_evaluations)?;
                match rt.call_block(block, vec![item.clone()])? {
                    ExecFlow::Value(k) => {
                        key_budget.charge_value(&k)?;
                        keyed.push((k, item));
                    }
                    ExecFlow::Return(v) => return Ok(ExecFlow::Return(v)),
                }
            }
            sort_polling(
                &mut keyed,
                |n| poll_wall_clock(rt, n),
                |(a, _), (b, _)| a.cmp_for_order(b),
            )?;
            let sorted = keyed.into_iter().map(|(_, item)| item.clone()).collect();
            Ok(ExecFlow::Value(Value::Array(sorted)))
        }
        "reverse" => {
            let rev = items.iter().rev().cloned().collect();
            Ok(ExecFlow::Value(Value::Array(rev)))
        }
        "first" => Ok(ExecFlow::Value(
            items.first().cloned().unwrap_or(Value::Nil),
        )),
        "last" => Ok(ExecFlow::Value(items.last().cloned().unwrap_or(Value::Nil))),
        "slice" => {
            let (start, len) = slice_bounds(&args)?;
            let start = start.min(items.len());
            let end = start.saturating_add(len).min(items.len());
            Ok(ExecFlow::Value(Value::from(items[start..end].to_vec())))
        }
        "uniq" => {
            let mut out: Vec<Value> = Vec::new();
            let mut seen: HashMap<u64, Vec<usize>> = HashMap::new();
            for (item, work) in items.iter().zip(1..) {
                poll_wall_clock(rt, work)?;
                let bucket = seen.entry(value_hash(item)).or_default();
                let duplicate = bucket.iter().any(|&index| out[index] == *item);
                if !duplicate {
                    bucket.push(out.len());
                    out.push(item.clone());
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "flatten" => {
            let mut out = Vec::new();
            for (item, work) in items.iter().zip(1..) {
                poll_wall_clock(rt, work)?;
                match item {
                    Value::Array(nested) => out.extend(nested.iter().cloned()),
                    other => out.push(other.clone()),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "any" => {
            let Some(block) = block else {
                return Err(RuntimeError::RequiresBlock("any".to_string()).into());
            };
            check_block_arity(block, 1)?;
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, vec![item.clone()])? {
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
                match rt.call_block(block, vec![item.clone()])? {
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

    /// Run a method under an already-exhausted wall clock and a zero
    /// loop-iteration budget, returning the error text. An accidental charge
    /// as loop iterations would fail before the periodic wall-clock check.
    fn work_error(name: &str, items: Vec<Value>, block: Option<&Block>) -> String {
        let mut runtime = backdated_runtime();
        let err = {
            let mut rt = runtime.evaluator();
            match eval_array_method(&mut rt, &items, name, Vec::new(), block) {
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
            "the work must not consume loop iterations: {text:?}"
        );
    }

    #[test]
    fn sort_comparisons_stop_at_the_wall_clock_without_charging_loop_iterations() {
        let items: Vec<Value> = (0..10_000)
            .map(|i| Value::Int((i * 7919) % 10_000))
            .collect();
        let text = work_error("sort", items, None);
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
        let text = work_error("sort_by", items, Some(&block));
        assert_wall_clock_error(&text);
    }

    #[test]
    fn uniq_and_flatten_stop_at_the_wall_clock_without_charging_loop_iterations() {
        for name in ["uniq", "flatten"] {
            let items = (0..10_000).map(Value::Int).collect();
            assert_wall_clock_error(&work_error(name, items, None));
        }
    }

    #[test]
    fn a_sort_stopped_by_the_wall_clock_does_not_panic() {
        // In this order the standard library notices if every comparison from
        // the first poll on answers "equal".
        let items = (0..300).map(|i| Value::Int(i * i * 7877 % 1013)).collect();
        assert_wall_clock_error(&work_error("sort", items, None));
    }
}
