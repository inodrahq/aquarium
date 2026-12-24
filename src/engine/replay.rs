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

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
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
pub use sui_types::supported_protocol_versions::Chain;
use sui_types::supported_protocol_versions::{ProtocolConfig, ProtocolVersion};
use sui_types::transaction::{
    CallArg, CheckedInputObjects, Command, InputObjectKind, InputObjects, ObjectArg,
    ObjectReadResult, ObjectReadResultKind, TransactionData, TransactionDataAPI, TransactionKind,
};

use move_binary_format::file_format_common::Opcodes;
use move_trace_format::format::{Effect, MoveTraceBuilder, TraceEvent};
use move_trace_format::interface::{EventFilter, Tracer, Writer};

use crate::engine::runtime_store::RuntimeStore;

/// The digest is not known to the network.
#[derive(Debug)]
pub struct TransactionNotFound(pub String);

impl std::fmt::Display for TransactionNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Transaction not found: {}", self.0)
    }
}

impl std::error::Error for TransactionNotFound {}

/// The transaction ran at a protocol version newer than this build knows.
#[derive(Debug)]
pub struct UnsupportedProtocol {
    pub version: u64,
    pub max: u64,
}

impl std::fmt::Display for UnsupportedProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "protocol version {} is newer than this build supports ({}): bump the Sui dependencies",
            self.version, self.max
        )
    }
}

impl std::error::Error for UnsupportedProtocol {}

/// Execution versions below this ignore the tracer, so their traces are empty.
const FIRST_TRACED_EXECUTION_VERSION: u64 = 3;

/// The chain whose protocol configs apply to a chain identifier: the genesis
/// checkpoint digest (GraphQL `chainIdentifier`) or its 4-byte hex short form.
pub fn chain_from_identifier(chain_id: &str) -> Chain {
    use sui_types::digests::{ChainIdentifier, CheckpointDigest};
    match chain_id.parse::<CheckpointDigest>() {
        Ok(digest) => ChainIdentifier::from(digest).chain(),
        Err(_) => ChainIdentifier::from_chain_short_id(&chain_id.to_string())
            .map_or(Chain::Unknown, |id| id.chain()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceDetail {
    /// Every event, as `sui replay --trace` writes it.
    Full,
    /// Only frame open/close and PTB events. The same format, without
    /// instructions and their effects, which are most of the size and CPU.
    Calls,
}

/// Keeps the events `detail` asks for, and the VM tracer's own errors, after
/// which the trace may be wrong.
struct FilterTracer {
    detail: TraceDetail,
    errors: Rc<RefCell<Vec<String>>>,
}

const MAX_TRACE_ERRORS: usize = 10;

impl Tracer for FilterTracer {
    fn notify(&mut self, event: &TraceEvent, _writer: Writer<'_>) -> bool {
        if let TraceEvent::Effect(effect) = event
            && let Effect::ExecutionError(msg) = effect.as_ref()
            && (msg.contains("TRACING ERROR") || msg.contains("VM tracer failed"))
        {
            let mut errors = self.errors.borrow_mut();
            if errors.len() < MAX_TRACE_ERRORS {
                errors.push(msg.clone());
            }
        }
        match self.detail {
            TraceDetail::Full => true,
            TraceDetail::Calls => matches!(
                event,
                TraceEvent::OpenFrame { .. }
                    | TraceEvent::CloseFrame { .. }
                    | TraceEvent::External(_)
            ),
        }
    }

    fn instruction_filter(&self, _instruction: &Opcodes, _pc: u16) -> Option<EventFilter> {
        match self.detail {
            TraceDetail::Full => Some(|_| true),
            TraceDetail::Calls => None,
        }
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
    /// `None` when not asked for, when the transaction did not execute on
    /// chain, or when its execution version cannot trace (protocol below 38).
    pub trace_gz: Option<Vec<u8>>,
    /// Errors the VM tracer reported. With any, the trace may be incomplete.
    pub trace_errors: Vec<String>,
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

/// Replays past transactions of one chain. Holds what is reused across
/// replays; object reads go through the store passed to [`Replayer::replay`].
pub struct Replayer {
    /// Protocol configs differ per chain. The store cannot tell for a custom
    /// GraphQL URL, so the caller names the chain.
    chain: Chain,
    executors: Mutex<HashMap<u64, Arc<dyn Executor + Send + Sync>>>,
    metrics: Metrics,
    /// Packages by `(id, epoch)` for system packages and `(id, 0)` for user
    /// packages (immutable). The store caches packages per checkpoint, which
    /// never hits across transactions.
    packages: Mutex<HashMap<(ObjectID, u64), Object>>,
    /// Reads that found nothing. The store does not cache misses, and the VM
    /// probes absent dynamic fields on every run. Past state does not change,
    /// so a miss stays a miss.
    misses: Mutex<BTreeSet<ObjectKey>>,
    /// Asks the network again about each new miss, see [`Replayer::with_miss_check`].
    miss_check: Option<crate::gql::Gql>,
}

const MAX_MISSES: usize = 1_000_000;

impl Replayer {
    pub fn new(chain: Chain) -> Self {
        Self {
            chain,
            executors: Mutex::default(),
            metrics: Metrics::default(),
            packages: Mutex::default(),
            misses: Mutex::default(),
            miss_check: None,
        }
    }

    /// Confirm every new miss with a read of our own against `gql`. The data
    /// store turns an item that came back null with an `errors` entry into
    /// "no such object", which would give other effects or a wrong trace.
    /// A replay usually has a few misses, so this is one small extra request.
    pub fn with_miss_check(mut self, gql: crate::gql::Gql) -> Self {
        self.miss_check = Some(gql);
        self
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
            .ok_or_else(|| TransactionNotFound(digest.to_string()))?;
        let (txn_data, expected, checkpoint) = (info.data, info.effects, info.checkpoint);
        let epoch = expected.executed_epoch();
        let epoch_data = crate::store::with_retry(|| store.epoch_info(epoch))?
            .ok_or_else(|| anyhow!("epoch {epoch} not found"))?;
        let protocol_version = epoch_data.protocol_version;
        // get_for_version panics on a version newer than this build.
        if protocol_version > ProtocolVersion::MAX.as_u64() {
            return Err(UnsupportedProtocol {
                version: protocol_version,
                max: ProtocolVersion::MAX.as_u64(),
            }
            .into());
        }
        let protocol_config =
            ProtocolConfig::get_for_version(ProtocolVersion::new(protocol_version), self.chain);

        let mut outcome = ReplayOutcome {
            digest: tx_digest,
            checkpoint,
            epoch,
            protocol_version,
            expected_effects: expected.clone(),
            effects: None,
            status: None,
            trace_gz: None,
            trace_errors: Vec::new(),
            load_ms: 0,
            exec_ms: 0,
        };
        if is_early_execution_error(expected.status()) {
            outcome.load_ms = t0.elapsed().as_millis();
            return Ok(outcome);
        }

        let executor = self.executor(&protocol_config)?;
        let objects = PackageCachedStore {
            inner: store,
            packages: &self.packages,
            misses: &self.misses,
            miss_check: self.miss_check.as_ref(),
            new_misses: Mutex::default(),
            epoch,
        };
        let result = (|| -> Result<()> {
            let object_cache =
                load_transaction_objects(&txn_data, &expected, checkpoint, &objects)?;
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
            let traceable = protocol_config.execution_version_as_option().unwrap_or(0)
                >= FIRST_TRACED_EXECUTION_VERSION;
            let trace_errors = Rc::new(RefCell::new(Vec::new()));
            let mut trace_builder = trace.filter(|_| traceable).map(|detail| {
                MoveTraceBuilder::new_with_tracer(Box::new(FilterTracer {
                    detail,
                    errors: trace_errors.clone(),
                }))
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
            outcome.trace_errors = trace_errors.take();
            outcome.exec_ms = t1.elapsed().as_millis();
            // The VM saw a failed read as an absent object, so these effects
            // say nothing about the chain.
            if let Some(e) = runtime.read_error() {
                bail!("a read failed during execution: {e}");
            }
            outcome.effects = Some(effects);
            outcome.status = Some(status);
            Ok(())
        })();
        if result.is_err() || !outcome.effects_match() {
            // A miss can come from a GraphQL index that had not caught up yet.
            // Keep it out of the cache so a later replay asks again.
            let new = std::mem::take(&mut *lock(&objects.new_misses));
            let mut misses = lock(&self.misses);
            for key in new {
                misses.remove(&key);
            }
        }
        result.map(|()| outcome)
    }

    fn executor(
        &self,
        config: &sui_types::supported_protocol_versions::ProtocolConfig,
    ) -> Result<Arc<dyn Executor + Send + Sync>> {
        let version = config.version.as_u64();
        if let Some(e) = lock(&self.executors).get(&version) {
            return Ok(e.clone());
        }
        let executor = sui_execution::executor(config, true)
            .map_err(|e| anyhow!("no executor for protocol {version}: {e}"))?;
        lock(&self.executors).insert(version, executor.clone());
        Ok(executor)
    }
}

/// The guarded maps stay valid if a replay panicked while holding one.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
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
    miss_check: Option<&'a crate::gql::Gql>,
    /// Misses this replay added.
    new_misses: Mutex<Vec<ObjectKey>>,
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
            let packages = lock(self.packages);
            let misses = lock(self.misses);
            for key in keys {
                let key = system_package_key(key);
                if misses.contains(&key) {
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
                miss_keys.push(key);
                out.push(None);
            }
        }
        if miss_keys.is_empty() {
            return Ok(out);
        }
        let fetched = crate::store::with_retry(|| self.inner.get_objects(&miss_keys))?;
        if let Some(gql) = self.miss_check {
            let absent: Vec<ObjectKey> = miss_keys
                .iter()
                .zip(&fetched)
                .filter(|(_, v)| v.is_none())
                .map(|(k, _)| k.clone())
                .collect();
            if !absent.is_empty() {
                crate::store::with_retry(|| gql.confirm_absent(&absent))?;
            }
        }
        let mut packages = lock(self.packages);
        let mut misses = lock(self.misses);
        let mut new_misses = lock(&self.new_misses);
        for ((slot, key), value) in miss_slots.into_iter().zip(miss_keys).zip(fetched) {
            match &value {
                None => {
                    if misses.len() >= MAX_MISSES {
                        misses.clear();
                    }
                    misses.insert(key.clone());
                    new_misses.push(key);
                }
                Some((obj, _))
                    if obj.is_package()
                        && matches!(key.version_query, VersionQuery::AtCheckpoint(_)) =>
                {
                    packages.insert(self.package_key(obj.id()), obj.clone());
                }
                Some(_) => {}
            }
            out[slot] = value;
        }
        Ok(out)
    }
}

/// System packages change only in an epoch's last checkpoint, after its user
/// transactions ran, so a transaction in checkpoint `cp` of epoch E ran with
/// the packages as of `cp - 1`: those are epoch E's for every `cp` in E. As of
/// `cp` itself they would already be E + 1's when `cp` ends the epoch.
fn system_package_key(key: &ObjectKey) -> ObjectKey {
    match key.version_query {
        VersionQuery::AtCheckpoint(cp) if sui_types::is_system_package(key.object_id) => {
            ObjectKey {
                object_id: key.object_id,
                version_query: VersionQuery::AtCheckpoint(cp.saturating_sub(1)),
            }
        }
        _ => key.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_packages_are_read_one_checkpoint_back() {
        let at = |id: ObjectID, cp| ObjectKey {
            object_id: id,
            version_query: VersionQuery::AtCheckpoint(cp),
        };
        let framework = sui_types::SUI_FRAMEWORK_PACKAGE_ID;
        assert_eq!(system_package_key(&at(framework, 100)), at(framework, 99));
        let user = ObjectID::from_hex_literal("0x1234").unwrap();
        assert_eq!(system_package_key(&at(user, 100)), at(user, 100));
        let clock = sui_types::SUI_CLOCK_OBJECT_ID;
        assert_eq!(system_package_key(&at(clock, 100)), at(clock, 100));
    }

    #[test]
    fn chains_from_identifiers() {
        assert_eq!(
            chain_from_identifier("69WiPg3DAQiwdxfncX6wYQ2siKwAe6L9BZthQea3JNMD"),
            Chain::Testnet
        );
        assert_eq!(chain_from_identifier("35834a8a"), Chain::Mainnet);
        assert_eq!(chain_from_identifier("nope"), Chain::Unknown);
    }
}
