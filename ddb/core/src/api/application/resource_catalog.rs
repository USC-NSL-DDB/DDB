use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};

use ddb_api_types::wkt::Timestamp;
use sha2::{Digest, Sha256};

use super::{timestamp_now, ApplicationError, ResourceIdKind};

#[derive(Clone)]
pub(crate) struct ResourceMetadata {
    pub(crate) created_at: Timestamp,
    pub(crate) revision: u64,
}

struct CatalogEntry {
    metadata: ResourceMetadata,
    fingerprint: Option<[u8; 32]>,
}

impl CatalogEntry {
    fn advance(&mut self) -> Result<(), ApplicationError> {
        self.metadata.revision = self.metadata.revision.checked_add(1).ok_or_else(|| {
            ApplicationError::new(
                ddb_api_types::v2::DdbErrorCode::Internal,
                "resource revision is exhausted",
            )
        })?;
        Ok(())
    }
}

struct CatalogState {
    entries: HashMap<(ResourceIdKind, String), CatalogEntry>,
    key_bytes: usize,
}

/// Bounded metadata that belongs to the public projection rather than the
/// debugger domain model.
pub(crate) struct ResourceCatalog {
    max_entries: usize,
    max_key_bytes: usize,
    max_total_key_bytes: usize,
    state: Mutex<CatalogState>,
}

impl ResourceCatalog {
    pub(crate) fn new(
        max_entries: usize,
        max_key_bytes: usize,
        max_total_key_bytes: usize,
    ) -> Self {
        assert!(max_entries > 0);
        assert!(max_key_bytes > 0);
        assert!(max_total_key_bytes >= max_key_bytes);
        Self {
            max_entries,
            max_key_bytes,
            max_total_key_bytes,
            state: Mutex::new(CatalogState {
                entries: HashMap::new(),
                key_bytes: 0,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, CatalogState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn entry<'a>(
        &self,
        state: &'a mut CatalogState,
        kind: ResourceIdKind,
        internal_id: String,
    ) -> Result<&'a mut CatalogEntry, ApplicationError> {
        use std::collections::hash_map::Entry;

        self.validate_key(&internal_id)?;
        let count = state.entries.len();
        match state.entries.entry((kind, internal_id)) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let bytes = state.key_bytes.saturating_add(entry.key().1.len());
                if count >= self.max_entries || bytes > self.max_total_key_bytes {
                    return Err(ApplicationError::resource_exhausted(
                        "public resource metadata capacity is exhausted",
                    ));
                }
                state.key_bytes = bytes;
                Ok(entry.insert(CatalogEntry {
                    metadata: ResourceMetadata {
                        created_at: timestamp_now(),
                        revision: 1,
                    },
                    fingerprint: None,
                }))
            }
        }
    }

    pub(crate) fn observe(
        &self,
        kind: ResourceIdKind,
        internal_id: impl ToString,
    ) -> Result<ResourceMetadata, ApplicationError> {
        let id = internal_id.to_string();
        Ok(self.entry(&mut self.state(), kind, id)?.metadata.clone())
    }

    pub(crate) fn bump(
        &self,
        kind: ResourceIdKind,
        internal_id: impl ToString,
    ) -> Result<ResourceMetadata, ApplicationError> {
        let id = internal_id.to_string();
        let mut state = self.state();
        let entry = self.entry(&mut state, kind, id)?;
        entry.advance()?;
        Ok(entry.metadata.clone())
    }

    /// Fingerprint outside the lock. Concurrent observations of the same
    /// transition must return the same revision, including the observer
    /// that publishes it to clients already holding the old revision.
    pub(crate) fn observe_versioned(
        &self,
        kind: ResourceIdKind,
        internal_id: impl ToString,
        version: &[u8],
    ) -> Result<ResourceMetadata, ApplicationError> {
        let id = internal_id.to_string();
        let fingerprint: [u8; 32] = Sha256::digest(version).into();
        let mut state = self.state();
        let entry = self.entry(&mut state, kind, id)?;
        if entry.fingerprint.is_some_and(|prior| prior != fingerprint) {
            entry.advance()?;
        }
        entry.fingerprint = Some(fingerprint);
        Ok(entry.metadata.clone())
    }

    #[cfg(test)]
    fn remove(&self, kind: ResourceIdKind, internal_id: impl ToString) {
        let internal_id = internal_id.to_string();
        let mut state = self.state();
        if state.entries.remove(&(kind, internal_id.clone())).is_some() {
            state.key_bytes = state.key_bytes.saturating_sub(internal_id.len());
        }
    }

    fn validate_key(&self, key: &str) -> Result<(), ApplicationError> {
        if key.is_empty() || key.len() > self.max_key_bytes {
            return Err(ApplicationError::resource_exhausted(
                "internal resource identity exceeds the public projection bound",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_is_stable_revisioned_and_bounded() {
        let catalog = ResourceCatalog::new(2, 8, 8);
        let first = catalog.observe(ResourceIdKind::Session, "1").unwrap();
        assert_eq!(
            catalog
                .observe(ResourceIdKind::Session, "1")
                .unwrap()
                .revision,
            first.revision
        );
        assert_eq!(
            catalog.bump(ResourceIdKind::Session, "1").unwrap().revision,
            2
        );
        catalog.observe(ResourceIdKind::Group, "22").unwrap();
        assert!(catalog.observe(ResourceIdKind::Thread, "333").is_err());
        catalog.remove(ResourceIdKind::Group, "22");
        assert!(catalog.observe(ResourceIdKind::Thread, "333").is_ok());
    }

    #[test]
    fn concurrent_projections_of_one_stop_share_the_new_revision() {
        let catalog = ResourceCatalog::new(1, 16, 16);
        let kind = ResourceIdKind::ExecutionState;
        let initial = catalog
            .observe_versioned(kind, "thread", b"running")
            .unwrap();
        // Publication, a snapshot and stop policies can all project the
        // same stop concurrently. A client discards events at the previous
        // revision. Use a large value to exercise overlapping fingerprints.
        let stop = vec![42; 1024 * 1024];
        let start = std::sync::Barrier::new(4);
        let revisions = std::thread::scope(|scope| {
            let observers = std::array::from_fn::<_, 4, _>(|_| {
                scope.spawn(|| {
                    start.wait();
                    catalog
                        .observe_versioned(kind, "thread", &stop)
                        .unwrap()
                        .revision
                })
            });
            observers.map(|observer| observer.join().unwrap())
        });
        assert_eq!(revisions, [initial.revision + 1; 4]);
        assert_eq!(
            catalog
                .observe_versioned(kind, "thread", b"running")
                .unwrap()
                .revision,
            initial.revision + 2
        );
    }

    #[test]
    fn versioned_observation_bumps_only_when_content_changes() {
        let catalog = ResourceCatalog::new(2, 16, 32);
        assert_eq!(
            catalog
                .observe_versioned(ResourceIdKind::Selection, "current", b"a")
                .unwrap()
                .revision,
            1
        );
        assert_eq!(
            catalog
                .observe_versioned(ResourceIdKind::Selection, "current", b"a")
                .unwrap()
                .revision,
            1
        );
        assert_eq!(
            catalog
                .observe_versioned(ResourceIdKind::Selection, "current", b"b")
                .unwrap()
                .revision,
            2
        );
    }
}
