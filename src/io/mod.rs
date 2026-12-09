use std::error::Error;
use std::path::Path;

mod fs;
mod memory;
mod unavailable;

pub use fs::StdIo;
pub use memory::InMemoryIo;
pub use unavailable::UnavailableIO;
#[allow(deprecated)]
pub use unavailable::UnavailableIo;

use crate::error::BudgetError;

/// Build the shared `BudgetError` returned when an IO call would exceed
/// `max_file_io_bytes`. Centralising it keeps the diagnostic text (and the
/// typed error) identical across every backend.
pub(crate) fn file_io_budget_error(limit: usize) -> BudgetError {
    BudgetError::new(format!(
        "resource limit exceeded: max file io bytes ({limit})"
    ))
}

pub trait Io {
    fn is_available(&self) -> bool {
        true
    }

    fn read(&self, path: &Path, max_bytes: Option<usize>) -> Result<Vec<u8>, Box<dyn Error>>;

    fn write(
        &mut self,
        path: &Path,
        content: &[u8],
        max_bytes: Option<usize>,
    ) -> Result<(), Box<dyn Error>>;
}
