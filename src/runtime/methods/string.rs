use std::error::Error;

use crate::error::BudgetError;
use crate::runtime::contract::CallContract;
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::Value;

use super::MethodTable;

pub const STR_METHODS: &MethodTable = &[
    ("len", CallContract::exact(0)),
    ("trim", CallContract::exact(0)),
    ("to_i", CallContract::exact(0)),
    ("upcase", CallContract::exact(0)),
    ("downcase", CallContract::exact(0)),
    ("split", CallContract::exact(1)),
    ("starts_with", CallContract::exact(1)),
    ("ends_with", CallContract::exact(1)),
    ("contains", CallContract::exact(1)),
    ("replace", CallContract::exact(2)),
    ("slice", CallContract::exact(2)),
];

pub fn eval_string_method(
    rt: &mut Evaluator<'_>,
    s: String,
    name: &str,
    args: Vec<Value>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "len" => Ok(ExecFlow::Value(Value::Int(s.chars().count() as i64))),
        "trim" => Ok(ExecFlow::Value(Value::Str(s.trim().to_string()))),
        "upcase" => Ok(ExecFlow::Value(Value::Str(s.to_uppercase()))),
        "downcase" => Ok(ExecFlow::Value(Value::Str(s.to_lowercase()))),
        "replace" => {
            let from = match args.first() {
                Some(Value::Str(from)) => from,
                _ => return Err("replace pattern must be a string".into()),
            };
            let to = match args.get(1) {
                Some(Value::Str(to)) => to,
                _ => return Err("replace replacement must be a string".into()),
            };
            if let Some(max) = rt.limits.max_string_bytes {
                // `str::replace` rewrites every non-overlapping match of
                // `from` (and every char boundary when `from` is empty), so
                // the result length is known before allocating it.  Saturation
                // keeps the estimate from overflowing; an overflow is far
                // larger than any finite `max` and is rejected below.
                let occurrences = s.matches(from.as_str()).count();
                let result_len = if to.len() >= from.len() {
                    s.len()
                        .saturating_add(occurrences.saturating_mul(to.len() - from.len()))
                } else {
                    s.len()
                        .saturating_sub(occurrences.saturating_mul(from.len() - to.len()))
                };
                if result_len > max {
                    return Err(BudgetError::new(format!(
                        "string size limit exceeded (max {max})"
                    ))
                    .into());
                }
            }
            Ok(ExecFlow::Value(Value::Str(s.replace(from, to))))
        }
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
            let start = start as usize;
            let len = len as usize;
            let out: String = s.chars().skip(start).take(len).collect();
            Ok(ExecFlow::Value(Value::Str(out)))
        }
        "split" => {
            let sep = match args.first() {
                Some(Value::Str(sep)) => sep,
                _ => return Err("split separator must be a string".into()),
            };
            // The result is one array node plus one node per piece.  Count the
            // pieces first so a large receiver cannot materialize an
            // over-budget array before `check_value` sees it.
            let piece_count = if sep.is_empty() {
                s.chars().count()
            } else {
                s.matches(sep.as_str()).count().saturating_add(1)
            };
            if let Some(max) = rt.limits.max_value_nodes {
                let total_nodes = piece_count.saturating_add(1);
                if total_nodes > max {
                    return Err(
                        BudgetError::new(format!("value node limit exceeded (max {max})")).into(),
                    );
                }
            }
            let max_string = rt.limits.max_string_bytes;
            let mut parts = Vec::with_capacity(piece_count);
            if sep.is_empty() {
                // Empty separator keeps the historical `chars()` behaviour:
                // one piece per character, without leading/trailing empties.
                for ch in s.chars() {
                    if let Some(max) = max_string {
                        if ch.len_utf8() > max {
                            return Err(BudgetError::new(format!(
                                "string size limit exceeded (max {max})"
                            ))
                            .into());
                        }
                    }
                    parts.push(Value::Str(ch.to_string()));
                }
            } else {
                for piece in s.split(sep.as_str()) {
                    if let Some(max) = max_string {
                        if piece.len() > max {
                            return Err(BudgetError::new(format!(
                                "string size limit exceeded (max {max})"
                            ))
                            .into());
                        }
                    }
                    parts.push(Value::Str(piece.to_string()));
                }
            }
            Ok(ExecFlow::Value(Value::Array(parts)))
        }
        "starts_with" => {
            let prefix = match args.first() {
                Some(Value::Str(prefix)) => prefix,
                _ => return Err("starts_with prefix must be a string".into()),
            };
            Ok(ExecFlow::Value(Value::Bool(s.starts_with(prefix.as_str()))))
        }
        "ends_with" => {
            let suffix = match args.first() {
                Some(Value::Str(suffix)) => suffix,
                _ => return Err("ends_with suffix must be a string".into()),
            };
            Ok(ExecFlow::Value(Value::Bool(s.ends_with(suffix.as_str()))))
        }
        "contains" => {
            let substr = match args.first() {
                Some(Value::Str(substr)) => substr,
                _ => return Err("contains substring must be a string".into()),
            };
            Ok(ExecFlow::Value(Value::Bool(s.contains(substr.as_str()))))
        }
        _ => Err(RuntimeError::UnknownMethod {
            receiver: "string".to_string(),
            name: name.to_string(),
        }
        .into()),
    }
}
