use std::collections::BTreeMap;
use std::error::Error;

use crate::ast::Block;
use crate::error::ServiceId;
use crate::runtime::builtins::{lookup_module_builtin, universal_value_builtin};
use crate::runtime::contract::{validate_call_contract, CallContract};
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::{checked_array_index, expect_string, validate_document_id};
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
    ("to_s", CallContract::exact(0)),
    ("inspect", CallContract::exact(0)),
    ("type_of", CallContract::exact(0)),
];

const COLLECTION_METHODS: &MethodTable = &[("doc", CallContract::exact(1))];

/// What a call of the method `name` of `receiver` may pass.
fn method_contract(receiver: &Value, name: &str) -> Result<CallContract, RuntimeError> {
    let tables: &[&MethodTable] = match receiver {
        Value::CollectionRef(_) => &[COLLECTION_METHODS, query::QUERY_METHODS],
        Value::CollectionGroupRef(_) | Value::QueryRef(_) => &[query::QUERY_METHODS],
        Value::Array(_) => &[array::ARRAY_METHODS],
        Value::Str(_) => &[string::STR_METHODS],
        Value::Timestamp(_) => &[misc::TIMESTAMP_METHODS],
        Value::Bytes(_) => &[misc::BYTES_METHODS],
        Value::Map(_) => &[map::MAP_METHODS],
        Value::Int(_) => &[int::INT_METHODS],
        _ => &[],
    };
    tables
        .iter()
        .chain([&UNIVERSAL_METHODS])
        .flat_map(|table| table.iter())
        .find_map(|(method, contract)| (*method == name).then_some(*contract))
        .ok_or_else(|| unknown_method(receiver, name))
}

/// Every method name that some value accepts after `.`, sorted.
pub fn value_method_names() -> Vec<&'static str> {
    let tables = [
        UNIVERSAL_METHODS,
        COLLECTION_METHODS,
        query::QUERY_METHODS,
        array::ARRAY_METHODS,
        string::STR_METHODS,
        misc::TIMESTAMP_METHODS,
        misc::BYTES_METHODS,
        map::MAP_METHODS,
        int::INT_METHODS,
    ];
    let mut names: Vec<_> = tables.concat().into_iter().map(|(name, _)| name).collect();
    names.sort();
    names.dedup();
    names
}

pub fn validate_method_call(
    receiver: &Value,
    name: &str,
    positional_len: usize,
    kwargs: &BTreeMap<String, Value>,
    block: Option<&Block>,
) -> Result<(), Box<dyn Error>> {
    validate_call_contract(
        &method_call_label(receiver, name),
        positional_len,
        kwargs,
        block,
        method_contract(receiver, name)?,
    )
}

pub fn required_service_for_method(receiver: &Value, name: &str) -> Option<ServiceId> {
    match receiver {
        Value::CollectionRef(_) | Value::CollectionGroupRef(_) | Value::QueryRef(_)
            if name == "get" || name == "count" =>
        {
            Some(ServiceId::Firestore)
        }
        Value::Module(module) => {
            lookup_module_builtin(*module, name).and_then(|spec| spec.required_service)
        }
        _ => None,
    }
}

/// Calls a method after `validate_method_call` has accepted the call.
pub fn eval_method_call(
    rt: &mut Evaluator<'_>,
    receiver: Value,
    name: &str,
    args: Vec<Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    if let Some(handler) = universal_value_builtin(name) {
        return handler(rt, vec![receiver], BTreeMap::new(), None);
    }

    match receiver {
        Value::CollectionRef(collection) if name == "doc" => {
            let id = expect_string(args.first())?;
            validate_document_id(id)?;
            Ok(ExecFlow::Value(Value::DocRef(DocRef {
                path: format!("{}/{}", collection.path, id),
            })))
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
        Value::Array(items) => match block {
            Some(block) => array::eval_array_block_method(rt, &items, name, args, block),
            None => array::eval_array_method(rt, &items, name, args),
        },
        Value::Timestamp(ts) => misc::eval_timestamp_method(ts, name, args),
        Value::Bytes(bytes) => misc::eval_bytes_method(rt, &bytes, name),
        Value::Map(map) => map::eval_map_method(&map, name, args),
        Value::Str(s) => string::eval_string_method(rt, &s, name, args),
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
                let block = contract.block.map_or(String::new(), |params| {
                    format!(" {{ |{}| 0 }}", ["a", "b"][..params.max].join(", "))
                });
                let script = format!("({receiver}).{name}({args}){block}");
                if let Err(error) = run_script(&script) {
                    let error = error.to_string();
                    assert!(!error.contains("unknown"), "{script}: {error}");
                }
            }
        }
    }
}
