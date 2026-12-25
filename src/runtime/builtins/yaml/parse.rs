//! `YAML.parse`: builds a value from the events of `granit_parser`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::error::Error;

use granit_parser::{Event, Marker, Parser, ScalarStyle, StrInput, Tag};

use super::super::codecs::{not_an_integer, ParseBudget};
use super::resolve;
use crate::ast::Block;
use crate::error::BudgetError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::expect_string;
use crate::value::Value;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub fn builtin_yaml_parse(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow> {
    let text = expect_string(args.first())?;
    let mut reader = Reader::new(text, ParseBudget::new(&rt.state.limits));
    let document = reader.document().map_err(|error| {
        if error.is::<BudgetError>() {
            return error;
        }
        let (line, column) = (reader.at.line(), reader.at.col() + 1);
        format!("YAML.parse error: {error} at line {line} column {column}").into()
    })?;
    Ok(ExecFlow::Value(document))
}

struct Reader<'a> {
    events: Parser<'a, StrInput<'a>>,
    /// Where the last event starts.
    at: Marker,
    budget: ParseBudget,
    /// The finished values with an anchor.
    anchors: HashMap<usize, Value>,
}

impl<'a> Reader<'a> {
    fn new(text: &'a str, budget: ParseBudget) -> Self {
        let options = granit_parser::options! {
            // The budget limits the depth.
            flow_nesting_limit: usize::MAX,
            block_nesting_limit: usize::MAX,
            // `|` does not add a line break that the end of the text lacks.
            block_scalar_eof_without_line_feed: true,
        };
        Self {
            events: Parser::new_from_str_with_options(text, options),
            at: Marker::default(),
            budget,
            anchors: HashMap::new(),
        }
    }

    fn next(&mut self) -> Result<Event<'a>> {
        let next = self.events.next().expect("the text ends once");
        let (event, span) = next.map_err(|error| {
            self.at = *error.marker();
            error.info().to_string()
        })?;
        self.at = span.start;
        Ok(event)
    }

    fn document(&mut self) -> Result<Value> {
        let mut document = None;
        loop {
            match self.next()? {
                Event::StreamStart { .. } | Event::DocumentEnd { .. } => {}
                Event::DocumentStart { .. } if document.is_none() => {}
                Event::DocumentStart { .. } => {
                    return Err("a second document is not allowed".into())
                }
                Event::StreamEnd { .. } => return Ok(document.unwrap_or(Value::Nil)),
                event => document = Some(self.value(event)?),
            }
        }
    }

    fn value(&mut self, event: Event<'a>) -> Result<Value> {
        let (anchor, value) = match event {
            Event::SequenceStart { anchor_id, .. } => (anchor_id, self.sequence()?),
            Event::MappingStart { anchor_id, .. } => (anchor_id, self.mapping()?),
            Event::Scalar {
                value: text,
                style,
                anchor_id,
                tag,
                ..
            } => {
                let value = scalar(&text, style, tag.as_deref(), false)?;
                self.budget.value(&value)?;
                (anchor_id, value)
            }
            Event::Alias { anchor_id, .. } => {
                let value = self.anchored(anchor_id)?;
                self.budget.value(&value)?;
                (anchor_id, value)
            }
            event => return Err(format!("unexpected {event:?}").into()),
        };
        self.anchor(anchor, &value);
        Ok(value)
    }

    fn sequence(&mut self) -> Result<Value> {
        self.budget.enter()?;
        let mut items = Vec::new();
        loop {
            match self.next()? {
                Event::SequenceEnd { .. } => break,
                event => items.push(self.value(event)?),
            }
        }
        self.budget.leave();
        Ok(Value::from(items))
    }

    fn mapping(&mut self) -> Result<Value> {
        self.budget.enter()?;
        let mut entries = BTreeMap::new();
        let mut merged = BTreeMap::new();
        loop {
            let name = match self.next()? {
                Event::MappingEnd { .. } => break,
                event => self.name(event)?,
            };
            if let Some(name) = &name {
                self.budget.key(name)?;
                // An import must not silently drop a repeated field (§17.2).
                if entries.contains_key(name) {
                    return Err(format!("duplicate map key \"{name}\"").into());
                }
            }
            let event = self.next()?;
            let value = self.value(event)?;
            match name {
                Some(name) => _ = entries.insert(name, value),
                None => merge(&mut merged, &value)?,
            }
        }
        self.budget.leave();
        // The entries of the mapping itself win, wherever `<<` stands.
        merge(&mut entries, &Value::from(merged))?;
        Ok(Value::from(entries))
    }

    /// The name of an entry, or `None` for the merge key.
    fn name(&mut self, event: Event<'a>) -> Result<Option<String>> {
        let unsupported = |kind| Err(format!("unsupported mapping key of type {kind}").into());
        let value = match event {
            Event::Scalar {
                value: text,
                style,
                anchor_id,
                tag,
                ..
            } => {
                let tag = tag.as_deref();
                let value = scalar(&text, style, tag, true)?;
                self.anchor(anchor_id, &value);
                let is_plain = matches!(style, ScalarStyle::Plain { .. });
                if text == "<<" && is_plain && yaml_tag(tag).as_deref() != Some("str") {
                    return Ok(None);
                }
                value
            }
            Event::Alias { anchor_id, .. } => self.anchored(anchor_id)?,
            Event::SequenceStart { .. } => return unsupported("Sequence"),
            Event::MappingStart { .. } => return unsupported("Mapping"),
            event => return Err(format!("unexpected {event:?}").into()),
        };
        match value {
            Value::Str(text) => Ok(Some(text.to_string())),
            Value::Int(number) => Ok(Some(number.to_string())),
            Value::Bool(flag) => Ok(Some(flag.to_string())),
            Value::Nil => Ok(Some("null".to_string())),
            Value::Array(_) => unsupported("Sequence"),
            _ => unsupported("Mapping"),
        }
    }

    fn anchor(&mut self, anchor: usize, value: &Value) {
        const NO_ANCHOR: usize = 0;
        if anchor != NO_ANCHOR {
            self.anchors.insert(anchor, value.clone());
        }
    }

    fn anchored(&self, anchor: usize) -> Result<Value> {
        let value = self.anchors.get(&anchor).cloned();
        value.ok_or_else(|| "a value cannot contain an alias to itself".into())
    }
}

/// Add the entries of a mapping, or of a sequence of mappings, that `into` lacks.
fn merge(into: &mut BTreeMap<String, Value>, from: &Value) -> Result<()> {
    let sources = match from {
        Value::Array(sources) => sources.as_slice(),
        source => std::slice::from_ref(source),
    };
    for source in sources {
        let Value::Map(entries) = source else {
            let kind = source.type_name();
            return Err(format!(
                "merge key << value must be a mapping or sequence of mappings, got {kind}"
            )
            .into());
        };
        for (name, value) in entries.iter() {
            into.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    Ok(())
}

/// The name of a tag like `!!str`. Other tags do not change a value.
fn yaml_tag(tag: Option<&Tag>) -> Option<Cow<'_, str>> {
    tag?.suffix_in_namespace("tag:yaml.org,2002:")
}

/// `is_name`: a number that Int cannot hold is no error in a name, which is text.
fn scalar(text: &str, style: ScalarStyle, tag: Option<&Tag>, is_name: bool) -> Result<Value> {
    let tag = yaml_tag(tag);
    let tag = tag.as_deref();
    let resolved = match (tag, style) {
        (Some("null" | "bool" | "int"), _) | (None, ScalarStyle::Plain { .. }) => resolve(text),
        (Some("float"), _) => Err(not_an_integer(text)),
        _ => Ok(None),
    };
    let value = match resolved {
        Ok(value) => value.unwrap_or_else(|| Value::from(text)),
        Err(_) if is_name => Value::from(text),
        Err(message) => return Err(message.into()),
    };
    match (tag, &value) {
        (Some("null"), Value::Nil)
        | (Some("bool"), Value::Bool(_))
        | (Some("int"), Value::Int(_)) => Ok(value),
        (Some(tag @ ("null" | "bool" | "int")), _) => {
            Err(format!("{text:?} is not a valid !!{tag}").into())
        }
        _ => Ok(value),
    }
}
