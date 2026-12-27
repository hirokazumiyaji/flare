use std::error::Error;

use crate::error::check_limit;
use crate::runtime::contract::CallContract;
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::{check_timestamp_range, expect_int};
use crate::value::{Timestamp, Value};

use super::MethodTable;

pub const TIMESTAMP_METHODS: &MethodTable = &[
    ("to_unix", CallContract::exact(0)),
    ("to_rfc3339", CallContract::exact(0)),
    ("iso8601", CallContract::exact(0)),
    ("year", CallContract::exact(0)),
    ("month", CallContract::exact(0)),
    ("day", CallContract::exact(0)),
    ("add_seconds", CallContract::exact(1)),
];

pub const BYTES_METHODS: &MethodTable = &[
    ("len", CallContract::exact(0)),
    ("size", CallContract::exact(0)),
    ("length", CallContract::exact(0)),
    ("empty?", CallContract::exact(0)),
    ("to_str", CallContract::exact(0)),
    ("to_array", CallContract::exact(0)),
];

pub fn eval_timestamp_method(
    ts: Timestamp,
    name: &str,
    args: Vec<Value>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "to_unix" => Ok(ExecFlow::Value(Value::Int(ts.seconds))),
        "to_rfc3339" | "iso8601" => Ok(ExecFlow::Value(Value::from(ts.to_rfc3339()?))),
        "year" => Ok(ExecFlow::Value(Value::Int(i64::from(ts.to_utc()?.year())))),
        "month" => Ok(ExecFlow::Value(Value::Int(i64::from(u8::from(
            ts.to_utc()?.month(),
        ))))),
        "day" => Ok(ExecFlow::Value(Value::Int(i64::from(ts.to_utc()?.day())))),
        "add_seconds" => {
            let seconds = ts
                .seconds
                .checked_add(expect_int(args.first())?)
                .ok_or(RuntimeError::IntegerOverflow)?;
            check_timestamp_range(seconds)?;
            Ok(ExecFlow::Value(Value::Timestamp(Timestamp { seconds })))
        }
        _ => unreachable!("no contract for {name}"),
    }
}

pub fn eval_bytes_method(
    rt: &mut Evaluator<'_>,
    bytes: &[u8],
    name: &str,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "len" | "size" | "length" => Ok(ExecFlow::Value(Value::Int(bytes.len() as i64))),
        "empty?" => Ok(ExecFlow::Value(Value::Bool(bytes.is_empty()))),
        "to_str" => {
            let s = std::str::from_utf8(bytes)
                .map_err(|e| format!("invalid UTF-8 at byte {}", e.valid_up_to()))?;
            Ok(ExecFlow::Value(Value::from(s)))
        }
        "to_array" => {
            let nodes = bytes.len().saturating_add(1);
            check_limit("value node", nodes, rt.limits.max_value_nodes)?;
            Ok(ExecFlow::Value(Value::Array(
                bytes.iter().map(|b| Value::Int(i64::from(*b))).collect(),
            )))
        }
        _ => unreachable!("no contract for {name}"),
    }
}
