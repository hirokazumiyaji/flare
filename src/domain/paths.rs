//! Paths and ids in Firestore and Storage. A text is checked when it becomes one
//! of these types, so no code that gets one has to check it again.

use std::error::Error;
use std::fmt;
use std::ops::Deref;
use std::str::FromStr;

use crate::domain::firestore_limits::{MAX_DOCUMENT_PATH_ELEMENTS, MAX_FIELD_NAME_BYTES};
use crate::storage::StorageError;
use crate::value::Text;

mod fields;

pub use fields::QueryFieldPath;
pub(crate) use fields::{check_field_name, UpdateFieldPath};

/// Says why a text is not a path or an id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidPath(String);

impl fmt::Display for InvalidPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for InvalidPath {}

macro_rules! checked_text {
    ($(#[$doc:meta])* $name:ident, $error:ty, $check:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Text);

        impl $name {
            pub fn as_str(&self) -> &str {
                self
            }
        }

        impl TryFrom<Text> for $name {
            type Error = $error;

            fn try_from(text: Text) -> Result<Self, $error> {
                $check(&text)?;
                Ok(Self(text))
            }
        }

        impl FromStr for $name {
            type Err = $error;

            fn from_str(text: &str) -> Result<Self, $error> {
                Text::from(text).try_into()
            }
        }

        impl Deref for $name {
            type Target = str;

            fn deref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

checked_text!(
    /// Where a document is: `users/1`. Ids of collections and of documents
    /// take turns, up to 100 of each.
    DocumentPath,
    InvalidPath,
    |path: &str| check_path(path, "document", "even")
);

checked_text!(
    /// Where a collection is: `users`, or `users/1/posts` below a document.
    CollectionPath,
    InvalidPath,
    |path: &str| check_path(path, "collection", "odd")
);

checked_text!(
    /// The id that all collections of a group have.
    CollectionGroupId,
    InvalidPath,
    |id: &str| check_single_id(id, "collection group id")
);

checked_text!(
    /// The name of an object in Storage: `avatars/alice.png`. It has one or more
    /// parts, because there are no collections.
    StorageObjectPath,
    StorageError,
    check_object_path
);

impl From<DocumentPath> for Text {
    fn from(path: DocumentPath) -> Self {
        path.0
    }
}

impl CollectionPath {
    /// The path of the document `id` in this collection.
    pub fn document(&self, id: &str) -> Result<DocumentPath, InvalidPath> {
        check_single_id(id, "document id")?;
        Text::from(format!("{self}/{id}")).try_into()
    }
}

fn check_path(path: &str, kind: &str, parity: &str) -> Result<(), InvalidPath> {
    let ids: Vec<&str> = path.split('/').collect();
    if ids.contains(&"") {
        let message = format!("invalid path: {path} (empty path segment)");
        return Err(InvalidPath(message));
    }
    if ids.len().is_multiple_of(2) != (parity == "even") {
        return Err(InvalidPath(format!(
            "invalid {kind} path: {path} (expected an {parity} number of segments)"
        )));
    }
    if ids.len() / 2 > MAX_DOCUMENT_PATH_ELEMENTS {
        return Err(InvalidPath(format!(
            "Key path is too long. Cannot exceed {MAX_DOCUMENT_PATH_ELEMENTS} elements."
        )));
    }
    for (index, id) in ids.iter().enumerate() {
        let id_kind = ["collection", "document"][index % 2];
        check_id(id).map_err(|reason| {
            InvalidPath(format!(
                "invalid {kind} path: {path} (segment {id:?} is an invalid {id_kind} id: {reason})"
            ))
        })?;
    }
    Ok(())
}

fn check_single_id(id: &str, kind: &str) -> Result<(), InvalidPath> {
    if id.is_empty() || id.contains('/') {
        return Err(InvalidPath(format!("invalid {kind}: {id}")));
    }
    check_id(id).map_err(|reason| InvalidPath(format!("invalid {kind}: {id} ({reason})")))
}

/// The rules are the same for collections and documents.
fn check_id(id: &str) -> Result<(), &'static str> {
    if id.len() > MAX_FIELD_NAME_BYTES {
        return Err("must be at most 1,500 UTF-8 bytes");
    }
    if id == "." || id == ".." {
        return Err("must not be \".\" or \"..\"");
    }
    if is_reserved(id) {
        return Err("must not match the reserved pattern __.*__");
    }
    Ok(())
}

fn check_object_path(path: &str) -> Result<(), StorageError> {
    let reason = if path.is_empty() {
        "path must not be empty"
    } else if path.len() > 1024 {
        "path exceeds 1024 bytes"
    } else if path.starts_with('/') || path.ends_with('/') {
        "leading or trailing '/' is not allowed"
    } else if path.contains("//") {
        "empty path segment"
    } else if path.contains('\0') {
        "NUL is not allowed"
    } else if path.contains(char::is_control) {
        "control characters are not allowed"
    } else {
        return Ok(());
    };
    Err(StorageError::invalid_path(path, reason))
}

/// Firestore keeps the names `__.*__` for itself. The ids that Datastore gave
/// to its entities, such as `__id7__`, stay usable for the documents that have
/// them.
fn is_reserved(name: &str) -> bool {
    let inner = name
        .strip_prefix("__")
        .and_then(|rest| rest.strip_suffix("__"));
    let is_number =
        |digits: &str| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    inner.is_some_and(|inner| !inner.strip_prefix("id").is_some_and(is_number))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;

    fn refusal<T: FromStr<Err: Error> + fmt::Debug>(text: &str) -> String {
        text.parse::<T>().unwrap_err().to_string()
    }

    #[test]
    fn a_refusal_says_what_is_wrong() {
        let users: CollectionPath = "users".parse().unwrap();
        let in_users = |id| users.document(id).unwrap_err().to_string();
        let cases = [
            (
                refusal::<DocumentPath>("users//1"),
                "invalid path: users//1 (empty path segment)",
            ),
            (
                refusal::<CollectionPath>(""),
                "invalid path:  (empty path segment)",
            ),
            (
                refusal::<DocumentPath>("users"),
                "invalid document path: users (expected an even number of segments)",
            ),
            (
                refusal::<CollectionPath>("users/1"),
                "invalid collection path: users/1 (expected an odd number of segments)",
            ),
            (
                refusal::<DocumentPath>("users/.."),
                r#"invalid document path: users/.. (segment ".." is an invalid document id: must not be "." or "..")"#,
            ),
            (
                refusal::<CollectionPath>("__a__/1/posts"),
                r#"invalid collection path: __a__/1/posts (segment "__a__" is an invalid collection id: must not match the reserved pattern __.*__)"#,
            ),
            (
                refusal::<CollectionGroupId>(""),
                "invalid collection group id: ",
            ),
            (
                refusal::<CollectionGroupId>("a/b"),
                "invalid collection group id: a/b",
            ),
            (in_users("a/b"), "invalid document id: a/b"),
            (
                in_users("__name__"),
                "invalid document id: __name__ (must not match the reserved pattern __.*__)",
            ),
            (
                refusal::<StorageObjectPath>(""),
                "invalid storage object path:  (path must not be empty)",
            ),
            (
                refusal::<StorageObjectPath>("/a"),
                "invalid storage object path: /a (leading or trailing '/' is not allowed)",
            ),
            (
                refusal::<StorageObjectPath>("a/"),
                "invalid storage object path: a/ (leading or trailing '/' is not allowed)",
            ),
            (
                refusal::<StorageObjectPath>("a//b"),
                "invalid storage object path: a//b (empty path segment)",
            ),
            (
                refusal::<StorageObjectPath>("a\0"),
                "invalid storage object path: a\0 (NUL is not allowed)",
            ),
            (
                refusal::<StorageObjectPath>("a\n"),
                "invalid storage object path: a\n (control characters are not allowed)",
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(message, expected);
        }
    }

    #[test]
    fn a_path_has_at_most_100_pairs_and_an_id_1500_bytes() {
        let segments = |count: usize| vec!["c"; count].join("/");
        let too_long = "Key path is too long. Cannot exceed 100 elements.";
        assert!(segments(200).parse::<DocumentPath>().is_ok());
        assert_eq!(refusal::<DocumentPath>(&segments(202)), too_long);
        assert!(segments(199).parse::<CollectionPath>().is_ok());
        assert_eq!(refusal::<CollectionPath>(&segments(203)), too_long);
        let longest: CollectionPath = segments(201).parse().unwrap();
        assert_eq!(longest.document("d").unwrap_err().to_string(), too_long);

        let id = "é".repeat(750);
        assert!(id.parse::<CollectionGroupId>().is_ok());
        assert!(format!("{id}/{id}").parse::<DocumentPath>().is_ok());
        let message = refusal::<CollectionGroupId>(&(id + "x"));
        assert!(message.ends_with("(must be at most 1,500 UTF-8 bytes)"));
    }

    #[test]
    fn a_storage_object_has_a_name_of_1024_bytes_at_most() {
        for text in [
            "avatar",
            "a/b/c",
            "__a__/..",
            &"a".repeat(1024),
            &"é".repeat(512),
        ] {
            let path: StorageObjectPath = text.parse().unwrap();
            assert_eq!(path.as_str(), text);
        }
        for text in ["a".repeat(1025), "é".repeat(513)] {
            let message = refusal::<StorageObjectPath>(&text);
            assert!(message.ends_with("(path exceeds 1024 bytes)"));
        }
    }

    /// The rules of spec §6 for an id.
    fn is_id(text: &str) -> bool {
        let in_underscores = text.len() >= 4 && text.starts_with("__") && text.ends_with("__");
        let from_datastore = in_underscores
            && text.len() > "__id__".len()
            && text.starts_with("__id")
            && text[4..text.len() - 2].chars().all(|c| c.is_ascii_digit());
        !matches!(text, "" | "." | "..") && (!in_underscores || from_datastore)
    }

    proptest! {
        #[test]
        fn a_path_is_made_of_ids(
            ids in vec(prop_oneof!["[a-z_.é`]{0,4}", "_{1,3}(id)?[0-9a]{0,2}_{1,3}"], 1..6),
            text in any::<String>(),
        ) {
            for text in [ids.join("/"), text] {
                let ids: Vec<&str> = text.split('/').collect();
                let valid = ids.iter().all(|id| is_id(id));
                let even = ids.len().is_multiple_of(2);
                let when = |accepted: bool| accepted.then_some(text.as_str());
                let document = text.parse::<DocumentPath>().ok();
                prop_assert_eq!(document.as_deref(), when(valid && even));
                let collection = text.parse::<CollectionPath>().ok();
                prop_assert_eq!(collection.as_deref(), when(valid && !even));
                let group = text.parse::<CollectionGroupId>().ok();
                prop_assert_eq!(group.as_deref(), when(valid && ids.len() == 1));
            }
        }
    }
}
