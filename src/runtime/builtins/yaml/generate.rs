//! `YAML.generate`: writes a value in block style. Files with generated text are
//! compared between versions, so the choice of quotes has to stay as it is.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::error::Error;
use std::io::Write;

use super::super::codecs::{generated, portable};
use super::resolve;
use crate::ast::Block;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::Value;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub fn builtin_yaml_generate(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow> {
    let value = &args[0];
    generated(rt, |out| {
        write_value(out, value, 0)?;
        Ok(out.write_all(b"\n")?)
    })
}

/// `indent` is the column where the second line of the value starts.
fn write_value(out: &mut impl Write, value: &Value, indent: usize) -> Result<()> {
    match &*portable(value) {
        Value::Nil => out.write_all(b"null")?,
        Value::Bool(flag) => write!(out, "{flag}")?,
        Value::Int(number) => write!(out, "{number}")?,
        // Without quotes a reader of YAML 1.1 takes it for a time, which it is.
        Value::Str(text) if matches!(value, Value::Timestamp(_)) => {
            out.write_all(text.as_bytes())?;
        }
        Value::Str(text) => write_text(out, text, indent)?,
        Value::Bytes(bytes) => {
            let numbers = bytes.iter().map(|byte| Value::Int(i64::from(*byte)));
            write_sequence(out, numbers, indent)?;
        }
        Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
            write_sequence(out, items.iter(), indent)?;
        }
        Value::Map(entries) => write_mapping(out, entries, indent)?,
        other => return Err(format!("cannot convert {} to YAML", other.type_name()).into()),
    }
    Ok(())
}

fn write_sequence(
    out: &mut impl Write,
    items: impl ExactSizeIterator<Item = impl Borrow<Value>>,
    indent: usize,
) -> Result<()> {
    if items.len() == 0 {
        out.write_all(b"[]")?;
    }
    for (index, item) in items.enumerate() {
        if index > 0 {
            start_line(out, indent)?;
        }
        out.write_all(b"- ")?;
        write_value(out, item.borrow(), indent + 2)?;
    }
    Ok(())
}

fn write_mapping(
    out: &mut impl Write,
    entries: &BTreeMap<String, Value>,
    indent: usize,
) -> Result<()> {
    if entries.is_empty() {
        out.write_all(b"{}")?;
    }
    for (index, (name, value)) in entries.iter().enumerate() {
        if index > 0 {
            start_line(out, indent)?;
        }
        let is_implicit = name.len() <= 128 && !name.contains(LINE_BREAKS);
        if !is_implicit {
            out.write_all(b"? ")?;
        }
        write_text(out, name, indent + 2)?;
        if !is_implicit {
            start_line(out, indent)?;
        }
        out.write_all(b":")?;
        // Where a container starts on a line of its own.
        let column = match value {
            _ if !is_implicit => None,
            Value::Map(entries) if !entries.is_empty() => Some(indent + 2),
            Value::AuthSession(_) => Some(indent + 2),
            Value::Bytes(bytes) if !bytes.is_empty() => Some(indent),
            Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items)
                if !items.is_empty() =>
            {
                Some(indent)
            }
            _ => None,
        };
        match column {
            Some(column) => start_line(out, column)?,
            None => out.write_all(b" ")?,
        }
        write_value(out, value, column.unwrap_or(indent + 2))?;
    }
    Ok(())
}

fn start_line(out: &mut impl Write, indent: usize) -> Result<()> {
    Ok(write!(out, "\n{:indent$}", "")?)
}

const LINE_BREAKS: [char; 5] = ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'];

fn write_text(out: &mut impl Write, text: &str, indent: usize) -> Result<()> {
    let is_multiline = text.contains('\n');
    if !text.chars().all(|c| c == '\n' || is_printable(c))
        || text.contains(" \n")
        || (is_multiline && text.ends_with(' '))
    {
        write_escaped(out, text)
    } else if is_multiline {
        // Also at the top level, where a value itself is not indented.
        write_literal(out, text, indent.max(2))
    } else if is_plain(text) {
        Ok(out.write_all(text.as_bytes())?)
    } else {
        Ok(write!(out, "'{}'", text.replace('\'', "''"))?)
    }
}

/// Without a line break. Some of it has a meaning only for older readers.
fn is_printable(c: char) -> bool {
    matches!(c, ' '..='~' | '\u{a0}'..='\u{fffd}' | '\u{10000}'..)
        && !matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}')
}

/// Whether a line of text needs no quotes.
fn is_plain(text: &str) -> bool {
    // Ruby takes `:a` for a symbol.
    let has_indicator = text.starts_with(|c| ",[]{}#&*!|>'\"%@`:".contains(c))
        || ["- ", "? ", "---", "...", " "]
            .iter()
            .any(|start| text.starts_with(start))
        || ["-", "?", "<<"].contains(&text)
        || text.contains(": ")
        || text.contains(" #")
        || text.ends_with([':', ' ']);
    !has_indicator && matches!(resolve(text), Ok(None)) && !has_meaning_in_yaml_1_1(text)
}

/// Whether a reader of YAML 1.1 could take the text for something else, as those
/// of Ruby and Python do. That of Ruby also reads words in any case, and `1,000`.
fn has_meaning_in_yaml_1_1(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(&text);
    if !unsigned.starts_with(|c: char| c == '.' || c.is_ascii_digit()) {
        let words = [
            "=", "null", "true", "yes", "y", "on", "false", "no", "n", "off",
        ];
        return words.contains(&text.as_str());
    }
    let is_date = matches!(
        unsigned.as_bytes(),
        [_, _, _, _, b'-', _, b'-', ..] | [_, _, _, _, b'-', _, _, b'-', ..]
    ) && unsigned.chars().all(|c| "0123456789-:.+tz ".contains(c));
    // `12:30` is a number to base 60, and `017` one to base 8. `resolve` knows neither.
    let number = unsigned.replace(['_', ',', ':'], "0");
    let is_digits = number.bytes().all(|byte| byte.is_ascii_digit());
    is_date || is_digits || !matches!(resolve(&number), Ok(None))
}

fn write_literal(out: &mut impl Write, text: &str, indent: usize) -> Result<()> {
    // A reader takes the indentation from the first line if it can.
    let hint = if text.starts_with([' ', '\n']) {
        "2"
    } else {
        ""
    };
    let (lines, line_breaks) = match text.strip_suffix('\n') {
        None => (text, "-"),
        Some(lines) if lines.is_empty() || lines.ends_with('\n') => (lines, "+"),
        Some(lines) => (lines, ""),
    };
    write!(out, "|{hint}{line_breaks}")?;
    for line in lines.split('\n') {
        start_line(out, if line.is_empty() { 0 } else { indent })?;
        out.write_all(line.as_bytes())?;
    }
    Ok(())
}

fn write_escaped(out: &mut impl Write, text: &str) -> Result<()> {
    out.write_all(b"\"")?;
    for c in text.chars() {
        match c {
            '"' | '\\' => write!(out, "\\{c}")?,
            '\0' => out.write_all(b"\\0")?,
            '\u{7}' => out.write_all(b"\\a")?,
            '\u{8}' => out.write_all(b"\\b")?,
            '\t' => out.write_all(b"\\t")?,
            '\n' => out.write_all(b"\\n")?,
            '\u{b}' => out.write_all(b"\\v")?,
            '\u{c}' => out.write_all(b"\\f")?,
            '\r' => out.write_all(b"\\r")?,
            '\u{1b}' => out.write_all(b"\\e")?,
            '\u{85}' => out.write_all(b"\\N")?,
            '\u{2028}' => out.write_all(b"\\L")?,
            '\u{2029}' => out.write_all(b"\\P")?,
            c if is_printable(c) => write!(out, "{c}")?,
            c if c <= '\u{ff}' => write!(out, "\\x{:02X}", u32::from(c))?,
            c => write!(out, "\\u{:04X}", u32::from(c))?,
        }
    }
    Ok(out.write_all(b"\"")?)
}
