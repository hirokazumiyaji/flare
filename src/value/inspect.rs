//! Values as text: what `to_s`, `inspect`, `puts`, and interpolation show.

use std::collections::btree_map;
use std::fmt::{self, Write};
use std::slice;

use super::Value;
use crate::error::BudgetError;

/// How many bytes of a Bytes value `inspect` shows.
const SHOWN_BYTES: usize = 32;

impl Value {
    /// Text that shows what the value is. A string is quoted and escaped.
    pub fn inspect(&self) -> String {
        let mut text = String::new();
        write_inspected(&mut text, self).expect("a String takes any text");
        text
    }

    /// `inspect`, or an error as soon as the text exceeds `max_bytes`.
    pub fn inspect_within(&self, max_bytes: Option<usize>) -> Result<String, BudgetError> {
        let mut text = LimitedText::new(max_bytes);
        write_inspected(&mut text, self).map_err(|fmt::Error| text.exceeded())?;
        Ok(text.into_string())
    }
}

/// The text that `to_s` returns: a string as it is, and any other value the way
/// `inspect` shows it.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_shown(f, self)
    }
}

/// Text that cannot exceed a limit. A value that is too large for it fails
/// before the rest of the value is written.
pub(crate) struct LimitedText {
    text: String,
    max_bytes: usize,
}

impl LimitedText {
    pub(crate) fn new(max_bytes: Option<usize>) -> Self {
        Self {
            text: String::new(),
            max_bytes: max_bytes.unwrap_or(usize::MAX),
        }
    }

    pub(crate) fn push_str(&mut self, text: &str) -> Result<(), BudgetError> {
        self.write_str(text).map_err(|fmt::Error| self.exceeded())
    }

    /// Add what `to_s` returns for `value`.
    pub(crate) fn push(&mut self, value: &Value) -> Result<(), BudgetError> {
        write_shown(self, value).map_err(|fmt::Error| self.exceeded())
    }

    pub(crate) fn into_string(self) -> String {
        self.text
    }

    fn exceeded(&self) -> BudgetError {
        BudgetError::exceeded("string size", self.max_bytes)
    }
}

impl Write for LimitedText {
    fn write_str(&mut self, piece: &str) -> fmt::Result {
        if piece.len() > self.max_bytes - self.text.len() {
            return Err(fmt::Error);
        }
        self.text.push_str(piece);
        Ok(())
    }
}

fn write_shown(out: &mut impl Write, value: &Value) -> fmt::Result {
    match value {
        Value::Str(text) => out.write_str(text),
        other => write_inspected(out, other),
    }
}

/// A container of which the rest of the entries and the end are not written.
struct Open<'a> {
    entries: Entries<'a>,
    is_first: bool,
    end: &'static str,
}

enum Entries<'a> {
    Items(slice::Iter<'a, Value>),
    Map(btree_map::Iter<'a, String, Value>),
}

impl<'a> Iterator for Entries<'a> {
    type Item = (Option<&'a String>, &'a Value);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Items(items) => items.next().map(|item| (None, item)),
            Self::Map(entries) => entries.next().map(|(key, value)| (Some(key), value)),
        }
    }
}

/// A value may nest deeper than the native stack allows, so the containers that
/// are still open are kept on the heap.
fn write_inspected(out: &mut impl Write, value: &Value) -> fmt::Result {
    let mut open = Vec::from_iter(write_start(out, value)?);
    while let Some(container) = open.last_mut() {
        let Some((key, value)) = container.entries.next() else {
            out.write_str(container.end)?;
            open.pop();
            continue;
        };
        if !std::mem::take(&mut container.is_first) {
            out.write_str(", ")?;
        }
        if let Some(key) = key {
            write_quoted(out, key)?;
            out.write_str(" => ")?;
        }
        open.extend(write_start(out, value)?);
    }
    Ok(())
}

/// Write the start of a container, or the whole of any other value.
fn write_start<'a>(out: &mut impl Write, value: &'a Value) -> Result<Option<Open<'a>>, fmt::Error> {
    match value {
        Value::Array(items) => return open_array(out, "[", items, "]"),
        Value::ArrayUnion(items) => return open_array(out, "ArrayUnion([", items, "])"),
        Value::ArrayRemove(items) => return open_array(out, "ArrayRemove([", items, "])"),
        Value::Map(map) => {
            out.write_str("{")?;
            return Ok(Some(Open {
                entries: Entries::Map(map.iter()),
                is_first: true,
                end: "}",
            }));
        }
        Value::Int(n) => write!(out, "{n}")?,
        Value::Str(text) => write_quoted(out, text)?,
        Value::Bool(flag) => write!(out, "{flag}")?,
        Value::Nil => out.write_str("nil")?,
        Value::Timestamp(time) => write!(out, "Timestamp({})", time.seconds)?,
        Value::Bytes(bytes) => write_bytes(out, bytes)?,
        Value::ServerTimestamp => out.write_str("ServerTimestamp")?,
        Value::DeleteField => out.write_str("DeleteField")?,
        Value::Increment(n) => write!(out, "Increment({n})")?,
        Value::Opaque(text) => out.write_str(text)?,
        Value::RedactedToken(name) => write!(out, "<redacted:{name}>")?,
        Value::Module(module) => out.write_str(module.name())?,
        Value::DocRef(doc) => write_reference(out, "DocRef path", &doc.path)?,
        Value::CollectionRef(collection) => {
            write_reference(out, "CollectionRef path", &collection.path)?;
        }
        Value::CollectionGroupRef(group) => {
            write_reference(out, "CollectionGroupRef id", &group.id)?;
        }
        Value::QueryRef(_) => out.write_str("#<QueryRef>")?,
        Value::Func(_) => out.write_str("<func>")?,
        Value::AuthSession(session) => write!(
            out,
            "AuthSession(user={}, id_token=<redacted>, refresh_token=<redacted>, expires_at={})",
            session.user.to_value(),
            session.expires_at
        )?,
    }
    Ok(None)
}

fn open_array<'a>(
    out: &mut impl Write,
    start: &str,
    items: &'a [Value],
    end: &'static str,
) -> Result<Option<Open<'a>>, fmt::Error> {
    out.write_str(start)?;
    Ok(Some(Open {
        entries: Entries::Items(items.iter()),
        is_first: true,
        end,
    }))
}

fn write_reference(out: &mut impl Write, what: &str, text: &str) -> fmt::Result {
    write!(out, "#<{what}=")?;
    write_quoted(out, text)?;
    out.write_str(">")
}

fn write_bytes(out: &mut impl Write, bytes: &[u8]) -> fmt::Result {
    out.write_str("Bytes(")?;
    for byte in bytes.iter().take(SHOWN_BYTES) {
        write!(out, "{byte:02x}")?;
    }
    if bytes.len() > SHOWN_BYTES {
        write!(out, ", {} more bytes", bytes.len() - SHOWN_BYTES)?;
    }
    out.write_str(")")
}

fn write_quoted(out: &mut impl Write, text: &str) -> fmt::Result {
    out.write_str("\"")?;
    let mut written = 0;
    for (index, c) in text.char_indices() {
        let is_plain = match c {
            '"' | '\\' => false,
            '#' => !text[index + 1..].starts_with('{'),
            c => !c.is_control(),
        };
        if is_plain {
            continue;
        }
        out.write_str(&text[written..index])?;
        match c {
            '\n' => out.write_str("\\n")?,
            '\r' => out.write_str("\\r")?,
            '\t' => out.write_str("\\t")?,
            c if c.is_control() => write!(out, "\\u{{{:04x}}}", c as u32)?,
            c => write!(out, "\\{c}")?,
        }
        written = index + c.len_utf8();
    }
    out.write_str(&text[written..])?;
    out.write_str("\"")
}
