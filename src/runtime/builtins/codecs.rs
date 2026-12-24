use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use serde::de::{
    self, DeserializeSeed, Deserializer, EnumAccess, Error as _, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};
use serde::ser::{Error as _SerError, Serialize, SerializeMap, SerializeSeq, Serializer};

use crate::ast::Block;
use crate::error::BudgetError;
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

/// Tracks the running depth/node/byte totals while a streaming visitor builds
/// a `Value` from a serde deserializer. Charging during the parse stops
/// anchor/alias amplification and huge flat payloads before the DOM exists
/// (§13, §17.2).
struct ParseBudget {
    depth: usize,
    nodes: usize,
    bytes: usize,
    max_depth: Option<usize>,
    max_nodes: Option<usize>,
    max_bytes: Option<usize>,
    kind: CodecKind,
    /// The limit that stopped the parse. The text of the error cannot tell: it
    /// may quote the input.
    exceeded: Option<BudgetError>,
    /// The value just read is a number that serde_json wrapped in a map.
    read_number: bool,
}

impl ParseBudget {
    fn new(rt: &Evaluator<'_>, kind: CodecKind) -> Self {
        Self {
            depth: 0,
            nodes: 0,
            bytes: 0,
            max_depth: rt.state.limits.max_value_depth,
            max_nodes: rt.state.limits.max_value_nodes,
            max_bytes: rt.state.limits.max_value_bytes,
            kind,
            exceeded: None,
            read_number: false,
        }
    }

    fn exceed(&mut self, detail: String) -> String {
        let full = format!("{}: {detail}", self.kind.prefix());
        self.exceeded = Some(BudgetError::new(full.clone()));
        full
    }

    /// Let `slack` levels more than the limit through.
    fn check_depth(&mut self, slack: usize) -> Result<(), String> {
        if let Some(limit) = self.max_depth {
            if self.depth > limit.saturating_add(slack) {
                return Err(self.exceed(format!(
                    "resource limit exceeded: max value depth ({limit})"
                )));
            }
        }
        Ok(())
    }

    fn charge_node(&mut self) -> Result<(), String> {
        self.nodes = self.nodes.saturating_add(1);
        if let Some(limit) = self.max_nodes {
            if self.nodes > limit {
                return Err(self.exceed(format!(
                    "resource limit exceeded: max value nodes ({limit})"
                )));
            }
        }
        Ok(())
    }

    fn charge_bytes(&mut self, added: usize) -> Result<(), String> {
        self.bytes = self.bytes.saturating_add(added);
        if let Some(limit) = self.max_bytes {
            if self.bytes > limit {
                return Err(self.exceed(format!("value byte limit exceeded (max {limit})")));
            }
        }
        Ok(())
    }
}

/// Incremental limits for `CSV.parse`: the root array exists from the start,
/// and every cloned header key / cell string is charged before it is built so
/// repeated headers cannot amplify a small input past `max_value_bytes`.
struct CsvParseBudget {
    nodes: usize,
    bytes: usize,
    max_nodes: Option<usize>,
    max_string_bytes: Option<usize>,
    max_value_bytes: Option<usize>,
}

impl CsvParseBudget {
    fn new(rt: &Evaluator<'_>) -> Self {
        Self {
            nodes: 1,
            bytes: 0,
            max_nodes: rt.state.limits.max_value_nodes,
            max_string_bytes: rt.state.limits.max_string_bytes,
            max_value_bytes: rt.state.limits.max_value_bytes,
        }
    }

    fn charge_node(&mut self) -> Result<(), Box<dyn Error>> {
        self.nodes = self.nodes.saturating_add(1);
        if let Some(limit) = self.max_nodes {
            if self.nodes > limit {
                return Err(BudgetError::new(format!(
                    "resource limit exceeded: max value nodes ({limit})"
                ))
                .into());
            }
        }
        Ok(())
    }

    fn check_string(&self, len: usize) -> Result<(), Box<dyn Error>> {
        if let Some(limit) = self.max_string_bytes {
            if len > limit {
                return Err(
                    BudgetError::new(format!("string size limit exceeded (max {limit})")).into(),
                );
            }
        }
        Ok(())
    }

    fn charge_bytes(&mut self, added: usize) -> Result<(), Box<dyn Error>> {
        self.bytes = self.bytes.saturating_add(added);
        if let Some(limit) = self.max_value_bytes {
            if self.bytes > limit {
                return Err(
                    BudgetError::new(format!("value byte limit exceeded (max {limit})")).into(),
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CodecKind {
    Json,
    Yaml,
}

impl CodecKind {
    fn prefix(self) -> &'static str {
        match self {
            CodecKind::Json => "JSON.parse error",
            CodecKind::Yaml => "YAML.parse error",
        }
    }
}

struct ValueSeed<'a> {
    budget: &'a mut ParseBudget,
    kind: CodecKind,
}

impl<'a, 'de> DeserializeSeed<'de> for ValueSeed<'a> {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(ValueVisitor {
            budget: self.budget,
            kind: self.kind,
        })
    }
}

struct ValueVisitor<'a> {
    budget: &'a mut ParseBudget,
    kind: CodecKind,
}

impl<'a> ValueVisitor<'a> {
    fn charge_scalar<E: de::Error>(&mut self) -> Result<(), E> {
        self.budget.charge_node().map_err(E::custom)
    }

    fn charge_str<E: de::Error>(&mut self, len: usize) -> Result<(), E> {
        self.budget.charge_node().map_err(E::custom)?;
        self.budget.charge_bytes(len).map_err(E::custom)
    }

    fn float_error<E: de::Error>(&self, repr: impl fmt::Display) -> E {
        E::custom(format!(
            "{}: number {repr} is not an integer (Float is unsupported)",
            self.kind.prefix()
        ))
    }

    fn out_of_range_error<E: de::Error>(&self, repr: impl fmt::Display) -> E {
        E::custom(format!(
            "{}: number {repr} is out of range for Int",
            self.kind.prefix()
        ))
    }
}

impl<'a, 'de> Visitor<'de> for ValueVisitor<'a> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self.kind {
            CodecKind::Json => "a JSON value",
            CodecKind::Yaml => "a YAML value",
        })
    }

    fn visit_bool<E: de::Error>(mut self, v: bool) -> Result<Value, E> {
        self.charge_scalar()?;
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(mut self, v: i64) -> Result<Value, E> {
        self.charge_scalar()?;
        Ok(Value::Int(v))
    }

    fn visit_u64<E: de::Error>(mut self, v: u64) -> Result<Value, E> {
        self.charge_scalar()?;
        match i64::try_from(v) {
            Ok(i) => Ok(Value::Int(i)),
            Err(_) => Err(self.out_of_range_error(v)),
        }
    }

    fn visit_i128<E: de::Error>(self, v: i128) -> Result<Value, E> {
        Err(self.out_of_range_error(v))
    }

    fn visit_u128<E: de::Error>(self, v: u128) -> Result<Value, E> {
        Err(self.out_of_range_error(v))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Err(self.float_error(format_args!("{v:?}")))
    }

    fn visit_str<E: de::Error>(mut self, v: &str) -> Result<Value, E> {
        self.charge_str(v.len())?;
        Ok(Value::Str(v.to_string()))
    }

    fn visit_string<E: de::Error>(mut self, v: String) -> Result<Value, E> {
        // serde_json passes the strings of a document to `visit_str`. Only the
        // digits of a number that fits no integer type (or `-0`) arrive here.
        if self.kind == CodecKind::Json {
            let value = self.decode_json_number(&v).map_err(E::custom)?;
            self.budget.read_number = true;
            return Ok(value);
        }
        self.charge_str(v.len())?;
        Ok(Value::Str(v))
    }

    fn visit_none<E: de::Error>(mut self) -> Result<Value, E> {
        self.charge_scalar()?;
        Ok(Value::Nil)
    }

    fn visit_unit<E: de::Error>(mut self) -> Result<Value, E> {
        self.charge_scalar()?;
        Ok(Value::Nil)
    }

    fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        ValueSeed {
            budget: self.budget,
            kind: self.kind,
        }
        .deserialize(deserializer)
    }

    fn visit_enum<A>(self, data: A) -> Result<Value, A::Error>
    where
        A: EnumAccess<'de>,
    {
        // serde_yaml exposes a tagged value (`!x foo`) as an enum whose variant
        // name is the tag; the tag itself is dropped so the inner value is
        // decoded as normal.
        let (_tag, variant) = data.variant_seed(IgnoredKeySeed)?;
        variant.newtype_variant_seed(ValueSeed {
            budget: self.budget,
            kind: self.kind,
        })
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        self.budget.charge_node().map_err(A::Error::custom)?;
        self.budget.depth = self.budget.depth.saturating_add(1);
        self.budget.check_depth(0).map_err(A::Error::custom)?;
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(ValueSeed {
            budget: &mut *self.budget,
            kind: self.kind,
        })? {
            items.push(item);
        }
        self.budget.depth -= 1;
        Ok(Value::Array(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        self.budget.charge_node().map_err(A::Error::custom)?;
        self.budget.depth = self.budget.depth.saturating_add(1);
        // In JSON this may be a wrapped number instead of a map. That is only
        // known after the first value, and a number is not a level of its own.
        let slack = usize::from(self.kind == CodecKind::Json);
        self.budget.check_depth(slack).map_err(A::Error::custom)?;

        let mut entries: BTreeMap<String, Value> = BTreeMap::new();
        let mut merged: BTreeMap<String, Value> = BTreeMap::new();

        while let Some(key) = map.next_key_seed(MapKeySeed { kind: self.kind })? {
            let value = map.next_value_seed(ValueSeed {
                budget: &mut *self.budget,
                kind: self.kind,
            })?;
            if std::mem::take(&mut self.budget.read_number) {
                self.budget.depth -= 1;
                return Ok(value);
            }
            self.budget.check_depth(0).map_err(A::Error::custom)?;
            self.budget
                .charge_bytes(key.len())
                .map_err(A::Error::custom)?;
            if self.kind == CodecKind::Yaml && key == YAML_MERGE_KEY {
                apply_yaml_merge(value, &mut merged).map_err(A::Error::custom)?;
            } else {
                // An import must not silently drop a repeated field (§17.2).
                if entries.contains_key(&key) {
                    return Err(A::Error::custom(format!(
                        "{}: duplicate map key \"{key}\"",
                        self.kind.prefix()
                    )));
                }
                entries.insert(key, value);
            }
        }
        // The loop has not checked an empty map.
        self.budget.check_depth(0).map_err(A::Error::custom)?;

        // Explicit keys always win over YAML merge defaults (§17.2).
        for (k, v) in entries {
            merged.insert(k, v);
        }
        self.budget.depth -= 1;
        Ok(Value::Map(merged))
    }
}

const YAML_MERGE_KEY: &str = "<<";

/// Merges `value` into `dest` with YAML 1.1 merge semantics: a `Map` is a
/// single source, a `Sequence` of `Map`s merges in order with earlier sources
/// winning over later ones, and a non-mapping value is rejected.
fn apply_yaml_merge(value: Value, dest: &mut BTreeMap<String, Value>) -> Result<(), String> {
    match value {
        Value::Map(m) => {
            for (k, v) in m {
                dest.entry(k).or_insert(v);
            }
            Ok(())
        }
        Value::Array(arr) => {
            for item in arr {
                let Value::Map(m) = item else {
                    return Err(format!(
                        "YAML.parse error: merge key << sequence item must be a mapping, got {}",
                        item.type_name()
                    ));
                };
                for (k, v) in m {
                    dest.entry(k).or_insert(v);
                }
            }
            Ok(())
        }
        other => Err(format!(
            "YAML.parse error: merge key << value must be a mapping or sequence of mappings, got {}",
            other.type_name()
        )),
    }
}

impl ValueVisitor<'_> {
    fn decode_json_number(&self, raw: &str) -> Result<Value, String> {
        if raw.contains(['.', 'e', 'E']) {
            return Err(format!(
                "{}: number {raw} is not an integer (Float is unsupported)",
                self.kind.prefix()
            ));
        }
        match raw.parse::<i64>() {
            Ok(i) => Ok(Value::Int(i)),
            Err(_) => Err(format!(
                "{}: number {raw} is out of range for Int",
                self.kind.prefix()
            )),
        }
    }
}

/// Seed used to decode the tag name of a serde_yaml enum variant; the tag is
/// transparent, so the name itself is discarded.
struct IgnoredKeySeed;

impl<'de> DeserializeSeed<'de> for IgnoredKeySeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(IgnoredKeyVisitor)
    }
}

struct IgnoredKeyVisitor;

impl<'de> Visitor<'de> for IgnoredKeyVisitor {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a YAML tag")
    }
    fn visit_str<E: de::Error>(self, _v: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_string<E: de::Error>(self, _v: String) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _v: u64) -> Result<(), E> {
        Ok(())
    }
}

struct MapKeySeed {
    kind: CodecKind,
}

impl<'de> DeserializeSeed<'de> for MapKeySeed {
    type Value = String;

    fn deserialize<D>(self, deserializer: D) -> Result<String, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(MapKeyVisitor { kind: self.kind })
    }
}

struct MapKeyVisitor {
    kind: CodecKind,
}

impl<'de> Visitor<'de> for MapKeyVisitor {
    type Value = String;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self.kind {
            CodecKind::Json => "a JSON object key",
            CodecKind::Yaml => "a YAML mapping key",
        })
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<String, E> {
        Ok(v.to_string())
    }
    fn visit_string<E: de::Error>(self, v: String) -> Result<String, E> {
        Ok(v)
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<String, E> {
        if self.kind == CodecKind::Yaml {
            Ok(v.to_string())
        } else {
            Err(E::custom("JSON object keys must be strings"))
        }
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<String, E> {
        if self.kind == CodecKind::Yaml {
            Ok(v.to_string())
        } else {
            Err(E::custom("JSON object keys must be strings"))
        }
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<String, E> {
        if self.kind == CodecKind::Yaml {
            Ok(v.to_string())
        } else {
            Err(E::custom("JSON object keys must be strings"))
        }
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<String, E> {
        if self.kind == CodecKind::Yaml {
            Ok(format!("{v:?}"))
        } else {
            Err(E::custom("JSON object keys must be strings"))
        }
    }
    fn visit_unit<E: de::Error>(self) -> Result<String, E> {
        if self.kind == CodecKind::Yaml {
            Ok("null".to_string())
        } else {
            Err(E::custom("JSON object keys must be strings"))
        }
    }
    fn visit_none<E: de::Error>(self) -> Result<String, E> {
        self.visit_unit()
    }
    fn visit_seq<A: SeqAccess<'de>>(self, _seq: A) -> Result<String, A::Error> {
        Err(A::Error::custom(format!(
            "{}: unsupported mapping key of type Sequence",
            self.kind.prefix()
        )))
    }
    fn visit_map<A: MapAccess<'de>>(self, _map: A) -> Result<String, A::Error> {
        Err(A::Error::custom(format!(
            "{}: unsupported mapping key of type Mapping",
            self.kind.prefix()
        )))
    }
    fn visit_newtype_struct<D>(self, deserializer: D) -> Result<String, D::Error>
    where
        D: Deserializer<'de>,
    {
        MapKeySeed { kind: self.kind }.deserialize(deserializer)
    }
    fn visit_enum<A>(self, data: A) -> Result<String, A::Error>
    where
        A: EnumAccess<'de>,
    {
        let (_tag, variant) = data.variant_seed(IgnoredKeySeed)?;
        variant.newtype_variant_seed(MapKeySeed { kind: self.kind })
    }
}

pub fn builtin_json_parse(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let text = expect_string(args.first())?;
    // Accept a leading UTF-8 BOM to match `CSV.parse` / `YAML.parse` and files
    // produced by Windows editors (§17.2).
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut budget = ParseBudget::new(rt, CodecKind::Json);
    let seed = ValueSeed {
        budget: &mut budget,
        kind: CodecKind::Json,
    };
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let val = seed
        .deserialize(&mut deserializer)
        .map_err(|e| codec_parse_error(CodecKind::Json, e, &mut budget))?;
    deserializer
        .end()
        .map_err(|e| codec_parse_error(CodecKind::Json, e, &mut budget))?;
    Ok(ExecFlow::Value(val))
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
    let max_bytes = rt.state.limits.max_string_bytes;
    let mut writer = BoundedWriter::new(
        Vec::new(),
        max_bytes,
        "resource limit exceeded: string size limit exceeded (max {})",
    );
    let result = if pretty {
        let mut ser = serde_json::Serializer::pretty(&mut writer);
        JsonValue(val).serialize(&mut ser)
    } else {
        let mut ser = serde_json::Serializer::new(&mut writer);
        JsonValue(val).serialize(&mut ser)
    };
    result.map_err(map_json_generate_error)?;
    let bytes = writer.into_inner();
    let text = String::from_utf8(bytes).map_err(|e| format!("JSON.generate error: {e}"))?;
    let result = Value::Str(text);
    validate_value_budget(rt, &result)?;
    Ok(ExecFlow::Value(result))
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

pub fn builtin_csv_parse(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let text = expect_string(args.first())?;
    let headers_enabled = if let Some(h) = kwargs.get("headers") {
        h.truthy()
    } else if let Some(h) = args.get(1) {
        h.truthy()
    } else {
        false
    };

    let mut reader = csv::ReaderBuilder::new()
        .has_headers(headers_enabled)
        .from_reader(text.as_bytes());

    let mut budget = CsvParseBudget::new(rt);

    let val = if headers_enabled {
        let raw_headers = reader
            .headers()
            .map_err(|e| format!("CSV.parse headers error: {e}"))?;
        let mut headers = Vec::new();
        let mut seen_headers = BTreeMap::new();
        for (col, h) in raw_headers.iter().enumerate() {
            budget.charge_node()?;
            budget.check_string(h.len())?;
            let header = h.to_string();
            if let Some(first_col) = seen_headers.get(&header) {
                return Err(format!(
                    "CSV.parse error: duplicate header key \"{header}\" at columns {first_col} and {col}"
                )
                .into());
            }
            seen_headers.insert(header.clone(), col);
            headers.push(header);
        }
        let mut rows = Vec::new();
        for record_res in reader.records() {
            let record = record_res.map_err(|e| format!("CSV.parse record error: {e}"))?;
            budget.charge_node()?;
            let mut map = BTreeMap::new();
            for (i, header) in headers.iter().enumerate() {
                let field_str = record.get(i).unwrap_or("");
                budget.charge_node()?;
                budget.check_string(field_str.len())?;
                budget.charge_bytes(header.len().saturating_add(field_str.len()))?;
                map.insert(header.clone(), Value::Str(field_str.to_string()));
            }
            rows.push(Value::Map(map));
        }
        Value::Array(rows)
    } else {
        let mut rows = Vec::new();
        for record_res in reader.records() {
            let record = record_res.map_err(|e| format!("CSV.parse record error: {e}"))?;
            budget.charge_node()?;
            let mut row = Vec::new();
            for f in record.iter() {
                budget.charge_node()?;
                budget.check_string(f.len())?;
                budget.charge_bytes(f.len())?;
                row.push(Value::Str(f.to_string()));
            }
            rows.push(Value::Array(row));
        }
        Value::Array(rows)
    };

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
        Value::Str(s) => Ok(s.clone()),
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
    let result = Value::Str(text);
    validate_value_budget(rt, &result)?;
    Ok(ExecFlow::Value(result))
}

pub fn builtin_yaml_parse(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let text = expect_string(args.first())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut budget = ParseBudget::new(rt, CodecKind::Yaml);
    let seed = ValueSeed {
        budget: &mut budget,
        kind: CodecKind::Yaml,
    };
    let deserializer = serde_yaml::Deserializer::from_str(text);
    let val = seed
        .deserialize(deserializer)
        .map_err(|e| codec_parse_error(CodecKind::Yaml, e, &mut budget))?;
    Ok(ExecFlow::Value(val))
}

/// Normalizes a serde error back to flare's codec wording. Visitor errors
/// already carry the `{JSON,YAML}.parse error:` prefix, which the deserializer
/// may wrap in a path (`a: …`) or a trailing location (` at line N column M`);
/// recover the flare message (§17.2).
fn codec_parse_error<E: fmt::Display>(
    kind: CodecKind,
    err: E,
    budget: &mut ParseBudget,
) -> Box<dyn Error> {
    if let Some(budget_err) = budget.exceeded.take() {
        return budget_err.into();
    }
    let msg = err.to_string();
    let prefix = kind.prefix();
    let core = match msg.find(prefix) {
        Some(idx) => strip_serde_location(&msg[idx..]).to_string(),
        None => format!("{prefix}: {}", strip_serde_location(&msg)),
    };
    core.into()
}

fn strip_serde_location(msg: &str) -> &str {
    if let Some(at) = msg.rfind(" at line ") {
        let rest = &msg[at + " at line ".len()..];
        if rest.contains("column ") {
            return &msg[..at];
        }
    }
    msg
}

pub fn builtin_yaml_generate(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let val = args.first().ok_or("expected value argument")?;
    let max_bytes = rt.state.limits.max_string_bytes;
    let mut writer = BoundedWriter::new(
        Vec::new(),
        max_bytes,
        "resource limit exceeded: string size limit exceeded (max {})",
    );
    YamlValue(val)
        .serialize(&mut serde_yaml::Serializer::new(&mut writer))
        .map_err(|e| -> Box<dyn Error> {
            let msg = e.to_string();
            if msg.contains("resource limit exceeded") {
                BudgetError::new(msg).into()
            } else if msg.starts_with("cannot convert ") {
                msg.into()
            } else {
                // serde_yaml wraps our I/O error; try the generic promotion
                // first so BudgetError still wins over `try/rescue`.
                let boxed: Box<dyn Error> = Box::new(e);
                let promoted = promote_resource_limit(boxed);
                if promoted.downcast_ref::<BudgetError>().is_some() {
                    promoted
                } else {
                    format!("YAML.generate error: {msg}").into()
                }
            }
        })?;
    let bytes = writer.into_inner();
    let text = String::from_utf8(bytes).map_err(|e| format!("YAML.generate error: {e}"))?;
    let result = Value::Str(text);
    validate_value_budget(rt, &result)?;
    Ok(ExecFlow::Value(result))
}

struct JsonValue<'a>(&'a Value);

impl Serialize for JsonValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_value(self.0, serializer, Format::Json)
    }
}

struct YamlValue<'a>(&'a Value);

impl Serialize for YamlValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_value(self.0, serializer, Format::Yaml)
    }
}

#[derive(Clone, Copy)]
enum Format {
    Json,
    Yaml,
}

impl Format {
    fn label(self) -> &'static str {
        match self {
            Format::Json => "JSON",
            Format::Yaml => "YAML",
        }
    }
}

fn serialize_value<S: Serializer>(
    value: &Value,
    serializer: S,
    format: Format,
) -> Result<S::Ok, S::Error> {
    match value {
        Value::Nil => serializer.serialize_unit(),
        Value::Bool(b) => serializer.serialize_bool(*b),
        Value::Int(i) => serializer.serialize_i64(*i),
        Value::Str(s) => serializer.serialize_str(s),
        Value::Bytes(b) => {
            // Stream the bytes as a sequence of small integers directly into
            // the serializer; no intermediate per-byte DOM is allocated.
            let mut seq = serializer.serialize_seq(Some(b.len()))?;
            for &byte in b.iter() {
                seq.serialize_element(&(byte as i64))?;
            }
            seq.end()
        }
        Value::Array(arr) | Value::ArrayUnion(arr) | Value::ArrayRemove(arr) => {
            let mut seq = serializer.serialize_seq(Some(arr.len()))?;
            for item in arr {
                seq.serialize_element(&FormattedValue {
                    value: item,
                    format,
                })?;
            }
            seq.end()
        }
        Value::Map(m) => {
            let mut map = serializer.serialize_map(Some(m.len()))?;
            for (k, v) in m {
                map.serialize_entry(k, &FormattedValue { value: v, format })?;
            }
            map.end()
        }
        Value::Timestamp(ts) => match ts.to_rfc3339() {
            Ok(rfc) => serializer.serialize_str(&rfc),
            Err(_) => serializer.serialize_i64(ts.seconds),
        },
        Value::DocRef(d) => serializer.serialize_str(&d.path),
        Value::CollectionRef(c) => serializer.serialize_str(&c.path),
        Value::CollectionGroupRef(cg) => serializer.serialize_str(&cg.id),
        Value::AuthSession(session) => serialize_value(&session.user_value(), serializer, format),
        Value::RedactedToken(tok) => serializer.serialize_str(tok),
        Value::Opaque(s) => serialize_opaque(s, serializer, format),
        other => Err(S::Error::custom(format!(
            "cannot convert {} to {}",
            other.type_name(),
            format.label()
        ))),
    }
}

fn serialize_opaque<S: Serializer>(
    raw: &str,
    serializer: S,
    format: Format,
) -> Result<S::Ok, S::Error> {
    if let Ok(i) = raw.parse::<i64>() {
        return serializer.serialize_i64(i);
    }
    match format {
        Format::Json => {
            if let Ok(n) = raw.parse::<serde_json::Number>() {
                // Emit via Number's own Serialize impl to preserve its spelling
                // (including arbitrary-precision float tokens).
                n.serialize(serializer)
            } else {
                serializer.serialize_str(raw)
            }
        }
        Format::Yaml => {
            if let Ok(f) = raw.parse::<f64>() {
                serializer.serialize_f64(f)
            } else {
                serializer.serialize_str(raw)
            }
        }
    }
}

/// Lightweight `Serialize` adapter that carries the output format into nested
/// container serializers.  Avoids boxing and keeps the per-element overhead
/// identical to the previous `serde_*::Value` approach.
struct FormattedValue<'a> {
    value: &'a Value,
    format: Format,
}

impl Serialize for FormattedValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_value(self.value, serializer, self.format)
    }
}
