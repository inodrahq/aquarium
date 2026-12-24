// Portions Copyright (c) Mysten Labs, Inc.
// Copyright (c) Inodra (modifications)
// SPDX-License-Identifier: Apache-2.0
//
// This file is ADAPTED FROM Mysten Labs' `sui-replay-2` crate
// (crates/sui-replay-2/src/execution.rs, the private `ReplayStore`), which is
// licensed under the Apache License, Version 2.0. It exposes a
// `sui_data_store::ObjectStore` to the Sui `Executor` through the runtime
// storage traits the VM requires. See the NOTICE file for attribution.

//! Adapter from a `sui_data_store::ObjectStore` to the Sui runtime storage
//! traits (`BackingStore`).
//!
//! During execution the Move VM resolves objects, packages and dynamic-field
//! children through these traits. [`RuntimeStore`] services each request by
//! reading through to the underlying data store (the fork overlay), pinning
//! "current" reads to the fork checkpoint, and caching by `(id, version)`.

use std::cell::RefCell;
use std::collections::BTreeMap;

use sui_data_store::{ObjectKey, ObjectStore as DataObjectStore, VersionQuery};
use sui_types::base_types::{ObjectID, ObjectRef, SequenceNumber, VersionNumber};
use sui_types::committee::EpochId;
use sui_types::error::{SuiErrorKind, SuiResult};
use sui_types::object::Object;
use sui_types::storage::{
    BackingPackageStore, ObjectStore, PackageObject, ParentSync, RuntimeObjectResolver,
};

/// Runtime-store adapter over a fork's data store, pinned at a checkpoint.
pub struct RuntimeStore<'a> {
    store: &'a dyn DataObjectStore,
    object_cache: RefCell<BTreeMap<ObjectID, BTreeMap<u64, Object>>>,
    checkpoint: u64,
    /// The first store read that failed. Some of the runtime traits cannot
    /// return an error, so the VM sees a failed read as an absent object.
    read_error: RefCell<Option<String>>,
}

impl<'a> RuntimeStore<'a> {
    /// Wrap a data store, anchoring "current" reads at `checkpoint`.
    pub fn new(store: &'a dyn DataObjectStore, checkpoint: u64) -> Self {
        Self {
            store,
            object_cache: RefCell::new(BTreeMap::new()),
            checkpoint,
            read_error: RefCell::new(None),
        }
    }

    /// Like [`new`](Self::new), seeded with objects already loaded by the caller.
    pub fn with_objects(
        store: &'a dyn DataObjectStore,
        checkpoint: u64,
        objects: BTreeMap<ObjectID, BTreeMap<u64, Object>>,
    ) -> Self {
        Self {
            store,
            object_cache: RefCell::new(objects),
            checkpoint,
            read_error: RefCell::new(None),
        }
    }

    /// The first read that failed, if any: then the execution is not valid.
    pub fn read_error(&self) -> Option<String> {
        self.read_error.borrow().clone()
    }

    /// One object, or `None` when the store has none. A failed read is recorded.
    fn fetch(
        &self,
        object_id: ObjectID,
        version_query: VersionQuery,
    ) -> anyhow::Result<Option<Object>> {
        match self.store.get_objects(&[ObjectKey {
            object_id,
            version_query,
        }]) {
            Ok(found) => Ok(found.into_iter().next().flatten().map(|(obj, _v)| obj)),
            Err(e) => {
                self.read_error
                    .borrow_mut()
                    .get_or_insert_with(|| format!("reading {object_id}: {e:#}"));
                Err(e)
            }
        }
    }

    fn cache_insert(&self, obj: &Object) {
        self.object_cache
            .borrow_mut()
            .entry(obj.id())
            .or_default()
            .insert(obj.version().value(), obj.clone());
    }

    fn get_object_at_version(
        &self,
        object_id: &ObjectID,
        version: VersionNumber,
    ) -> Option<Object> {
        if let Some(obj) = self
            .object_cache
            .borrow()
            .get(object_id)
            .and_then(|versions| versions.get(&version.value()).cloned())
        {
            return Some(obj);
        }
        let object = self
            .fetch(*object_id, VersionQuery::Version(version.value()))
            .ok()?;
        if let Some(obj) = &object {
            self.cache_insert(obj);
        }
        object
    }
}

impl BackingPackageStore for RuntimeStore<'_> {
    fn get_package_object(&self, package_id: &ObjectID) -> SuiResult<Option<PackageObject>> {
        if let Some(versions) = self.object_cache.borrow().get(package_id) {
            // Packages are immutable: at most one version is ever cached.
            if let Some(obj) = versions.values().next() {
                return Ok(Some(PackageObject::new(obj.clone())));
            }
        }
        let fetched = self
            .fetch(*package_id, VersionQuery::AtCheckpoint(self.checkpoint))
            .map_err(|e| SuiErrorKind::Storage(e.to_string()))?;
        match fetched {
            Some(package) => {
                self.cache_insert(&package);
                Ok(Some(PackageObject::new(package)))
            }
            None => Ok(None),
        }
    }
}

impl ObjectStore for RuntimeStore<'_> {
    fn get_object(&self, object_id: &ObjectID) -> Option<Object> {
        if let Some(versions) = self.object_cache.borrow().get(object_id) {
            return versions.last_key_value().map(|(_v, obj)| obj.clone());
        }
        let fetched = self
            .fetch(*object_id, VersionQuery::AtCheckpoint(self.checkpoint))
            .ok()??;
        self.cache_insert(&fetched);
        Some(fetched)
    }

    fn get_object_by_key(&self, object_id: &ObjectID, version: VersionNumber) -> Option<Object> {
        self.get_object_at_version(object_id, version)
    }
}

impl RuntimeObjectResolver for RuntimeStore<'_> {
    fn read_child_object(
        &self,
        _parent: &ObjectID,
        child: &ObjectID,
        child_version_upper_bound: SequenceNumber,
    ) -> SuiResult<Option<Object>> {
        let object = self
            .fetch(
                *child,
                VersionQuery::RootVersion(child_version_upper_bound.value()),
            )
            .map_err(|e| SuiErrorKind::Storage(e.to_string()))?;
        if let Some(obj) = &object {
            self.cache_insert(obj);
        }
        Ok(object)
    }

    fn get_object_received_at_version(
        &self,
        _owner: &ObjectID,
        receiving_object_id: &ObjectID,
        receive_object_at_version: SequenceNumber,
        _epoch_id: EpochId,
    ) -> SuiResult<Option<Object>> {
        Ok(self.get_object_at_version(receiving_object_id, receive_object_at_version))
    }
}

// The VM never drives these in the execution paths Aquarium uses; match the
// upstream replay behaviour of failing loudly rather than guessing.

impl ParentSync for RuntimeStore<'_> {
    fn get_latest_parent_entry_ref_deprecated(&self, object_id: ObjectID) -> Option<ObjectRef> {
        unreachable!("unexpected ParentSync::get_latest_parent_entry_ref_deprecated({object_id})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails every read of `broken`, finds nothing else.
    struct Flaky {
        broken: ObjectID,
    }

    impl DataObjectStore for Flaky {
        fn get_objects(&self, keys: &[ObjectKey]) -> anyhow::Result<Vec<Option<(Object, u64)>>> {
            if keys.iter().any(|k| k.object_id == self.broken) {
                anyhow::bail!("connection reset");
            }
            Ok(keys.iter().map(|_| None).collect())
        }
    }

    #[test]
    fn a_failed_read_is_recorded_and_a_miss_is_not() {
        let broken = ObjectID::from_hex_literal("0xbad").unwrap();
        let store = Flaky { broken };
        let runtime = RuntimeStore::new(&store, 10);
        let absent = ObjectID::from_hex_literal("0x1234").unwrap();
        assert!(runtime.get_object(&absent).is_none());
        assert!(runtime.read_error().is_none());
        assert!(runtime.get_object(&broken).is_none());
        assert!(runtime.read_error().unwrap().contains("connection reset"));
    }
}
