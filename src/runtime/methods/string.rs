use std::error::Error;

use crate::ast::Block;
use crate::error::check_limit;
use crate::runtime::contract::CallContract;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::{Text, Value};

use super::{slice_bounds, MethodTable};

pub const STR_METHODS: &MethodTable = &[
    ("len", CallContract::exact(0)),
    ("size", CallContract::exact(0)),
    ("length", CallContract::exact(0)),
    ("empty?", CallContract::exact(0)),
    ("trim", CallContract::exact(0)),
    ("strip", CallContract::exact(0)),
    ("chars", CallContract::exact(0)),
    ("lines", CallContract::exact(0)),
    ("each_line", CallContract::exact(0).with_block(1, 1)),
    ("chomp", CallContract::exact(0)),
    ("to_i", CallContract::exact(0)),
    ("upcase", CallContract::exact(0)),
    ("downcase", CallContract::exact(0)),
    ("split", CallContract::range(0, 1)),
    ("starts_with", CallContract::exact(1)),
    ("start_with?", CallContract::exact(1)),
    ("ends_with", CallContract::exact(1)),
    ("end_with?", CallContract::exact(1)),
    ("contains", CallContract::exact(1)),
    ("include?", CallContract::exact(1)),
    ("replace", CallContract::exact(2)),
    ("delete_prefix", CallContract::exact(1)),
    ("delete_suffix", CallContract::exact(1)),
    ("slice", CallContract::exact(2)),
];

pub fn eval_string_method(
    rt: &mut Evaluator<'_>,
    s: &Text,
    name: &str,
    args: Vec<Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match name {
        "len" | "size" | "length" => Ok(ExecFlow::Value(Value::Int(s.char_count() as i64))),
        "empty?" => Ok(ExecFlow::Value(Value::Bool(s.is_empty()))),
        "trim" | "strip" => Ok(ExecFlow::Value(Value::from(s.trim()))),
        "chomp" => Ok(ExecFlow::Value(Value::from(
            s.strip_suffix("\r\n")
                .or_else(|| s.strip_suffix(['\n', '\r']))
                .unwrap_or(s),
        ))),
        "lines" => {
            let parts = s.split_inclusive('\n');
            string_parts(rt, parts.clone().count(), parts.map(Value::from))
        }
        "each_line" => {
            let block = block.expect("validated required block");
            for line in s.split_inclusive('\n') {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [Value::from(line)])? {
                    ExecFlow::Value(_) => {}
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::Str(s.clone())))
        }
        "upcase" => Ok(ExecFlow::Value(Value::from(s.to_uppercase()))),
        "downcase" => Ok(ExecFlow::Value(Value::from(s.to_lowercase()))),
        "replace" => {
            let from = match args.first() {
                Some(Value::Str(from)) => from,
                _ => return Err("replace pattern must be a string".into()),
            };
            let to = match args.get(1) {
                Some(Value::Str(to)) => to,
                _ => return Err("replace replacement must be a string".into()),
            };
            // Refused before it is built: the result can be far larger than its
            // parts.
            let occurrences = s.matches(from.as_str()).count();
            let kept = s.len() - occurrences * from.len();
            let bytes = kept.saturating_add(occurrences.saturating_mul(to.len()));
            check_limit("string size", bytes, rt.limits.max_string_bytes)?;
            Ok(ExecFlow::Value(Value::from(s.replace(from.as_str(), to))))
        }
        "delete_prefix" | "delete_suffix" => {
            let affix = match args.first() {
                Some(Value::Str(affix)) => affix,
                _ => return Err(format!("{name} argument must be a string").into()),
            };
            let stripped = if name == "delete_prefix" {
                s.strip_prefix(affix.as_str())
            } else {
                s.strip_suffix(affix.as_str())
            };
            let value = match stripped {
                Some(rest) if rest.len() != s.len() => Value::from(rest),
                _ => Value::Str(s.clone()),
            };
            Ok(ExecFlow::Value(value))
        }
        "slice" => {
            let (start, len) = slice_bounds(&args)?;
            Ok(ExecFlow::Value(Value::from(s.slice_chars(start, len))))
        }
        "split" | "chars" => {
            let sep = match args.first() {
                None if name == "chars" => Some(""),
                None => None,
                Some(Value::Str(sep)) => Some(sep.as_str()),
                _ => return Err("split separator must be a string".into()),
            };
            match sep {
                None => {
                    let parts = s.split_whitespace();
                    string_parts(rt, parts.clone().count(), parts.map(Value::from))
                }
                Some("") => string_parts(
                    rt,
                    s.char_count(),
                    s.chars().map(|c| Value::from(c.to_string())),
                ),
                Some(sep) => string_parts(
                    rt,
                    s.matches(sep).count().saturating_add(1),
                    s.split(sep).map(Value::from),
                ),
            }
        }
        "starts_with" | "start_with?" => {
            let prefix = match args.first() {
                Some(Value::Str(prefix)) => prefix,
                _ => return Err(format!("{name} prefix must be a string").into()),
            };
            Ok(ExecFlow::Value(Value::Bool(s.starts_with(prefix.as_str()))))
        }
        "ends_with" | "end_with?" => {
            let suffix = match args.first() {
                Some(Value::Str(suffix)) => suffix,
                _ => return Err(format!("{name} suffix must be a string").into()),
            };
            Ok(ExecFlow::Value(Value::Bool(s.ends_with(suffix.as_str()))))
        }
        "contains" | "include?" => {
            let substr = match args.first() {
                Some(Value::Str(substr)) => substr,
                _ => return Err(format!("{name} substring must be a string").into()),
            };
            Ok(ExecFlow::Value(Value::Bool(s.contains(substr.as_str()))))
        }
        _ => unreachable!("no contract for {name}"),
    }
}

fn string_parts(
    rt: &Evaluator<'_>,
    piece_count: usize,
    parts: impl Iterator<Item = Value>,
) -> Result<ExecFlow, Box<dyn Error>> {
    check_limit(
        "value node",
        piece_count.saturating_add(1),
        rt.limits.max_value_nodes,
    )?;
    let mut values = Vec::with_capacity(piece_count);
    values.extend(parts);
    Ok(ExecFlow::Value(Value::from(values)))
}
