use std::error::Error;

use crate::auth::AuthSession;
use crate::error::BudgetError;
use crate::runtime::contract::CallContract;
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::{check_timestamp_range, expect_int};
use crate::value::{Timestamp, Value};

pub fn timestamp_method_contract(name: &str) -> Option<CallContract> {
    match name {
        "to_unix" | "to_rfc3339" => Some(CallContract::exact(0)),
        "add_seconds" => Some(CallContract::exact(1)),
        _ => None,
    }
}

pub fn bytes_method_contract(name: &str) -> Option<CallContract> {
    match name {
        "len" | "to_str" | "to_array" => Some(CallContract::exact(0)),
        _ => None,
    }
}

pub fn auth_session_method_contract(_name: &str) -> Option<CallContract> {
    None
}

pub fn eval_timestamp_method(
    ts: Timestamp,
    name: &str,
    args: Vec<Value>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "to_unix" => Ok(ExecFlow::Value(Value::Int(ts.seconds))),
        "to_rfc3339" => Ok(ExecFlow::Value(Value::Str(ts.to_rfc3339()?))),
        "add_seconds" => {
            let seconds = ts
                .seconds
                .checked_add(expect_int(args.first())?)
                .ok_or(RuntimeError::IntegerOverflow)?;
            check_timestamp_range(seconds)?;
            Ok(ExecFlow::Value(Value::Timestamp(Timestamp { seconds })))
        }
        _ => Err(RuntimeError::UnknownMethod {
            receiver: "timestamp".to_string(),
            name: name.to_string(),
        }
        .into()),
    }
}

pub fn eval_bytes_method(
    rt: &mut Evaluator<'_>,
    bytes: Vec<u8>,
    name: &str,
    _args: Vec<Value>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "len" => Ok(ExecFlow::Value(Value::Int(bytes.len() as i64))),
        "to_str" => {
            let s = String::from_utf8(bytes)
                .map_err(|e| format!("invalid UTF-8 at byte {}", e.utf8_error().valid_up_to()))?;
            Ok(ExecFlow::Value(Value::Str(s)))
        }
        "to_array" => {
            if let Some(max) = rt.limits.max_value_nodes {
                let total_nodes = bytes.len().saturating_add(1);
                if total_nodes > max {
                    return Err(
                        BudgetError::new(format!("value node limit exceeded (max {max})")).into(),
                    );
                }
            }
            Ok(ExecFlow::Value(Value::Array(
                bytes.into_iter().map(|b| Value::Int(b as i64)).collect(),
            )))
        }
        _ => Err(RuntimeError::UnknownMethod {
            receiver: "bytes".to_string(),
            name: name.to_string(),
        }
        .into()),
    }
}

pub fn eval_auth_session_method(
    _session: &AuthSession,
    name: &str,
    _args: Vec<Value>,
) -> Result<ExecFlow, Box<dyn Error>> {
    Err(RuntimeError::UnknownMethod {
        receiver: "auth session".to_string(),
        name: name.to_string(),
    }
    .into())
}
