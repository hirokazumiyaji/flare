//! Values as text: what `to_s`, `inspect`, `puts`, and interpolation show.

use super::Value;
use crate::error::BudgetError;

impl Value {
    /// `inspect`, or an error as soon as the text exceeds `max_bytes`.
    pub fn inspect_within(&self, max_bytes: Option<usize>) -> Result<String, BudgetError> {
        self.inspect_bounded(max_bytes.unwrap_or(usize::MAX))
            .map_err(|max| BudgetError::exceeded("string size", max))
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
        if text.len() > self.max_bytes - self.text.len() {
            return Err(self.exceeded());
        }
        self.text.push_str(text);
        Ok(())
    }

    /// Add what `to_s` returns for `value`.
    pub(crate) fn push(&mut self, value: &Value) -> Result<(), BudgetError> {
        if let Value::Str(text) = value {
            return self.push_str(text);
        }
        match value.inspect_bounded(self.max_bytes - self.text.len()) {
            Ok(text) => self.push_str(&text),
            Err(_) => Err(self.exceeded()),
        }
    }

    pub(crate) fn into_string(self) -> String {
        self.text
    }

    fn exceeded(&self) -> BudgetError {
        BudgetError::exceeded("string size", self.max_bytes)
    }
}
