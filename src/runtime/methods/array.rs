use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::error::Error;

use crate::ast::Block;
use crate::domain::accounting::{Measure, TreeBudget, ValueCost};
use crate::error::check_limit;
use crate::runtime::contract::CallContract;
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::{LimitedText, Shared, Value};

use super::{slice_bounds, MethodTable};

/// Stable sort that fails if the time of the script is over.
///
/// It still sorts to the end then: the standard library panics if the
/// comparisons contradict each other, so none may be cut short.
fn sort_in_time<T>(
    rt: &Evaluator<'_>,
    items: &mut [T],
    order: impl Fn(&T, &T) -> Ordering,
) -> Result<(), Box<dyn Error>> {
    let mut comparisons = 0u32;
    let mut in_time = Ok(());
    items.sort_by(|a, b| {
        // Not `poll_wall_clock`: with its shared count, sorting numbers takes a
        // fifth longer.
        comparisons = comparisons.wrapping_add(1);
        if comparisons.is_multiple_of(1024) {
            in_time = rt.check_wall_clock();
        }
        order(a, b)
    });
    in_time
}

pub const ARRAY_METHODS: &MethodTable = &[
    ("dig", CallContract::range(1, usize::MAX)),
    ("each", CallContract::exact(0).with_block(1, 1)),
    ("each_slice", CallContract::exact(1).with_block(1, 1)),
    ("map", CallContract::exact(0).with_block(1, 1)),
    ("filter_map", CallContract::exact(0).with_block(1, 1)),
    ("flat_map", CallContract::exact(0).with_block(1, 1)),
    ("group_by", CallContract::exact(0).with_block(1, 1)),
    ("tally", CallContract::exact(0)),
    ("filter", CallContract::exact(0).with_block(1, 1)),
    ("select", CallContract::exact(0).with_block(1, 1)),
    ("reject", CallContract::exact(0).with_block(1, 1)),
    ("partition", CallContract::exact(0).with_block(1, 1)),
    ("find", CallContract::exact(0).with_block(1, 1)),
    ("each_with_index", CallContract::exact(0).with_block(2, 2)),
    ("map_with_index", CallContract::exact(0).with_block(2, 2)),
    ("sort_by", CallContract::exact(0).with_block(1, 1)),
    ("min_by", CallContract::exact(0).with_block(1, 1)),
    ("max_by", CallContract::exact(0).with_block(1, 1)),
    ("any", CallContract::exact(0).with_block(1, 1)),
    ("all", CallContract::exact(0).with_block(1, 1)),
    ("any?", CallContract::exact(0).with_optional_block(1, 1)),
    ("all?", CallContract::exact(0).with_optional_block(1, 1)),
    ("none?", CallContract::exact(0).with_optional_block(1, 1)),
    ("one?", CallContract::exact(0).with_optional_block(1, 1)),
    ("count", CallContract::range(0, 1).with_optional_block(1, 1)),
    ("sum", CallContract::range(0, 1).with_optional_block(1, 1)),
    ("reduce", CallContract::range(0, 1).with_block(2, 2)),
    ("inject", CallContract::range(0, 1).with_block(2, 2)),
    ("len", CallContract::exact(0)),
    ("size", CallContract::exact(0)),
    ("length", CallContract::exact(0)),
    ("empty?", CallContract::exact(0)),
    ("sort", CallContract::exact(0)),
    ("min", CallContract::exact(0)),
    ("max", CallContract::exact(0)),
    ("minmax", CallContract::exact(0)),
    ("reverse", CallContract::exact(0)),
    ("first", CallContract::exact(0)),
    ("last", CallContract::exact(0)),
    ("uniq", CallContract::exact(0)),
    ("flatten", CallContract::exact(0)),
    ("compact", CallContract::exact(0)),
    ("contains", CallContract::exact(1)),
    ("include?", CallContract::exact(1)),
    ("take", CallContract::exact(1)),
    ("drop", CallContract::exact(1)),
    ("slice", CallContract::exact(2)),
    ("join", CallContract::range(0, 1)),
    ("to_h", CallContract::exact(0)),
];

fn eval_array_quantifier(
    rt: &mut Evaluator<'_>,
    items: &[Value],
    name: &str,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let target = !matches!(name, "all" | "all?");
    let stop_after = if name == "one?" { 2 } else { 1 };
    let mut matches = 0;
    for item in items {
        rt.consume_loop_iteration()?;
        let truthy = match block {
            Some(block) => match rt.call_block(block, [item.clone()])? {
                ExecFlow::Value(value) => value.truthy(),
                flow @ ExecFlow::Return(_) => return Ok(flow),
            },
            None => item.truthy(),
        };
        if truthy == target {
            matches += 1;
            if matches == stop_after {
                break;
            }
        }
    }
    let result = match name {
        "any" | "any?" | "one?" => matches == 1,
        _ => matches == 0,
    };
    Ok(ExecFlow::Value(Value::Bool(result)))
}

fn eval_array_count(
    rt: &mut Evaluator<'_>,
    items: &[Value],
    target: Option<&Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut count = 0;
    if let Some(target) = target {
        for item in items {
            rt.consume_loop_iteration()?;
            count += i64::from(item == target);
        }
    } else if let Some(block) = block {
        for item in items {
            rt.consume_loop_iteration()?;
            match rt.call_block(block, [item.clone()])? {
                ExecFlow::Value(value) => count += i64::from(value.truthy()),
                flow @ ExecFlow::Return(_) => return Ok(flow),
            }
        }
    } else {
        count = items.len() as i64;
    }
    Ok(ExecFlow::Value(Value::Int(count)))
}

fn eval_array_sum(
    rt: &mut Evaluator<'_>,
    items: &[Value],
    args: Vec<Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let Value::Int(mut total) = args.into_iter().next().unwrap_or(Value::Int(0)) else {
        return Err("sum expects integers".into());
    };
    for item in items {
        rt.consume_loop_iteration()?;
        let value = match block {
            Some(block) => match rt.call_block(block, [item.clone()])? {
                ExecFlow::Value(value) => value,
                flow @ ExecFlow::Return(_) => return Ok(flow),
            },
            None => item.clone(),
        };
        let Value::Int(value) = value else {
            return Err("sum expects integers".into());
        };
        total = total
            .checked_add(value)
            .ok_or(RuntimeError::IntegerOverflow)?;
    }
    Ok(ExecFlow::Value(Value::Int(total)))
}

fn append_flattened(
    out: &mut Vec<Value>,
    budget: &mut TreeBudget,
    value: Value,
    max_depth: Option<usize>,
) -> Result<(), Box<dyn Error>> {
    let measure = Measure::of(&value);
    if let Value::Array(items) = value {
        // The nested array's root is replaced by the result's already charged root.
        budget.charge(ValueCost {
            nodes: measure.cost.nodes - 1,
            ..measure.cost
        })?;
        out.extend(items.iter().cloned());
    } else {
        check_limit("value nesting", measure.depth + 1, max_depth)?;
        budget.charge(measure.cost)?;
        out.push(value);
    }
    Ok(())
}

/// The methods that call a block for the items.
pub fn eval_array_block_method(
    rt: &mut Evaluator<'_>,
    items: &[Value],
    name: &str,
    args: Vec<Value>,
    block: &Block,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "each_slice" => {
            let size = match args[0] {
                Value::Int(size) if size > 0 => usize::try_from(size).unwrap_or(usize::MAX),
                _ => return Err("each_slice size must be a positive int".into()),
            };
            for chunk in items.chunks(size) {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [Value::from(chunk.to_vec())])? {
                    ExecFlow::Value(_) => {}
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::Nil))
        }
        "each" | "each_with_index" => {
            for (item, index) in items.iter().zip(0..) {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [item.clone(), Value::Int(index)])? {
                    ExecFlow::Value(_) => {}
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::Nil))
        }
        "map" | "map_with_index" | "filter_map" | "flat_map" => {
            let mut out = vec![];
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for (item, index) in items.iter().zip(0..) {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [item.clone(), Value::Int(index)])? {
                    ExecFlow::Value(v) if name == "filter_map" && !v.truthy() => continue,
                    ExecFlow::Value(v) if name == "flat_map" => {
                        append_flattened(&mut out, &mut budget, v, rt.limits.max_value_depth)?;
                    }
                    ExecFlow::Value(v) => {
                        budget.charge_value(&v)?;
                        out.push(v);
                    }
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "group_by" => {
            let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for item in items {
                rt.consume_loop_iteration()?;
                let key = match rt.call_block(block, [item.clone()])? {
                    ExecFlow::Value(Value::Str(key)) => key,
                    ExecFlow::Value(_) => return Err("group_by key must be a string".into()),
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                };
                budget.charge_value(item)?;
                if let Some(group) = groups.get_mut(key.as_str()) {
                    group.push(item.clone());
                } else {
                    budget.charge(ValueCost {
                        nodes: 1,
                        bytes: key.len(),
                    })?;
                    groups.insert(key.to_string(), vec![item.clone()]);
                }
            }
            let groups = groups
                .into_iter()
                .map(|(key, items)| (key, Value::from(items)))
                .collect::<BTreeMap<_, _>>();
            Ok(ExecFlow::Value(Value::from(groups)))
        }
        "filter" | "select" | "reject" => {
            let kept = name != "reject";
            let mut out = vec![];
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [item.clone()])? {
                    ExecFlow::Value(v) if v.truthy() == kept => out.push(item.clone()),
                    ExecFlow::Value(_) => {}
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "partition" => {
            let mut matches = Vec::new();
            let mut rest = Vec::new();
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [item.clone()])? {
                    ExecFlow::Value(v) if v.truthy() => matches.push(item.clone()),
                    ExecFlow::Value(_) => rest.push(item.clone()),
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::from(vec![
                Value::from(matches),
                Value::from(rest),
            ])))
        }
        "find" => {
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [item.clone()])? {
                    ExecFlow::Value(v) if v.truthy() => return Ok(ExecFlow::Value(item.clone())),
                    ExecFlow::Value(_) => {}
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::Nil))
        }
        "any" | "all" | "any?" | "all?" | "none?" | "one?" => {
            eval_array_quantifier(rt, items, name, Some(block))
        }
        "count" => eval_array_count(rt, items, args.first(), Some(block)),
        "sum" => eval_array_sum(rt, items, args, Some(block)),
        "reduce" | "inject" => {
            let mut items = items.iter();
            let Some(mut acc) = args.into_iter().next().or_else(|| items.next().cloned()) else {
                return Ok(ExecFlow::Value(Value::Nil));
            };
            for item in items {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [acc, item.clone()])? {
                    ExecFlow::Value(v) => acc = v,
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(acc))
        }
        "min_by" | "max_by" => {
            let order = if name == "min_by" {
                Ordering::Less
            } else {
                Ordering::Greater
            };
            let mut best: Option<(&Value, Value)> = None;
            for item in items {
                rt.consume_loop_iteration()?;
                let key = match rt.call_block(block, [item.clone()])? {
                    ExecFlow::Value(key) => key,
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                };
                if best
                    .as_ref()
                    .is_none_or(|(_, best_key)| key.cmp_for_order(best_key) == order)
                {
                    best = Some((item, key));
                }
            }
            Ok(ExecFlow::Value(
                best.map(|(item, _)| item.clone()).unwrap_or(Value::Nil),
            ))
        }
        "sort_by" => {
            let mut keyed = Vec::with_capacity(items.len());
            // The sort keys are temporary values, but every one is a clone the
            // script can make the block return; charge them against the same
            // budget so `sort_by { b }` cannot hold one clone per element.
            let mut key_budget = TreeBudget::new(rt.limits.value_cost());
            for item in items {
                match rt.call_block(block, [item.clone()])? {
                    ExecFlow::Value(k) => {
                        key_budget.charge_value(&k)?;
                        keyed.push((k, item));
                    }
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            sort_in_time(rt, &mut keyed, |(a, _), (b, _)| a.cmp_for_order(b))?;
            let sorted = keyed.into_iter().map(|(_, item)| item.clone()).collect();
            Ok(ExecFlow::Value(Value::Array(sorted)))
        }
        _ => unreachable!("no contract for {name}"),
    }
}

fn eval_array_extreme(
    rt: &mut Evaluator<'_>,
    items: &[Value],
    order: Ordering,
) -> Result<ExecFlow, Box<dyn Error>> {
    let Some((first, rest)) = items.split_first() else {
        return Ok(ExecFlow::Value(Value::Nil));
    };
    let mut best = first;
    for item in rest {
        rt.poll_wall_clock()?;
        if item.cmp_for_order(best) == order {
            best = item;
        }
    }
    Ok(ExecFlow::Value(best.clone()))
}

/// The methods that take no block.
pub fn eval_array_method(
    rt: &mut Evaluator<'_>,
    items: &Shared<Vec<Value>>,
    name: &str,
    args: Vec<Value>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "any?" | "all?" | "none?" | "one?" => eval_array_quantifier(rt, items, name, None),
        "count" => eval_array_count(rt, items, args.first(), None),
        "sum" => eval_array_sum(rt, items, args, None),
        "tally" => {
            let mut counts = BTreeMap::new();
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for item in items {
                rt.consume_loop_iteration()?;
                let Value::Str(key) = item else {
                    return Err("tally expects strings".into());
                };
                if let Some(Value::Int(count)) = counts.get_mut(key.as_str()) {
                    *count += 1;
                } else {
                    budget.charge(ValueCost {
                        nodes: 1,
                        bytes: key.len(),
                    })?;
                    counts.insert(key.to_string(), Value::Int(1));
                }
            }
            Ok(ExecFlow::Value(Value::from(counts)))
        }
        "contains" | "include?" => {
            let found = items.contains(&args[0]);
            Ok(ExecFlow::Value(Value::Bool(found)))
        }
        "to_h" => {
            let mut map = BTreeMap::new();
            for item in items {
                rt.poll_wall_clock()?;
                let error = "to_h expects [string, value] pairs";
                let Value::Array(pair) = item else {
                    return Err(error.into());
                };
                let [Value::Str(key), value] = pair.as_slice() else {
                    return Err(error.into());
                };
                map.insert(key.to_string(), value.clone());
            }
            Ok(ExecFlow::Value(Value::from(map)))
        }
        "join" => {
            let sep = match args.first() {
                Some(Value::Str(sep)) => sep.as_str(),
                Some(_) => return Err("join separator must be a string".into()),
                None => "",
            };
            let mut text = LimitedText::new(rt.limits.max_string_bytes);
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    text.push_str(sep)?;
                }
                text.push(item)?;
            }
            Ok(ExecFlow::Value(Value::from(text.into_string())))
        }
        "len" | "size" | "length" => Ok(ExecFlow::Value(Value::Int(items.len() as i64))),
        "empty?" => Ok(ExecFlow::Value(Value::Bool(items.is_empty()))),
        "sort" => {
            let mut sorted = items.to_vec();
            sort_in_time(rt, &mut sorted, Value::cmp_for_order)?;
            Ok(ExecFlow::Value(Value::from(sorted)))
        }
        "min" => eval_array_extreme(rt, items, Ordering::Less),
        "max" => eval_array_extreme(rt, items, Ordering::Greater),
        "minmax" => {
            let Some((first, rest)) = items.split_first() else {
                return Ok(ExecFlow::Value(Value::from(vec![Value::Nil, Value::Nil])));
            };
            let mut min = first;
            let mut max = first;
            for item in rest {
                rt.poll_wall_clock()?;
                if item.cmp_for_order(min).is_lt() {
                    min = item;
                } else if item.cmp_for_order(max).is_gt() {
                    max = item;
                }
            }
            Ok(ExecFlow::Value(Value::from(vec![min.clone(), max.clone()])))
        }
        "reverse" => {
            let rev = items.iter().rev().cloned().collect();
            Ok(ExecFlow::Value(Value::Array(rev)))
        }
        "first" => Ok(ExecFlow::Value(
            items.first().cloned().unwrap_or(Value::Nil),
        )),
        "last" => Ok(ExecFlow::Value(items.last().cloned().unwrap_or(Value::Nil))),
        "take" | "drop" => {
            let count = match args[0] {
                Value::Int(n) if n >= 0 => usize::try_from(n).unwrap_or(usize::MAX),
                _ => return Err(format!("{name} count must be a non-negative int").into()),
            };
            let (head, tail) = items.split_at(count.min(items.len()));
            let kept = if name == "take" { head } else { tail };
            let result = if kept.len() == items.len() {
                items.clone()
            } else {
                kept.to_vec().into()
            };
            Ok(ExecFlow::Value(Value::Array(result)))
        }
        "slice" => {
            let (start, len) = slice_bounds(&args)?;
            let start = start.min(items.len());
            let end = start.saturating_add(len).min(items.len());
            Ok(ExecFlow::Value(Value::from(items[start..end].to_vec())))
        }
        "uniq" => {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for item in items {
                rt.poll_wall_clock()?;
                if seen.insert(item) {
                    out.push(item.clone());
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "flatten" => {
            let mut out = Vec::new();
            for item in items {
                rt.poll_wall_clock()?;
                match item {
                    Value::Array(nested) => out.extend(nested.iter().cloned()),
                    other => out.push(other.clone()),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        _ => unreachable!("no contract for {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Expr, ExprKind, Stmt};
    use crate::error::Span;
    use crate::firestore::InMemoryFirestore;
    use crate::limits::RuntimeLimits;
    use crate::runtime::methods::eval_method_call;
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
            match eval_method_call(&mut rt, Value::from(items), name, vec![], block) {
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
    fn extrema_stop_at_the_wall_clock_without_charging_loop_iterations() {
        for name in ["min", "max", "minmax"] {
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
