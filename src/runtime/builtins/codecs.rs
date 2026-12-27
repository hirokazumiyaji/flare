use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use serde::de::{self, DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde::ser::{Error as _SerError, Serialize, Serializer};

use crate::ast::Block;
use crate::domain::accounting::{CostLimits, Measure, TreeBudget, ValueCost};
use crate::error::{check_limit, BudgetError};
use crate::limits::{native_stack_levels, RuntimeLimits};
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::expect_string;
use crate::value::Value;

use super::io::promote_resource_limit;

/// Counts a document against the limits while it is read, so that a short text
/// cannot build a huge value (§13, §17.2).
pub(super) struct ParseBudget {
    total: TreeBudget,
    depth: usize,
    max_depth: Option<usize>,
    stack_levels: usize,
}

impl ParseBudget {
    pub(super) fn new(limits: &RuntimeLimits) -> Self {
        Self {
            total: TreeBudget::new(limits.value_cost()),
            depth: 0,
            max_depth: limits.max_value_depth,
            stack_levels: native_stack_levels(),
        }
    }

    /// Count a complete value at the current depth.
    pub(super) fn value(&mut self, value: &Value) -> Result<(), Box<dyn Error>> {
        let measure = Measure::of(value);
        let depth = self.depth.saturating_add(measure.depth);
        check_limit("value nesting", depth, self.max_depth)?;
        if depth > self.stack_levels {
            return Err(BudgetError::new("native stack limit exceeded").into());
        }
        self.total.charge(measure.cost)
    }

    /// Count an array or a Map. The values up to `leave` are inside it.
    pub(super) fn enter(&mut self) -> Result<(), Box<dyn Error>> {
        // Without its content it costs what any single value costs.
        self.value(&Value::Nil)?;
        self.depth += 1;
        Ok(())
    }

    pub(super) fn leave(&mut self) {
        self.depth -= 1;
    }

    pub(super) fn key(&mut self, key: &str) -> Result<(), Box<dyn Error>> {
        self.total.charge(ValueCost {
            nodes: 0,
            bytes: key.len(),
        })
    }
}

struct JsonDocument {
    budget: ParseBudget,
    /// The limit that stopped the parse. serde keeps only the text of an error,
    /// which cannot tell: it may quote the input.
    exceeded: Option<Box<dyn Error>>,
    /// The value just read is a number that serde_json wrapped in a map.
    read_number: bool,
}

impl JsonDocument {
    /// Turn a limit that `count` runs into into an error of serde.
    fn check<E: de::Error>(
        &mut self,
        count: impl FnOnce(&mut ParseBudget) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), E> {
        count(&mut self.budget).map_err(|error| {
            let text = E::custom(&error);
            self.exceeded = Some(error);
            text
        })
    }

    /// Why `text` could not be read, and where in it.
    fn error(&mut self, text: &str, error: &serde_json::Error) -> Box<dyn Error> {
        if let Some(exceeded) = self.exceeded.take() {
            return exceeded;
        }
        // serde_json counts the column in bytes.
        let (line, bytes) = (error.line(), error.column());
        let start = text.split('\n').nth(line - 1).unwrap_or_default();
        let characters = start.char_indices().take_while(|(at, _)| *at < bytes);
        let column = characters.count();
        let message = error.to_string();
        let position = format!(" at line {line} column {bytes}");
        let reason = message.strip_suffix(&position).unwrap_or(&message);
        format!("JSON.parse error: {reason} at line {line} column {column}").into()
    }
}

/// Reads one value of the document.
struct JsonReader<'a>(&'a mut JsonDocument);

impl JsonReader<'_> {
    fn scalar<E: de::Error>(self, value: Value) -> Result<Value, E> {
        self.0.check(|budget| budget.value(&value))?;
        Ok(value)
    }
}

impl<'de> DeserializeSeed<'de> for JsonReader<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for JsonReader<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        self.scalar(Value::Nil)
    }

    fn visit_bool<E: de::Error>(self, flag: bool) -> Result<Value, E> {
        self.scalar(Value::Bool(flag))
    }

    fn visit_i64<E: de::Error>(self, number: i64) -> Result<Value, E> {
        self.scalar(Value::Int(number))
    }

    fn visit_u64<E: de::Error>(self, number: u64) -> Result<Value, E> {
        match i64::try_from(number) {
            Ok(number) => self.scalar(Value::Int(number)),
            Err(_) => Err(E::custom(out_of_range(number))),
        }
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Value, E> {
        self.scalar(Value::from(text))
    }

    /// The strings of a document go to `visit_str`. Only the digits of a number
    /// that fits no integer type (or `-0`) arrive here.
    fn visit_string<E: de::Error>(self, digits: String) -> Result<Value, E> {
        if digits.contains(['.', 'e', 'E']) {
            return Err(E::custom(not_an_integer(digits)));
        }
        let number = digits.parse();
        let number = number.map_err(|_| E::custom(out_of_range(digits)))?;
        self.0.read_number = true;
        Ok(Value::Int(number))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        self.0.check(ParseBudget::enter)?;
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(JsonReader(self.0))? {
            items.push(item);
        }
        self.0.budget.leave();
        Ok(Value::from(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        self.0.check(ParseBudget::enter)?;
        let mut entries = BTreeMap::new();
        while let Some(name) = map.next_key::<String>()? {
            // An import must not silently drop a repeated field (§17.2).
            if entries.contains_key(&name) {
                return Err(A::Error::custom(format!("duplicate map key \"{name}\"")));
            }
            let value = map.next_value_seed(JsonReader(self.0))?;
            if std::mem::take(&mut self.0.read_number) {
                self.0.budget.leave();
                return Ok(value);
            }
            self.0.check(|budget| budget.key(&name))?;
            entries.insert(name, value);
        }
        self.0.budget.leave();
        Ok(Value::from(entries))
    }
}

pub(super) fn not_an_integer(number: impl fmt::Display) -> String {
    format!("number {number} is not an integer (Float is unsupported)")
}

pub(super) fn out_of_range(number: impl fmt::Display) -> String {
    format!("number {number} is out of range for Int")
}

pub fn builtin_json_parse(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let text = expect_string(args.first())?;
    // Editors on Windows write one (§17.2).
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut document = JsonDocument {
        budget: ParseBudget::new(&rt.state.limits),
        exceeded: None,
        read_number: false,
    };
    let mut deserializer = serde_json::Deserializer::from_str(text);
    // The budget has a limit for the native stack.
    deserializer.disable_recursion_limit();
    let value = JsonReader(&mut document).deserialize(&mut deserializer);
    let value = value.and_then(|value| deserializer.end().map(|()| value));
    let value = value.map_err(|error| document.error(text, &error))?;
    Ok(ExecFlow::Value(value))
}

pub fn builtin_json_generate(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let val = &args[0];
    let pretty = args.get(1).is_some_and(Value::truthy);
    generated(rt, |out| {
        let result = if pretty {
            serde_json::to_writer_pretty(out, &JsonValue(val))
        } else {
            serde_json::to_writer(out, &JsonValue(val))
        };
        // The error of serde does not give out the error of the writer.
        Ok(result.map_err(std::io::Error::from)?)
    })
}

/// The text that `write` produces, within the limit on strings.
pub(super) fn generated(
    rt: &Evaluator<'_>,
    write: impl FnOnce(&mut LimitedWriter) -> Result<(), Box<dyn Error>>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut out = LimitedWriter {
        content: Vec::new(),
        max_bytes: rt.limits.max_string_bytes,
    };
    write(&mut out).map_err(promote_resource_limit)?;
    let text = String::from_utf8(out.content)?;
    Ok(ExecFlow::Value(Value::from(text)))
}

/// Stops a generator as soon as its text exceeds the limit on strings.
pub(super) struct LimitedWriter {
    content: Vec<u8>,
    max_bytes: Option<usize>,
}

impl std::io::Write for LimitedWriter {
    fn write(&mut self, piece: &[u8]) -> std::io::Result<usize> {
        let bytes = self.content.len().saturating_add(piece.len());
        check_limit("string size", bytes, self.max_bytes).map_err(std::io::Error::other)?;
        self.content.extend_from_slice(piece);
        Ok(piece.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reads a CSV text field by field, so that a limit can stop it in the middle
/// of a record with millions of fields.
struct CsvFields<'a> {
    text: &'a str,
    position: usize,
    reader: csv_core::Reader,
    field: Vec<u8>,
}

impl<'a> CsvFields<'a> {
    fn new(text: &'a str, delimiter: u8) -> Self {
        Self {
            text,
            position: 0,
            reader: csv_core::ReaderBuilder::new().delimiter(delimiter).build(),
            field: vec![0; 4096],
        }
    }

    /// The next field, and whether it is the last one of its record.
    fn next(&mut self) -> Option<(&str, bool)> {
        use csv_core::ReadFieldResult::{End, Field, InputEmpty, OutputFull};
        let mut len = 0;
        loop {
            let input = &self.text.as_bytes()[self.position..];
            let (result, read, written) = self.reader.read_field(input, &mut self.field[len..]);
            self.position += read;
            len += written;
            match result {
                InputEmpty => {}
                OutputFull => self.field.resize(self.field.len() * 2, 0),
                Field { record_end } => {
                    let field = std::str::from_utf8(&self.field[..len])
                        .expect("only ASCII characters are cut out of the text");
                    return Some((field, record_end));
                }
                End => return None,
            }
        }
    }

    /// The line of the first record at or after `position`.
    fn line_of_record(&self, position: usize) -> usize {
        let record = self.text[position..].trim_start_matches(['\r', '\n']);
        let before = &self.text[..self.text.len() - record.len()];
        before.matches(['\r', '\n']).count() - before.matches("\r\n").count() + 1
    }
}

/// Read the header row: its names, of which at most `max_names` are kept, and
/// how many there are.
fn read_csv_header(
    fields: &mut CsvFields<'_>,
    max_names: Option<usize>,
) -> Result<(Vec<String>, usize), Box<dyn Error>> {
    let mut names = Vec::new();
    let mut columns: BTreeMap<String, usize> = BTreeMap::new();
    let mut width = 0;
    while let Some((name, last)) = fields.next() {
        if let Some(first) = columns.get(name) {
            return Err(format!(
                "CSV.parse error: duplicate header key \"{name}\" at columns {first} and {width}"
            )
            .into());
        }
        if max_names.is_none_or(|max| width < max) {
            columns.insert(name.to_string(), width);
            names.push(name.to_string());
        }
        width += 1;
        if last {
            break;
        }
    }
    Ok((names, width))
}

/// Parse a CSV text into an array of maps (with `headers`) or arrays, charging
/// every field before it is stored.
fn parse_csv(
    text: &str,
    headers: bool,
    delimiter: u8,
    limits: CostLimits,
) -> Result<Value, Box<dyn Error>> {
    let mut fields = CsvFields::new(text, delimiter);
    let mut budget = TreeBudget::container(limits);
    let (names, mut width) = if headers {
        // A row with more fields than this is over the limit in any case.
        let (names, width) = read_csv_header(&mut fields, limits.nodes)?;
        (names, Some(width))
    } else {
        (Vec::new(), None)
    };

    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut start = fields.position;
    while let Some((field, last)) = fields.next() {
        budget.charge(ValueCost {
            nodes: 1 + usize::from(row.is_empty()),
            bytes: names.get(row.len()).map_or(0, String::len) + field.len(),
        })?;
        if !headers && row.is_empty() {
            row.reserve_exact(width.unwrap_or_default());
        }
        row.push(Value::from(field));
        if !last {
            continue;
        }
        let expected = *width.get_or_insert(row.len());
        if row.len() != expected {
            return Err(format!(
                "CSV.parse error: record {} (line {}): expected {expected} fields, found {}",
                rows.len() + 1 + usize::from(headers),
                fields.line_of_record(start),
                row.len(),
            )
            .into());
        }
        rows.push(if headers {
            Value::Map(names.iter().cloned().zip(row.drain(..)).collect())
        } else {
            Value::from(std::mem::take(&mut row))
        });
        start = fields.position;
    }
    Ok(Value::from(rows))
}

fn csv_arguments(args: &[Value]) -> Result<(&[Value], u8), Box<dyn Error>> {
    let (delimiter, positional) = args.split_last().unwrap();
    let invalid =
        "invalid CSV delimiter: expected a single ASCII character other than CR, LF, NUL or quote";
    let Value::Str(text) = delimiter else {
        return Err(invalid.into());
    };
    match text.as_bytes() {
        [byte] if !matches!(byte, b'\r' | b'\n' | b'"' | 0) => Ok((positional, *byte)),
        _ => Err(invalid.into()),
    }
}

pub fn builtin_csv_parse(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let (args, delimiter) = csv_arguments(&args)?;
    let text = expect_string(args.first())?;
    let headers = args.get(1).is_some_and(Value::truthy);

    let rows = parse_csv(text, headers, delimiter, rt.limits.value_cost())?;
    Ok(ExecFlow::Value(rows))
}

/// Converts a single value to its CSV string form.  Shared by the Map-row
/// and Array-row branches so `Timestamp` and `DocRef` are formatted the same
/// way JSON does, and so unsupported composite / binary values fail loudly
/// instead of writing a Ruby-looking `inspect` representation into the
/// output (§17.2).
fn csv_cell(v: &Value) -> Result<Cow<'_, str>, Box<dyn Error>> {
    match v {
        Value::Str(s) => Ok(Cow::Borrowed(s)),
        Value::Nil => Ok(Cow::Borrowed("")),
        Value::Int(i) => Ok(Cow::Owned(i.to_string())),
        Value::Bool(b) => Ok(Cow::Borrowed(if *b { "true" } else { "false" })),
        Value::Timestamp(ts) => ts
            .to_rfc3339()
            .map(Cow::Owned)
            .map_err(|e| -> Box<dyn Error> { format!("CSV.generate error: {e}").into() }),
        Value::DocRef(d) => Ok(Cow::Borrowed(&d.path)),
        Value::CollectionRef(c) => Ok(Cow::Borrowed(&c.path)),
        Value::CollectionGroupRef(cg) => Ok(Cow::Borrowed(&cg.id)),
        other => Err(format!("cannot convert {} to CSV", other.type_name()).into()),
    }
}

fn write_csv_record<'a>(
    writer: &mut csv::Writer<impl std::io::Write>,
    record: &mut Vec<Cow<'a, str>>,
    cells: impl Iterator<Item = &'a Value>,
) -> Result<(), Box<dyn Error>> {
    // Conversion errors in a row take precedence over its output limit.
    record.clear();
    for cell in cells {
        record.push(csv_cell(cell)?);
    }
    writer.write_record(record.iter().map(|cell| cell.as_bytes()))?;
    Ok(())
}

pub fn builtin_csv_generate(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let (args, delimiter) = csv_arguments(&args)?;
    let Value::Array(rows) = &args[0] else {
        return Err("CSV.generate expects an array".into());
    };
    generated(rt, |out| {
        let mut writer = csv::WriterBuilder::new()
            .delimiter(delimiter)
            .from_writer(out);
        let headers = args.get(1);
        match (rows.first(), headers) {
            (Some(Value::Map(_)), _) | (_, Some(_)) => write_csv_maps(&mut writer, rows, headers)?,
            (Some(Value::Array(_)), _) => write_csv_arrays(&mut writer, rows)?,
            (Some(_), _) => {
                return Err("CSV.generate expects an array of maps or array of arrays".into())
            }
            (None, _) => {}
        }
        Ok(writer.flush()?)
    })
}

fn write_csv_maps(
    writer: &mut csv::Writer<impl std::io::Write>,
    rows: &[Value],
    explicit_headers: Option<&Value>,
) -> Result<(), Box<dyn Error>> {
    let mut headers = Vec::new();
    let mut seen = BTreeSet::new();
    match explicit_headers {
        Some(Value::Array(names)) if !names.is_empty() => {
            for name in names.iter() {
                let Value::Str(name) = name else {
                    return Err("CSV.generate headers must be a nonempty array of strings".into());
                };
                if !seen.insert(name.as_str()) {
                    return Err(
                        format!("CSV.generate error: duplicate header key \"{name}\"").into(),
                    );
                }
                headers.push(name.as_str());
            }
        }
        Some(_) => return Err("CSV.generate headers must be a nonempty array of strings".into()),
        None => {}
    }
    for row in rows {
        let Value::Map(map) = row else {
            return Err("CSV.generate with map rows requires all elements to be maps".into());
        };
        if explicit_headers.is_none() {
            headers.extend(
                map.keys()
                    .map(String::as_str)
                    .filter(|name| seen.insert(*name)),
            );
        }
    }
    writer.write_record(&headers)?;
    let mut record = Vec::with_capacity(headers.len());
    for row in rows {
        let Value::Map(map) = row else { unreachable!() };
        let cells = headers
            .iter()
            .map(|name| map.get(*name).unwrap_or(&Value::Nil));
        write_csv_record(writer, &mut record, cells)?;
    }
    Ok(())
}

fn write_csv_arrays(
    writer: &mut csv::Writer<impl std::io::Write>,
    rows: &[Value],
) -> Result<(), Box<dyn Error>> {
    let mut width = None;
    let mut record = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let Value::Array(cells) = row else {
            return Err("CSV.generate with array rows requires all elements to be arrays".into());
        };
        let expected = *width.get_or_insert(cells.len());
        if cells.len() != expected {
            return Err(format!(
                "CSV.generate error: record {}: expected {expected} fields, found {}",
                index + 1,
                cells.len(),
            )
            .into());
        }
        write_csv_record(writer, &mut record, cells.iter())?;
    }
    Ok(())
}

/// What JSON and YAML write for a value that they have no form for.
pub(super) fn portable(value: &Value) -> Cow<'_, Value> {
    Cow::Owned(match value {
        Value::Timestamp(time) => time
            .to_rfc3339()
            .map_or(Value::Int(time.seconds), Value::from),
        Value::DocRef(document) => Value::from(document.path.as_str()),
        Value::CollectionRef(collection) => Value::from(collection.path.as_str()),
        Value::CollectionGroupRef(group) => Value::from(group.id.as_str()),
        Value::AuthSession(session) => session.user_value(),
        Value::RedactedToken(name) => Value::from(*name),
        Value::Opaque(text) => Value::from(text.as_str()),
        _ => return Cow::Borrowed(value),
    })
}

struct JsonValue<'a>(&'a Value);

impl Serialize for JsonValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &*portable(self.0) {
            Value::Nil => serializer.serialize_unit(),
            Value::Bool(flag) => serializer.serialize_bool(*flag),
            Value::Int(number) => serializer.serialize_i64(*number),
            Value::Str(text) => serializer.serialize_str(text),
            Value::Bytes(bytes) => serializer.collect_seq(bytes.iter()),
            Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
                serializer.collect_seq(items.iter().map(JsonValue))
            }
            Value::Map(entries) => {
                serializer.collect_map(entries.iter().map(|(name, value)| (name, JsonValue(value))))
            }
            other => {
                let kind = other.type_name();
                Err(S::Error::custom(format!("cannot convert {kind} to JSON")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::accounting::cost_of;
    use proptest::collection::vec;
    use proptest::prelude::*;

    fn parse_csv_within(
        text: &str,
        headers: bool,
        nodes: Option<usize>,
        bytes: Option<usize>,
    ) -> Result<Value, String> {
        let limits = CostLimits {
            name: "value",
            nodes,
            bytes,
        };
        parse_csv(text, headers, b',', limits).map_err(|error| error.to_string())
    }

    #[test]
    fn values_that_are_only_there_to_be_shown_become_text() {
        let double = "Double(1.5)";
        assert_eq!(
            *portable(&Value::Opaque(double.into())),
            Value::from(double)
        );
        let token = Value::RedactedToken("id_token");
        assert_eq!(*portable(&token), Value::from("id_token"));
    }

    proptest! {
        #[test]
        fn csv_is_charged_exactly_what_the_result_costs(
            table in (1usize..6).prop_flat_map(|width| vec(vec("[a-c\u{3042}]{0,3}", width), 0..5)),
            headers: bool,
        ) {
            // The numbers keep the header names distinct.
            let line = |cells: Vec<String>| {
                let cells = cells.iter().zip(0..).map(|(cell, i)| format!("{i}{cell}"));
                cells.collect::<Vec<_>>().join(",")
            };
            let text = table.into_iter().map(line).collect::<Vec<_>>().join("\n");
            let rows = parse_csv_within(&text, headers, None, None).unwrap();
            let ValueCost { nodes, bytes } = cost_of(&rows);
            let exact = parse_csv_within(&text, headers, Some(nodes), Some(bytes));
            prop_assert_eq!(exact, Ok(rows));
            // The empty result is one node, which the caller checks.
            if nodes > 1 {
                let error = parse_csv_within(&text, headers, Some(nodes - 1), None);
                prop_assert_eq!(error, Err(format!("value node limit exceeded (max {})", nodes - 1)));
            }
            if bytes > 0 {
                let error = parse_csv_within(&text, headers, None, Some(bytes - 1));
                prop_assert_eq!(error, Err(format!("value byte limit exceeded (max {})", bytes - 1)));
            }
        }
    }

    #[test]
    fn a_csv_field_may_be_longer_than_the_initial_buffer() {
        let field = "\u{3042}".repeat(10_000);
        let rows = parse_csv_within(&format!("a,{field}"), false, None, None).unwrap();
        let row = Value::from(vec![Value::Str("a".into()), Value::from(field)]);
        assert_eq!(rows, Value::from(vec![row]));
    }
}
