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

use crate::error::{check_limit, BudgetError};

fn check_file_size(bytes: usize, max_bytes: Option<usize>) -> Result<(), BudgetError> {
    check_limit("file size", bytes, max_bytes)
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
