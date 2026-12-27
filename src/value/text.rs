//! Text that the copies of a value own together.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

const CHARS_PER_CHUNK: usize = 64;

fn offset_of(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map_or(text.len(), |(offset, _)| offset)
}

/// Immutable text with any number of owners.
#[derive(Clone)]
pub struct Text {
    storage: Storage,
}

#[derive(Clone)]
enum Storage {
    Ascii(Arc<str>),
    Short(Arc<str>, u8),
    Indexed(Arc<IndexedText>),
}

struct IndexedText {
    text: Arc<str>,
    chars: usize,
    offsets: OnceLock<Box<[usize]>>,
}

impl IndexedText {
    fn byte_offset(&self, index: usize) -> usize {
        if index >= self.chars {
            return self.text.len();
        }
        let chunk = index / CHARS_PER_CHUNK;
        let start = if chunk == 0 {
            0
        } else {
            self.offsets.get_or_init(|| {
                self.text
                    .char_indices()
                    .step_by(CHARS_PER_CHUNK)
                    .map(|(offset, _)| offset)
                    .collect()
            })[chunk]
        };
        start + offset_of(&self.text[start..], index % CHARS_PER_CHUNK)
    }
}

impl Text {
    pub fn as_str(&self) -> &str {
        self
    }

    pub fn char_count(&self) -> usize {
        match &self.storage {
            Storage::Ascii(text) => text.len(),
            Storage::Short(_, count) => usize::from(*count),
            Storage::Indexed(text) => text.chars,
        }
    }

    /// At most `len` characters from the character at `start` on.
    pub fn slice_chars(&self, start: usize, len: usize) -> &str {
        match &self.storage {
            Storage::Ascii(text) => {
                let start = start.min(text.len());
                let end = start.saturating_add(len).min(text.len());
                &text[start..end]
            }
            Storage::Short(text, _) => {
                let rest = &text[offset_of(text, start)..];
                &rest[..offset_of(rest, len)]
            }
            Storage::Indexed(text) => {
                if len == 0 || start >= text.chars {
                    return "";
                }
                let byte_start = text.byte_offset(start);
                let rest = &text.text[byte_start..];
                let byte_len = if len <= CHARS_PER_CHUNK {
                    offset_of(rest, len)
                } else {
                    text.byte_offset(start.saturating_add(len)) - byte_start
                };
                &rest[..byte_len]
            }
        }
    }
}

impl<T: Into<Arc<str>>> From<T> for Text {
    fn from(text: T) -> Self {
        let text = text.into();
        let chars = text.chars().count();
        let storage = if chars == text.len() {
            Storage::Ascii(text)
        } else if chars <= CHARS_PER_CHUNK {
            Storage::Short(text, chars as u8)
        } else {
            Storage::Indexed(Arc::new(IndexedText {
                text,
                chars,
                offsets: OnceLock::new(),
            }))
        };
        Self { storage }
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        match &self.storage {
            Storage::Ascii(text) | Storage::Short(text, _) => text,
            Storage::Indexed(text) => &text.text,
        }
    }
}

impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Text {}

impl PartialOrd for Text {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Text {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for Text {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
        self.char_count().hash(state);
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        **self == *other
    }
}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        **self == **other
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::{Storage, Text, CHARS_PER_CHUNK};
    use proptest::prelude::*;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::Arc;

    #[test]
    fn a_host_can_use_it_like_a_string() {
        let text = Text::from("naïve");
        assert_eq!(text, "naïve");
        assert_eq!(text, *"naïve");
        assert_ne!(text, "naive");
        assert_ne!(text, *"naive");
        assert_eq!(format!("{text} {text:?}"), "naïve \"naïve\"");
    }

    #[test]
    fn scalar_slices_cross_chunks_without_changing_unicode() {
        let source = "日aか\u{3099}🙂🚀".repeat(CHARS_PER_CHUNK);
        let text = Text::from(source.as_str());
        let count = source.chars().count();
        for start in (0..=count + 1).chain([usize::MAX]) {
            for len in [
                0,
                1,
                2,
                CHARS_PER_CHUNK - 1,
                CHARS_PER_CHUNK,
                CHARS_PER_CHUNK + 1,
                usize::MAX,
            ] {
                let expected: String = source.chars().skip(start).take(len).collect();
                assert_eq!(text.slice_chars(start, len), expected);
            }
        }
        assert_eq!(text.char_count(), count);
    }

    #[test]
    fn extreme_bounds_work_for_every_storage_kind() {
        for source in [
            "".to_owned(),
            "abc".to_owned(),
            "e\u{301}🙂".to_owned(),
            "日".repeat(CHARS_PER_CHUNK + 1),
        ] {
            let text = Text::from(source.as_str());
            for start in [0, 1, source.chars().count(), usize::MAX] {
                for len in [0, 1, usize::MAX] {
                    let expected: String = source.chars().skip(start).take(len).collect();
                    assert_eq!(text.slice_chars(start, len), expected);
                }
            }
        }
    }

    #[test]
    fn offsets_are_lazy_and_shared_by_clones() {
        let text = Text::from("日".repeat(CHARS_PER_CHUNK * 3));
        let clone = text.clone();
        let Storage::Indexed(indexed) = &text.storage else {
            panic!("long Unicode text needs shared metadata");
        };
        let Storage::Indexed(cloned) = &clone.storage else {
            panic!("clones keep shared metadata");
        };
        assert!(Arc::ptr_eq(indexed, cloned));
        assert_eq!(text.slice_chars(usize::MAX, 1), "");
        assert_eq!(text.slice_chars(CHARS_PER_CHUNK, 0), "");
        assert_eq!(text.slice_chars(CHARS_PER_CHUNK - 1, 1), "日");
        assert!(indexed.offsets.get().is_none());
        assert_eq!(clone.slice_chars(CHARS_PER_CHUNK + 1, 1), "日");
        assert!(indexed.offsets.get().is_some());
        assert_eq!(text.slice_chars(CHARS_PER_CHUNK * 2, 1), "日");
    }

    #[test]
    fn ascii_and_short_unicode_do_not_need_index_metadata() {
        assert!(matches!(
            Text::from("a".repeat(CHARS_PER_CHUNK * 4)).storage,
            Storage::Ascii(_)
        ));
        assert!(matches!(
            Text::from("日".repeat(CHARS_PER_CHUNK)).storage,
            Storage::Short(..)
        ));
    }

    #[test]
    fn indexed_content_keeps_its_equality_order_and_hash() {
        let source = "日aか\u{3099}🙂🚀".repeat(CHARS_PER_CHUNK);
        let indexed = Text::from(source.as_str());
        let clone = indexed.clone();
        let plain = Text::from(source.as_str());
        let hash = |text: &Text| {
            let mut hasher = DefaultHasher::new();
            text.hash(&mut hasher);
            hasher.finish()
        };
        let original_hash = hash(&indexed);
        indexed.slice_chars(CHARS_PER_CHUNK, 1);
        for text in [&indexed, &clone, &plain] {
            assert_eq!(text, &plain);
            assert_eq!(text.cmp(&plain), std::cmp::Ordering::Equal);
            assert_eq!(hash(text), original_hash);
            assert!(text < &Text::from(format!("{source}z")));
        }
    }

    #[test]
    fn text_remains_small_and_shareable_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Text>();
        assert!(std::mem::size_of::<Text>() <= 24);
        assert!(std::mem::size_of::<crate::value::Value>() <= 32);
    }

    proptest! {
        #[test]
        fn characters_are_found_as_if_counted_from_the_start(
            text in prop_oneof!["[a-z]{0,8}", "[a-zé日🎉]{0,256}", any::<String>()],
            start in prop_oneof![0..384usize, Just(usize::MAX)],
            len in prop_oneof![0..384usize, Just(usize::MAX)],
        ) {
            let shared = Text::from(text.as_str());
            let expected: String = text.chars().skip(start).take(len).collect();
            prop_assert_eq!(shared.slice_chars(start, len), expected);
            prop_assert_eq!(shared.char_count(), text.chars().count());
        }
    }
}
