use std::collections::BTreeMap;
use std::error::Error;

use crate::ast::Block;
use crate::domain::accounting::{TreeBudget, ValueCost};
use crate::runtime::contract::CallContract;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::{Shared, Value};

use super::MethodTable;

pub const MAP_METHODS: &MethodTable = &[
    ("each", CallContract::exact(0).with_block(2, 2)),
    ("map", CallContract::exact(0).with_block(2, 2)),
    ("select", CallContract::exact(0).with_block(2, 2)),
    ("reject", CallContract::exact(0).with_block(2, 2)),
    ("transform_values", CallContract::exact(0).with_block(1, 1)),
    ("dig", CallContract::range(1, usize::MAX)),
    ("fetch", CallContract::range(1, 2).with_optional_block(0, 1)),
    ("keys", CallContract::exact(0)),
    ("values", CallContract::exact(0)),
    ("values_at", CallContract::any()),
    ("len", CallContract::exact(0)),
    ("size", CallContract::exact(0)),
    ("length", CallContract::exact(0)),
    ("empty?", CallContract::exact(0)),
    ("entries", CallContract::exact(0)),
    ("compact", CallContract::exact(0)),
    ("has_key", CallContract::exact(1)),
    ("key?", CallContract::exact(1)),
    ("delete", CallContract::exact(1)),
    ("merge", CallContract::exact(1)),
    ("slice", CallContract::any()),
    ("except", CallContract::any()),
];

pub fn eval_map_method(
    rt: &mut Evaluator<'_>,
    mut map: Shared<BTreeMap<String, Value>>,
    name: &str,
    args: Vec<Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "each" | "map" => {
            let block = block.expect("validated required block");
            let mut results = (name == "map").then(Vec::new);
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for (key, value) in &map {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [Value::from(key.as_str()), value.clone()])? {
                    ExecFlow::Value(value) => {
                        if let Some(out) = &mut results {
                            budget.charge_value(&value)?;
                            out.push(value);
                        }
                    }
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(results.map_or(Value::Nil, Value::from)))
        }
        "select" | "reject" => {
            let block = block.expect("validated required block");
            let keep = name == "select";
            let mut kept = Vec::new();
            for (key, value) in &map {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [Value::from(key.as_str()), value.clone()])? {
                    ExecFlow::Value(v) if v.truthy() == keep => {
                        kept.push((key.clone(), value.clone()));
                    }
                    ExecFlow::Value(_) => {}
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::Map(kept.into_iter().collect())))
        }
        "transform_values" => {
            let block = block.expect("validated required block");
            let mut out = BTreeMap::new();
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for (key, value) in &map {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [value.clone()])? {
                    ExecFlow::Value(value) => {
                        budget.charge(ValueCost {
                            nodes: 0,
                            bytes: key.len(),
                        })?;
                        budget.charge_value(&value)?;
                        out.insert(key.clone(), value);
                    }
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "fetch" => {
            let key = match args.first() {
                Some(Value::Str(key)) => key,
                _ => return Err("fetch key must be a string".into()),
            };
            if let Some(value) = map.get(key.as_str()) {
                return Ok(ExecFlow::Value(value.clone()));
            }
            if let Some(block) = block {
                return rt.call_block(block, [Value::Str(key.clone())]);
            }
            match args.get(1) {
                Some(default) => Ok(ExecFlow::Value(default.clone())),
                None => Err(format!("key not found: {key}").into()),
            }
        }
        "keys" => Ok(ExecFlow::Value(Value::Array(
            map.keys().map(|key| Value::from(key.as_str())).collect(),
        ))),
        "values" => Ok(ExecFlow::Value(Value::Array(
            map.values().cloned().collect(),
        ))),
        "values_at" => {
            let mut values = args;
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for slot in &mut values {
                rt.poll_wall_clock()?;
                let Value::Str(key) = slot else {
                    return Err("values_at key must be a string".into());
                };
                let value = map.get(key.as_str()).unwrap_or(&Value::Nil);
                budget.charge_value(value)?;
                *slot = value.clone();
            }
            Ok(ExecFlow::Value(Value::from(values)))
        }
        "len" | "size" | "length" => Ok(ExecFlow::Value(Value::Int(map.len() as i64))),
        "empty?" => Ok(ExecFlow::Value(Value::Bool(map.is_empty()))),
        "has_key" | "key?" => {
            let key = match args.first() {
                Some(Value::Str(k)) => k,
                _ => return Err(format!("{name} key must be a string").into()),
            };
            Ok(ExecFlow::Value(Value::Bool(map.contains_key(key.as_str()))))
        }
        "entries" => {
            let entries = map
                .iter()
                .map(|(k, v)| Value::from(vec![Value::from(k.as_str()), v.clone()]))
                .collect();
            Ok(ExecFlow::Value(Value::Array(entries)))
        }
        "slice" => {
            let mut out = BTreeMap::new();
            for key in &args {
                rt.poll_wall_clock()?;
                let Value::Str(key) = key else {
                    return Err("slice key must be a string".into());
                };
                if out.contains_key(key.as_str()) {
                    continue;
                }
                if let Some(value) = map.get(key.as_str()) {
                    out.insert(key.to_string(), value.clone());
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "except" => {
            let mut keys = Vec::new();
            for key in &args {
                rt.poll_wall_clock()?;
                let Value::Str(key) = key else {
                    return Err("except key must be a string".into());
                };
                if map.contains_key(key.as_str()) {
                    keys.push(key.as_str());
                }
            }
            if keys.is_empty() {
                return Ok(ExecFlow::Value(Value::Map(map)));
            }
            keys.sort_unstable();
            keys.dedup();
            let mut kept = Vec::with_capacity(map.len() - keys.len());
            let mut removed = keys.into_iter().peekable();
            for (key, value) in &map {
                rt.poll_wall_clock()?;
                if removed.next_if_eq(&key.as_str()).is_none() {
                    kept.push((key.clone(), value.clone()));
                }
            }
            Ok(ExecFlow::Value(Value::Map(kept.into_iter().collect())))
        }
        "delete" => {
            let key = match args.first() {
                Some(Value::Str(k)) => k,
                _ => return Err("delete key must be a string".into()),
            };
            if map.contains_key(key.as_str()) {
                map.make_mut().remove(key.as_str());
            }
            Ok(ExecFlow::Value(Value::Map(map)))
        }
        "merge" => {
            let other = match args.first() {
                Some(Value::Map(m)) => m,
                _ => return Err("merge argument must be a map".into()),
            };
            if map.is_empty() {
                return Ok(ExecFlow::Value(Value::Map(other.clone())));
            }
            if !other.is_empty() {
                map.make_mut()
                    .extend(other.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            Ok(ExecFlow::Value(Value::Map(map)))
        }
        _ => unreachable!("no contract for {name}"),
    }
}
