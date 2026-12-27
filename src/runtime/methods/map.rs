use std::collections::BTreeMap;
use std::error::Error;

use crate::runtime::contract::CallContract;
use crate::runtime::evaluator::ExecFlow;
use crate::value::Value;

use super::MethodTable;

pub const MAP_METHODS: &MethodTable = &[
    ("dig", CallContract::range(1, usize::MAX)),
    ("keys", CallContract::exact(0)),
    ("values", CallContract::exact(0)),
    ("len", CallContract::exact(0)),
    ("empty?", CallContract::exact(0)),
    ("entries", CallContract::exact(0)),
    ("compact", CallContract::exact(0)),
    ("has_key", CallContract::exact(1)),
    ("key?", CallContract::exact(1)),
    ("delete", CallContract::exact(1)),
    ("merge", CallContract::exact(1)),
];

pub fn eval_map_method(
    map: &BTreeMap<String, Value>,
    name: &str,
    args: Vec<Value>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "keys" => Ok(ExecFlow::Value(Value::Array(
            map.keys().map(|key| Value::from(key.as_str())).collect(),
        ))),
        "values" => Ok(ExecFlow::Value(Value::Array(
            map.values().cloned().collect(),
        ))),
        "len" => Ok(ExecFlow::Value(Value::Int(map.len() as i64))),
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
