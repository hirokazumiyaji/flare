//! Text that the copies of a value own together.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// Immutable text with any number of owners.
///
/// Scripts count in characters. How many there are is counted once; text with
/// as many characters as bytes is ASCII, so each of its characters can be
/// found without walking over the ones before it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Text {
    text: Arc<str>,
    chars: usize,
}

impl Text {
    pub fn as_str(&self) -> &str {
        self
    }

    pub fn char_count(&self) -> usize {
        self.chars
    }

    /// At most `len` characters from the character at `start` on.
    pub fn slice_chars(&self, start: usize, len: usize) -> &str {
        let is_ascii = self.chars == self.text.len();
        let offset_of = |text: &str, index: usize| {
            if is_ascii {
                index.min(text.len())
            } else {
                let mut chars = text.char_indices();
                chars.nth(index).map_or(text.len(), |(offset, _)| offset)
            }
        };
        let rest = &self.text[offset_of(&self.text, start)..];
        &rest[..offset_of(rest, len)]
    }
}

impl<T: Into<Arc<str>>> From<T> for Text {
    fn from(text: T) -> Self {
        let text = text.into();
        let chars = text.chars().count();
        Self { text, chars }
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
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
    use super::Text;
    use proptest::prelude::*;

    #[test]
    fn a_host_can_use_it_like_a_string() {
        let text = Text::from("naïve");
        assert_eq!(text, "naïve");
        assert_eq!(text, *"naïve");
        assert_ne!(text, "naive");
        assert_ne!(text, *"naive");
        assert_eq!(format!("{text} {text:?}"), "naïve \"naïve\"");
    }

    proptest! {
        #[test]
        fn characters_are_found_as_if_counted_from_the_start(
            text in prop_oneof!["[a-z]{0,8}", "[a-zé日🎉]{0,8}", any::<String>()],
            start in 0..12usize,
            len in prop_oneof![0..12usize, Just(usize::MAX)],
        ) {
            let shared = Text::from(text.as_str());
            let expected: String = text.chars().skip(start).take(len).collect();
            prop_assert_eq!(shared.slice_chars(start, len), expected);
            prop_assert_eq!(shared.char_count(), text.chars().count());
        }
    }
}
