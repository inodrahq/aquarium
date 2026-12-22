// Portions Copyright (c) Mysten Labs, Inc.
// Copyright (c) Inodra (modifications)
// SPDX-License-Identifier: Apache-2.0
//
// Object loading and the executor call follow Mysten Labs' `sui-replay-2`
// crate (crates/sui-replay-2/src/{replay_txn,execution}.rs, Apache-2.0). See
// the NOTICE file for attribution.

//! Replay a past transaction: re-execute it at its own epoch and protocol
//! version against its inputs at their historical versions, and compare the
//! effects with the ones recorded on chain.
//!
//! A [`Replayer`] is long-lived: it keeps one executor per protocol version and
//! a package cache, and reads through the caller's (cached) network store, so
//! later replays skip most network reads.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use sui_data_store::{
    EpochStore, ObjectKey, ObjectStore as DataObjectStore, TransactionStore, VersionQuery,
};
use sui_execution::Executor;
use sui_types::SUI_ACCUMULATOR_ROOT_OBJECT_ID;
use sui_types::TypeTag;
use sui_types::base_types::{ObjectID, SequenceNumber, SuiAddress, SystemObjectVersions};
use sui_types::coin_reservation::{
    BorrowedCoinReservationResolver, CoinReservationResolverTrait, ParsedObjectRefWithdrawal,
};
use sui_types::digests::{
    TransactionDigest, get_mainnet_chain_identifier, get_testnet_chain_identifier,
};
use sui_types::effects::{
    InputConsensusObject, TransactionEffects, TransactionEffectsAPI, UnchangedConsensusKind,
};
use sui_types::error::ExecutionError;
use sui_types::execution_params::{
    ExecutionOrEarlyError, FundsWithdrawStatus, get_early_execution_error,
};
use sui_types::execution_status::{ExecutionErrorKind, ExecutionFailure, ExecutionStatus};
use sui_types::metrics::ExecutionMetrics;
use sui_types::object::Object;
use sui_types::supported_protocol_versions::Chain;
use sui_types::transaction::{
    CallArg, CheckedInputObjects, Command, InputObjectKind, InputObjects, ObjectArg,
    ObjectReadResult, ObjectReadResultKind, TransactionData, TransactionDataAPI, TransactionKind,
};

use move_binary_format::file_format_common::Opcodes;
use move_trace_format::format::{MoveTraceBuilder, TraceEvent};
use move_trace_format::interface::{EventFilter, Tracer, Writer};

use crate::engine::runtime_store::RuntimeStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceDetail {
    /// Every event, as `sui replay --trace` writes it.
    Full,
    /// Only frame open/close and PTB events. The same format, without
    /// instructions and their effects, which are most of the size and CPU.
    Calls,
}

struct CallsTracer;

impl Tracer for CallsTracer {
    fn notify(&mut self, event: &TraceEvent, _writer: Writer<'_>) -> bool {
        matches!(
            event,
            TraceEvent::OpenFrame { .. } | TraceEvent::CloseFrame { .. } | TraceEvent::External(_)
        )
    }

    fn instruction_filter(&self, _instruction: &Opcodes, _pc: u16) -> Option<EventFilter> {
        None
    }
}

type ObjectCache = BTreeMap<ObjectID, BTreeMap<u64, Object>>;

/// The result of replaying one transaction.
pub struct ReplayOutcome {
    pub digest: TransactionDigest,
    pub checkpoint: u64,
    pub epoch: u64,
    pub protocol_version: u64,
    /// Effects recorded on chain.
    pub expected_effects: TransactionEffects,
    /// Effects of the local re-execution. `None` when the transaction failed
    /// before execution on chain (nothing to re-run).
    pub effects: Option<TransactionEffects>,
    pub status: Option<Result<(), ExecutionError>>,
    /// Move trace as zstd-compressed JSON lines (same format as `sui replay --trace`).
    pub trace_gz: Option<Vec<u8>>,
    pub load_ms: u128,
    pub exec_ms: u128,
}

impl ReplayOutcome {
    pub fn effects_match(&self) -> bool {
        self.effects
            .as_ref()
            .is_none_or(|e| e == &self.expected_effects)
    }
}

/// Replays past transactions. Holds what is reused across replays; object
/// reads go through the store passed to [`Replayer::replay`].
#[derive(Default)]
pub struct Replayer {
    executors: Mutex<HashMap<u64, Arc<dyn Executor + Send + Sync>>>,
    metrics: Metrics,
    /// Packages by `(id, epoch)` for system packages (upgraded only at epoch
    /// change) and `(id, 0)` for user packages (immutable). The store caches
    /// packages per checkpoint, which never hits across transactions.
    packages: Mutex<HashMap<(ObjectID, u64), Object>>,
    /// Reads that found nothing. The store does not cache misses, and the VM
    /// probes absent dynamic fields on every run. Past state does not change,
    /// so a miss stays a miss.
    misses: Mutex<BTreeSet<ObjectKey>>,
}

const MAX_MISSES: usize = 1_000_000;

impl Replayer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn replay<S>(
        &self,
        store: &S,
        digest: &str,
        trace: Option<TraceDetail>,
    ) -> Result<ReplayOutcome>
    where
        S: DataObjectStore + TransactionStore + EpochStore,
    {
        let t0 = Instant::now();
        let tx_digest: TransactionDigest = digest
            .parse()
            .map_err(|e| anyhow!("bad digest {digest}: {e}"))?;
        let info = crate::store::with_retry(|| store.transaction_data_and_effects(digest))?
            .ok_or_else(|| anyhow!("Transaction not found: {digest}"))?;
        let (txn_data, expected, checkpoint) = (info.data, info.effects, info.checkpoint);
        let epoch = expected.executed_epoch();
        let protocol_config = crate::store::with_retry(|| store.protocol_config(epoch))?
            .ok_or_else(|| anyhow!("protocol config missing for epoch {epoch}"))?;
        let protocol_version = protocol_config.version.as_u64();

        let mut outcome = ReplayOutcome {
            digest: tx_digest,
            checkpoint,
            epoch,
            protocol_version,
            expected_effects: expected.clone(),
            effects: None,
            status: None,
            trace_gz: None,
            load_ms: 0,
            exec_ms: 0,
        };
        if is_early_execution_error(expected.status()) {
            outcome.load_ms = t0.elapsed().as_millis();
            return Ok(outcome);
        }

        let epoch_data = crate::store::with_retry(|| store.epoch_info(epoch))?
            .ok_or_else(|| anyhow!("epoch {epoch} not found"))?;
        let executor = self.executor(&protocol_config)?;
        let objects = PackageCachedStore {
            inner: store,
            packages: &self.packages,
            misses: &self.misses,
            epoch,
        };
        let object_cache = load_transaction_objects(&txn_data, &expected, checkpoint, &objects)?;
        let input_objects = input_objects_for_replay(&txn_data, &object_cache)?;
        outcome.load_ms = t0.elapsed().as_millis();

        let t1 = Instant::now();
        let runtime = RuntimeStore::with_objects(&objects, checkpoint, object_cache);
        let input_objects = CheckedInputObjects::new_for_replay(input_objects);
        let early_error = get_early_execution_error(
            &tx_digest,
            &input_objects,
            &HashSet::new(),
            &FundsWithdrawStatus::MaybeSufficient,
            txn_data.expiration(),
            None,
        );
        let system_object_versions = SystemObjectVersions::from_effects(&expected, &runtime);
        let mut kind = txn_data.kind().clone();
        let rewritten_inputs = if early_error.is_none() {
            rewrite_coin_reservation_inputs(
                protocol_config.chain(),
                &runtime,
                txn_data.sender(),
                &mut kind,
                system_object_versions
                    .get(&SUI_ACCUMULATOR_ROOT_OBJECT_ID)
                    .map(|v| v.version),
            )
            .with_context(|| format!("resolving coin reservation inputs of {digest}"))?
        } else {
            None
        };
        let execution_params = match early_error {
            None => ExecutionOrEarlyError::ok(None),
            Some(errors) => ExecutionOrEarlyError::failed(errors, None),
        };
        let mut trace_builder = trace.map(|detail| match detail {
            TraceDetail::Full => MoveTraceBuilder::new(),
            TraceDetail::Calls => MoveTraceBuilder::new_with_tracer(Box::new(CallsTracer)),
        });
        let (_inner, _gas, effects, _timing, status) = executor
            .execute_transaction_to_effects_and_execution_error(
                &runtime,
                &protocol_config,
                self.metrics.0.clone(),
                false,
                execution_params,
                &epoch,
                epoch_data.start_timestamp,
                input_objects,
                system_object_versions,
                // As upstream replay: unsettled object-fund withdrawals are not reconstructed.
                &sui_types::accumulator_root::EmptyUnsettledObjectFunds,
                txn_data.gas_data().clone(),
                epoch_data.rgp,
                kind,
                rewritten_inputs,
                txn_data.sender(),
                tx_digest,
                &mut trace_builder,
            );
        outcome.trace_gz = trace_builder.map(|b| b.into_trace().into_compressed_json_bytes());
        outcome.exec_ms = t1.elapsed().as_millis();
        outcome.effects = Some(effects);
        outcome.status = Some(status);
        Ok(outcome)
    }

    fn executor(
        &self,
        config: &sui_types::supported_protocol_versions::ProtocolConfig,
    ) -> Result<Arc<dyn Executor + Send + Sync>> {
        let version = config.version.as_u64();
        if let Some(e) = self.executors.lock().unwrap().get(&version) {
            return Ok(e.clone());
        }
        let executor = sui_execution::executor(config, true)
            .map_err(|e| anyhow!("no executor for protocol {version}: {e}"))?;
        self.executors
            .lock()
            .unwrap()
            .insert(version, executor.clone());
        Ok(executor)
    }
}

struct Metrics(Arc<ExecutionMetrics>);

impl Default for Metrics {
    fn default() -> Self {
        Self(Arc::new(
            ExecutionMetrics::new(&prometheus::Registry::new()),
        ))
    }
}

struct PackageCachedStore<'a, S> {
    inner: &'a S,
    packages: &'a Mutex<HashMap<(ObjectID, u64), Object>>,
    misses: &'a Mutex<BTreeSet<ObjectKey>>,
    epoch: u64,
}

impl<S> PackageCachedStore<'_, S> {
    fn package_key(&self, id: ObjectID) -> (ObjectID, u64) {
        if sui_types::is_system_package(id) {
            (id, self.epoch)
        } else {
            (id, 0)
        }
    }
}

impl<S: DataObjectStore> DataObjectStore for PackageCachedStore<'_, S> {
    fn get_objects(&self, keys: &[ObjectKey]) -> anyhow::Result<Vec<Option<(Object, u64)>>> {
        let mut out = Vec::with_capacity(keys.len());
        let mut miss_slots = Vec::new();
        let mut miss_keys = Vec::new();
        {
            let packages = self.packages.lock().unwrap();
            let misses = self.misses.lock().unwrap();
            for key in keys {
                if misses.contains(key) {
                    out.push(None);
                    continue;
                }
                if matches!(key.version_query, VersionQuery::AtCheckpoint(_))
                    && let Some(p) = packages.get(&self.package_key(key.object_id))
                {
                    out.push(Some((p.clone(), p.version().value())));
                    continue;
                }
                miss_slots.push(out.len());
                miss_keys.push(key.clone());
                out.push(None);
            }
        }
        if miss_keys.is_empty() {
            return Ok(out);
        }
        let fetched = crate::store::with_retry(|| self.inner.get_objects(&miss_keys))?;
        let mut packages = self.packages.lock().unwrap();
        let mut misses = self.misses.lock().unwrap();
        for ((slot, key), value) in miss_slots.into_iter().zip(&miss_keys).zip(fetched) {
            if value.is_none() {
                if misses.len() >= MAX_MISSES {
                    misses.clear();
                }
                misses.insert(key.clone());
            }
            if let Some((obj, _)) = &value
                && obj.is_package()
                && matches!(key.version_query, VersionQuery::AtCheckpoint(_))
            {
                packages.insert(self.package_key(obj.id()), obj.clone());
            }
            out[slot] = value;
        }
        Ok(out)
    }
}

fn load_transaction_objects(
    txn_data: &TransactionData,
    effects: &TransactionEffects,
    checkpoint: u64,
    store: &dyn DataObjectStore,
) -> Result<ObjectCache> {
    let mut packages = get_packages(txn_data)?;
    let keys = get_txn_object_keys(txn_data, effects);
    let (mut cache, type_packages) = load_objects(&keys, store)?;
    packages.extend(type_packages);
    let pkg_keys: Vec<ObjectKey> = packages
        .into_iter()
        .map(|object_id| ObjectKey {
            object_id,
            version_query: VersionQuery::AtCheckpoint(checkpoint),
        })
        .collect();
    let (pkgs, _) = load_objects(&pkg_keys, store)?;
    for (id, versions) in pkgs {
        cache.entry(id).or_default().extend(versions);
    }
    Ok(cache)
}

fn get_packages(txn_data: &TransactionData) -> Result<BTreeSet<ObjectID>> {
    let mut packages = BTreeSet::new();
    if let TransactionKind::ProgrammableTransaction(ptb) = txn_data.kind() {
        for cmd in &ptb.commands {
            match cmd {
                Command::MoveCall(call) => {
                    packages.insert(call.package);
                    for t in &call.type_arguments {
                        packages_from_type_tag(&t.to_type_tag()?, &mut packages);
                    }
                }
                Command::MakeMoveVec(Some(t), _) => {
                    packages_from_type_tag(&t.to_type_tag()?, &mut packages);
                }
                Command::Publish(_, deps) => packages.extend(deps),
                Command::Upgrade(_, deps, pkg, _) => {
                    packages.extend(deps);
                    packages.insert(*pkg);
                }
                _ => {}
            }
        }
    }
    Ok(packages)
}

fn load_objects(
    keys: &[ObjectKey],
    store: &dyn DataObjectStore,
) -> Result<(ObjectCache, BTreeSet<ObjectID>)> {
    let mut packages = BTreeSet::new();
    let mut cache = ObjectCache::new();
    for (object, _) in store.get_objects(keys)?.into_iter().flatten() {
        if let Some(tag) = object.as_inner().struct_tag() {
            packages_from_type_tag(&tag.into(), &mut packages);
        }
        cache
            .entry(object.id())
            .or_default()
            .insert(object.version().value(), object);
    }
    Ok((cache, packages))
}

/// Owned/receiving inputs and gas at the versions the transaction names,
/// consensus inputs at the versions its effects record.
fn get_txn_object_keys(txn_data: &TransactionData, effects: &TransactionEffects) -> Vec<ObjectKey> {
    let mut versions: BTreeMap<ObjectID, u64> = BTreeMap::new();
    for obj in effects.accessed_consensus_objects() {
        if let InputConsensusObject::Mutate((id, v, _))
        | InputConsensusObject::ReadOnly((id, v, _)) = obj
        {
            versions.insert(id, v.value());
        }
    }
    for (id, kind) in effects.unchanged_consensus_objects() {
        if let UnchangedConsensusKind::ReadOnlyRoot((v, _)) = kind {
            versions.insert(id, v.value());
        }
    }
    let mut inputs: Vec<(ObjectID, u64)> = txn_data
        .gas_data()
        .payment
        .iter()
        .map(|(id, v, _)| (*id, v.value()))
        .collect();
    if let TransactionKind::ProgrammableTransaction(ptb) = txn_data.kind() {
        for input in &ptb.inputs {
            if let CallArg::Object(
                ObjectArg::ImmOrOwnedObject((id, v, _)) | ObjectArg::Receiving((id, v, _)),
            ) = input
            {
                inputs.push((*id, v.value()));
            }
        }
    }
    for (id, v) in inputs {
        versions.entry(id).or_insert(v);
    }
    versions
        .into_iter()
        .map(|(object_id, v)| ObjectKey {
            object_id,
            version_query: VersionQuery::Version(v),
        })
        .collect()
}

fn input_objects_for_replay(
    txn_data: &TransactionData,
    cache: &ObjectCache,
) -> Result<InputObjects> {
    let mut resolved = Vec::new();
    for kind in txn_data.input_objects()? {
        let object = match &kind {
            InputObjectKind::MovePackage(id) | InputObjectKind::SharedMoveObject { id, .. } => {
                cache
                    .get(id)
                    .and_then(|v| v.values().next())
                    .ok_or_else(|| anyhow!("input {id} was not loaded"))?
            }
            InputObjectKind::ImmOrOwnedMoveObject((id, version, _)) => cache
                .get(id)
                .and_then(|v| v.get(&version.value()))
                .ok_or_else(|| anyhow!("input {id} v{} was not loaded", version.value()))?,
        };
        let input_object_kind = match kind {
            InputObjectKind::ImmOrOwnedMoveObject(_) => {
                InputObjectKind::ImmOrOwnedMoveObject(object.compute_object_reference())
            }
            k => k,
        };
        resolved.push(ObjectReadResult {
            input_object_kind,
            object: ObjectReadResultKind::Object(object.clone()),
        });
    }
    Ok(InputObjects::new(resolved))
}

// Mirrors sui-core's `rewrite_transaction_for_coin_reservations`.
fn rewrite_coin_reservation_inputs(
    chain: Chain,
    store: &RuntimeStore<'_>,
    sender: SuiAddress,
    kind: &mut TransactionKind,
    accumulator_version: Option<SequenceNumber>,
) -> Result<Option<Vec<bool>>> {
    let TransactionKind::ProgrammableTransaction(pt) = kind else {
        return Ok(None);
    };
    if pt.coin_reservation_obj_refs().next().is_none() {
        return Ok(None);
    }
    let chain_identifier = match chain {
        Chain::Mainnet => get_mainnet_chain_identifier(),
        Chain::Testnet => get_testnet_chain_identifier(),
        Chain::Unknown => bail!("coin reservation inputs need a mainnet or testnet chain id"),
    };
    let resolver = BorrowedCoinReservationResolver::new(store);
    let mut rewritten = Vec::with_capacity(pt.inputs.len());
    for input in pt.inputs.iter_mut() {
        if let CallArg::Object(ObjectArg::ImmOrOwnedObject(object_ref)) = input
            && let Some(parsed) = ParsedObjectRefWithdrawal::parse(object_ref, chain_identifier)
        {
            *input = CallArg::FundsWithdrawal(resolver.resolve_funds_withdrawal(
                sender,
                parsed,
                accumulator_version,
            )?);
            rewritten.push(true);
        } else {
            rewritten.push(false);
        }
    }
    Ok(Some(rewritten))
}

fn packages_from_type_tag(typ: &TypeTag, packages: &mut BTreeSet<ObjectID>) {
    match typ {
        TypeTag::Struct(s) => {
            packages.insert(s.address.into());
            for t in &s.type_params {
                packages_from_type_tag(t, packages);
            }
        }
        TypeTag::Vector(t) => packages_from_type_tag(t, packages),
        _ => {}
    }
}

/// The transaction failed before entering the VM on chain.
fn is_early_execution_error(status: &ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Failure(ExecutionFailure {
            error: ExecutionErrorKind::CertificateDenied
                | ExecutionErrorKind::InputObjectDeleted
                | ExecutionErrorKind::ExecutionCancelledDueToSharedObjectCongestion { .. }
                | ExecutionErrorKind::ExecutionCancelledDueToRandomnessUnavailable
                | ExecutionErrorKind::InsufficientFundsForWithdraw
                | ExecutionErrorKind::TransactionExpired,
            ..
        })
    )
}
