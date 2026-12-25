use std::collections::BTreeMap;
use std::error::Error;

use super::{validate_content_type, Storage, StorageError, StorageMetadata};
use crate::domain::memory::{record_bytes, MemoryShare, SharedByteBudget};
use crate::domain::paths::StorageObjectPath;

/// Deterministic in-memory Storage backend used by the default runtime and
/// by unit tests. It stores bytes as `Vec<u8>`; no UTF-8 conversion occurs.
#[derive(Debug, Clone, Default)]
pub struct InMemoryStorage {
    objects: BTreeMap<StorageObjectPath, StoredObject>,
    next_generation: u64,
    /// The aggregate `object_bytes` of `objects`.
    memory: MemoryShare,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredObject {
    data: Vec<u8>,
    metadata: StorageMetadata,
}

/// Estimated heap bytes of an object with `size` bytes of data. Its path is
/// held twice, as the key and as the name in `metadata`.
fn object_bytes(path: &str, metadata: &StorageMetadata, size: usize) -> usize {
    record_bytes(metadata.strings().map(str::len).chain([path.len(), size]))
}

impl Storage for InMemoryStorage {
    fn set_shared_memory_budget(&mut self, budget: SharedByteBudget) {
        self.memory.move_to(budget);
    }

    fn upload(
        &mut self,
        path: &StorageObjectPath,
        data: &[u8],
        content_type: &str,
    ) -> Result<StorageMetadata, Box<dyn Error>> {
        validate_content_type(content_type)?;
        let size = u64::try_from(data.len())
            .map_err(|_| StorageError::invalid_data("storage object is too large"))?;
        let generation = self.next_generation.saturating_add(1);
        let metadata = StorageMetadata {
            name: path.to_string(),
            bucket: "flare-memory".to_string(),
            content_type: content_type.to_string(),
            size,
            generation: generation.to_string(),
            metageneration: "1".to_string(),
            ..StorageMetadata::default()
        };
        let previous = self.objects.get(path).map_or(0, |object| {
            object_bytes(path, &object.metadata, object.data.len())
        });
        // Refuse before the data is copied in, so the store never holds a
        // rejected object (#416).
        self.memory
            .resize(previous, object_bytes(path, &metadata, data.len()))?;
        self.next_generation = generation;
        self.objects.insert(
            path.clone(),
            StoredObject {
                data: data.to_vec(),
                metadata: metadata.clone(),
            },
        );
        Ok(metadata)
    }

    fn download(&self, path: &StorageObjectPath) -> Result<Vec<u8>, Box<dyn Error>> {
        self.objects
            .get(path)
            .map(|object| object.data.clone())
            .ok_or_else(|| StorageError::not_found(path).into())
    }

    fn metadata(&self, path: &StorageObjectPath) -> Result<StorageMetadata, Box<dyn Error>> {
        self.objects
            .get(path)
            .map(|object| object.metadata.clone())
            .ok_or_else(|| StorageError::not_found(path).into())
    }

    fn delete(&mut self, path: &StorageObjectPath) -> Result<(), Box<dyn Error>> {
        let Some(removed) = self.objects.remove(path) else {
            return Err(StorageError::not_found(path).into());
        };
        let released = object_bytes(path, &removed.metadata, removed.data.len());
        self.memory.resize(released, 0)?;
        Ok(())
    }
}

impl InMemoryStorage {
    /// Number of stored objects. This is useful for tests but is not exposed
    /// as a script API (listing is outside the MVP).
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str) -> StorageObjectPath {
        path.parse().unwrap()
    }

    #[test]
    fn crud_round_trips_arbitrary_bytes_and_metadata() {
        let mut storage = InMemoryStorage::default();
        let bytes = vec![0x00, 0xff, 0x80, b'a', 0x00];
        let metadata = storage
            .upload(&at("avatars/alice.bin"), &bytes, "application/octet-stream")
            .unwrap();
        assert_eq!(metadata.name, "avatars/alice.bin");
        assert_eq!(metadata.content_type, "application/octet-stream");
        assert_eq!(metadata.size, bytes.len() as u64);
        assert_eq!(storage.download(&at("avatars/alice.bin")).unwrap(), bytes);
        assert_eq!(
            storage.metadata(&at("avatars/alice.bin")).unwrap(),
            metadata
        );
        storage.delete(&at("avatars/alice.bin")).unwrap();
        assert!(storage.is_empty());
    }

    #[test]
    fn missing_objects_have_a_specific_error() {
        let mut storage = InMemoryStorage::default();
        let err = storage.download(&at("missing")).unwrap_err();
        assert!(
            format!("{err}").contains("storage object not found"),
            "{err}"
        );
        let err = storage.metadata(&at("missing")).unwrap_err();
        assert!(
            format!("{err}").contains("storage object not found"),
            "{err}"
        );
        let err = storage.delete(&at("missing")).unwrap_err();
        assert!(
            format!("{err}").contains("storage object not found"),
            "{err}"
        );
    }

    #[test]
    fn replacement_keeps_metadata_consistent() {
        let mut storage = InMemoryStorage::default();
        let first = storage
            .upload(&at("objects/a"), b"old", "text/plain")
            .unwrap();
        let second = storage
            .upload(&at("objects/a"), &[0, 1, 2], "image/png")
            .unwrap();
        assert_ne!(first.generation, second.generation);
        assert_eq!(second.size, 3);
        assert_eq!(storage.download(&at("objects/a")).unwrap(), vec![0, 1, 2]);
        assert_eq!(storage.metadata(&at("objects/a")).unwrap(), second);
    }

    #[test]
    fn invalid_content_type_is_rejected_before_storing() {
        let mut storage = InMemoryStorage::default();
        let err = storage
            .upload(&at("objects/a"), b"x", "not a type")
            .unwrap_err();
        assert!(
            format!("{err}").contains("invalid storage content type"),
            "{err}"
        );
        assert!(storage.is_empty());
    }
}
