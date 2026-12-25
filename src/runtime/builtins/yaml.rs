//! The YAML codec.

mod generate;
mod parse;

pub use generate::builtin_yaml_generate;
pub use parse::builtin_yaml_parse;

use crate::value::Value;

/// The value of a plain scalar in the core schema (YAML 1.2.2, §10.3.2), which
/// `0b` for binary numbers extends. `None` stands for text, an error for a
/// number that Int cannot hold.
fn resolve(text: &str) -> Result<Option<Value>, String> {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Some(Value::Nil)),
        "true" | "True" | "TRUE" => return Ok(Some(Value::Bool(true))),
        "false" | "False" | "FALSE" => return Ok(Some(Value::Bool(false))),
        ".nan" | ".NaN" | ".NAN" => return Err(not_an_integer(text)),
        _ => {}
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (digits, radix) = match unsigned.get(..2) {
        Some("0x") => (&unsigned[2..], 16),
        Some("0o") => (&unsigned[2..], 8),
        Some("0b") => (&unsigned[2..], 2),
        _ => (unsigned, 10),
    };
    // `017` is octal for some readers and decimal for others.
    let is_ambiguous = radix == 10 && digits.len() > 1 && digits.starts_with('0');
    if !digits.is_empty() && !is_ambiguous && digits.chars().all(|c| c.is_digit(radix)) {
        let sign = if text.starts_with('-') { "-" } else { "" };
        return match i64::from_str_radix(&format!("{sign}{digits}"), radix) {
            Ok(number) => Ok(Some(Value::Int(number))),
            Err(_) => Err(format!("number {text} is out of range for Int")),
        };
    }
    // `f64::from_str` also reads words, such as `inf`.
    let is_float = unsigned.starts_with(|c: char| c == '.' || c.is_ascii_digit())
        && unsigned.contains(['.', 'e', 'E'])
        && unsigned.parse::<f64>().is_ok();
    if is_float || matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return Err(not_an_integer(text));
    }
    Ok(None)
}

fn not_an_integer(text: &str) -> String {
    format!("number {text} is not an integer (Float is unsupported)")
}
