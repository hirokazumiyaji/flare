use std::error::Error;

use crate::ast::Block;
use crate::runtime::builtins::universal_value_builtin;
use crate::runtime::contract::CallContract;
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::{checked_array_index, eval_index, expect_string};
use crate::value::{DocRef, Value};

pub mod array;
pub mod int;
pub mod map;
pub mod misc;
pub mod query;
pub mod string;

/// Read the arguments of `slice(start, len)`. A number too large for `usize`
/// is past the end of every value.
fn slice_bounds(args: &[Value]) -> Result<(usize, usize), Box<dyn Error>> {
    let bound = |index: usize, name: &str| match args.get(index) {
        Some(Value::Int(n)) if *n < 0 => Err(format!("slice {name} must be >= 0")),
        Some(Value::Int(n)) => Ok(checked_array_index(*n).unwrap_or(usize::MAX)),
        _ => Err(format!("slice {name} must be an int")),
    };
    Ok((bound(0, "start")?, bound(1, "len")?))
}

/// What an error calls a receiver with methods of its own.
fn receiver_name(receiver: &Value) -> Option<&'static str> {
    Some(match receiver {
        Value::CollectionRef(_) | Value::CollectionGroupRef(_) | Value::QueryRef(_) => "query",
        Value::Array(_) => "array",
        Value::Str(_) => "string",
        Value::Int(_) => "int",
        Value::Timestamp(_) => "timestamp",
        Value::Bytes(_) => "bytes",
        Value::AuthSession(_) => "auth session",
        Value::Map(_) => "map",
        _ => return None,
    })
}

pub fn method_call_label(receiver: &Value, name: &str) -> String {
    match receiver {
        Value::Module(module) => format!("{}.{name}", module.name()),
        Value::CollectionRef(_) if name == "doc" => format!("collection method {name}"),
        _ => {
            let receiver = receiver_name(receiver).unwrap_or(receiver.type_name());
            format!("{receiver} method {name}")
        }
    }
}

fn unknown_method(receiver: &Value, name: &str) -> RuntimeError {
    let name = name.to_string();
    match receiver {
        Value::Nil => RuntimeError::CannotCallMethodOnNil(name),
        Value::Module(module) => RuntimeError::UnknownModuleMethod {
            module: module.name().to_string(),
            name,
        },
        _ => match receiver_name(receiver) {
            Some(receiver) => RuntimeError::UnknownMethod {
                receiver: receiver.to_string(),
                name,
            },
            None => RuntimeError::CannotCallMethodOnType {
                name,
                type_name: receiver.type_name().to_string(),
            },
        },
    }
}

/// Method names with what a call to each must look like.
pub type MethodTable = [(&'static str, CallContract)];

const UNIVERSAL_METHODS: &MethodTable = &[
    ("nil?", CallContract::exact(0)),
    ("to_s", CallContract::exact(0)),
    ("inspect", CallContract::exact(0)),
    ("type_of", CallContract::exact(0)),
];

const COLLECTION_METHODS: &MethodTable = &[("doc", CallContract::exact(1))];

pub(crate) const VALUE_TYPE_METHODS: &[(&str, &[&MethodTable])] = &[
    ("Array", &[array::ARRAY_METHODS]),
    ("Str", &[string::STR_METHODS]),
    ("Map", &[map::MAP_METHODS]),
    ("Bytes", &[misc::BYTES_METHODS]),
    ("Int", &[int::INT_METHODS]),
    ("Timestamp", &[misc::TIMESTAMP_METHODS]),
    ("CollectionRef", &[COLLECTION_METHODS, query::QUERY_METHODS]),
    ("CollectionGroupRef", &[query::QUERY_METHODS]),
    ("QueryRef", &[query::QUERY_METHODS]),
];

/// What a call of the method `name` of `receiver` may pass.
pub fn method_contract(
    receiver: &Value,
    name: &str,
) -> Result<&'static CallContract, RuntimeError> {
    let lookup = |table: &'static MethodTable| {
        table
            .iter()
            .find_map(|(method, contract)| (*method == name).then_some(contract))
    };
    match receiver {
        Value::CollectionRef(_) => {
            lookup(COLLECTION_METHODS).or_else(|| lookup(query::QUERY_METHODS))
        }
        Value::CollectionGroupRef(_) | Value::QueryRef(_) => lookup(query::QUERY_METHODS),
        Value::Array(_) => lookup(array::ARRAY_METHODS),
        Value::Str(_) => lookup(string::STR_METHODS),
        Value::Timestamp(_) => lookup(misc::TIMESTAMP_METHODS),
        Value::Bytes(_) => lookup(misc::BYTES_METHODS),
        Value::Map(_) => lookup(map::MAP_METHODS),
        Value::Int(_) => lookup(int::INT_METHODS),
        _ => None,
    }
    .or_else(|| lookup(UNIVERSAL_METHODS))
    .ok_or_else(|| unknown_method(receiver, name))
}

/// Every method name that some value accepts after `.`, sorted.
pub fn value_method_names() -> Vec<&'static str> {
    method_names(
        VALUE_TYPE_METHODS
            .iter()
            .flat_map(|(_, tables)| tables.iter().copied()),
    )
}

#[cfg(feature = "cli")]
pub(crate) fn type_method_names(name: &str) -> Option<Vec<&'static str>> {
    VALUE_TYPE_METHODS
        .iter()
        .find(|(type_name, _)| *type_name == name)
        .map(|(_, tables)| method_names(tables.iter().copied()))
}

fn method_names(tables: impl Iterator<Item = &'static MethodTable>) -> Vec<&'static str> {
    let mut names: Vec<_> = tables
        .chain([UNIVERSAL_METHODS])
        .flat_map(|table| table.iter().map(|(name, _)| *name))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Calls a method that `method_contract` knows, with what the contract allows.
pub fn eval_method_call(
    rt: &mut Evaluator<'_>,
    receiver: Value,
    name: &str,
    args: Vec<Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    if name == "nil?" {
        return Ok(ExecFlow::Value(Value::Bool(matches!(receiver, Value::Nil))));
    }
    if let Some(handler) = universal_value_builtin(name) {
        return handler(rt, vec![receiver], None);
    }

    if name == "dig" {
        let mut value = receiver;
        for key in args {
            match &value {
                Value::Nil => return Ok(ExecFlow::Value(Value::Nil)),
                Value::Array(_) | Value::Map(_) => {
                    rt.poll_wall_clock()?;
                    value = eval_index(&value, key)?;
                }
                _ => return Err(format!("cannot dig into {}", value.type_name()).into()),
            }
        }
        return Ok(ExecFlow::Value(value));
    }

    match receiver {
        Value::CollectionRef(collection) if name == "doc" => {
            let path = collection.path.document(expect_string(args.first())?)?;
            Ok(ExecFlow::Value(Value::DocRef(DocRef { path })))
        }
        Value::CollectionRef(collection) => {
            query::eval_query_method(rt, collection.to_query(), name, args).map(ExecFlow::Value)
        }
        Value::CollectionGroupRef(group) => {
            query::eval_query_method(rt, group.to_query(), name, args).map(ExecFlow::Value)
        }
        Value::QueryRef(query) => {
            query::eval_query_method(rt, query.into_inner(), name, args).map(ExecFlow::Value)
        }
        Value::Array(mut items) if name == "compact" => {
            if items.iter().any(|item| matches!(item, Value::Nil)) {
                items.make_mut().retain(|item| !matches!(item, Value::Nil));
            }
            Ok(ExecFlow::Value(Value::Array(items)))
        }
        Value::Map(mut entries) if name == "compact" => {
            if entries.values().any(|value| matches!(value, Value::Nil)) {
                entries
                    .make_mut()
                    .retain(|_, value| !matches!(value, Value::Nil));
            }
            Ok(ExecFlow::Value(Value::Map(entries)))
        }
        Value::Array(items) => match block {
            Some(block) => array::eval_array_block_method(rt, &items, name, args, block),
            None => array::eval_array_method(rt, &items, name, args),
        },
        Value::Timestamp(ts) => misc::eval_timestamp_method(ts, name, args),
        Value::Bytes(bytes) => misc::eval_bytes_method(rt, &bytes, name),
        Value::Map(map) => map::eval_map_method(rt, &map, name, args, block),
        Value::Str(s) => string::eval_string_method(rt, &s, name, args, block),
        Value::Int(n) => int::eval_int_method(rt, n, name, block),
        _ => unreachable!("no contract for {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_script;

    #[test]
    fn every_listed_method_is_implemented() {
        for (receiver, table) in [
            ("nil", UNIVERSAL_METHODS),
            ("col(\"c\")", COLLECTION_METHODS),
            ("col(\"c\")", query::QUERY_METHODS),
            ("[1, 2]", array::ARRAY_METHODS),
            ("\"abc\"", string::STR_METHODS),
            ("timestamp(0)", misc::TIMESTAMP_METHODS),
            ("bytes(\"a\")", misc::BYTES_METHODS),
            ("{a: 1}", map::MAP_METHODS),
            ("1", int::INT_METHODS),
        ] {
            for (name, contract) in table {
                let args = vec!["0"; contract.positional.min].join(", ");
                let mut blocks = vec![String::new()];
                if let Some(block) = contract.block {
                    if block.required {
                        blocks.clear();
                    }
                    blocks.push(format!(
                        " {{ |{}| 0 }}",
                        ["a", "b"][..block.arity.max].join(", ")
                    ));
                }
                for block in blocks {
                    let script = format!("({receiver}).{name}({args}){block}");
                    if let Err(error) = run_script(&script) {
                        let error = error.to_string();
                        for rejected in [
                            "unknown",
                            "requires {",
                            "block expects",
                            "does not take a block",
                        ] {
                            assert!(!error.contains(rejected), "{script}: {error}");
                        }
                    }
                }
            }
        }
    }
}
