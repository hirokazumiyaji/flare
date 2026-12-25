use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use serde::de::{self, DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde::ser::{Error as _SerError, Serialize, Serializer};

use crate::ast::Block;
use crate::domain::accounting::{CostLimits, Measure, TreeBudget, ValueCost};
use crate::error::BudgetError;
use crate::limits::{native_stack_levels, RuntimeLimits};
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::expect_string;
use crate::value::Value;

use super::io::{promote_resource_limit, validate_value_budget, BoundedWriter};

fn map_csv_error(e: csv::Error) -> Box<dyn Error> {
    let message = format!("CSV.generate error: {e}");
    match e.into_kind() {
        csv::ErrorKind::Io(io_err) => promote_resource_limit(io_err.into()),
        _ => message.into(),
    }
}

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
        if let Some(max) = self.max_depth.filter(|max| depth > *max) {
            return Err(
                BudgetError::new(format!("value nesting limit exceeded (max {max})")).into(),
            );
        }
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
    _kwargs: BTreeMap<String, Value>,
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
    kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let val = args.first().ok_or("expected value argument")?;
    let pretty = if let Some(p) = kwargs.get("pretty") {
        p.truthy()
    } else if let Some(p) = args.get(1) {
        p.truthy()
    } else {
        false
    };
    generated(rt, |out| {
        let result = if pretty {
            serde_json::to_writer_pretty(out, &JsonValue(val))
        } else {
            serde_json::to_writer(out, &JsonValue(val))
        };
        result.map_err(map_json_generate_error)
    })
}

/// The text that `write` produces, within the limits on strings and values.
pub(super) fn generated(
    rt: &Evaluator<'_>,
    write: impl FnOnce(&mut BoundedWriter<Vec<u8>>) -> Result<(), Box<dyn Error>>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut out = BoundedWriter::new(
        Vec::new(),
        rt.state.limits.max_string_bytes,
        "resource limit exceeded: string size limit exceeded (max {})",
    );
    write(&mut out).map_err(promote_resource_limit)?;
    let text = Value::from(String::from_utf8(out.into_inner())?);
    validate_value_budget(rt, &text)?;
    Ok(ExecFlow::Value(text))
}

fn map_json_generate_error(e: serde_json::Error) -> Box<dyn Error> {
    if e.is_io() {
        BudgetError::new(e.to_string()).into()
    } else {
        let msg = e.to_string();
        if msg.starts_with("cannot convert ") {
            msg.into()
        } else {
            format!("JSON.generate error: {msg}").into()
        }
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
    fn new(text: &'a str) -> Self {
        Self {
            text,
            position: 0,
            reader: csv_core::Reader::new(),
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
        before.matches('\n').count() + 1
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
fn parse_csv(text: &str, headers: bool, limits: CostLimits) -> Result<Value, Box<dyn Error>> {
    let mut fields = CsvFields::new(text);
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
        let cells = std::mem::take(&mut row);
        rows.push(if headers {
            Value::Map(names.iter().cloned().zip(cells).collect())
        } else {
            Value::from(cells)
        });
        start = fields.position;
    }
    Ok(Value::from(rows))
}

pub fn builtin_csv_parse(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let text = expect_string(args.first())?;
    let headers = if let Some(h) = kwargs.get("headers") {
        h.truthy()
    } else if let Some(h) = args.get(1) {
        h.truthy()
    } else {
        false
    };

    let val = parse_csv(text, headers, rt.limits.value_cost())?;
    validate_value_budget(rt, &val)?;
    Ok(ExecFlow::Value(val))
}

/// Converts a single value to its CSV string form.  Shared by the Map-row
/// and Array-row branches so `Timestamp` and `DocRef` are formatted the same
/// way JSON does, and so unsupported composite / binary values fail loudly
/// instead of writing a Ruby-looking `inspect` representation into the
/// output (§17.2).
fn csv_cell(v: &Value) -> Result<String, Box<dyn Error>> {
    match v {
        Value::Str(s) => Ok(s.to_string()),
        Value::Nil => Ok(String::new()),
        Value::Int(i) => Ok(i.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Timestamp(ts) => ts
            .to_rfc3339()
            .map_err(|e| -> Box<dyn Error> { format!("CSV.generate error: {e}").into() }),
        Value::DocRef(d) => Ok(d.path.clone()),
        Value::CollectionRef(c) => Ok(c.path.clone()),
        Value::CollectionGroupRef(cg) => Ok(cg.id.clone()),
        other => Err(format!("cannot convert {} to CSV", other.type_name()).into()),
    }
}

pub fn builtin_csv_generate(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let val = args.first().ok_or("expected array argument")?;
    let Value::Array(rows) = val else {
        return Err("CSV.generate expects an array".into());
    };
    let max_bytes = rt.state.limits.max_string_bytes;
    let mut wtr = csv::Writer::from_writer(BoundedWriter::new(
        Vec::new(),
        max_bytes,
        "resource limit exceeded: string size limit exceeded (max {})",
    ));

    if !rows.is_empty() {
        if let Value::Map(_) = &rows[0] {
            let mut headers = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for row in rows {
                let Value::Map(map) = row else {
                    return Err(
                        "CSV.generate with map rows requires all elements to be maps".into(),
                    );
                };
                for k in map.keys() {
                    if seen.insert(k.clone()) {
                        headers.push(k.clone());
                    }
                }
            }
            wtr.write_record(&headers).map_err(map_csv_error)?;
            for row in rows {
                let Value::Map(map) = row else { unreachable!() };
                let record = headers
                    .iter()
                    .map(|h| csv_cell(map.get(h).unwrap_or(&Value::Nil)))
                    .collect::<Result<Vec<_>, _>>()?;
                wtr.write_record(&record).map_err(map_csv_error)?;
            }
        } else if let Value::Array(_) = &rows[0] {
            for row in rows {
                let Value::Array(cols) = row else {
                    return Err(
                        "CSV.generate with array rows requires all elements to be arrays".into(),
                    );
                };
                let record = cols.iter().map(csv_cell).collect::<Result<Vec<_>, _>>()?;
                wtr.write_record(&record).map_err(map_csv_error)?;
            }
        } else {
            return Err("CSV.generate expects an array of maps or array of arrays".into());
        }
    }

    let bounded = wtr
        .into_inner()
        .map_err(|e| promote_resource_limit(Box::new(e.into_error())))?;
    let bytes = bounded.into_inner();
    let text = String::from_utf8(bytes).map_err(|e| format!("CSV.generate error: {e}"))?;
    let result = Value::from(text);
    validate_value_budget(rt, &result)?;
    Ok(ExecFlow::Value(result))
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
        parse_csv(text, headers, limits).map_err(|error| error.to_string())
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
