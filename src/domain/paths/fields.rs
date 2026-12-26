//! Paths of the fields in a document.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use super::{is_reserved, InvalidPath};
use crate::domain::firestore_limits::{
    MAX_FIELD_NAME_BYTES, MAX_FIELD_PATH_BYTES, MAX_FIELD_PATH_NAMES,
};
use crate::value::Value;

/// Stands for the path of the document where a query names a field.
const DOCUMENT_ID: &str = "__name__";

/// A field that a query compares or sorts by: `age`, `address.city`, or
/// `` `a.b` `` for one with a dot in its name. `__name__` stands for the path
/// of the document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QueryFieldPath {
    names: Vec<String>,
    /// How Firestore spells it.
    text: String,
}

impl QueryFieldPath {
    /// The path as Firestore spells it, which is not always how the script
    /// did: `a-b` is `` `a-b` ``.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub(crate) fn is_document_id(&self) -> bool {
        self.text == DOCUMENT_ID
    }

    /// The value of the field in a document. A document does not know its own
    /// path, so there is none for `__name__`.
    pub(crate) fn lookup<'a>(&self, fields: &'a BTreeMap<String, Value>) -> Option<&'a Value> {
        value_at(fields, &self.names)
    }
}

impl fmt::Display for QueryFieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl FromStr for QueryFieldPath {
    type Err = InvalidPath;

    /// Only a name with a dot or a backtick has to be in backticks. A name like
    /// `a-b` may be, although Firestore asks for them there too.
    fn from_str(text: &str) -> Result<Self, InvalidPath> {
        let invalid = |reason| InvalidPath(format!("invalid field path: {text} ({reason})"));
        if text.is_empty() {
            return Err(invalid("empty field path"));
        }
        let mut names = Vec::new();
        let mut next = Some(text);
        while let Some(rest) = next {
            let (name, after) = if let Some(quoted) = rest.strip_prefix('`') {
                unquote(quoted).ok_or_else(|| invalid("unterminated quoted field segment"))?
            } else {
                let (name, after) = rest.split_at(rest.find('.').unwrap_or(rest.len()));
                if name.contains('`') {
                    return Err(invalid("backtick must delimit a complete segment"));
                }
                (name.to_string(), after)
            };
            if name.is_empty() {
                return Err(invalid("empty field segment"));
            }
            names.push(name);
            next = after.strip_prefix('.');
            if next.is_none() && !after.is_empty() {
                return Err(invalid(
                    "quoted segment must be followed by '.' or end of path",
                ));
            }
        }
        if text != DOCUMENT_ID && names.iter().any(|name| name == DOCUMENT_ID) {
            return Err(invalid(
                "__name__ is a document-name pseudo-field and cannot be nested",
            ));
        }
        let text = spell(&names);
        check_length(&text)?;
        Ok(Self { names, text })
    }
}

/// The field that a write changes: `age`, or `address.city` for one in a Map.
/// Paths are in the order of their names, so those of the fields in a Map come
/// right after that of the Map.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct UpdateFieldPath(Vec<String>);

impl UpdateFieldPath {
    /// A field of the document itself, whatever its name looks like.
    pub(crate) fn from_name(name: &str) -> Result<Self, InvalidPath> {
        check_field_name(name)?;
        Ok(Self(vec![name.to_string()]))
    }

    /// The field `name` in the Map at this path.
    pub(crate) fn child(&self, name: &str) -> Result<Self, InvalidPath> {
        let names = self.0.iter().map(String::as_str);
        Self::from_names(&format!("{self}.{name}"), names.chain([name]))
    }

    fn from_names<'a>(
        text: &str,
        names: impl Iterator<Item = &'a str>,
    ) -> Result<Self, InvalidPath> {
        let invalid = |reason| InvalidPath(format!("invalid field path: {text} ({reason})"));
        check_length(text)?;
        let mut checked = Vec::new();
        for name in names {
            if checked.len() == MAX_FIELD_PATH_NAMES {
                return Err(invalid(format!(
                    "field path must have at most {MAX_FIELD_PATH_NAMES} segments"
                )));
            }
            if !is_simple_field_name(name) {
                return Err(invalid(format!(
                    "segment {name:?} must match [A-Za-z_][A-Za-z0-9_]*"
                )));
            }
            check_field_name(name)?;
            checked.push(name.to_string());
        }
        Ok(Self(checked))
    }

    pub(crate) fn names(&self) -> &[String] {
        &self.0
    }

    /// Whether `other` is the same field, or one in it.
    pub(crate) fn contains(&self, other: &Self) -> bool {
        other.0.starts_with(&self.0)
    }

    pub(crate) fn lookup<'a>(&self, fields: &'a BTreeMap<String, Value>) -> Option<&'a Value> {
        value_at(fields, &self.0)
    }

    /// Puts `value` in the field, or removes the field if there is none. The
    /// Maps around a value are made if they are missing.
    pub(crate) fn write(
        &self,
        fields: &mut BTreeMap<String, Value>,
        value: Option<Value>,
    ) -> Result<(), String> {
        write_at(fields, &self.0, value)
    }
}

impl FromStr for UpdateFieldPath {
    type Err = InvalidPath;

    /// There are no backticks here, so every name has to be a simple one.
    fn from_str(text: &str) -> Result<Self, InvalidPath> {
        Self::from_names(text, text.split('.'))
    }
}

impl fmt::Display for UpdateFieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&spell(&self.0))
    }
}

/// Read a name up to its closing backtick, and return what comes after it.
fn unquote(text: &str) -> Option<(String, &str)> {
    let mut name = String::new();
    let mut chars = text.chars();
    loop {
        match chars.next()? {
            '`' => return Some((name, chars.as_str())),
            '\\' => name.push(chars.next()?),
            char => name.push(char),
        }
    }
}

/// The value at the end of a path, if the fields before it are Maps.
fn value_at<'a>(fields: &'a BTreeMap<String, Value>, names: &[String]) -> Option<&'a Value> {
    let (name, rest) = names.split_first()?;
    match (fields.get(name)?, rest) {
        (value, []) => Some(value),
        (Value::Map(inner), rest) => value_at(inner, rest),
        _ => None,
    }
}

fn write_at(
    fields: &mut BTreeMap<String, Value>,
    names: &[String],
    value: Option<Value>,
) -> Result<(), String> {
    let (name, rest) = names.split_first().expect("a path has a name");
    match (rest, value) {
        ([], Some(value)) => {
            fields.insert(name.clone(), value);
        }
        ([], None) => {
            fields.remove(name);
        }
        (_, None) if !fields.contains_key(name) => {}
        (rest, value) => {
            let empty = || Value::from(BTreeMap::new());
            let Value::Map(inner) = fields.entry(name.clone()).or_insert_with(empty) else {
                return Err(format!(
                    "cannot update field path: field {name:?} is not a map"
                ));
            };
            write_at(inner.make_mut(), rest, value)?;
        }
    }
    Ok(())
}

/// Firestore refuses 1,500 bytes too, although it says "longer".
fn check_length(path: &str) -> Result<(), InvalidPath> {
    if path.len() >= MAX_FIELD_PATH_BYTES {
        return Err(InvalidPath(format!(
            "property path is longer than {MAX_FIELD_PATH_BYTES} bytes."
        )));
    }
    Ok(())
}

/// Refuses a name that no field can have, in a document or in a Map.
pub(crate) fn check_field_name(name: &str) -> Result<(), InvalidPath> {
    let message = if name.is_empty() {
        "The property.name is the empty string.".to_string()
    } else if name.len() > MAX_FIELD_NAME_BYTES {
        format!(
            "invalid field name: {name:?} is too large (maximum {MAX_FIELD_NAME_BYTES} UTF-8 bytes)"
        )
    } else if is_reserved(name) {
        format!("field name {name} is reserved")
    } else {
        return Ok(());
    };
    Err(InvalidPath(message))
}

/// Whether Firestore needs no backticks around the name.
fn is_simple_field_name(name: &str) -> bool {
    let is_word = |char: char| char.is_ascii_alphanumeric() || char == '_';
    let starts_with_digit = name.starts_with(|char: char| char.is_ascii_digit());
    !name.is_empty() && !starts_with_digit && name.chars().all(is_word)
}

/// How Firestore spells the path with these names.
fn spell(names: &[String]) -> String {
    let quote = |name: &String| match is_simple_field_name(name) {
        true => name.clone(),
        false => format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`")),
    };
    names.iter().map(quote).collect::<Vec<_>>().join(".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::btree_set;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    #[test]
    fn a_path_is_spelled_like_firestore_does() {
        for (text, names, spelled) in [
            ("age", &["age"][..], "age"),
            ("_a1.b", &["_a1", "b"], "_a1.b"),
            ("`a`.`b.c`", &["a", "b.c"], "a.`b.c`"),
            ("a-b.1.é", &["a-b", "1", "é"], "`a-b`.`1`.`é`"),
            (r"`a\`b\\c\d`", &[r"a`b\cd"], r"`a\`b\\cd`"),
            (r"a\b", &[r"a\b"], r"`a\\b`"),
            ("__name__", &["__name__"], "__name__"),
        ] {
            let path: QueryFieldPath = text.parse().unwrap();
            assert_eq!(path.names, names);
            assert_eq!(path.as_str(), spelled);
            assert_eq!(path.is_document_id(), text == "__name__");
            assert_eq!(spelled.parse(), Ok(path));
        }
    }

    #[test]
    fn a_refusal_says_what_is_wrong() {
        for (text, reason) in [
            ("", "empty field path"),
            (".a", "empty field segment"),
            ("a.", "empty field segment"),
            ("a..b", "empty field segment"),
            ("``", "empty field segment"),
            ("`a", "unterminated quoted field segment"),
            (r"`a\`", "unterminated quoted field segment"),
            ("a`b`", "backtick must delimit a complete segment"),
            (
                "`a`b",
                "quoted segment must be followed by '.' or end of path",
            ),
            (
                "a.__name__",
                "__name__ is a document-name pseudo-field and cannot be nested",
            ),
            (
                "`__name__`",
                "__name__ is a document-name pseudo-field and cannot be nested",
            ),
        ] {
            let error = text.parse::<QueryFieldPath>().unwrap_err();
            let expected = format!("invalid field path: {text} ({reason})");
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn a_path_is_shorter_than_1500_bytes_with_its_backticks() {
        assert!("x".repeat(1499).parse::<QueryFieldPath>().is_ok());
        assert!("-".repeat(1497).parse::<QueryFieldPath>().is_ok());
        for text in ["x".repeat(1500), "-".repeat(1498)] {
            let error = text.parse::<QueryFieldPath>().unwrap_err();
            let expected = "property path is longer than 1500 bytes.";
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn a_nested_field_is_looked_up_in_maps_only() {
        let map = |name: &str, value| BTreeMap::from([(name.to_string(), value)]);
        let inner = map("b.c", Value::Int(1));
        let fields = map("a", Value::from(inner.clone()));
        for (path, expected) in [
            ("a", Some(Value::from(inner))),
            ("a.`b.c`", Some(Value::Int(1))),
            ("a.b.c", None),
            ("a.`b.c`.d", None),
            ("b", None),
            ("__name__", None),
        ] {
            let path: QueryFieldPath = path.parse().unwrap();
            assert_eq!(path.lookup(&fields), expected.as_ref(), "{path}");
        }
    }

    #[test]
    fn a_written_path_has_simple_names() {
        let names = |count: usize| vec!["a"; count].join(".");
        let long = |bytes: usize| "x".repeat(bytes);
        for text in ["a", "_a1.B", "__id7__.a", &names(20), &long(1499)] {
            let path: UpdateFieldPath = text.parse().unwrap();
            assert_eq!(path.names().join("."), text);
            assert_eq!(path.to_string(), text);
        }
        let not_simple =
            |name: &str| format!("(segment {name:?} must match [A-Za-z_][A-Za-z0-9_]*)");
        for (text, reason) in [
            ("", not_simple("")),
            ("a..b", not_simple("")),
            ("a.1b", not_simple("1b")),
            ("a-b.c", not_simple("a-b")),
            ("`a`", not_simple("`a`")),
            ("é", not_simple("é")),
            (
                &names(21),
                "(field path must have at most 20 segments)".into(),
            ),
        ] {
            let error = text.parse::<UpdateFieldPath>().unwrap_err();
            let expected = format!("invalid field path: {text} {reason}");
            assert_eq!(error.to_string(), expected);
        }
        for (text, expected) in [
            ("a.__b__", "field name __b__ is reserved"),
            (&long(1500), "property path is longer than 1500 bytes."),
        ] {
            let error = text.parse::<UpdateFieldPath>().unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn a_field_of_the_document_may_have_any_name() {
        for (name, spelled) in [("a", "a"), ("a.b", "`a.b`"), ("1`", r"`1\``")] {
            let path = UpdateFieldPath::from_name(name).unwrap();
            assert_eq!(path.names(), [name]);
            assert_eq!(path.to_string(), spelled);
        }
        assert!(UpdateFieldPath::from_name(&"x".repeat(1500)).is_ok());
        let long = "x".repeat(1501);
        let too_large =
            format!("invalid field name: {long:?} is too large (maximum 1500 UTF-8 bytes)");
        for (name, expected) in [
            ("", "The property.name is the empty string."),
            ("__a__", "field name __a__ is reserved"),
            (&long, &too_large),
        ] {
            let error = UpdateFieldPath::from_name(name).unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn a_field_in_a_map_has_one_more_name() {
        let path: UpdateFieldPath = "a.b".parse().unwrap();
        assert_eq!(path.child("c"), "a.b.c".parse());
        let error = path.child("c.d").unwrap_err().to_string();
        assert!(error.starts_with("invalid field path: a.b.c.d (segment \"c.d\" "));
    }

    #[test]
    fn a_field_is_written_in_maps_only() {
        let map = |name: &str, value| BTreeMap::from([(name.to_string(), value)]);
        let one = || Some(Value::Int(1));
        let in_a = |inner: BTreeMap<_, _>| map("a", inner.into());
        let no_map = |name| format!("cannot update field path: field {name:?} is not a map");
        for (fields, path, value, expected) in [
            (
                BTreeMap::new(),
                "a.b",
                one(),
                Ok(in_a(map("b", Value::Int(1)))),
            ),
            (
                in_a(map("b", Value::Nil)),
                "a.b",
                one(),
                Ok(in_a(map("b", Value::Int(1)))),
            ),
            (
                in_a(map("b", Value::Nil)),
                "a.b",
                None,
                Ok(in_a(BTreeMap::new())),
            ),
            (in_a(map("b", Value::Nil)), "a", None, Ok(BTreeMap::new())),
            // Nothing is made to remove a field from it.
            (BTreeMap::new(), "a.b", None, Ok(BTreeMap::new())),
            (map("a", Value::Nil), "a.b", one(), Err(no_map("a"))),
            (map("a", Value::Nil), "a.b", None, Err(no_map("a"))),
            (in_a(map("b", Value::Nil)), "a.b.c", one(), Err(no_map("b"))),
        ] {
            let path: UpdateFieldPath = path.parse().unwrap();
            let mut written = fields.clone();
            let result = path.write(&mut written, value.clone());
            assert_eq!(
                result.map(|()| written.clone()),
                expected,
                "{path} in {fields:?}"
            );
            if expected.is_ok() {
                assert_eq!(path.lookup(&written), value.as_ref());
            }
        }
    }

    proptest! {
        #[test]
        fn a_field_in_another_one_comes_right_after_it(
            paths in btree_set(r"[ab](\.[ab0]?[ab]){0,3}", 1..8),
        ) {
            let paths: BTreeSet<UpdateFieldPath> =
                paths.iter().filter_map(|path| path.parse().ok()).collect();
            let paths = Vec::from_iter(paths);
            let mut later = paths.iter().enumerate().map(|(i, path)| (path, &paths[i + 1..]));
            let overlap = later.any(|(path, rest)| rest.iter().any(|other| path.contains(other)));
            let neighbors = paths.windows(2).any(|pair| pair[0].contains(&pair[1]));
            prop_assert_eq!(neighbors, overlap);
        }
    }
}
