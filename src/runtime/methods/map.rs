use std::collections::BTreeMap;
use std::error::Error;

use crate::ast::Block;
use crate::domain::accounting::{TreeBudget, ValueCost};
use crate::runtime::contract::CallContract;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::Value;

use super::MethodTable;

pub const MAP_METHODS: &MethodTable = &[
    ("each", CallContract::exact(0).with_block(2, 2)),
    ("map", CallContract::exact(0).with_block(2, 2)),
    ("transform_values", CallContract::exact(0).with_block(1, 1)),
    ("dig", CallContract::range(1, usize::MAX)),
    ("fetch", CallContract::range(1, 2).with_optional_block(0, 1)),
    ("keys", CallContract::exact(0)),
    ("values", CallContract::exact(0)),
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
    map: &BTreeMap<String, Value>,
    name: &str,
    args: Vec<Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "each" | "map" => {
            let block = block.expect("validated required block");
            let mut results = (name == "map").then(Vec::new);
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for (key, value) in map {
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
        "transform_values" => {
            let block = block.expect("validated required block");
            let mut out = BTreeMap::new();
            let mut budget = TreeBudget::container(rt.limits.value_cost());
            for (key, value) in map {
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
            let mut keys = Vec::with_capacity(args.len());
            for key in &args {
                rt.poll_wall_clock()?;
                let Value::Str(key) = key else {
                    return Err("except key must be a string".into());
                };
                keys.push(key.as_str());
            }
            keys.sort_unstable();
            let mut out = BTreeMap::new();
            for (key, value) in map {
                rt.poll_wall_clock()?;
                if keys.binary_search(&key.as_str()).is_err() {
                    out.insert(key.clone(), value.clone());
                }
            }
            Ok(ExecFlow::Value(Value::from(out)))
        }
        "delete" => {
            let key = match args.first() {
                Some(Value::Str(k)) => k,
                _ => return Err("delete key must be a string".into()),
            };
            let mut new_map = map.clone();
            new_map.remove(key.as_str());
            Ok(ExecFlow::Value(Value::from(new_map)))
        }
        "merge" => {
            let other = match args.first() {
                Some(Value::Map(m)) => m,
                _ => return Err("merge argument must be a map".into()),
            };
            let mut new_map = map.clone();
            new_map.extend(other.iter().map(|(k, v)| (k.clone(), v.clone())));
            Ok(ExecFlow::Value(Value::from(new_map)))
        }
        _ => unreachable!("no contract for {name}"),
    }
}
