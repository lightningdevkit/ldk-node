// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use bdk_chain::spk_client::{FullScanRequest, SyncRequest};
use bdk_chain::ChainPosition;
use bdk_wallet::descriptor::ExtendedDescriptor;
use bdk_wallet::error::{BuildFeeBumpError, CreateTxError};
use bdk_wallet::signer::SignersContainer;
use bdk_wallet::{
	FinalizeInputOutcome, KeychainKind, LocalOutput, PersistedWallet, SignOptions, Update,
	WalletEvent,
};
use bitcoin::address::NetworkUnchecked;
use bitcoin::blockdata::constants::{COINBASE_MATURITY, WITNESS_SCALE_FACTOR};
use bitcoin::blockdata::locktime::absolute::LockTime;
use bitcoin::hashes::Hash;
use bitcoin::key::XOnlyPublicKey;
use bitcoin::psbt::{self, Psbt};
use bitcoin::secp256k1::ecdh::SharedSecret;
use bitcoin::secp256k1::ecdsa::{RecoverableSignature, Signature};
use bitcoin::secp256k1::{All, PublicKey, Scalar, Secp256k1, SecretKey};
use bitcoin::transaction::Sequence;
use bitcoin::{
	Address, Amount, FeeRate, OutPoint, ScriptBuf, SignedAmount, Transaction, TxOut, Txid,
	WPubkeyHash, Weight, WitnessProgram, WitnessVersion,
};
use lightning::chain::chaininterface::{
	ChannelFunding, FundingCandidate, FundingPurpose, INCREMENTAL_RELAY_FEE_SAT_PER_1000_WEIGHT,
};
use lightning::chain::channelmonitor::ANTI_REORG_DELAY;
use lightning::chain::transaction::OutPoint as LdkOutPoint;
use lightning::chain::{BlockLocator, ClaimId, Listen};
use lightning::ln::channel_state::{SpliceCandidateDetails, SpliceCandidateStatus, SpliceDetails};
use lightning::ln::channelmanager::PaymentId;
use lightning::ln::inbound_payment::ExpandedKey;
use lightning::ln::msgs::{TxAddInput, UnsignedGossipMessage};
use lightning::ln::script::ShutdownScript;
use lightning::ln::types::ChannelId;
use lightning::sign::{
	ChangeDestinationSource, EntropySource, InMemorySigner, KeysManager, NodeSigner, OutputSpender,
	PeerStorageKey, Recipient, SignerProvider, SpendableOutputDescriptor,
};
use lightning::util::message_signing;
use lightning::util::wallet_utils::{
	CoinSelection, CoinSelectionSource, ConfirmedUtxo, Input, Utxo, WalletSource,
};
use lightning_invoice::RawBolt11Invoice;
use payment_stores::{PaymentStores, PaymentStoresGuard};
use persist::KVStoreWalletPersister;

use crate::config::{
	Config, ADDRESS_POOL_SIZE, CHANNEL_TX_FACTS_MAX_RECORDS, CHANNEL_TX_FACTS_PRUNE_PAGES_PER_TIP,
	CHANNEL_TX_FACTS_RETENTION_BLOCKS,
};
#[cfg(test)]
use crate::data_store::{KeepAllEntries, KeepLeastRecentlyUsed};
use crate::data_store::{StorableObject, UpdatableObject};
use crate::fee_estimator::{ConfirmationTarget, FeeEstimator, OnchainFeeEstimator};
use crate::logger::{log_debug, log_error, log_info, log_trace, log_warn, LdkLogger, Logger};
use crate::payment::store::{Channel, ConfirmationStatus, PaymentDetailsUpdate};
use crate::payment::{
	PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus, TransactionType,
};
use crate::runtime::Runtime;
use crate::types::{Broadcaster, ChannelTxFactsStore, OnchainPaymentTracker, PaymentStore};
use crate::wallet::payment_tracker::{tracks_channel, FundingTxCandidate, TrackedOnchainPayment};
use crate::wallet::provenance::{
	ChannelLiveness, ChannelTxFacts, ChannelTxFactsRejection, FactsAdmission, FactsRecordOutcome,
	FactsRetention, LocalFundingFigures, RetentionCheck, TxProvenance,
};
use crate::{ChainSource, Error};

pub(crate) enum OnchainSendAmount {
	ExactRetainingReserve { amount_sats: u64, cur_anchor_reserve_sats: u64 },
	AllRetainingReserve { cur_anchor_reserve_sats: u64 },
	AllDrainingReserve,
}

pub(crate) enum FundingAmount {
	Exact { amount_sats: u64 },
	Max,
}

/// Where a payjoin fallback transaction stands, as returned by
/// [`Wallet::payjoin_fallback_status`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PayjoinFallbackStatus {
	/// Neither the fallback nor a transaction double-spending it has confirmed through
	/// [`ANTI_REORG_DELAY`], so the fallback may still need broadcasting.
	Unresolved,
	/// The fallback confirmed through [`ANTI_REORG_DELAY`].
	Confirmed,
	/// This transaction, double-spending the fallback, confirmed through [`ANTI_REORG_DELAY`].
	Conflicted(Transaction),
}

/// What recording an interactive funding round this node is about to sign came to, as it decides
/// whether the round may be signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignedFundingRecord {
	/// This node's share of the round is on record, or the round has nothing to record. The round
	/// may be signed.
	Recorded,
	/// This node's share of the round is not on record, and this node will not put it there later.
	/// Signing would release a transaction whoever first observes it records with the wallet's view
	/// of a funding output both parties own — the whole of it read as this node's spend, a figure
	/// that is never corrected — so the round is cancelled instead.
	Unmeasurable,
}

mod payment_stores;
pub(crate) mod payment_tracker;
pub(crate) mod persist;
pub(crate) mod provenance;
pub(crate) mod ser;
#[cfg(test)]
pub(crate) mod test_utils;

pub(crate) const DUST_LIMIT_SATS: u64 = 546;

/// The number of external addresses kept revealed, persisted, and ready for handout via
/// [`Wallet::pop_pooled_address`] and [`Wallet::get_new_address`].
///
/// Each channel open consumes two pooled addresses (one for the destination script and one for
/// the upfront shutdown script), and the pool is refilled after every handout, so this bounds
/// how many channels can be opened while wallet persistence is unavailable rather than steady
/// state throughput.
///
/// Pooled addresses are revealed-but-unused, widening what incremental chain syncs must watch.
/// Handouts consume the pool oldest first, which keeps the pool beyond the handed-out
/// addresses, where it cannot hide funds from a full scan's stop gap — except transiently when
/// a handout fails while a concurrent one proceeds (see [`Wallet::get_new_address`]); such
/// inversions are bounded by the pool size and consumed by the next handouts. Handed-out
/// scripts that have yet to appear on-chain (e.g. the shutdown scripts of open channels) count
/// against the configured gap, as they did before the pool existed.
pub(crate) const ADDRESS_POOL_TARGET_SIZE: usize = ADDRESS_POOL_SIZE as usize;

/// A pool of pre-revealed external addresses whose derivation indices are already persisted,
/// allowing LDK's synchronous [`SignerProvider`] callbacks to obtain fresh addresses without
/// waiting on wallet persistence.
struct AddressPool {
	/// Addresses ready for handout: their reveal is durably persisted, so every chain sync path
	/// watches their scripts.
	available: VecDeque<(u32, bitcoin::Address)>,
	/// Addresses revealed in-memory whose persistence has not succeeded yet. They are published
	/// to `available` by the next successful [`Wallet::refill_address_pool`] run.
	unpublished: Vec<(u32, bitcoin::Address)>,
}

impl AddressPool {
	/// Rebuilds the pool from its persisted derivation indices; reloading them is what keeps
	/// restarts from burning fresh derivation indices on every run.
	fn new(
		persisted_indices: Vec<u32>, wallet: &PersistedWallet<KVStoreWalletPersister>,
		logger: &Logger,
	) -> Self {
		let last_revealed = wallet.derivation_index(KeychainKind::External);
		let mut available = VecDeque::new();
		for index in persisted_indices {
			// Only trust indices the persisted wallet actually revealed: anything beyond
			// `last_revealed` would hand out a script no chain sync path watches. The record is
			// written before the wallet change set it references, so a crash between the writes
			// leaves it listing indices the wallet never revealed; the next refill re-derives
			// them.
			if last_revealed.map_or(false, |last| index <= last) {
				let address = wallet.peek_address(KeychainKind::External, index).address;
				available.push_back((index, address));
			} else {
				log_error!(
					logger,
					"Dropping persisted address pool index {} beyond the wallet's last revealed index",
					index
				);
			}
		}
		Self { available, unpublished: Vec::new() }
	}
}

pub(crate) struct Wallet {
	// A BDK on-chain wallet.
	inner: Mutex<PersistedWallet<KVStoreWalletPersister>>,
	// External and internal signing keys are kept outside the BDK wallet.
	signers: [SignersContainer; 2],
	persister: tokio::sync::Mutex<KVStoreWalletPersister>,
	address_pool: Mutex<AddressPool>,
	// Serializes refill runs so concurrent pops never over-reveal.
	address_pool_refill_lock: tokio::sync::Mutex<()>,
	broadcaster: Arc<Broadcaster>,
	fee_estimator: Arc<OnchainFeeEstimator>,
	chain_source: Arc<ChainSource>,
	runtime: Arc<Runtime>,
	config: Arc<Config>,
	logger: Arc<Logger>,
	// The wallet's payment stores; see the type for the lock serializing their writers.
	payment_stores: PaymentStores,
	// What this node's channels reported about the transactions they produced, keyed by
	// transaction id.
	channel_tx_facts_store: Arc<ChannelTxFactsStore>,
	// Where to ask which channels the node still has on-chain state for, set once that state
	// exists. Recorded facts are kept while it is unset.
	channel_liveness: OnceLock<Arc<dyn ChannelLiveness>>,
	// How far the dropping of recorded facts has walked the store, and how many records the
	// store contains.
	facts_retention: FactsRetention,
}

impl Wallet {
	pub(crate) fn new(
		wallet: bdk_wallet::PersistedWallet<KVStoreWalletPersister>,
		signers: [SignersContainer; 2], wallet_persister: KVStoreWalletPersister,
		persisted_pool_indices: Vec<u32>, broadcaster: Arc<Broadcaster>,
		fee_estimator: Arc<OnchainFeeEstimator>, chain_source: Arc<ChainSource>,
		payment_store: Arc<PaymentStore>, runtime: Arc<Runtime>, config: Arc<Config>,
		logger: Arc<Logger>, payment_tracker: Arc<OnchainPaymentTracker>,
		channel_tx_facts_store: Arc<ChannelTxFactsStore>,
	) -> Self {
		let address_pool = Mutex::new(AddressPool::new(persisted_pool_indices, &wallet, &logger));
		let inner = Mutex::new(wallet);
		let persister = tokio::sync::Mutex::new(wallet_persister);
		let address_pool_refill_lock = tokio::sync::Mutex::new(());
		Self {
			inner,
			signers,
			persister,
			address_pool,
			address_pool_refill_lock,
			broadcaster,
			fee_estimator,
			chain_source,
			runtime,
			config,
			logger,
			payment_stores: PaymentStores::new(payment_store, payment_tracker),
			channel_tx_facts_store,
			channel_liveness: OnceLock::new(),
			facts_retention: FactsRetention::new(),
		}
	}

	/// Tells the wallet where to ask which channels the node still has on-chain state for, so
	/// that the facts recorded for a channel can be dropped once the channel is no longer live.
	///
	/// The node's channel state is built on top of the wallet, so it can only be handed over
	/// afterwards; until it is, no recorded fact is dropped.
	pub(crate) fn set_channel_liveness(&self, liveness: Arc<dyn ChannelLiveness>) {
		if self.channel_liveness.set(liveness).is_err() {
			debug_assert!(false, "The wallet is told where to find the node's channels once");
		}
	}

	/// Records the node's channel outputs for channels not reported by a producer: ones opened
	/// before this node recorded channel facts at all, and ones whose report failed in an earlier
	/// session. A channel's outputs are its funding output and the outputs the sweeper tracks for
	/// it, so a close or a sweep of such a channel is classified like any other.
	///
	/// A node whose producers reported everything finds each output on record already and
	/// writes nothing. An output this pass fails to record stays unclassified until the next
	/// start repeats the pass, which is no reason to fail this one.
	pub(crate) async fn record_channel_outputs(&self) {
		let Some(channel_outputs) =
			self.channel_liveness.get().and_then(|liveness| liveness.channel_outputs())
		else {
			log_error!(
				self.logger,
				"Failed to consult the node's channel state for its channel outputs; outputs not reported by a producer stay unclassified until the next start"
			);
			return;
		};
		for facts in ChannelTxFacts::of_channel_outputs(channel_outputs) {
			let txid = facts.txid;
			if let Err(e) = self.record_channel_tx_facts(facts).await {
				log_error!(
					self.logger,
					"Failed to record what channel transaction {} is from the node's channel state: {}",
					txid,
					e
				);
			}
		}
	}

	/// Records what a producer reported about the transaction `facts` describes, merging it into
	/// whatever this node already knows about that transaction.
	///
	/// Re-recording facts already known writes nothing, so a producer may safely replay its
	/// event. Facts that contradict what is recorded are rejected and logged rather than
	/// overwriting it: one of the two producers is wrong, and the recorded facts came first.
	///
	/// A report the store has no room for is likewise refused, and reported as
	/// [`FactsRecordOutcome::Incomplete`] rather than as a failure: the store is as it was, and
	/// what the refusal costs the reporting producer is a transaction this node cannot say anything
	/// about. Only what this node has no record of at all is refused that way — a transaction it
	/// already describes goes on being described, however full the store is.
	pub(crate) async fn record_channel_tx_facts(
		&self, facts: ChannelTxFacts,
	) -> Result<FactsRecordOutcome, Error> {
		self.record_channel_tx_facts_admitted(facts, FactsAdmission::Capped).await
	}

	/// Records the funding transaction this node built for a channel it is opening, as
	/// [`Self::record_channel_tx_facts`] does, admitted however many records the store contains.
	///
	/// The cap bounds what a counterparty drives; a channel this node chose to fund is not that,
	/// and without its funding output on record the transaction and every transaction spending
	/// it, the channel's close among them, are reported without a classification.
	pub(crate) async fn record_own_funding_tx_facts(
		&self, facts: ChannelTxFacts,
	) -> Result<FactsRecordOutcome, Error> {
		self.record_channel_tx_facts_admitted(facts, FactsAdmission::Exempt).await
	}

	/// Records what a producer reported, as [`Self::record_channel_tx_facts`] does, with
	/// `admission` deciding whether the number of records the store may contain applies to a
	/// transaction it has no record of at all.
	async fn record_channel_tx_facts_admitted(
		&self, facts: ChannelTxFacts, admission: FactsAdmission,
	) -> Result<FactsRecordOutcome, Error> {
		let txid = facts.txid;
		// Dated by the chain tip the report arrives at, which is what retention measures from.
		let facts = facts.reported_at_height(self.latest_checkpoint_height());
		// The rejection is reported out of the closure rather than through it, so that the read,
		// the merge and the write stay one critical section of the store's mutation lock.
		let mut rejection = None;
		let mut created = false;
		self.channel_tx_facts_store
			.mutate(&txid, |current| match current {
				Some(recorded) => match recorded.clone().merged_with(&facts) {
					Ok(merged) => merged,
					Err(e) => {
						rejection = Some(e);
						None
					},
				},
				// A transaction not yet recorded at all needs room of its own, unless the producer
				// is exempt from the cap; one already on record is merged into above however full
				// the store is, so an obligation this node took on is never half-kept.
				None if admission == FactsAdmission::Capped && !self.facts_retention.has_room() => {
					rejection = Some(ChannelTxFactsRejection::NoRoom {
						limit: CHANNEL_TX_FACTS_MAX_RECORDS,
					});
					None
				},
				None => match facts.clone().size_checked() {
					Ok(checked) => {
						created = true;
						Some(checked)
					},
					Err(e) => {
						rejection = Some(e);
						None
					},
				},
			})
			.await?;
		if created {
			self.facts_retention.record_created();
		}

		match rejection {
			Some(e) if e.is_resource_limit() => {
				log_error!(self.logger, "Not recording what transaction {} is: {}", txid, e,);
				Ok(FactsRecordOutcome::Incomplete)
			},
			Some(e) => {
				log_error!(
					self.logger,
					"Rejected facts contradicting what is recorded for transaction {}: {}",
					txid,
					e,
				);
				Err(Error::PersistenceFailed)
			},
			None => Ok(FactsRecordOutcome::Recorded),
		}
	}

	/// Classifies the record of `txid`, if one exists and is still unclassified, from the facts
	/// recorded about it. The event handler calls this once a channel's report is recorded: the
	/// chain-tip pass reaches only records still pending, and a report can land after the record
	/// of its transaction graduated, as a claim's does: LDK reports the outputs a claim paid this
	/// wallet at the very depth the claim's record graduates at. Not for the wallet's own writers,
	/// which hold its locks: classifying takes them. A failure leaves the record unclassified and
	/// is logged.
	pub(crate) async fn classify_recorded_transaction(&self, txid: Txid) {
		let payment_id = match self.find_payment_by_txid(txid).await {
			Ok(Some(payment_id)) => payment_id,
			Ok(None) => PaymentId(txid.to_byte_array()),
			Err(e) => {
				log_error!(
					self.logger,
					"Failed to look up the payment of transaction {} to classify it: {}",
					txid,
					e
				);
				return;
			},
		};
		if let Err(e) = self.classify_recorded_transactions(vec![(payment_id, txid)]).await {
			log_error!(
				self.logger,
				"Failed to classify transaction {} from what was recorded of it: {}",
				txid,
				e
			);
		}
	}

	/// The height of the chain tip the wallet has seen.
	fn latest_checkpoint_height(&self) -> u32 {
		self.inner.lock().expect("lock").latest_checkpoint().height()
	}

	/// Everything this node recorded about `tx` and about the transactions its inputs spend, as
	/// classifying `tx` needs it.
	///
	/// Facts that cannot be read are logged and left out, leaving the transaction less
	/// classifiable rather than failing the caller. That suits classification, which writes a
	/// record's type only and runs again on the next tip change while the record is pending.
	/// Wallet sync writes a record's amount and fee from a complete answer only, so it reads
	/// through [`Self::read_tx_provenance`] instead, as does any caller whose decision must not
	/// rest on a partial answer.
	async fn tx_provenance(&self, txid: Txid, tx: &Transaction) -> TxProvenance {
		let self_facts = self.channel_tx_facts(&txid).await;
		let parents: HashSet<Txid> =
			tx.input.iter().map(|input| input.previous_output.txid).collect();
		let mut parent_facts = HashMap::new();
		for parent in parents {
			if let Some(facts) = self.channel_tx_facts(&parent).await {
				parent_facts.insert(parent, facts);
			}
		}
		TxProvenance::new(self_facts, parent_facts)
	}

	/// [`Self::tx_provenance`] for a decision that must not be taken on a partial answer: a fact
	/// that cannot be read fails the caller rather than being left out. `self_facts` is the
	/// caller's read of `tx`'s own facts.
	async fn read_tx_provenance(
		&self, self_facts: Option<ChannelTxFacts>, tx: &Transaction,
	) -> Result<TxProvenance, Error> {
		let parents: HashSet<Txid> =
			tx.input.iter().map(|input| input.previous_output.txid).collect();
		let mut parent_facts = HashMap::new();
		for parent in parents {
			if let Some(facts) = self.channel_tx_facts_store.get(&parent).await? {
				parent_facts.insert(parent, facts);
			}
		}
		Ok(TxProvenance::new(self_facts, parent_facts))
	}

	/// What this node's channels reported about the transaction `txid`, or nothing when they
	/// reported nothing or the report cannot be read.
	async fn channel_tx_facts(&self, txid: &Txid) -> Option<ChannelTxFacts> {
		match self.channel_tx_facts_store.get(txid).await {
			Ok(facts) => facts,
			Err(e) => {
				log_error!(
					self.logger,
					"Failed to read what this node recorded about transaction {}: {}",
					txid,
					e,
				);
				None
			},
		}
	}

	pub(crate) fn get_full_scan_request(&self) -> FullScanRequest<KeychainKind> {
		self.inner.lock().expect("lock").start_full_scan().build()
	}

	/// A seen-at time under which `tx` takes precedence over everything it conflicts with.
	///
	/// BDK keeps, of two conflicting unconfirmed transactions, the one last seen later, and drops a
	/// transaction evicted at or after the time it was last seen. A transaction keeps its
	/// ancestors with it, so a descendant of a conflict counts like the conflict itself. The
	/// current time alone does not settle any of this: each may carry the same second.
	fn next_seen_at(wallet: &bdk_wallet::Wallet, tx: &Transaction) -> u64 {
		let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
		let graph = wallet.tx_graph();
		let latest_timestamp = graph
			.direct_conflicts(tx)
			.flat_map(|(_, conflict_txid)| {
				std::iter::once(conflict_txid)
					.chain(graph.walk_descendants(conflict_txid, |_, txid| Some(txid)))
			})
			.chain(std::iter::once(tx.compute_txid()))
			.flat_map(|txid| {
				[
					graph.get_tx_node(txid).and_then(|node| node.last_seen),
					graph.get_last_evicted(txid),
				]
				.into_iter()
				.flatten()
			})
			.max()
			.unwrap_or(0);
		now.max(latest_timestamp.saturating_add(1))
	}

	pub(crate) fn get_incremental_sync_request(&self) -> SyncRequest<(KeychainKind, u32)> {
		self.inner.lock().expect("lock").start_sync_with_revealed_spks().build()
	}

	pub(crate) fn get_cached_txs(&self) -> Vec<Arc<Transaction>> {
		self.inner.lock().expect("lock").tx_graph().full_txs().map(|tx_node| tx_node.tx).collect()
	}

	#[cfg(feature = "chain-bitcoind")]
	pub(crate) fn get_unconfirmed_txids(&self) -> Vec<Txid> {
		self.inner
			.lock()
			.expect("lock")
			.transactions()
			.filter(|t| t.chain_position.is_unconfirmed())
			.map(|t| t.tx_node.txid)
			.collect()
	}

	#[cfg(feature = "chain-bitcoind")]
	pub(crate) fn current_best_block(&self) -> BlockLocator {
		let checkpoint = self.inner.lock().expect("lock").latest_checkpoint();
		let mut current_block = Some(checkpoint.clone());
		let previous_blocks = std::array::from_fn(|_| {
			let child = current_block.take()?;
			// BDK's checkpoint chain may be sparse; only accept contiguous parents.
			let parent = child.prev().filter(|cp| cp.height() + 1 == child.height())?;
			current_block = Some(parent.clone());
			Some(parent.hash())
		});
		BlockLocator { block_hash: checkpoint.hash(), height: checkpoint.height(), previous_blocks }
	}

	pub(crate) async fn apply_update(&self, update: impl Into<Update>) -> Result<(), Error> {
		let mut locked_persister = self.persister.lock().await;
		let pending_sends = self.pending_send_txids().await;
		let events = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			let applied = locked_wallet.events_helper(|wallet| {
				wallet.apply_update(update)?;
				Self::restore_evicted_sends(wallet, &pending_sends);
				Ok::<_, bdk_chain::local_chain::CannotConnectError>(())
			});
			match applied {
				Ok(events) => events,
				Err(e) => {
					log_error!(self.logger, "Sync failed due to chain connection error: {}", e);
					return Err(Error::WalletOperationFailed);
				},
			}
		};
		self.update_payment_store(events).await.map_err(|e| {
			log_error!(self.logger, "Failed to update payment store: {}", e);
			Error::PersistenceFailed
		})?;

		let change_set = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			Self::unlock_confirmed_spends(&mut locked_wallet);
			locked_wallet.take_staged().unwrap_or_default()
		};
		locked_persister.persist_changeset(change_set).await.map_err(|e| {
			log_error!(self.logger, "Failed to persist wallet: {}", e);
			Error::PersistenceFailed
		})?;
		Ok(())
	}

	/// The transactions of this node's own on-chain sends that have yet to confirm, each with the
	/// transactions it replaced.
	///
	/// A record that cannot be read is left out, so that its send is merely not returned to the
	/// wallet's view by this sync.
	async fn pending_send_txids(&self) -> Vec<(Txid, Vec<Txid>)> {
		let mut sends = Vec::new();
		for pending in self.payment_stores.tracked_payments(|p| p.txid.is_some()).await {
			let record = match self.payment_stores.payment(&pending.id()).await {
				Ok(Some(record)) => record,
				Ok(None) => continue,
				Err(e) => {
					log_error!(
						self.logger,
						"Failed to read payment {} to check for a pending send: {}",
						pending.id(),
						e
					);
					continue;
				},
			};
			if record.direction != PaymentDirection::Outbound
				|| record.status != PaymentStatus::Pending
			{
				continue;
			}
			// A transaction of a channel carries a type, and is LDK's to rebroadcast.
			if let PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: None,
			} = record.kind
			{
				sends.push((txid, pending.conflicting_txids.clone()));
			}
		}
		sends
	}

	/// Returns the given sends to the wallet's view if a chain source update evicted them.
	///
	/// A chain source evicts an unconfirmed transaction it does not report, which includes one it
	/// has yet to see. The inputs of a send the node only just made would then be available for
	/// another spend until a later update reports the send.
	///
	/// A send only returns if that changes nothing else in the wallet's view: returning it over
	/// a conflict, or along with a parent that is itself gone from the view, would put the
	/// wallet's own guess above what the chain source reported. The exception is a conflict the
	/// send replaced, given along with it: a chain source that has yet to see a fee bump still
	/// reports the transaction the bump replaced. That holds only while the replaced transaction
	/// is unconfirmed, as nothing returns over a confirmed transaction.
	fn restore_evicted_sends(wallet: &mut bdk_wallet::Wallet, sends: &[(Txid, Vec<Txid>)]) {
		// One send at a time: a send returns only once its parent has, and what the view holds
		// changes with every send returned. Each send is tried for return at most once, so that
		// this ends even if the wallet keeps a returned send out of its view.
		let mut candidates: Vec<&(Txid, Vec<Txid>)> = sends.iter().collect();
		loop {
			let mut in_view = HashSet::new();
			let mut confirmed = HashSet::new();
			for tx in wallet.transactions() {
				in_view.insert(tx.tx_node.txid);
				if tx.chain_position.is_confirmed() {
					confirmed.insert(tx.tx_node.txid);
				}
			}
			let graph = wallet.tx_graph();
			let returning = candidates.iter().enumerate().find_map(|(index, (txid, replaced))| {
				if in_view.contains(txid) {
					return None;
				}
				let tx = graph.get_tx(*txid)?;
				let displaces_a_conflict = graph.direct_conflicts(&tx).any(|(_, conflict_txid)| {
					confirmed.contains(&conflict_txid)
						|| (in_view.contains(&conflict_txid) && !replaced.contains(&conflict_txid))
				});
				let returns_a_parent = tx.input.iter().any(|txin| {
					let parent_txid = txin.previous_output.txid;
					graph.get_tx(parent_txid).is_some() && !in_view.contains(&parent_txid)
				});
				(!displaces_a_conflict && !returns_a_parent).then_some((index, tx))
			});
			let Some((index, tx)) = returning else {
				break;
			};
			candidates.swap_remove(index);
			let seen_at = Self::next_seen_at(wallet, &tx);
			wallet.apply_unconfirmed_txs([(tx, seen_at)]);
		}
	}

	/// Unlocks the outpoints a confirmed transaction spends.
	///
	/// A lock outlives a spend that is only unconfirmed: a chain source that stops reporting the
	/// spending transaction evicts it from the wallet, and the lock is then all that keeps its
	/// inputs from being selected again.
	fn unlock_confirmed_spends(wallet: &mut PersistedWallet<KVStoreWalletPersister>) {
		if wallet.list_locked_outpoints().next().is_none() {
			return;
		}
		let confirmed: HashSet<Txid> = wallet
			.transactions()
			.filter(|tx| tx.chain_position.is_confirmed())
			.map(|tx| tx.tx_node.txid)
			.collect();
		let spent: Vec<OutPoint> = wallet
			.list_locked_outpoints()
			.filter(|outpoint| {
				wallet.tx_graph().outspends(*outpoint).iter().any(|txid| confirmed.contains(txid))
			})
			.collect();
		for outpoint in spent {
			wallet.unlock_outpoint(outpoint);
		}
	}

	/// The wallet outputs locked for the channel funding transaction `txid`, as recorded when the
	/// wallet built it. Empty if nothing is on record.
	pub(crate) async fn locked_funding_inputs(&self, txid: &Txid) -> Vec<OutPoint> {
		self.channel_tx_facts(txid).await.map(|facts| facts.locked_inputs).unwrap_or_default()
	}

	/// Unlocks every outpoint `is_referenced` does not vouch for.
	///
	/// The wallet locks the inputs of a channel funding transaction or splice contribution when
	/// it selects them, as it learns of the transaction spending them only from a later sync. A
	/// lock is returned when LDK discards the transaction or never takes it
	/// ([`Self::release_inputs_and_outputs`]), and dropped once the transaction confirms.
	///
	/// LDK does not report every transaction it lets go, though: not one it lost to a restart,
	/// and not a withheld funding transaction whose channel closed. This returns what such a lock
	/// holds.
	pub(crate) async fn unlock_unreferenced_outpoints(
		&self, is_referenced: impl Fn(&OutPoint) -> bool,
	) -> Result<(), Error> {
		let mut locked_persister = self.persister.lock().await;
		let change_set = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			let unreferenced: Vec<OutPoint> = locked_wallet
				.list_locked_outpoints()
				.filter(|outpoint| !is_referenced(outpoint))
				.collect();
			for outpoint in unreferenced {
				log_info!(self.logger, "Unlocking wallet output {} no channel refers to", outpoint);
				locked_wallet.unlock_outpoint(outpoint);
			}
			locked_wallet.take_staged().unwrap_or_default()
		};
		locked_persister.persist_changeset(change_set).await.map_err(|e| {
			log_error!(self.logger, "Failed to persist wallet: {}", e);
			Error::PersistenceFailed
		})
	}

	#[cfg(feature = "chain-bitcoind")]
	pub(crate) async fn apply_mempool_txs(
		&self, unconfirmed_txs: Vec<(Transaction, u64)>, evicted_txids: Vec<(Txid, u64)>,
	) -> Result<(), Error> {
		if unconfirmed_txs.is_empty() && evicted_txids.is_empty() {
			return Ok(());
		}

		let mut locked_persister = self.persister.lock().await;
		let pending_sends = self.pending_send_txids().await;
		let events = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			locked_wallet
				.events_helper(|wallet| -> Result<(), std::convert::Infallible> {
					wallet.apply_unconfirmed_txs(unconfirmed_txs);
					wallet.apply_evicted_txs(evicted_txids);
					Self::restore_evicted_sends(wallet, &pending_sends);
					Ok(())
				})
				.expect("applying mempool updates cannot fail")
		};

		self.update_payment_store(events).await.map_err(|e| {
			log_error!(self.logger, "Failed to update payment store: {}", e);
			Error::PersistenceFailed
		})?;

		let change_set = self.inner.lock().expect("lock").take_staged().unwrap_or_default();
		locked_persister.persist_changeset(change_set).await.map_err(|e| {
			log_error!(self.logger, "Failed to persist wallet: {}", e);
			Error::PersistenceFailed
		})?;

		Ok(())
	}

	async fn update_payment_store(&self, mut events: Vec<WalletEvent>) -> Result<(), Error> {
		if events.is_empty() {
			return Ok(());
		}

		// Sort events to ensure proper sequencing for data consistency:
		// 1. TXReplaced (0) before TxUnconfirmed (1) - Critical for RBF handling
		//    When a transaction is replaced via RBF, both events fire. Processing
		//    TXReplaced first stores the replaced transaction, allowing TxUnconfirmed
		//    to detect and skip duplicate payment record creation.
		// 2. TxConfirmed (2) before ChainTipChanged (3) - Ensures height accuracy
		//    ChainTipChanged updates block height. Processing TxConfirmed first ensures
		//    it references the correct height for confirmation depth calculations.
		// 3. Other events follow in deterministic order for predictable processing
		if events.len() > 1 {
			events.sort_by_key(|e| match e {
				WalletEvent::TxReplaced { .. } => 0,
				WalletEvent::TxUnconfirmed { .. } => 1,
				WalletEvent::TxConfirmed { .. } => 2,
				WalletEvent::ChainTipChanged { .. } => 3,
				WalletEvent::TxDropped { .. } => 4,
				_ => 5,
			});
		}

		for event in events {
			match event {
				WalletEvent::TxConfirmed { txid, tx, block_time, .. } => {
					let cur_height = self.inner.lock().expect("lock").latest_checkpoint().height();
					let confirmation_height = block_time.block_id.height;
					let payment_status = if cur_height >= confirmation_height + ANTI_REORG_DELAY - 1
					{
						PaymentStatus::Succeeded
					} else {
						PaymentStatus::Pending
					};

					let confirmation_status = ConfirmationStatus::Confirmed {
						block_hash: block_time.block_id.hash,
						height: confirmation_height,
						timestamp: block_time.confirmation_time,
					};

					self.record_wallet_tx(txid, &tx, payment_status, confirmation_status).await?;
				},
				WalletEvent::ChainTipChanged { new_tip, .. } => {
					// An entry whose transaction wallet sync has yet to observe doesn't have a
					// payment record yet, so it cannot graduate.
					let tracked_payments: Vec<TrackedOnchainPayment> =
						self.payment_stores.tracked_payments(|p| p.txid.is_some()).await;

					let mut unconfirmed_outbound_txids: Vec<Txid> = Vec::new();
					let mut unclassified_transactions: Vec<(PaymentId, Txid)> = Vec::new();

					for payment in tracked_payments {
						// The pass is re-derived at every tip, so an entry whose record cannot be
						// read now is left for the next one rather than costing the others theirs.
						let details = match self.payment_stores.payment(&payment.id()).await {
							Ok(Some(details)) => details,
							Ok(None) => continue,
							Err(e) => {
								log_error!(
									self.logger,
									"Failed to read pending payment {} at chain tip {}: {}",
									payment.id(),
									new_tip.height,
									e
								);
								continue;
							},
						};
						if details.status != PaymentStatus::Pending {
							self.remove_entry_of_settled_payment(details.id).await;
							continue;
						}

						// A record written before the channel that produced its transaction
						// reported what the transaction is says nothing about it yet. The report
						// may have arrived since, so try again while the record is in hand.
						if let PaymentKind::Onchain { txid, tx_type: None, .. } = details.kind {
							unclassified_transactions.push((details.id, txid));
						}

						match details.kind {
							PaymentKind::Onchain {
								status: ConfirmationStatus::Confirmed { height, .. },
								..
							} => {
								let payment_id = details.id;
								if new_tip.height >= height + ANTI_REORG_DELAY - 1 {
									// Graduate from the live record, not the snapshot listed
									// above: a write landing since then must not have its
									// figures rolled back. The status-only update carries
									// no figures/txid/confirmation, so nothing a concurrent
									// writer wrote can be clobbered; the update machinery bumps
									// `latest_update_timestamp` and no-ops when the record is
									// already `Succeeded`. A record that has diverged from the
									// snapshot (or was removed) declines, leaving future
									// events to drive it.
									let mut graduated = false;
									// Taken per payment: the conflict check on unconfirmed payments below
									// takes the lock itself.
									let stores = self.payment_stores.lock().await;
									stores
										.mutate_payment(&payment_id, |existing| {
											let current = existing?;
											match current.kind {
												PaymentKind::Onchain {
													status:
														ConfirmationStatus::Confirmed { height, .. },
													..
												} if new_tip.height
													>= height + ANTI_REORG_DELAY - 1 =>
												{
													graduated = true;
													let mut update =
														PaymentDetailsUpdate::new(payment_id);
													update.status = Some(PaymentStatus::Succeeded);
													let mut updated = current.clone();
													updated.update(update).then_some(updated)
												},
												_ => None,
											}
										})
										.await?;
									if graduated {
										stores.remove_tracked_payment(&payment_id).await?;
									}
								}
							},
							PaymentKind::Onchain {
								txid,
								status: ConfirmationStatus::Unconfirmed,
								..
							} => {
								if self
									.fail_funding_payment_lost_to_conflict(
										&payment,
										&details,
										new_tip.height,
									)
									.await?
								{
									continue;
								}
								if details.direction == PaymentDirection::Outbound {
									unconfirmed_outbound_txids.push(txid);
								}
							},
							_ => {},
						}
					}

					self.classify_recorded_transactions(unclassified_transactions).await?;

					// After the classification above, so that facts are dropped only after the
					// records they could still classify have been classified.
					self.prune_channel_tx_facts(new_tip.height).await;

					if !unconfirmed_outbound_txids.is_empty() {
						let txs_to_broadcast: Vec<Transaction> = {
							let locked_wallet = self.inner.lock().expect("lock");
							unconfirmed_outbound_txids
								.iter()
								.filter_map(|txid| {
									locked_wallet
										.get_tx(*txid)
										.map(|tx| tx.tx_node.tx.as_ref().clone())
								})
								.collect()
						};

						if !txs_to_broadcast.is_empty() {
							let tx_count = txs_to_broadcast.len();
							for tx in txs_to_broadcast {
								self.broadcaster.broadcast(tx);
							}
							log_info!(
								self.logger,
								"Rebroadcast {} unconfirmed transactions on chain tip change",
								tx_count
							);
						}
					}
				},
				WalletEvent::TxUnconfirmed { txid, tx, .. } => {
					self.record_wallet_tx(
						txid,
						&tx,
						PaymentStatus::Pending,
						ConfirmationStatus::Unconfirmed,
					)
					.await?;
				},
				WalletEvent::TxReplaced { txid, conflicts, .. } => {
					// See `record_wallet_tx`: id resolution and the writes below must not
					// interleave with the funding-record writers. Whether the pending entry is
					// written below is decided from a read of the payment record, which must not go
					// stale against a concurrent write either.
					let stores = self.payment_stores.lock().await;

					let Some(payment_id) = self.find_payment_by_txid(txid).await? else {
						log_error!(
							self.logger,
							"Could not find payment for replaced transaction {}. Skipping.",
							txid
						);
						continue;
					};

					// Collect all conflict txids
					let mut conflict_txids: Vec<Txid> =
						conflicts.iter().map(|(_, conflict_txid)| *conflict_txid).collect();

					conflict_txids.push(txid);
					// An id outlives its record: the facts recorded when a round was signed
					// identify its payment before anything has created it, and go on
					// identifying it once `remove_payment` has taken it away. In either case
					// there is no record to update here, and failing would abandon the rest of
					// the batch and the wallet's own view of the chain with it.
					let Some(payment) = stores.payment(&payment_id).await? else {
						log_debug!(
							self.logger,
							"No payment {} on record for replaced transaction {}. Skipping.",
							payment_id,
							txid,
						);
						continue;
					};

					// A terminal record means the entry is the leftover of an interrupted settle
					// — the record write landed, the entry removal was lost to a crash — and this
					// event is the restart's replay of the same transition: finish the interrupted
					// removal.
					if payment.status != PaymentStatus::Pending {
						stores.remove_tracked_payment(&payment_id).await?;
						continue;
					}

					self.upsert_tracked_payment(&stores, payment, conflict_txids).await?;
				},
				WalletEvent::TxDropped { txid, tx } => {
					self.record_wallet_tx(
						txid,
						&tx,
						PaymentStatus::Pending,
						ConfirmationStatus::Unconfirmed,
					)
					.await?;
				},
				_ => {
					continue;
				},
			};
		}

		Ok(())
	}

	/// Records the wallet transaction `txid` with the given status, resolving the payment it
	/// belongs to and keeping its tracker entry in step with the record.
	async fn record_wallet_tx(
		&self, txid: Txid, tx: &Transaction, payment_status: PaymentStatus,
		confirmation_status: ConfirmationStatus,
	) -> Result<(), Error> {
		// Hold the cross-store lock from payment-id resolution through the last write:
		// a funding-record write landing in between would leave the id resolved
		// against a torn candidate index and the generic fallback below overwriting
		// (or duplicating) the record that write had just made.
		let stores = self.payment_stores.lock().await;

		// One read of the transaction's facts serves both resolving its payment and, should the
		// record be written from the transaction, its provenance.
		let self_facts = self.channel_tx_facts_store.get(&txid).await;
		let (found_id, found_entry) = self.find_payment_of_tx(txid, &self_facts).await?;
		let mut payment_id = found_id.unwrap_or_else(|| PaymentId(txid.to_byte_array()));
		let entry = match found_entry {
			Some(entry) => Some(entry),
			None => stores.tracked_payment(&payment_id).await?,
		};

		match self
			.apply_funding_status_update_locked(
				&stores,
				payment_id,
				entry,
				txid,
				confirmation_status,
			)
			.await?
		{
			FundingStatusUpdate::Applied => return Ok(()),
			FundingStatusUpdate::NotFunding => {},
			// Not part of the funding payment's history (e.g. a close spending the
			// funding outpoint): record it under its own id below instead, unless a
			// settled funding payment sits there already.
			FundingStatusUpdate::Foreign => {
				match self.foreign_transaction_payment_id(payment_id, txid).await? {
					Some(fallback_id) => payment_id = fallback_id,
					None => {
						log_debug!(
							self.logger,
							"Skipping wallet event for transaction {} of a settled funding payment",
							txid,
						);
						return Ok(());
					},
				}
			},
		}

		// A record written from the wallet's own view would misread a shared input of
		// an interactively negotiated funding as wholly this node's, and once the
		// record is classified or settled its amount and fee are never written again.
		// So a fact that cannot be read fails the pass, as a write that fails does,
		// rather than write the record on that view.
		let provenance = self.read_tx_provenance(self_facts?, tx).await?;
		let payment = {
			let locked_wallet = self.inner.lock().expect("lock");
			self.create_payment_from_tx(
				&locked_wallet,
				txid,
				payment_id,
				tx,
				&provenance,
				payment_status,
				confirmation_status,
			)
		};

		stores.insert_or_update_payment(payment.clone()).await?;

		if payment_status == PaymentStatus::Pending {
			self.upsert_tracked_payment(&stores, payment, Vec::new()).await?;
		} else {
			// The transaction was first observed already confirmed through the reorg
			// depth, so the record is written settled and never graduates. An entry
			// under its id that no record promoted yet -- the signed rounds of a splice
			// whose transaction nothing had observed before -- tracked this payment
			// alone, and with the payment settled tracks nothing further, as the entry
			// of a graduated record does.
			stores.remove_tracked_payment(&payment_id).await?;
		}
		Ok(())
	}

	/// Removes the entry of the payment `id` if its record is settled, as a write landing between
	/// the record's settlement and the entry's removal leaves it. Decided from the record as read
	/// under the lock, as a concurrent reorg may have taken the record back to `Pending`. A failure
	/// is logged, and the next chain tip tries again.
	async fn remove_entry_of_settled_payment(&self, id: PaymentId) {
		let stores = self.payment_stores.lock().await;
		let result = match stores.payment(&id).await {
			Ok(Some(record)) if record.status != PaymentStatus::Pending => {
				stores.remove_tracked_payment(&id).await
			},
			Ok(_) => Ok(()),
			Err(e) => Err(e),
		};
		if let Err(e) = result {
			log_error!(self.logger, "Failed to remove the entry of settled payment {}: {}", id, e);
		}
	}

	/// Classifies the transactions of the given payments from the facts this node has recorded
	/// about them, for records that do not say what their transaction is.
	///
	/// This is how a record written before the producing channel reported its transaction picks
	/// that report up: the facts are durable, so a report arriving after the record does reach it,
	/// on the next chain tip while the record is pending and as the report is recorded otherwise.
	/// A transaction the facts still cannot account for leaves its record as it is, and so does a
	/// record that already classifies its transaction: whoever classified it knew more than the
	/// facts alone say.
	async fn classify_recorded_transactions(
		&self, payments: Vec<(PaymentId, Txid)>,
	) -> Result<(), Error> {
		for (payment_id, txid) in payments {
			let tx = {
				let locked_wallet = self.inner.lock().expect("lock");
				locked_wallet.get_tx(txid).map(|tx| tx.tx_node.tx.as_ref().clone())
			};
			let Some(tx) = tx else {
				continue;
			};
			let Some(tx_type) = self.tx_provenance(txid, &tx).await.classify(&tx) else {
				continue;
			};

			// Taken per payment, like the graduation above.
			let stores = self.payment_stores.lock().await;
			// An interactive funding's entry tracks its channels. They are listed before the
			// record is classified, so that a failure in between leaves the record unclassified
			// for the next chain tip to retry.
			if let TransactionType::InteractiveFunding { channels } = &tx_type {
				let unclassified = matches!(
					stores.payment(&payment_id).await?,
					Some(PaymentDetails { kind: PaymentKind::Onchain { tx_type: None, .. }, .. })
				);
				if unclassified {
					stores
						.mutate_tracked_payment(&payment_id, |existing| {
							let mut entry = existing?.clone();
							entry.track_funding_channels(channels).then_some(entry)
						})
						.await?;
				}
			}
			let mut update = PaymentDetailsUpdate::new(payment_id);
			update.tx_type = Some(Some(tx_type));
			let classified = stores
				.mutate_payment(&payment_id, |existing| {
					let current = existing?;
					// Whether the record is still unclassified is decided inside the store's
					// critical section, where the answer cannot go stale against a
					// classification written since this payment was listed.
					if !matches!(current.kind, PaymentKind::Onchain { tx_type: None, .. }) {
						return None;
					}
					let mut updated = current.clone();
					updated.update(update).then_some(updated)
				})
				.await?;
			if classified.is_some() {
				log_debug!(
					self.logger,
					"Classified transaction {} from what is recorded of it",
					txid
				);
			}
		}
		Ok(())
	}

	/// Drops the facts this node has no use for anymore, a bounded batch of the store at a time.
	///
	/// A transaction's facts go only once all of it holds: the node has not learned anything
	/// about the transaction for [`CHANNEL_TX_FACTS_RETENTION_BLOCKS`], every channel the facts
	/// list is gone from the node's channel manager, chain monitor and output sweeper, the pending
	/// payment store no longer refers to the transaction, and whatever spend of a recorded funding
	/// the wallet knows of has settled, buried past twice [`ANTI_REORG_DELAY`]. Each of those is a
	/// way the facts could still be needed, so any one of them keeps them.
	///
	/// The walk of the store resumes where the previous tip left it, so a batch costs one page
	/// however large the store is, and a full walk doubles as the census the admission of new
	/// records is bounded by.
	///
	/// Nothing here is reported to the caller: dropping records is housekeeping, and failing the
	/// chain tip pass over it would cost the payment graduations it shares the pass with.
	async fn prune_channel_tx_facts(&self, tip_height: u32) {
		let Some(live_channels) = self.channel_liveness.get().and_then(|l| l.live_channels())
		else {
			return;
		};
		let pending_txids = self.tracked_txids().await;

		let mut walk = self.facts_retention.walk().await;
		for _ in 0..CHANNEL_TX_FACTS_PRUNE_PAGES_PER_TIP {
			let page = match self.channel_tx_facts_store.list_page(walk.cursor.clone()).await {
				Ok(page) => page,
				Err(e) => {
					// Including a token the backend will not take back, which would otherwise
					// fail every tip from here on: start the walk over instead.
					log_error!(self.logger, "Failed to list recorded channel facts: {}", e);
					walk.cursor = None;
					walk.seen = 0;
					return;
				},
			};
			walk.seen = walk.seen.saturating_add(page.objects.len());

			for facts in page.objects {
				let check = RetentionCheck {
					tip_height,
					retention_blocks: CHANNEL_TX_FACTS_RETENTION_BLOCKS,
					live_channels: &live_channels,
					pending_txids: &pending_txids,
					funding_spends_settled: self.funding_spends_settled(
						&facts,
						tip_height,
						&pending_txids,
					),
				};
				if !facts.is_prunable(&check) {
					continue;
				}
				let txid = facts.txid;
				match self.drop_recorded_facts(facts).await {
					Ok(true) => {
						walk.seen = walk.seen.saturating_sub(1);
						self.facts_retention.record_dropped();
						log_debug!(
							self.logger,
							"Dropped what was recorded about transaction {}: nothing needs it anymore",
							txid,
						);
					},
					Ok(false) => {},
					Err(e) => {
						log_error!(
							self.logger,
							"Failed to drop what was recorded about transaction {}: {}",
							txid,
							e,
						);
					},
				}
			}

			match page.next_page_token {
				Some(token) => walk.cursor = Some(token),
				None => {
					// The walk has been all the way round, so its count is the number of records
					// in the store. Start the next walk from the beginning.
					self.facts_retention.walk_completed(walk.seen);
					walk.cursor = None;
					walk.seen = 0;
					break;
				},
			}
		}
	}

	/// Drops the recorded facts `facts` was read as, and reports whether anything was dropped.
	///
	/// The record goes only while it still is the one that was read: the retention check ran on a
	/// record in hand, and a producer merging a report into it since may have recorded a channel
	/// that would have kept it. The store's own critical section is what makes that check and the
	/// removal one step, which a read followed by a removal would not be.
	async fn drop_recorded_facts(&self, facts: ChannelTxFacts) -> Result<bool, Error> {
		let txid = facts.txid;
		self.channel_tx_facts_store.remove_if(&txid, |recorded| *recorded == facts).await
	}

	/// Whether every spend in the wallet's graph of a funding output `facts` records is buried past
	/// twice [`ANTI_REORG_DELAY`] and has its own payment settled, so that these facts have no
	/// transaction left to classify.
	///
	/// A funding output without a spend in the wallet's graph counts as settled: a commitment
	/// transaction that pays none of the wallet's scripts never enters its graph, so to the wallet
	/// a channel closed that way looks unspent for good, and the facts never get a transaction
	/// of it to classify. Whether the channel may still produce one is the liveness check's
	/// question, which keeps the facts for as long as the channel is live.
	fn funding_spends_settled(
		&self, facts: &ChannelTxFacts, tip_height: u32, pending_txids: &HashSet<Txid>,
	) -> bool {
		let mut funding_vouts = facts.funding_vouts().peekable();
		if funding_vouts.peek().is_none() {
			return true;
		}

		let locked_wallet = self.inner.lock().expect("lock");
		funding_vouts.all(|vout| {
			let outpoint = OutPoint { txid: facts.txid, vout };
			locked_wallet.tx_graph().outspends(outpoint).iter().all(|spender| {
				// A spender still pending has yet to be told what it is, so the facts that would
				// tell it must stay. `get_tx` is canonical-only, so a spend that lost a conflict
				// is neither something to classify nor something to wait for.
				match locked_wallet.get_tx(*spender).map(|tx| tx.chain_position) {
					None => true,
					Some(ChainPosition::Confirmed { anchor, .. }) => {
						!pending_txids.contains(spender)
							&& tip_height
								>= anchor.block_id.height.saturating_add(2 * ANTI_REORG_DELAY)
					},
					Some(ChainPosition::Unconfirmed { .. }) => false,
				}
			})
		})
	}

	/// Every transaction the payment tracker still refers to: each entry's own
	/// transaction, the interactive-funding rounds it lists as candidates or as locked, and the
	/// conflicts wallet sync recorded against it.
	async fn tracked_txids(&self) -> HashSet<Txid> {
		let mut txids = HashSet::new();
		for entry in self.payment_stores.tracked_payments(|_| true).await {
			txids.extend(entry.txid);
			txids.extend(entry.candidates().iter().map(|candidate| candidate.txid));
			txids.extend(entry.conflicting_txids.iter().copied());
			txids.extend(entry.locked_rounds().iter().copied());
		}
		txids
	}

	/// The id to record a transaction under that the funding-status check found foreign to the
	/// funding record resolved for it as `resolved_id`: its own txid-derived id, or `None` when a
	/// funding record sits there already. A funding record wallet sync created for a round it
	/// could not attribute keeps the txid-derived id of that transaction, so a wallet event for it
	/// falls back to this id whenever the pending entry no longer maps it — which only happens
	/// once the negotiation settled and the entry was removed. The generic event handling must
	/// then skip its write: merging a wallet-view `Pending` payment into the settled record would
	/// resurrect it with figures the negotiation never reported. When `resolved_id` is the txid-derived
	/// id already, the funding-status check has read that record, and finding the transaction
	/// foreign to it is this very case; only a fallback from a different id needs a read.
	async fn foreign_transaction_payment_id(
		&self, resolved_id: PaymentId, txid: Txid,
	) -> Result<Option<PaymentId>, Error> {
		let fallback_id = PaymentId(txid.to_byte_array());
		if resolved_id == fallback_id {
			return Ok(None);
		}
		let has_funding_record =
			self.payment_stores.payment(&fallback_id).await?.is_some_and(|payment| {
				matches!(
					payment.kind,
					PaymentKind::Onchain {
						tx_type: Some(
							TransactionType::Funding { .. }
								| TransactionType::InteractiveFunding { .. }
						),
						..
					}
				)
			});
		Ok(if has_funding_record { None } else { Some(fallback_id) })
	}

	/// Fails a funding payment whose transaction has irrevocably lost a conflict: a transaction
	/// outside the record's candidate history — e.g. a channel close double-spending a pending
	/// splice's shared input — has confirmed through [`ANTI_REORG_DELAY`], and a transaction
	/// confirmed that deep spends an input of the record's transaction and of every candidate.
	/// Returns whether the payment is failed with its pending entry gone, whether this pass
	/// failed it or finished an earlier pass's interrupted entry removal; either way it has no
	/// transaction left to rebroadcast, and the record drops out of the tip-change pass.
	///
	/// Only funding-classified records are considered: nothing re-submits a replaced funding
	/// transaction under the same record (an RBF round is a new candidate), so a foreign conflict
	/// confirmed to that depth is final for them. Whether a round can still confirm depends on its
	/// own inputs, because the conflict may have double-spent only one round of the negotiation: as
	/// long as some candidate — any recorded round, or the record's own transaction should wallet
	/// sync have rotated it to an unrecorded one — can still confirm, the record must stay pending.
	/// Whether a round is still canonical does not answer that: BDK also drops a round from the
	/// canonical set when the mempool evicts it, and an evicted round can be rebroadcast and
	/// confirm. Nor does a round's absence from the wallet's transaction graph: the graph learns a
	/// transaction from wallet sync alone, and the counterparty has the same signed round and may
	/// broadcast it, so a round the wallet never saw is not counted as one that cannot confirm.
	///
	/// `payment` and `record` are the entry and its record as the tip pass listed them; the
	/// decision is made from both as read again under the lock.
	async fn fail_funding_payment_lost_to_conflict(
		&self, payment: &TrackedOnchainPayment, record: &PaymentDetails, tip_height: u32,
	) -> Result<bool, Error> {
		let payment_id = match record.kind {
			PaymentKind::Onchain {
				status: ConfirmationStatus::Unconfirmed,
				tx_type:
					Some(
						TransactionType::Funding { .. }
						| TransactionType::InteractiveFunding { .. },
					),
				..
			} => record.id,
			_ => return Ok(false),
		};
		if payment.conflicting_txids.is_empty() {
			return Ok(false);
		}

		// Serialize with the funding-record writers, which extend the candidate history: the
		// decision below must see that history in its settled form, and holding the lock keeps a
		// concurrent write from resurrecting the entry removed at the end.
		let stores = self.payment_stores.lock().await;

		// Re-read the entry under the lock; the listing snapshot may predate a record write.
		let entry = match stores.tracked_payment(&payment_id).await? {
			Some(entry) => entry,
			None => return Ok(false),
		};

		// The failure below writes the record first and removes the entry second, so a crash in
		// between leaves a `Failed` record with a lingering entry. Finish that removal from the
		// record's status rather than by asking again whether the rounds can confirm: the failure
		// is already recorded, and the graph may no longer contain the round that caused it.
		let details = match stores.payment(&payment_id).await? {
			Some(PaymentDetails { status: PaymentStatus::Failed, .. }) => {
				stores.remove_tracked_payment(&payment_id).await?;
				log_info!(
					self.logger,
					"Removed the lingering entry of failed funding payment {}",
					payment_id,
				);
				return Ok(true);
			},
			Some(details) if details.status == PaymentStatus::Pending => details,
			_ => return Ok(false),
		};
		let (conflicting_txids, candidates) = (&entry.conflicting_txids, entry.candidates());
		let record_txid = match details.kind {
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type:
					Some(
						TransactionType::Funding { .. }
						| TransactionType::InteractiveFunding { .. },
					),
			} => txid,
			_ => return Ok(false),
		};

		let foreign_conflicts: Vec<Txid> = conflicting_txids
			.iter()
			.copied()
			.filter(|conflict| *conflict != record_txid && entry.candidate(*conflict).is_none())
			.collect();
		if foreign_conflicts.is_empty() {
			return Ok(false);
		}

		let lost = {
			let locked_wallet = self.inner.lock().expect("lock");
			let confirmed_to_depth =
				|txid: Txid| match locked_wallet.get_tx(txid).map(|tx| tx.chain_position) {
					Some(ChainPosition::Confirmed { anchor, .. }) => {
						tip_height >= anchor.block_id.height + ANTI_REORG_DELAY - 1
					},
					_ => false,
				};
			// A round can no longer confirm once a transaction confirmed to depth spends one of
			// its inputs. The graph keeps evicted transactions, so the same test applies to an
			// evicted round. A round the wallet never saw counts as one that can still confirm:
			// the graph learns a transaction from wallet sync alone, and the counterparty has
			// the same signed round and may broadcast it.
			let graph = locked_wallet.tx_graph();
			let cannot_confirm = |txid: Txid| match graph.get_tx(txid) {
				Some(tx) => {
					graph.direct_conflicts(&tx).any(|(_, spender)| confirmed_to_depth(spender))
				},
				None => false,
			};
			cannot_confirm(record_txid)
				&& candidates.iter().all(|c| cannot_confirm(c.txid))
				&& foreign_conflicts.iter().any(|conflict| confirmed_to_depth(*conflict))
		};
		if !lost {
			return Ok(false);
		}

		let outcome =
			self.fail_unconfirmed_funding_payment_locked(&stores, payment_id, record_txid).await?;
		match outcome {
			FundingPaymentFailure::Failed => {
				log_info!(
					self.logger,
					"Failed funding payment {}: transaction {} lost to a conflicting transaction confirmed beyond the reorg depth",
					payment_id,
					record_txid,
				);
			},
			// A lingering entry was removed above, before the rounds were checked.
			FundingPaymentFailure::EntryRemoved | FundingPaymentFailure::MovedOn => {},
		}
		Ok(outcome != FundingPaymentFailure::MovedOn)
	}

	/// Fails the funding payment `payment_id` while its record still waits on the unconfirmed
	/// funding transaction `record_txid`, and removes its pending entry, reporting what it did. As
	/// with graduation, the decision is made from the live record and only the status is written.
	/// A record already `Failed` — a prior pass whose entry removal was lost to a crash — still
	/// matches, no-ops the update, and gets its lingering entry removed.
	async fn fail_unconfirmed_funding_payment_locked(
		&self, stores: &PaymentStoresGuard<'_>, payment_id: PaymentId, record_txid: Txid,
	) -> Result<FundingPaymentFailure, Error> {
		let mut outcome = FundingPaymentFailure::MovedOn;
		stores
			.mutate_payment(&payment_id, |existing| {
				let current = existing?;
				match current.kind {
					PaymentKind::Onchain {
						txid,
						status: ConfirmationStatus::Unconfirmed,
						tx_type:
							Some(
								TransactionType::Funding { .. }
								| TransactionType::InteractiveFunding { .. },
							),
					} if txid == record_txid => {
						let mut update = PaymentDetailsUpdate::new(payment_id);
						update.status = Some(PaymentStatus::Failed);
						let mut updated = current.clone();
						if updated.update(update) {
							outcome = FundingPaymentFailure::Failed;
							Some(updated)
						} else {
							outcome = FundingPaymentFailure::EntryRemoved;
							None
						}
					},
					_ => None,
				}
			})
			.await?;
		if outcome != FundingPaymentFailure::MovedOn {
			stores.remove_tracked_payment(&payment_id).await?;
		}
		Ok(outcome)
	}

	/// Resolves the funding payments of the closed channel `channel_id`, whose monitor settled on
	/// and still watches `tracked_rounds` (as [`closed_channel_tracked_rounds`] lists them): a
	/// round that was never broadcast is dropped from its record, as
	/// [`Self::drop_abandoned_splice_rounds`] does, and every payment left waiting on an
	/// unconfirmed splice round with no round of ours among `tracked_rounds`, and none LDK
	/// promoted to the channel's funding before, is failed. The monitor watches every pending
	/// round of ours that can still confirm, and a round that was the funding once — a zero-conf
	/// splice locks before its transaction confirms — can confirm still, every later splice
	/// building on it, so such a payment waits for a transaction that cannot.
	///
	/// In the usual order the monitor still watches every pending round when the channel closes,
	/// and the `DiscardFunding` events it queues once the close matures find the channel no longer
	/// listed and resolve the payments the same way, by the rounds the monitor watches then. The
	/// order flips when one sync delivers the close and its maturity while the background
	/// processor is between the channel manager's event pass and the chain monitor's: the
	/// monitor's events then find the channel still listed, and an event for a listed channel
	/// resolves no payment — the promotion of a sibling round does, when there is one, and here
	/// there is none. This settles what those events left behind.
	pub(crate) async fn resolve_closed_channel_splice_rounds(
		&self, channel_id: ChannelId, tracked_rounds: &[Txid],
	) -> Result<(), Error> {
		// Serialize with the other funding-record writers, which all hold this lock from their
		// reads through their last write.
		let stores = self.payment_stores.lock().await;
		self.resolve_closed_channel_splice_rounds_locked(&stores, channel_id, tracked_rounds).await
	}

	/// [`Self::resolve_closed_channel_splice_rounds`] for a caller already holding the
	/// funding-record writers' lock.
	async fn resolve_closed_channel_splice_rounds_locked(
		&self, stores: &PaymentStoresGuard<'_>, channel_id: ChannelId, tracked_rounds: &[Txid],
	) -> Result<(), Error> {
		self.drop_abandoned_splice_rounds_locked(stores, channel_id, tracked_rounds).await?;
		self.fail_funding_payments_without_tracked_round_locked(
			stores,
			channel_id,
			tracked_rounds,
			FundingResolution::Close,
		)
		.await?;
		// Logged whatever the two passes found: a payment graduated by a sync running alongside
		// leaves them nothing to log, and the decision should still show.
		log_debug!(
			self.logger,
			"Resolved the funding payments of channel {} after its close by the {} round(s) its \
			monitor watches",
			channel_id,
			tracked_rounds.len(),
		);
		Ok(())
	}

	/// Fails every funding payment of `channel_id` still waiting on an unconfirmed splice round
	/// while its record lists no round of ours that is among `tracked_rounds` or was promoted to
	/// the channel's funding (see [`Self::resolve_promoted_splice_round`]), removing its pending
	/// entry; a payment with such a round is left as it is. The rounds of ours are the candidates
	/// recorded with a stake, and the record's own transaction only when the candidates do not list
	/// it, as for a record from before candidates were tracked: a recorded candidate counts by its
	/// stake alone, whichever round the record points at. A payment that moved on — its round
	/// confirmed, or it was failed already — is not touched beyond the entry a failure cut short
	/// left behind. An entry without a record yet — wallet sync never observed a transaction of its
	/// splice — is failed on the same terms, under a record written for it then from the share of
	/// its newest round of ours the signing recorded, and removed; it is removed without one when
	/// that round moved no wallet funds and so has no share on record. `resolution` is the occasion
	/// the log lines report.
	async fn fail_funding_payments_without_tracked_round_locked(
		&self, stores: &PaymentStoresGuard<'_>, channel_id: ChannelId, tracked_rounds: &[Txid],
		resolution: FundingResolution,
	) -> Result<(), Error> {
		let occasion = match resolution {
			FundingResolution::Close => format!("of closed channel {}", channel_id),
			FundingResolution::Promotion(promoted) => {
				format!("of channel {} once splice round {} locked", channel_id, promoted)
			},
		};
		let entries = stores.tracked_payments(|entry| tracks_channel(entry, channel_id)).await;
		for entry in entries {
			let details = match entry.txid {
				Some(_) => match stores.payment(&entry.id()).await? {
					Some(details) => details,
					None => {
						log_debug!(
							self.logger,
							"Funding payment {} {} has no record: leaving its entry as it is",
							entry.id(),
							occasion,
						);
						continue;
					},
				},
				// An entry with no payment record yet — wallet sync has not observed a
				// transaction of this splice — has no payment to fail. The drop pass has taken
				// back its rounds that were never broadcast, so the rounds left are ones LDK
				// released: the entry lists no round of ours that is tracked or locked, so its
				// rounds cannot confirm anymore. The attempt is failed under a record written for
				// it now, from the share of its newest round of ours the signing recorded, so
				// that it shows in the payment list as one wallet sync had observed would; the
				// entry has no further round to track and goes.
				None => {
					let payment_id = entry.id();
					let rounds_of_ours: Vec<Txid> = entry
						.candidates()
						.iter()
						.filter(|candidate| candidate.amount_msat.is_some())
						.map(|candidate| candidate.txid)
						.collect();
					if let Some(kept) = rounds_of_ours.iter().find(|txid| {
						tracked_rounds.contains(txid) || entry.locked_rounds().contains(txid)
					}) {
						log_info!(
							self.logger,
							"Splice round {} of ours can still confirm: keeping the entry of unobserved funding payment {} {}",
							kept,
							payment_id,
							occasion,
						);
						continue;
					}
					// The share of the newest round of ours, as the signing recorded it. A round of
					// ours may have none on record: the signing records nothing for a round that
					// moves no wallet funds (`interactive_funding_figures`), such as a splice-out to
					// an external address, yet a later round signed with it in the history lists it
					// as ours by its contribution, and the drop of that later round leaves it the
					// newest. Such a round was never a payment of the wallet's, so there is nothing
					// to fail: the entry goes without a record. A failed read is no answer about
					// the round, and fails the pass for the event to be replayed.
					let newest_round = rounds_of_ours.last().copied();
					let figures = match newest_round {
						Some(txid) => self
							.channel_tx_facts_store
							.get(&txid)
							.await?
							.and_then(|facts| facts.local_figures),
						None => None,
					};
					let (Some(newest_round), Some(figures)) = (newest_round, figures) else {
						stores.remove_tracked_payment(&payment_id).await?;
						log_info!(
							self.logger,
							"Removed the entry of unobserved funding payment {} {} without a record: no round of ours with a share on record",
							payment_id,
							occasion,
						);
						continue;
					};
					let failed = PaymentDetails::new(
						payment_id,
						PaymentKind::Onchain {
							txid: newest_round,
							status: ConfirmationStatus::Unconfirmed,
							tx_type: Some(TransactionType::InteractiveFunding {
								channels: entry.funding_channels().to_vec(),
							}),
						},
						figures.amount_msat,
						figures.fee_paid_msat,
						figures.direction,
						PaymentStatus::Failed,
					);
					stores.insert_or_update_payment(failed).await?;
					stores.remove_tracked_payment(&payment_id).await?;
					log_info!(
						self.logger,
						"Failed unobserved funding payment {} {} under splice round {}: no round of ours can confirm",
						payment_id,
						occasion,
						newest_round,
					);
					continue;
				},
			};
			let payment_id = details.id;
			let record_txid = match &details.kind {
				PaymentKind::Onchain {
					txid,
					status: ConfirmationStatus::Unconfirmed,
					tx_type: Some(TransactionType::InteractiveFunding { .. }),
				} => *txid,
				_ => {
					log_debug!(
						self.logger,
						"Funding payment {} {} no longer waits on an unconfirmed round",
						payment_id,
						occasion,
					);
					continue;
				},
			};
			// Wallet sync moves the record onto whichever of its candidates it sees, ours or not,
			// so a recorded candidate counts by its stake alone; the record's transaction counts
			// only where the candidates do not list it.
			let recorded_round = entry.candidate(record_txid).is_none().then_some(record_txid);
			let mut rounds_of_ours = entry
				.candidates()
				.iter()
				.filter(|candidate| candidate.amount_msat.is_some())
				.map(|candidate| candidate.txid)
				.chain(recorded_round);
			if let Some(kept) = rounds_of_ours
				.find(|txid| tracked_rounds.contains(txid) || entry.locked_rounds().contains(txid))
			{
				log_info!(
					self.logger,
					"Splice round {} of ours can still confirm: keeping funding payment {} {}",
					kept,
					payment_id,
					occasion,
				);
				continue;
			}
			match self
				.fail_unconfirmed_funding_payment_locked(stores, payment_id, record_txid)
				.await?
			{
				FundingPaymentFailure::Failed => {
					log_info!(
						self.logger,
						"Failed funding payment {} {}: no round of ours can confirm",
						payment_id,
						occasion,
					);
				},
				FundingPaymentFailure::EntryRemoved => {
					log_info!(
						self.logger,
						"Removed the lingering entry of failed funding payment {} {}",
						payment_id,
						occasion,
					);
				},
				FundingPaymentFailure::MovedOn => {
					log_warn!(
						self.logger,
						"Funding payment {} {} moved on from transaction {}: leaving it as it is",
						payment_id,
						occasion,
						record_txid,
					);
				},
			}
		}
		Ok(())
	}

	/// Resolves what LDK's promotion of the splice round `promoted` to the funding of `channel_id`,
	/// as its `ChannelReady` reports, means for the channel's funding payments. `tracked_rounds`
	/// lists the rounds LDK still tracks for the channel once promoted, as
	/// [`tracked_splice_rounds`] does — the promoted round alone, unless a contribution queued
	/// behind it was negotiated already — or is `None` for a channel the manager no longer lists,
	/// whose close settles its payments.
	///
	/// The promotion is recorded first, in the funding payment whose record lists the round. A
	/// zero-conf splice is promoted as soon as `splice_locked` is exchanged, before its transaction
	/// confirms, and every later splice builds on it, so the round can still confirm once the
	/// channel's funding has moved on from it and once the channel has closed — when neither the
	/// channel manager lists it nor the monitor watches it anymore — and its payment is kept then.
	/// The promotion is not recorded for a round absent from every funding payment's record — this
	/// node did not contribute to it, or its record graduated already — nor for one recorded as
	/// promoted already (a replayed event).
	///
	/// LDK discards the round's siblings as it promotes the round, queuing a `DiscardFunding` for
	/// each contribution of ours it returns — one that refers to the contribution, not the round —
	/// so the channel's other payments are resolved here, from the rounds LDK still tracks: a
	/// round that was never broadcast is dropped from its record, as
	/// [`Self::drop_abandoned_splice_rounds`] does, and every payment left waiting on an
	/// unconfirmed round with no round of ours among `tracked_rounds` and none promoted before is
	/// failed: a round this node did not contribute to has locked, so our rounds cannot
	/// confirm anymore. A replayed event finds the promoted round recorded and keeps its payment
	/// whatever LDK tracks by then.
	pub(crate) async fn resolve_promoted_splice_round(
		&self, channel_id: ChannelId, promoted: Txid, tracked_rounds: Option<&[Txid]>,
	) -> Result<(), Error> {
		// Serialize with the other funding-record writers, which all hold this lock from their
		// reads through their last write.
		let stores = self.payment_stores.lock().await;
		self.record_locked_splice_round_locked(&stores, channel_id, promoted).await?;
		let tracked_rounds = match tracked_rounds {
			Some(tracked_rounds) => tracked_rounds,
			None => {
				log_debug!(
					self.logger,
					"Channel {} is no longer listed as splice round {} locks: leaving its funding \
					payments to its close",
					channel_id,
					promoted,
				);
				return Ok(());
			},
		};
		// The drop goes first: a round nothing broadcast is taken back rather than failed, and
		// the payment recorded for it alone goes with it.
		self.drop_abandoned_splice_rounds_locked(&stores, channel_id, tracked_rounds).await?;
		self.fail_funding_payments_without_tracked_round_locked(
			&stores,
			channel_id,
			tracked_rounds,
			FundingResolution::Promotion(promoted),
		)
		.await?;
		log_debug!(
			self.logger,
			"Resolved the funding payments of channel {} as splice round {} locked, by the {} \
			round(s) LDK tracks",
			channel_id,
			promoted,
			tracked_rounds.len(),
		);
		Ok(())
	}

	/// Records that LDK promoted the splice round `txid` to the funding of `channel_id` in the
	/// funding payment whose record lists the round, for a caller holding the funding-record
	/// writers' lock (see [`Self::resolve_promoted_splice_round`]).
	async fn record_locked_splice_round_locked(
		&self, stores: &PaymentStoresGuard<'_>, channel_id: ChannelId, txid: Txid,
	) -> Result<(), Error> {
		let entries = stores
			.tracked_payments(|entry| {
				tracks_channel(entry, channel_id)
					&& entry.candidate(txid).is_some()
					&& !entry.locked_rounds().contains(&txid)
			})
			.await;
		for entry in entries {
			let payment_id = entry.id();
			stores
				.mutate_tracked_payment(&payment_id, |existing| {
					let mut entry = existing?.clone();
					entry.record_locked_round(txid).then_some(entry)
				})
				.await?;
			log_info!(
				self.logger,
				"Splice round {} of funding payment {} locked as the funding of channel {}",
				txid,
				payment_id,
				channel_id,
			);
		}
		Ok(())
	}

	pub(crate) async fn create_funding_transaction(
		&self, output_script: ScriptBuf, amount: Amount, confirmation_target: ConfirmationTarget,
		locktime: LockTime, fee_rate: Option<FeeRate>,
	) -> Result<Transaction, Error> {
		// Use the set fee_rate or default to fee estimation.
		let fee_rate =
			fee_rate.unwrap_or_else(|| self.fee_estimator.estimate_fee_rate(confirmation_target));
		let mut locked_persister = self.persister.lock().await;
		let (tx, change_set) = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			let mut tx_builder = locked_wallet.build_tx();
			tx_builder.add_recipient(output_script, amount).fee_rate(fee_rate).nlocktime(locktime);

			let mut psbt = match tx_builder.finish() {
				Ok(psbt) => {
					log_trace!(self.logger, "Created funding PSBT: {:?}", psbt);
					psbt
				},
				Err(err) => {
					log_error!(self.logger, "Failed to create funding transaction: {}", err);
					return Err(err.into());
				},
			};

			match locked_wallet.sign_with_signers(
				&mut psbt,
				&self.signers.each_ref(),
				SignOptions::default(),
			) {
				Ok(finalized) => {
					if !finalized {
						return Err(Error::OnchainTxCreationFailed);
					}
				},
				Err(err) => {
					log_error!(self.logger, "Failed to create funding transaction: {}", err);
					return Err(err.into());
				},
			}

			let tx = psbt.extract_tx().map_err(|e| {
				log_error!(self.logger, "Failed to extract transaction: {}", e);
				e
			})?;

			// See `unlock_unreferenced_outpoints` for what a lock is for and what returns it.
			//
			// A funding transaction an LSPS2 service withholds until its payment is claimed is
			// locked as well, and nothing reports it if the payment never is: its inputs then stay
			// locked for as long as the channel exists.
			for txin in &tx.input {
				locked_wallet.lock_outpoint(txin.previous_output);
			}

			(tx, locked_wallet.take_staged().unwrap_or_default())
		};
		let locked = tx.input.iter().map(|txin| txin.previous_output);
		self.persist_new_locks(&mut locked_persister, change_set, locked).await?;

		Ok(tx)
	}

	/// Returns a fresh address, served from the address pool so that external handouts consume
	/// the oldest revealed index first.
	///
	/// Allocating in reveal order keeps the window of revealed-but-unused scripts compact: as
	/// soon as a handed-out address is used on-chain, everything before it no longer counts
	/// towards a from-seed restore's full-scan stop gap. Minting a fresh index here instead
	/// would strand the pooled indices as an ever-growing unused tail in front of every address
	/// a restore must discover. The order has one exception: a handout that fails while a
	/// concurrent one proceeds can return its address to the pool below an index already handed
	/// out.
	///
	/// Unlike [`Wallet::pop_pooled_address`], this may wait on persistence, so the handout is
	/// made durable before the address is returned: the awaited refill rewrites the pool record
	/// (no longer containing the popped index) before topping the pool back up, so a restart
	/// never hands the returned address out again. On failure the address instead returns to
	/// the pool unhanded-out, with a compensating record write covering the case where the
	/// failed refill had already rewritten the record.
	pub(crate) async fn get_new_address(&self) -> Result<bitcoin::Address, Error> {
		let (index, address) = loop {
			if let Some(entry) = self.address_pool.lock().expect("lock").available.pop_front() {
				break entry;
			}
			// Another caller may pop what this refill publishes before the re-check, so loop
			// rather than assuming a successful refill leaves the pool non-empty.
			self.refill_address_pool().await?;
		};

		// Force the record rewrite: a failed handout's push-back can leave the pool over its
		// target size, and an early-returning refill would then leave the just-popped index
		// durably recorded, handing the address out again after a restart.
		match self.refill_address_pool_inner(true).await {
			Ok(()) => Ok(address),
			Err(e) => {
				// The address was never handed out, so return it for the next caller rather
				// than leaving its index revealed but unreachable. Reinsert by index:
				// concurrent failed handouts complete in pop order, so pushing to the front
				// would reverse their segment and let the next successful handout skip past a
				// lower index, stranding it behind a used address in a from-seed restore's scan.
				{
					let mut locked_pool = self.address_pool.lock().expect("lock");
					let position = locked_pool.available.partition_point(|(i, _)| *i < index);
					locked_pool.available.insert(position, (index, address));
				}
				// The refill may have failed after rewriting the record, which then durably
				// excludes the pushed-back index; rewrite it from the restored pool so a crash
				// before the next successful refill doesn't strand the index outside the pool.
				self.rewrite_pool_record().await;
				Err(e)
			},
		}
	}

	/// Returns an address whose reveal is already durably persisted, or `None` if the pool is
	/// exhausted.
	///
	/// This is safe to call from sync callbacks (e.g., [`SignerProvider`]) that LDK invokes on
	/// runtime worker threads while holding channel locks: it never waits on persistence, only
	/// popping from the pre-persisted pool and scheduling a background refill. Blocking such a
	/// callback on persistence can deadlock the runtime, as other tasks blocking synchronously on
	/// the same channel locks may capture the remaining workers, leaving none to drive the
	/// persistence future the callback would wait on.
	///
	/// Failing closed on an empty pool (rather than revealing an unpersisted address) ensures we
	/// never hand out a script that would go unwatched if the node crashed before its reveal
	/// landed: incremental chain syncs only query scripts the persisted wallet has revealed.
	///
	/// The handout itself is not persisted: if the node restarts before the refill scheduled here
	/// rewrites the pool record, the popped address may be handed out again after the restart.
	/// Its reveal is durable either way, so the script always stays watched — the cost is bounded
	/// address reuse, not fund visibility.
	pub(crate) fn pop_pooled_address(self: &Arc<Self>) -> Option<bitcoin::Address> {
		let popped = self.address_pool.lock().expect("lock").available.pop_front();

		// Spawning cancellable lets shutdown abort an in-flight refill rather than wait on it.
		// Aborting mid-refill (or dropping a refill spawned during shutdown) is safe: the reveals
		// are staged with the persister in the same critical section that takes them from the
		// wallet, and nothing is published whose persistence the refill did not see complete.
		let wallet = Arc::clone(self);
		self.runtime.spawn_cancellable_background_task(async move {
			if let Err(e) = wallet.refill_address_pool().await {
				log_error!(wallet.logger, "Failed to refill the address pool: {}", e);
			}
		});

		popped.map(|(_, address)| address)
	}

	/// Tops the address pool up to [`ADDRESS_POOL_TARGET_SIZE`], publishing newly revealed
	/// addresses only after their reveal has been durably persisted.
	pub(crate) async fn refill_address_pool(&self) -> Result<(), Error> {
		self.refill_address_pool_inner(false).await
	}

	/// [`Wallet::refill_address_pool`], where `force_record_rewrite` makes the pool-record
	/// rewrite unconditional: a pool at or over its target size otherwise skips it, which after
	/// a pop would leave the popped index in the record.
	async fn refill_address_pool_inner(&self, force_record_rewrite: bool) -> Result<(), Error> {
		let _refill_guard = self.address_pool_refill_lock.lock().await;

		if !force_record_rewrite {
			let locked_pool = self.address_pool.lock().expect("lock");
			if locked_pool.unpublished.is_empty()
				&& locked_pool.available.len() >= ADDRESS_POOL_TARGET_SIZE
			{
				return Ok(());
			}
		}

		let mut locked_persister = self.persister.lock().await;
		let indices = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			let mut locked_pool = self.address_pool.lock().expect("lock");
			let needed = ADDRESS_POOL_TARGET_SIZE
				.saturating_sub(locked_pool.available.len() + locked_pool.unpublished.len());
			for _ in 0..needed {
				let address_info = locked_wallet.reveal_next_address(KeychainKind::External);
				locked_pool.unpublished.push((address_info.index, address_info.address));
			}
			// Hand the reveals straight to the persister: this refill may run as a task the
			// runtime aborts at shutdown, and holding the taken change set across an await
			// would lose the reveals if the abort lands there — a later refill run would then
			// publish addresses no persisted wallet state covers.
			locked_persister.stage(locked_wallet.take_staged().unwrap_or_default());
			locked_pool
				.available
				.iter()
				.chain(locked_pool.unpublished.iter())
				.map(|(index, _)| *index)
				.collect::<Vec<u32>>()
		};

		// Persist the pool record before the reveals. A crash between the two writes then leaves
		// record entries the persisted wallet doesn't cover, which reloading drops and the next
		// refill re-derives to the same indices — rather than durably revealed indices missing
		// from the record, which no path would ever pool or hand out again (burning them).
		// Writing the record first also drops popped indices from it as early as possible,
		// narrowing the restart window in which a handed-out address is handed out again.
		// Skip the reveal flush when the record write fails: reveals made durable without
		// record coverage would, after a crash, be indices no path ever pools or hands out
		// again — permanently skipped in the keychain, widening the gap a restore from seed
		// must scan across. Retained in the persister instead, they either flush with a later
		// persist call or die with the process, in which case the next run re-derives the same
		// indices. (An unrelated persist call can still flush them before the record retry
		// succeeds, so the window is narrowed, not closed.)
		locked_persister.persist_address_pool(indices).await.map_err(|e| {
			log_error!(self.logger, "Failed to persist address pool: {}", e);
			Error::PersistenceFailed
		})?;
		// On failure the reveals stay in `unpublished` (never handed out) and the persister
		// retains the change set, so the next refill run retries both.
		locked_persister.persist_staged().await.map_err(|e| {
			log_error!(self.logger, "Failed to persist wallet: {}", e);
			Error::PersistenceFailed
		})?;

		// Both writes are durable, so the addresses may be handed out.
		let mut locked_pool = self.address_pool.lock().expect("lock");
		let unpublished = core::mem::take(&mut locked_pool.unpublished);
		locked_pool.available.extend(unpublished);
		Ok(())
	}

	/// Best-effort rewrite of the pool record from the pool's current contents, used to
	/// re-include a pushed-back index whose handout's record write succeeded before the handout
	/// failed. Failures are only logged: the pool still covers the index in memory and the next
	/// successful refill rewrites the record anyway, so only a crash before then strands the
	/// index outside the pool.
	async fn rewrite_pool_record(&self) {
		let mut locked_persister = self.persister.lock().await;
		let indices: Vec<u32> = {
			let locked_pool = self.address_pool.lock().expect("lock");
			locked_pool
				.available
				.iter()
				.chain(locked_pool.unpublished.iter())
				.map(|(index, _)| *index)
				.collect()
		};
		let _ = locked_persister.persist_address_pool(indices).await;
	}

	/// Returns the lowest-index internal address that no transaction known to the wallet pays,
	/// revealing a fresh one only once every revealed address is used. Calling this repeatedly
	/// returns the same address until a transaction paying it reaches the wallet or
	/// [`Self::reserve_internal_address`] marks it used.
	pub(crate) async fn next_unused_internal_address(&self) -> Result<bitcoin::Address, Error> {
		self.next_unused_internal_address_inner(false).await
	}

	/// Like [`Self::next_unused_internal_address`], but also marks the returned address used, so
	/// that neither method hands it out again while the transaction paying it is still being built
	/// or negotiated. The mark is held in memory only and is derived again from the wallet's
	/// transactions after a restart; [`Self::release_outputs`] clears it if the transaction is
	/// abandoned.
	pub(crate) async fn reserve_internal_address(&self) -> Result<bitcoin::Address, Error> {
		self.next_unused_internal_address_inner(true).await
	}

	async fn next_unused_internal_address_inner(
		&self, mark_used: bool,
	) -> Result<bitcoin::Address, Error> {
		let mut locked_persister = self.persister.lock().await;
		let (address_info, change_set) = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			let address_info = locked_wallet.next_unused_address(KeychainKind::Internal);
			if mark_used {
				locked_wallet.mark_used(KeychainKind::Internal, address_info.index);
			}
			(address_info, locked_wallet.take_staged().unwrap_or_default())
		};
		locked_persister.persist_changeset(change_set).await.map_err(|e| {
			log_error!(self.logger, "Failed to persist wallet: {}", e);
			Error::PersistenceFailed
		})?;
		Ok(address_info.address)
	}

	/// Frees the wallet addresses paid by `outputs` for reuse, for a transaction that will not be
	/// made after all.
	pub(crate) async fn release_outputs(&self, outputs: Vec<TxOut>) -> Result<(), Error> {
		self.release_inputs_and_outputs(Vec::new(), outputs).await
	}

	/// Locks `outpoints` against selection for another transaction, for inputs chosen without
	/// [`Self::select_confirmed_utxos`].
	pub(crate) async fn lock_outpoints(&self, outpoints: Vec<OutPoint>) -> Result<(), Error> {
		let mut locked_persister = self.persister.lock().await;
		let (newly_locked, change_set) = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			// A fee bump of a splice carries the inputs of the round it replaces, which hold
			// that round's locks already.
			let newly_locked: Vec<OutPoint> = outpoints
				.into_iter()
				.filter(|outpoint| !locked_wallet.is_outpoint_locked(*outpoint))
				.collect();
			for outpoint in &newly_locked {
				locked_wallet.lock_outpoint(*outpoint);
			}
			(newly_locked, locked_wallet.take_staged().unwrap_or_default())
		};
		self.persist_new_locks(&mut locked_persister, change_set, newly_locked.into_iter()).await
	}

	/// Persists a change set that locks `newly_locked`. If that fails the caller does not hand
	/// out what the locks were taken for, and nothing would ever return them, so they are dropped.
	async fn persist_new_locks(
		&self, persister: &mut KVStoreWalletPersister, change_set: bdk_wallet::ChangeSet,
		newly_locked: impl Iterator<Item = OutPoint>,
	) -> Result<(), Error> {
		persister.persist_changeset(change_set).await.map_err(|e| {
			log_error!(self.logger, "Failed to persist wallet: {}", e);
			let mut locked_wallet = self.inner.lock().expect("lock");
			for outpoint in newly_locked {
				locked_wallet.unlock_outpoint(outpoint);
			}
			Error::PersistenceFailed
		})
	}

	/// Returns what the wallet held for a transaction that will not be made after all: unlocks
	/// `inputs` and frees the wallet addresses paid by `outputs` for reuse.
	pub(crate) async fn release_inputs_and_outputs(
		&self, inputs: Vec<OutPoint>, outputs: Vec<TxOut>,
	) -> Result<(), Error> {
		let mut locked_persister = self.persister.lock().await;
		let change_set = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			for outpoint in inputs {
				locked_wallet.unlock_outpoint(outpoint);
			}
			for txout in outputs {
				if let Some((keychain, index)) =
					locked_wallet.derivation_of_spk(txout.script_pubkey)
				{
					// This mirrors the removed BDK helper: it only frees superficial usage marks.
					locked_wallet.unmark_used(keychain, index);
				}
			}
			locked_wallet.take_staged().unwrap_or_default()
		};
		locked_persister.persist_changeset(change_set).await.map_err(|e| {
			log_error!(self.logger, "Failed to persist wallet: {}", e);
			Error::PersistenceFailed
		})?;

		Ok(())
	}

	pub(crate) fn get_balances(
		&self, total_anchor_channels_reserve_sats: u64,
	) -> Result<(u64, u64), Error> {
		let locked_wallet = self.inner.lock().expect("lock");
		let balances = self.get_balances_inner(&locked_wallet, total_anchor_channels_reserve_sats);
		#[cfg(debug_assertions)]
		let has_confirmed_funds = locked_wallet.balance().confirmed != Amount::ZERO;
		drop(locked_wallet);

		// Make sure `list_confirmed_utxos` returns at least one `Utxo` we could use to spend/bump
		// Anchors if we have any confirmed amounts.
		#[cfg(debug_assertions)]
		if has_confirmed_funds {
			debug_assert!(
				self.list_confirmed_utxos_inner().map_or(false, |v| !v.is_empty()),
				"Confirmed amounts should always be available for Anchor spending"
			);
		}

		balances
	}

	fn get_balances_inner(
		&self, wallet: &PersistedWallet<KVStoreWalletPersister>,
		total_anchor_channels_reserve_sats: u64,
	) -> Result<(u64, u64), Error> {
		let balance = wallet.balance();
		// Locked outputs still belong to the wallet, but are promised to a pending funding. Only
		// those the trusted spendable balance counts are taken off it: confirmed outputs, and
		// unconfirmed change.
		let locked_amount_sats: u64 = wallet
			.list_locked_unspent()
			.filter_map(|outpoint| wallet.get_utxo(outpoint))
			.filter(|utxo| {
				utxo.chain_position.is_confirmed() || utxo.keychain == KeychainKind::Internal
			})
			.map(|utxo| utxo.txout.value.to_sat())
			.sum();
		let (total, spendable) = (
			balance.total().to_sat(),
			balance
				.trusted_spendable()
				.to_sat()
				.saturating_sub(total_anchor_channels_reserve_sats)
				.saturating_sub(locked_amount_sats),
		);

		Ok((total, spendable))
	}

	pub(crate) fn get_spendable_amount_sats(
		&self, total_anchor_channels_reserve_sats: u64,
	) -> Result<u64, Error> {
		self.get_balances(total_anchor_channels_reserve_sats).map(|(_, s)| s)
	}

	/// Returns the value of our confirmed outputs that are neither spent nor locked for a pending
	/// funding transaction.
	///
	/// Unlike [`Self::get_spendable_amount_sats`], this leaves out unconfirmed change. A pending
	/// splice's change is only counted there once wallet sync has seen its transaction, while its
	/// inputs are locked from the start.
	pub(crate) fn get_confirmed_unlocked_amount_sats(&self) -> u64 {
		let locked_wallet = self.inner.lock().expect("lock");
		locked_wallet
			.list_unspent()
			.filter(|utxo| {
				utxo.chain_position.is_confirmed()
					&& !locked_wallet.is_outpoint_locked(utxo.outpoint)
			})
			.map(|utxo| utxo.txout.value.to_sat())
			.sum()
	}

	fn build_drain_psbt(
		&self, locked_wallet: &mut PersistedWallet<KVStoreWalletPersister>,
		drain_script: ScriptBuf, cur_anchor_reserve_sats: u64, fee_rate: FeeRate,
	) -> Result<Psbt, Error> {
		let anchor_address = if cur_anchor_reserve_sats > DUST_LIMIT_SATS {
			Some(locked_wallet.peek_address(KeychainKind::Internal, 0))
		} else {
			None
		};

		let mut tx_builder = locked_wallet.build_tx();
		tx_builder.drain_wallet().drain_to(drain_script).fee_rate(fee_rate);

		if let Some(address_info) = anchor_address {
			tx_builder.add_recipient(
				address_info.address.script_pubkey(),
				Amount::from_sat(cur_anchor_reserve_sats),
			);
		}

		let psbt = tx_builder.finish().map_err(|err| {
			log_error!(self.logger, "Failed to create temporary drain transaction: {err}");
			err
		})?;

		Ok(psbt)
	}

	/// Builds a temporary drain transaction and returns the maximum amount that would be sent to
	/// the drain output, along with the PSBT for further inspection.
	///
	/// The returned PSBT needs no cleanup. Draining to a fixed script means BDK neither reserves a
	/// change address nor locks inputs for it. Cancelling it via `release_outputs` would instead
	/// clear the usage mark on the anchor reserve placeholder address, which a pending transaction
	/// may have reserved as its change address.
	fn get_max_drain_amount(
		&self, locked_wallet: &mut PersistedWallet<KVStoreWalletPersister>,
		drain_script: ScriptBuf, cur_anchor_reserve_sats: u64, fee_rate: FeeRate,
	) -> Result<(u64, Psbt), Error> {
		let spendable_amount_sats = self
			.get_balances_inner(&locked_wallet, cur_anchor_reserve_sats)
			.map(|(_, s)| s)
			.unwrap_or(0);

		if spendable_amount_sats == 0 {
			log_error!(
				self.logger,
				"Unable to determine max amount: no spendable funds available."
			);
			return Err(Error::InsufficientFunds);
		}

		let tmp_psbt = self.build_drain_psbt(
			locked_wallet,
			drain_script.clone(),
			cur_anchor_reserve_sats,
			fee_rate,
		)?;

		let drain_output_value = tmp_psbt
			.unsigned_tx
			.output
			.iter()
			.find(|o| o.script_pubkey == drain_script)
			.map(|o| o.value)
			.ok_or_else(|| {
				log_error!(self.logger, "Failed to find drain output in temporary transaction");
				Error::InsufficientFunds
			})?;

		let max_amount = drain_output_value.to_sat();

		if max_amount < DUST_LIMIT_SATS {
			log_error!(
				self.logger,
				"Unable to proceed: available funds would be consumed entirely by fees. \
				Available: {spendable_amount_sats}sats, drain output: {}sats.",
				drain_output_value.to_sat(),
			);
			return Err(Error::InsufficientFunds);
		}

		Ok((max_amount, tmp_psbt))
	}

	/// Returns the maximum amount available for funding a channel, accounting for on-chain fees
	/// and anchor reserves.
	pub(crate) fn get_max_funding_amount(
		&self, cur_anchor_reserve_sats: u64, fee_rate: FeeRate,
	) -> Result<u64, Error> {
		let mut locked_wallet = self.inner.lock().expect("lock");

		// Use a dummy P2WSH script (34 bytes) to match the size of a real funding output.
		let dummy_p2wsh_script = ScriptBuf::new().to_p2wsh();

		let (max_amount, _) = self.get_max_drain_amount(
			&mut locked_wallet,
			dummy_p2wsh_script,
			cur_anchor_reserve_sats,
			fee_rate,
		)?;

		Ok(max_amount)
	}

	/// Returns the wallet's confirmed UTXOs as inputs for a funding contribution that spends them
	/// in full, e.g. when splicing all on-chain funds into a channel. Like coin selection, this
	/// excludes unconfirmed outputs and immature coinbase outputs.
	pub(crate) fn list_confirmed_funding_inputs(&self) -> Result<Vec<ConfirmedUtxo>, Error> {
		let locked_wallet = self.inner.lock().expect("lock");

		debug_assert!(matches!(
			locked_wallet.public_descriptor(KeychainKind::External),
			ExtendedDescriptor::Wpkh(_)
		));
		debug_assert!(matches!(
			locked_wallet.public_descriptor(KeychainKind::Internal),
			ExtendedDescriptor::Wpkh(_)
		));

		let tip_height = locked_wallet.latest_checkpoint().height();
		let mut inputs = Vec::new();
		for utxo in locked_wallet.list_unspent() {
			if locked_wallet.is_outpoint_locked(utxo.outpoint) {
				continue;
			}
			let Some(confirmation_height) = utxo.chain_position.confirmation_height_upper_bound()
			else {
				continue;
			};

			let prevtx = locked_wallet
				.tx_details(utxo.outpoint.txid)
				.map(|tx_details| tx_details.tx.deref().clone())
				.ok_or_else(|| {
					log_error!(
						self.logger,
						"Failed to get previous transaction for {}",
						utxo.outpoint.txid
					);
					Error::WalletOperationFailed
				})?;

			if prevtx.is_coinbase()
				&& tip_height.saturating_sub(confirmation_height) + 1 < COINBASE_MATURITY
			{
				continue;
			}

			let input = ConfirmedUtxo::new_p2wpkh(prevtx, utxo.outpoint.vout).map_err(|()| {
				log_error!(
					self.logger,
					"Failed to use {} as a funding input: not a P2WPKH output",
					utxo.outpoint
				);
				Error::WalletOperationFailed
			})?;
			inputs.push(input);
		}

		Ok(inputs)
	}

	pub(crate) fn parse_and_validate_address(&self, address: &Address) -> Result<Address, Error> {
		Address::<NetworkUnchecked>::from_str(address.to_string().as_str())
			.map_err(|_| Error::InvalidAddress)?
			.require_network(self.config.network)
			.map_err(|_| Error::InvalidAddress)
	}

	pub(crate) async fn send_to_address(
		&self, address: &bitcoin::Address, send_amount: OnchainSendAmount,
		fee_rate: Option<FeeRate>,
	) -> Result<Txid, Error> {
		self.parse_and_validate_address(&address)?;

		// Use the set fee_rate or default to fee estimation.
		let confirmation_target = ConfirmationTarget::OnchainPayment;
		let fee_rate =
			fee_rate.unwrap_or_else(|| self.fee_estimator.estimate_fee_rate(confirmation_target));

		let mut locked_persister = self.persister.lock().await;
		let (tx, seen_at, events, change_set) = {
			let mut locked_wallet = self.inner.lock().expect("lock");

			// Prepare the tx_builder. We properly check the reserve requirements (again) further down.
			let tx_builder = match send_amount {
				OnchainSendAmount::ExactRetainingReserve { amount_sats, .. } => {
					let mut tx_builder = locked_wallet.build_tx();
					let amount = Amount::from_sat(amount_sats);
					tx_builder.add_recipient(address.script_pubkey(), amount).fee_rate(fee_rate);
					tx_builder
				},
				OnchainSendAmount::AllRetainingReserve { cur_anchor_reserve_sats }
					if cur_anchor_reserve_sats > DUST_LIMIT_SATS =>
				{
					let (max_amount, tmp_psbt) = self.get_max_drain_amount(
						&mut locked_wallet,
						address.script_pubkey(),
						cur_anchor_reserve_sats,
						fee_rate,
					)?;

					let estimated_tx_fee =
						locked_wallet.calculate_fee(&tmp_psbt.unsigned_tx).map_err(|e| {
							log_error!(
								self.logger,
								"Failed to calculate fee of temporary transaction: {}",
								e
							);
							e
						})?;

					let mut tx_builder = locked_wallet.build_tx();
					tx_builder
						.add_recipient(address.script_pubkey(), Amount::from_sat(max_amount))
						.fee_absolute(estimated_tx_fee);
					tx_builder
				},
				OnchainSendAmount::AllDrainingReserve
				| OnchainSendAmount::AllRetainingReserve { cur_anchor_reserve_sats: _ } => {
					let mut tx_builder = locked_wallet.build_tx();
					tx_builder.drain_wallet().drain_to(address.script_pubkey()).fee_rate(fee_rate);
					tx_builder
				},
			};

			let mut psbt = match tx_builder.finish() {
				Ok(psbt) => {
					log_trace!(self.logger, "Created PSBT: {:?}", psbt);
					psbt
				},
				Err(err) => {
					log_error!(self.logger, "Failed to create transaction: {}", err);
					return Err(err.into());
				},
			};

			// Check the reserve requirements (again) and return an error if they aren't met.
			match send_amount {
				OnchainSendAmount::ExactRetainingReserve {
					amount_sats,
					cur_anchor_reserve_sats,
				} => {
					let spendable_amount_sats = self
						.get_balances_inner(&locked_wallet, cur_anchor_reserve_sats)
						.map(|(_, s)| s)
						.unwrap_or(0);
					let tx_fee_sats = locked_wallet
						.calculate_fee(&psbt.unsigned_tx)
						.map_err(|e| {
							log_error!(
								self.logger,
								"Failed to calculate fee of candidate transaction: {}",
								e
							);
							e
						})?
						.to_sat();
					if spendable_amount_sats < amount_sats.saturating_add(tx_fee_sats) {
						log_error!(self.logger,
							"Unable to send payment due to insufficient funds. Available: {}sats, Required: {}sats + {}sats fee",
							spendable_amount_sats,
							amount_sats,
							tx_fee_sats,
						);
						return Err(Error::InsufficientFunds);
					}
				},
				OnchainSendAmount::AllRetainingReserve { cur_anchor_reserve_sats } => {
					let spendable_amount_sats = self
						.get_balances_inner(&locked_wallet, cur_anchor_reserve_sats)
						.map(|(_, s)| s)
						.unwrap_or(0);
					let (sent, received) = locked_wallet.sent_and_received(&psbt.unsigned_tx);
					let drain_amount = sent - received;
					if spendable_amount_sats < drain_amount.to_sat() {
						log_error!(self.logger,
							"Unable to send payment due to insufficient funds. Available: {}sats, Required: {}",
							spendable_amount_sats,
							drain_amount,
						);
						return Err(Error::InsufficientFunds);
					}
				},
				_ => {},
			}

			match locked_wallet.sign_with_signers(
				&mut psbt,
				&self.signers.each_ref(),
				SignOptions::default(),
			) {
				Ok(finalized) => {
					if !finalized {
						return Err(Error::OnchainTxCreationFailed);
					}
				},
				Err(err) => {
					log_error!(self.logger, "Failed to create transaction: {}", err);
					return Err(err.into());
				},
			}

			let tx = psbt.extract_tx().map_err(|e| {
				log_error!(self.logger, "Failed to extract transaction: {}", e);
				e
			})?;
			// The wallet learns of the transaction here rather than from the next sync, so that
			// nothing built before then spends the same inputs.
			let seen_at = Self::next_seen_at(&locked_wallet, &tx);
			let events = locked_wallet.apply_unconfirmed_txs_events([(tx.clone(), seen_at)]);
			(tx, seen_at, events, locked_wallet.take_staged().unwrap_or_default())
		};
		let txid = tx.compute_txid();
		// The wallet is written first: a crash in between then leaves a transaction the next sync
		// evicts, rather than a payment record for a transaction the wallet does not know.
		let recorded = async {
			locked_persister.persist_changeset(change_set).await.map_err(|e| {
				log_error!(self.logger, "Failed to persist wallet: {}", e);
				Error::PersistenceFailed
			})?;
			self.update_payment_store(events).await.map_err(|e| {
				log_error!(self.logger, "Failed to update payment store: {}", e);
				Error::PersistenceFailed
			})
		}
		.await;
		if let Err(e) = recorded {
			// The send is reported as failed, so nothing may broadcast the transaction later on:
			// it leaves the wallet's view, and its payment record with it.
			self.inner.lock().expect("lock").apply_evicted_txs([(txid, seen_at)]);
			if let Err(e) = self.remove_payment(&PaymentId(txid.to_byte_array())).await {
				log_error!(self.logger, "Failed to remove the payment of a failed send: {}", e);
			}
			return Err(e);
		}

		self.broadcaster.broadcast(tx);

		match send_amount {
			OnchainSendAmount::ExactRetainingReserve { amount_sats, .. } => {
				log_info!(
					self.logger,
					"Created new transaction {} sending {}sats on-chain to address {}",
					txid,
					amount_sats,
					address
				);
			},
			OnchainSendAmount::AllRetainingReserve { cur_anchor_reserve_sats } => {
				log_info!(
					self.logger,
					"Created new transaction {} sending available on-chain funds retaining a reserve of {}sats to address {}",
					txid,
					cur_anchor_reserve_sats,
					address,
				);
			},
			OnchainSendAmount::AllDrainingReserve => {
				log_info!(
					self.logger,
					"Created new transaction {} sending all available on-chain funds to address {}",
					txid,
					address
				);
			},
		}

		Ok(txid)
	}

	pub(crate) async fn select_confirmed_utxos(
		&self, must_spend: Vec<Input>, must_pay_to: &[TxOut], fee_rate: FeeRate,
	) -> Result<CoinSelection, ()> {
		let mut locked_persister = self.persister.lock().await;
		let (coin_selection, change_set) = {
			let mut locked_wallet = self.inner.lock().expect("lock");

			debug_assert!(matches!(
				locked_wallet.public_descriptor(KeychainKind::External),
				ExtendedDescriptor::Wpkh(_)
			));
			debug_assert!(matches!(
				locked_wallet.public_descriptor(KeychainKind::Internal),
				ExtendedDescriptor::Wpkh(_)
			));

			// LDK refuses a contribution with an input it could not announce to the counterparty,
			// and does so only once the selection is made and its inputs are locked.
			let unannounceable: Vec<OutPoint> = locked_wallet
				.list_unspent()
				.filter(|utxo| {
					locked_wallet
						.tx_graph()
						.get_tx(utxo.outpoint.txid)
						.is_some_and(|prevtx| !fits_tx_add_input(&prevtx))
				})
				.map(|utxo| utxo.outpoint)
				.collect();

			let mut tx_builder = locked_wallet.build_tx();
			tx_builder.only_witness_utxo();
			tx_builder.unspendable(unannounceable);

			for input in &must_spend {
				let psbt_input = psbt::Input {
					witness_utxo: Some(input.previous_utxo.clone()),
					..Default::default()
				};
				let weight = ldk_to_bdk_satisfaction_weight(input.satisfaction_weight);
				tx_builder.add_foreign_utxo(input.outpoint, psbt_input, weight).map_err(|_| ())?;
			}

			for output in must_pay_to {
				tx_builder.add_recipient(output.script_pubkey.clone(), output.value);
			}

			tx_builder.fee_rate(fee_rate);
			tx_builder.exclude_unconfirmed();

			let unsigned_tx = tx_builder
				.finish()
				.map_err(|e| {
					log_error!(self.logger, "Failed to select confirmed UTXOs: {}", e);
				})?
				.unsigned_tx;

			let confirmed_utxos = unsigned_tx
				.input
				.iter()
				.filter(|txin| {
					must_spend.iter().all(|input| input.outpoint != txin.previous_output)
				})
				.filter_map(|txin| {
					locked_wallet
						.tx_details(txin.previous_output.txid)
						.map(|tx_details| tx_details.tx.deref().clone())
						.map(|prevtx| ConfirmedUtxo::new_p2wpkh(prevtx, txin.previous_output.vout))
				})
				.collect::<Result<Vec<_>, ()>>()?;

			if unsigned_tx.output.len() > must_pay_to.len() + 1 {
				log_error!(
					self.logger,
					"Unexpected number of change outputs during coin selection: {}",
					unsigned_tx.output.len() - must_pay_to.len(),
				);
				return Err(());
			}

			// See `unlock_unreferenced_outpoints` for what a lock is for and what returns it. LDK
			// reports nothing if the caller fails to build a contribution from the selection,
			// which leaves these locks to that sweep.
			for utxo in &confirmed_utxos {
				locked_wallet.lock_outpoint(utxo.outpoint());
			}

			let change_output = unsigned_tx
				.output
				.into_iter()
				.find(|txout| must_pay_to.iter().all(|output| output != txout));

			(
				CoinSelection { confirmed_utxos, change_output },
				locked_wallet.take_staged().unwrap_or_default(),
			)
		};

		let locked = coin_selection.confirmed_utxos.iter().map(|utxo| utxo.outpoint());
		self.persist_new_locks(&mut locked_persister, change_set, locked).await.map_err(|_| ())?;

		Ok(coin_selection)
	}

	fn list_confirmed_utxos_inner(&self) -> Result<Vec<Utxo>, ()> {
		let locked_wallet = self.inner.lock().expect("lock");
		let mut utxos = Vec::new();
		let confirmed_txs: Vec<Txid> = locked_wallet
			.transactions()
			.filter(|t| t.chain_position.is_confirmed())
			.map(|t| t.tx_node.txid)
			.collect();
		// Locked outputs are listed as well: bumping the anchor of a closing channel may not wait
		// for a funding that is still being negotiated, and takes its inputs if it has to.
		let unspent_confirmed_utxos =
			locked_wallet.list_unspent().filter(|u| confirmed_txs.contains(&u.outpoint.txid));

		for u in unspent_confirmed_utxos {
			let script_pubkey = u.txout.script_pubkey;
			match script_pubkey.witness_version() {
				Some(version @ WitnessVersion::V0) => {
					// According to the SegWit rules of [BIP 141] a witness program is defined as:
					// > A scriptPubKey (or redeemScript as defined in BIP16/P2SH) that consists of
					// > a 1-byte push opcode (one of OP_0,OP_1,OP_2,.. .,OP_16) followed by a direct
					// > data push between 2 and 40 bytes gets a new special meaning. The value of
					// > the first push is called the "version byte". The following byte vector
					// > pushed is called the "witness program"."
					//
					// We therefore skip the first byte we just read via `witness_version` and use
					// the rest (i.e., the data push) as the raw bytes to construct the
					// `WitnessProgram` below.
					//
					// [BIP 141]: https://github.com/bitcoin/bips/blob/master/bip-0141.mediawiki#witness-program
					let witness_bytes = &script_pubkey.as_bytes()[2..];
					let witness_program =
						WitnessProgram::new(version, witness_bytes).map_err(|e| {
							log_error!(self.logger, "Failed to retrieve script payload: {}", e);
						})?;

					let wpkh = WPubkeyHash::from_slice(&witness_program.program().as_bytes())
						.map_err(|e| {
							log_error!(self.logger, "Failed to retrieve script payload: {}", e);
						})?;
					let utxo = Utxo::new_v0_p2wpkh(u.outpoint, u.txout.value, &wpkh);
					utxos.push(utxo);
				},
				Some(version @ WitnessVersion::V1) => {
					// According to the SegWit rules of [BIP 141] a witness program is defined as:
					// > A scriptPubKey (or redeemScript as defined in BIP16/P2SH) that consists of
					// > a 1-byte push opcode (one of OP_0,OP_1,OP_2,.. .,OP_16) followed by a direct
					// > data push between 2 and 40 bytes gets a new special meaning. The value of
					// > the first push is called the "version byte". The following byte vector
					// > pushed is called the "witness program"."
					//
					// We therefore skip the first byte we just read via `witness_version` and use
					// the rest (i.e., the data push) as the raw bytes to construct the
					// `WitnessProgram` below.
					//
					// [BIP 141]: https://github.com/bitcoin/bips/blob/master/bip-0141.mediawiki#witness-program
					let witness_bytes = &script_pubkey.as_bytes()[2..];
					let witness_program =
						WitnessProgram::new(version, witness_bytes).map_err(|e| {
							log_error!(self.logger, "Failed to retrieve script payload: {}", e);
						})?;

					XOnlyPublicKey::from_slice(&witness_program.program().as_bytes()).map_err(
						|e| {
							log_error!(self.logger, "Failed to retrieve script payload: {}", e);
						},
					)?;

					let utxo = Utxo {
						outpoint: u.outpoint,
						output: TxOut {
							value: u.txout.value,
							script_pubkey: ScriptBuf::new_witness_program(&witness_program),
						},
						satisfaction_weight: 1 /* empty script_sig */ * WITNESS_SCALE_FACTOR as u64 +
							1 /* witness items */ + 1 /* schnorr sig len */ + 64, // schnorr sig
						sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
					};
					utxos.push(utxo);
				},
				Some(version) => {
					log_error!(self.logger, "Unexpected witness version: {}", version,);
				},
				None => {
					log_error!(
						self.logger,
						"Tried to use a non-witness script. This must never happen."
					);
					panic!("Tried to use a non-witness script. This must never happen.");
				},
			}
		}

		Ok(utxos)
	}

	async fn get_change_script_inner(&self) -> Result<ScriptBuf, ()> {
		let mut locked_persister = self.persister.lock().await;
		let (address_info, change_set) = {
			let mut locked_wallet = self.inner.lock().expect("lock");
			let address_info = locked_wallet.next_unused_address(KeychainKind::Internal);
			(address_info, locked_wallet.take_staged().unwrap_or_default())
		};
		locked_persister.persist_changeset(change_set).await.map_err(|e| {
			log_error!(self.logger, "Failed to persist wallet: {}", e);
		})?;
		Ok(address_info.address.script_pubkey())
	}

	pub(crate) fn sign_owned_inputs(&self, unsigned_tx: Transaction) -> Result<Transaction, ()> {
		let locked_wallet = self.inner.lock().expect("lock");

		let mut psbt = Psbt::from_unsigned_tx(unsigned_tx).map_err(|e| {
			log_error!(self.logger, "Failed to construct PSBT: {}", e);
		})?;
		// Use list_output rather than get_utxo to include outputs spent by unconfirmed
		// transactions (e.g., a prior splice being replaced via RBF), which a synced wallet would
		// otherwise no longer treat as an owned UTXO.
		let mut wallet_outputs: HashMap<OutPoint, LocalOutput> =
			locked_wallet.list_output().map(|output| (output.outpoint, output)).collect();
		for (i, txin) in psbt.unsigned_tx.input.iter().enumerate() {
			if let Some(utxo) = wallet_outputs.remove(&txin.previous_output) {
				psbt.inputs[i] = locked_wallet.get_psbt_input(utxo, None, true).map_err(|e| {
					log_error!(self.logger, "Failed to construct PSBT input: {}", e);
				})?;
			}
		}

		let mut sign_options = SignOptions::default();
		sign_options.trust_witness_utxo = true;

		match locked_wallet.sign_with_signers(&mut psbt, &self.signers.each_ref(), sign_options) {
			Ok(finalized) => debug_assert!(!finalized),
			Err(e) => {
				log_error!(self.logger, "Failed to sign owned inputs: {}", e);
				return Err(());
			},
		}
		self.finalize_wallet_inputs(&locked_wallet, &mut psbt)?;

		match psbt.extract_tx() {
			Ok(tx) => Ok(tx),
			Err(bitcoin::psbt::ExtractTxError::MissingInputValue { tx }) => Ok(tx),
			Err(e) => {
				log_error!(self.logger, "Failed to extract transaction: {}", e);
				Err(())
			},
		}
	}

	fn sign_psbt_inner(&self, mut psbt: Psbt) -> Result<Transaction, ()> {
		let locked_wallet = self.inner.lock().expect("lock");

		// While BDK populates both `witness_utxo` and `non_witness_utxo` fields, LDK does not. As
		// BDK by default doesn't trust the witness UTXO to account for the Segwit bug, we must
		// disable it here as otherwise we fail to sign.
		let mut sign_options = SignOptions::default();
		sign_options.trust_witness_utxo = true;

		locked_wallet
			.sign_with_signers(&mut psbt, &self.signers.each_ref(), sign_options)
			.map_err(|err| {
				log_error!(self.logger, "Failed to sign transaction: {}", err);
			})?;
		self.finalize_wallet_inputs(&locked_wallet, &mut psbt)?;

		let tx = psbt.extract_tx().map_err(|e| {
			log_error!(self.logger, "Failed to extract transaction: {}", e);
			()
		})?;

		Ok(tx)
	}

	fn finalize_wallet_inputs(
		&self, wallet: &bdk_wallet::Wallet, psbt: &mut Psbt,
	) -> Result<(), ()> {
		let outcome = wallet.try_finalize_psbt(psbt).map_err(|e| {
			log_error!(self.logger, "Failed to finalize transaction: {}", e);
		})?;
		for (index, input_outcome) in outcome.into_outcomes() {
			match input_outcome {
				FinalizeInputOutcome::AlreadyFinalized | FinalizeInputOutcome::Finalized => {},
				// Expected for LDK's inputs, which BDK cannot finalize.
				FinalizeInputOutcome::MissingDescriptor => {},
				// A descriptor that BDK recognizes must be satisfied before we return the
				// transaction.
				FinalizeInputOutcome::CouldNotSatisfy(e) => {
					log_error!(self.logger, "Failed to finalize wallet input {}: {}", index, e);
					return Err(());
				},
			}
		}
		Ok(())
	}

	/// Resolves the id under which a newly signed round of the interactive funding with negotiated
	/// history `candidates` is recorded. A round already on record keeps its record: the id of the
	/// first round of the history any record tracks is adopted (wallet sync may record a round
	/// before this node does), so a replacement, a replayed signing and a sync-created record
	/// converge on one record. A record already failed is passed over: wallet sync fails a payment
	/// whose round lost to a conflicting spend confirmed while the channel stays open, LDK still
	/// tracks the round and a fee bump of it is signed with the round among its candidates, and a
	/// failed record's status is never revisited, so the bump filed under it would go untracked.
	/// A history no live record tracks gets a fresh id. The caller holds the cross-store lock:
	/// resolved outside it, the id could go stale against a record wallet sync creates for the
	/// same transaction before the caller's write.
	/// `signed_facts` is the caller's read of the facts of the round `signed_txid`.
	async fn resolve_interactive_funding_id(
		&self, stores: &PaymentStoresGuard<'_>, candidates: &[FundingCandidate], signed_txid: Txid,
		signed_facts: &Result<Option<ChannelTxFacts>, Error>,
	) -> Result<PaymentId, Error> {
		for candidate in candidates.iter() {
			let found = if candidate.txid == signed_txid {
				self.find_payment_of_tx(candidate.txid, signed_facts).await?.0
			} else {
				self.find_payment_by_txid(candidate.txid).await?
			};
			if let Some(id) = found {
				let failed = stores
					.payment(&id)
					.await?
					.is_some_and(|payment| payment.status == PaymentStatus::Failed);
				if !failed {
					return Ok(id);
				}
			}
		}
		Ok(random_payment_id())
	}

	/// Builds this node's share of the `active` round of an interactive funding whose negotiated
	/// history is `candidates`, and the per-candidate figures of that history, for recording the
	/// round under `payment_id`. Returns `None` when there is nothing to record: no local
	/// contribution to the round, or no wallet-level activity.
	fn interactive_funding_figures(
		&self, payment_id: PaymentId, candidates: &[FundingCandidate], active: &FundingCandidate,
		tx: &Transaction,
	) -> Option<(LocalFundingFigures, Vec<FundingTxCandidate>)> {
		let txid = active.txid;

		let aggregate = aggregate_local_stakes(active);
		let amount_msat = match aggregate.amount_msat {
			Some(amt) => Some(amt),
			None => {
				log_trace!(
					self.logger,
					"Not recording signed funding {} as a payment: no local contribution",
					txid,
				);
				return None;
			},
		};

		// A contribution doesn't mean the tx touches our on-chain wallet: a splice-out to an
		// external address sends channel funds to a third party, which BDK sees as zero wallet
		// movement. Nothing for the on-chain payment store to record, so skip it.
		let (wallet_amount_msat, _wallet_fee_msat, _wallet_direction) =
			self.onchain_payment_fields(tx);
		if wallet_amount_msat == Some(0) {
			log_trace!(
				self.logger,
				"Not recording signed funding {} as a payment: no wallet-level activity",
				txid,
			);
			return None;
		}

		// Record every candidate's figures (`None` for any round we didn't contribute to, e.g. a
		// counterparty-initiated splice our `splice_in` later joined via RBF) so the confirmed
		// candidate's amount/fee can be applied on confirmation, even if it isn't the last one
		// broadcast or one we contributed to.
		let candidate_records: Vec<FundingTxCandidate> = candidates
			.iter()
			.map(|candidate| {
				let aggregate = aggregate_local_stakes(candidate);
				FundingTxCandidate {
					txid: candidate.txid,
					amount_msat: aggregate.amount_msat,
					fee_paid_msat: aggregate.fee_paid_msat,
					awaiting_broadcast: false,
				}
			})
			.collect();

		let figures = LocalFundingFigures {
			funding_payment_id: payment_id,
			amount_msat,
			fee_paid_msat: aggregate.fee_paid_msat,
			direction: aggregate.direction,
		};
		Some((figures, candidate_records))
	}

	/// Records what this node knows about a splice round it is about to sign, before
	/// [`ChannelManager::funding_transaction_signed`] releases our signatures: without them the
	/// counterparty cannot broadcast, so the record precedes anything wallet sync could observe.
	///
	/// Two things are written. The round's transaction gets a provenance fact recording it as an
	/// interactive funding of the round's channels and carrying this node's share of it along with
	/// the funding payment the round belongs to, so that whoever first observes the transaction —
	/// wallet sync, whichever party broadcast it — records it under that payment rather than as a
	/// payment of its own, with this node's figures rather than the wallet's view of a funding
	/// output both parties own. The payment tracker gets the round's place in the channel's splice
	/// history, marked as awaiting broadcast until LDK reports the splice negotiated and
	/// [`Self::record_broadcast_splice_round`] clears the mark: only such a round can be abandoned
	/// without a trace, and [`Self::drop_abandoned_splice_rounds`] takes it back once LDK no longer
	/// tracks it. No payment record is written here — wallet sync creates it when it observes the
	/// transaction, and resolves its identity through the fact.
	///
	/// `candidates` is the channel's pending splice history as [`funding_candidates`] lists it from
	/// the channel's [`SpliceDetails`], so the history is written in full, under the id
	/// [`Self::resolve_interactive_funding_id`] resolves (that of a record already tracking any
	/// round of the history, else a fresh one).
	///
	/// Nothing is recorded for a round missing from the history (reset between the event's
	/// emission and its handling, so LDK will refuse the signed transaction), already recorded (a
	/// replayed event), or without a local contribution or wallet-level activity. A failed write
	/// leaves the caller to replay: a losing RBF candidate's contribution figures exist only while
	/// the candidate is live in the channel's splice details, and both writes are idempotent, so
	/// the replay completes whichever of them was lost.
	///
	/// The round's facts are admitted however many records the store contains, so that a store full
	/// of other transactions cannot leave this node signing a round it has no measure of. A refusal
	/// that a replay would only meet again reports the round [`SignedFundingRecord::Unmeasurable`],
	/// without writing anything, for the caller to cancel the round rather than sign it.
	///
	/// [`ChannelManager::funding_transaction_signed`]: lightning::ln::channelmanager::ChannelManager::funding_transaction_signed
	pub(crate) async fn record_signed_funding(
		&self, tx: &Transaction, candidates: &[FundingCandidate],
	) -> Result<SignedFundingRecord, Error> {
		let txid = tx.compute_txid();
		let signed_round = match candidates.iter().find(|candidate| candidate.txid == txid) {
			Some(round) => round,
			None => {
				log_trace!(
					self.logger,
					"Not recording signed funding {}: not among the channel's pending splice rounds",
					txid,
				);
				return Ok(SignedFundingRecord::Recorded);
			},
		};
		let funding_channels: Vec<Channel> = signed_round
			.channels
			.iter()
			.map(|channel| Channel {
				counterparty_node_id: channel.counterparty_node_id,
				channel_id: channel.channel_id,
			})
			.collect();

		// Resolution, the reads and the writes below must share one lock acquisition, as in every
		// funding-record write: done outside it, the id could go stale against a record wallet
		// sync creates for the same transaction before the write.
		let stores = self.payment_stores.lock().await;
		// The facts of a round already on record identify its payment and this node's share of
		// it. Those facts are immutable, so a replay adopts them rather than deriving figures
		// afresh: LDK may have adjusted the contribution's fee fields since, and a second answer
		// would be refused rather than recorded, leaving the event replaying forever.
		let signed_facts = self.channel_tx_facts_store.get(&txid).await;
		let recorded_figures = match &signed_facts {
			Ok(facts) => facts.as_ref().and_then(|facts| facts.local_figures.clone()),
			Err(e) => {
				log_error!(
					self.logger,
					"Failed to read what this node recorded about transaction {}: {}",
					txid,
					e,
				);
				None
			},
		};
		let payment_id = match &recorded_figures {
			Some(figures) => figures.funding_payment_id,
			None => {
				self.resolve_interactive_funding_id(&stores, candidates, txid, &signed_facts)
					.await?
			},
		};
		let (figures, mut history) =
			match self.interactive_funding_figures(payment_id, candidates, signed_round, tx) {
				Some(record) => record,
				None => return Ok(SignedFundingRecord::Recorded),
			};
		let figures = recorded_figures.unwrap_or(figures);
		let direction = figures.direction;
		// Only the signed round awaits broadcast: LDK broadcast the others once their signatures
		// were exchanged. Its figures are those its facts carry, so the entry agrees with them.
		if let Some(signed) = history.iter_mut().find(|candidate| candidate.txid == txid) {
			signed.awaiting_broadcast = true;
			signed.amount_msat = figures.amount_msat;
			signed.fee_paid_msat = figures.fee_paid_msat;
		}

		let prior_pending = stores.tracked_payment(&payment_id).await?;
		// A replayed signing event re-offers a transaction already recorded; nothing to add.
		if prior_pending.as_ref().is_some_and(|entry| entry.candidate(txid).is_some()) {
			return Ok(SignedFundingRecord::Recorded);
		}
		// Merge LDK's history into the recorded one — appending the new rounds — rather than
		// replace it: LDK's history omits a recorded round it has since abandoned, whose removal is
		// `drop_abandoned_splice_rounds`' job once LDK reports the failure, so a recorded round LDK
		// no longer lists must survive the write. A recorded round keeps its figures, which its
		// immutable facts carry too, however LDK has since adjusted the contribution's fee fields.
		//
		// The merge clears an earlier round's awaiting-broadcast mark, which is right only
		// because LDK refuses a new negotiation while one awaits signatures and handles events in
		// order, stopping at the first failure: the earlier round's `SpliceNegotiated` event was
		// pushed before this signing event and has been handled by now. Should LDK ever reorder
		// them, this would clear the mark of a round whose event has not been handled yet.
		let mut recorded =
			prior_pending.as_ref().map(|entry| entry.candidates().to_vec()).unwrap_or_default();
		for candidate in history {
			match recorded.iter_mut().find(|stored| stored.txid == candidate.txid) {
				Some(stored) => stored.awaiting_broadcast = false,
				None => recorded.push(candidate),
			}
		}

		// The fact goes first: it is what ties the transaction to this payment, so a failure
		// afterwards leaves the round attributable rather than a history pointing at a payment
		// the transaction would never be filed under.
		//
		// The round is admitted whatever the store's count: this node decides whether to sign it,
		// and a record describing a round and this node's share of it carries no outputs, so it is
		// among the smallest the store contains. What can still refuse it is a record already as
		// large as one record may be, which never shrinks — so the round is reported unmeasurable
		// for the caller to cancel, rather than released with the wallet's view of a funding output
		// both parties own standing in for this node's share.
		let facts = ChannelTxFacts::new(txid)
			.with_self_role(TransactionType::InteractiveFunding {
				channels: funding_channels.clone(),
			})
			.with_local_figures(figures);
		let outcome = self.record_channel_tx_facts_admitted(facts, FactsAdmission::Exempt).await?;
		if outcome == FactsRecordOutcome::Incomplete {
			log_error!(
				self.logger,
				"Not signing interactive funding {}: this node's share of it is not on record",
				txid,
			);
			return Ok(SignedFundingRecord::Unmeasurable);
		}
		// Any round of the history may be the one that confirms, including the rounds this
		// node didn't contribute to. Write facts for those too, carrying this payment's id and
		// no share, so `find_payment_by_txid` can still map a confirming round to the payment
		// after graduation removes the pending entry that lists it. Facts are immutable, so a
		// round that is already attributed to a payment is left alone; an attribution is taken
		// back only with the payment it names, by [`Self::drop_abandoned_splice_rounds`].
		for candidate in candidates.iter().filter(|candidate| candidate.txid != txid) {
			if aggregate_local_stakes(candidate).amount_msat.is_some() {
				continue;
			}
			let attributed = self
				.channel_tx_facts(&candidate.txid)
				.await
				.is_some_and(|facts| facts.local_figures.is_some());
			if attributed {
				continue;
			}
			self.record_channel_tx_facts(ChannelTxFacts::new(candidate.txid).with_local_figures(
				LocalFundingFigures {
					funding_payment_id: payment_id,
					amount_msat: None,
					fee_paid_msat: None,
					direction,
				},
			))
			.await?;
		}

		stores
			.mutate_tracked_payment(&payment_id, |existing| {
				let mut changed = existing.is_none();
				let mut entry = existing.cloned().unwrap_or_else(|| {
					TrackedOnchainPayment::signed_rounds(payment_id, Vec::new(), Vec::new())
				});
				if entry.track_funding_channels(&funding_channels) {
					changed = true;
				}
				if entry.candidates() != recorded.as_slice() {
					entry.funding.get_or_insert_with(Default::default).rounds = recorded.clone();
					changed = true;
				}
				changed.then_some(entry)
			})
			.await?;
		log_debug!(
			self.logger,
			"Recorded signed splice funding {} ({} candidates)",
			txid,
			candidates.len(),
		);

		// The history is complete; merging the duplicates wallet sync created for earlier rounds
		// is a courtesy. The signed round can have no duplicate yet, as our signatures have not
		// left the node, and the round's `SpliceNegotiated` event re-runs the merge, replaying on
		// failure, so a failure here is logged rather than replaying the signing. A round
		// abandoned before that event leaves the duplicates as they were: records of their own.
		if let Err(e) = self.merge_duplicate_candidate_records(&stores, payment_id, &recorded).await
		{
			log_error!(
				self.logger,
				"Failed to merge duplicate records into funding payment {}: {}",
				payment_id,
				e,
			);
		}
		Ok(SignedFundingRecord::Recorded)
	}

	/// Marks a splice round recorded when signing ([`Self::record_signed_funding`]) as broadcast
	/// once LDK reports the splice negotiated: `SpliceNegotiated` is emitted only once our
	/// `tx_signatures` for the round are ready to send, so the counterparty may have them by then
	/// and may broadcast the round, which is therefore no longer dropped as abandoned. Then merges
	/// the duplicate records wallet sync created for the record's candidates
	/// ([`Self::merge_duplicate_candidate_records`]), completing a merge the signing left
	/// unfinished. Nothing is written for a round no funding payment of `channel_id` tracks (no
	/// local contribution, or no wallet-level activity); a replayed event finds the round marked
	/// already and only re-runs the merge.
	pub(crate) async fn record_broadcast_splice_round(
		&self, channel_id: ChannelId, txid: Txid,
	) -> Result<(), Error> {
		// Serialize with the other funding-record writers, which all hold this lock from their
		// reads through their last write.
		let stores = self.payment_stores.lock().await;

		let entries = stores
			.tracked_payments(|entry| {
				tracks_channel(entry, channel_id) && entry.candidate(txid).is_some()
			})
			.await;
		for entry in entries {
			let payment_id = entry.id();
			let marked = stores
				.mutate_tracked_payment(&payment_id, |existing| {
					let mut entry = existing?.clone();
					let round =
						entry.funding.as_mut()?.rounds.iter_mut().find(|candidate| {
							candidate.txid == txid && candidate.awaiting_broadcast
						})?;
					round.awaiting_broadcast = false;
					Some(entry)
				})
				.await?;
			if marked.is_some() {
				log_debug!(
					self.logger,
					"Marked splice round {} of channel {} as broadcast in funding payment {}",
					txid,
					channel_id,
					payment_id,
				);
			}
			// The round's record is complete, so the duplicates wallet sync created for earlier
			// rounds can be folded in. A failure replays the event, which re-runs the merge
			// idempotently.
			self.merge_duplicate_candidate_records(&stores, payment_id, entry.candidates()).await?;
		}
		Ok(())
	}

	/// Drops from a channel's funding records the splice rounds LDK abandoned before they could be
	/// broadcast. A round this node signed is recorded before our signatures leave the node
	/// ([`Self::record_signed_funding`]) and marked as awaiting broadcast until its
	/// `SpliceNegotiated` event clears the mark ([`Self::record_broadcast_splice_round`]). Should
	/// LDK drop the round in between — the counterparty aborts before the signatures are exchanged,
	/// or the channel closes — it can no longer be broadcast, and left in place the record would
	/// wait forever on a payment that can never confirm.
	///
	/// `tracked_rounds` lists the rounds LDK still tracks for the channel, as
	/// [`tracked_splice_rounds`] reads them (for a closed channel, its last funding and the rounds
	/// its monitor still watches, as [`closed_channel_tracked_rounds`] reads them). A recorded
	/// round is dropped if it awaits broadcast, LDK no longer tracks it, and the wallet has not
	/// seen its transaction either — the counterparty may broadcast a round it received our
	/// signatures for while LDK still waits on its own. A round LDK handed the broadcaster keeps
	/// its place once its `SpliceNegotiated` event has cleared the mark, whether wallet sync has
	/// seen it yet or not; one whose event is still unhandled when the channel closes is listed in
	/// `tracked_rounds` because the channel's monitor, which saw the counterparty commit to it,
	/// still watches it, and so keeps its place as well, as does a round LDK promoted to the
	/// channel's funding (recorded by [`Self::resolve_promoted_splice_round`]), broadcast with its
	/// signatures exchanged whether or not its `SpliceNegotiated` event has cleared the mark yet.
	/// Dropping the record's current round hands the record back to the last remaining round this
	/// node contributed to, figures included; dropping the last such round removes the record, as
	/// whatever rounds remain are not this node's payment (LDK keeps this node's contributions to a
	/// suffix of the rounds), and takes back their attribution to it, for wallet sync to record
	/// them from its own view. A record that no longer waits on the dropped round — wallet sync
	/// moved it on, or an earlier drop was cut short after moving it — keeps its state and only
	/// loses the round from its history. When that round was the last of ours, the record is of a
	/// round of the counterparty's alone: the remaining rounds lose their attribution to it and the
	/// entry its history, and wallet sync records the rounds from its own view.
	pub(crate) async fn drop_abandoned_splice_rounds(
		&self, channel_id: ChannelId, tracked_rounds: &[Txid],
	) -> Result<(), Error> {
		// Serialize with the other funding-record writers, which all hold this lock from their
		// reads through their last write.
		let stores = self.payment_stores.lock().await;
		self.drop_abandoned_splice_rounds_locked(&stores, channel_id, tracked_rounds).await
	}

	/// [`Self::drop_abandoned_splice_rounds`] for a caller already holding the funding-record
	/// writers' lock.
	async fn drop_abandoned_splice_rounds_locked(
		&self, stores: &PaymentStoresGuard<'_>, channel_id: ChannelId, tracked_rounds: &[Txid],
	) -> Result<(), Error> {
		let entries = stores
			.tracked_payments(|entry| {
				tracks_channel(entry, channel_id)
					&& entry.candidates().iter().any(|candidate| candidate.awaiting_broadcast)
			})
			.await;

		for entry in entries {
			let payment_id = entry.id();
			let (abandoned, remaining): (Vec<FundingTxCandidate>, Vec<FundingTxCandidate>) = {
				let locked_wallet = self.inner.lock().expect("lock");
				// The graph learns a round LDK broadcast from wallet sync alone, so this check only
				// adds what a sync has already seen to `tracked_rounds`.
				entry.candidates().iter().cloned().partition(|candidate| {
					candidate.awaiting_broadcast
						&& !tracked_rounds.contains(&candidate.txid)
						&& !entry.locked_rounds().contains(&candidate.txid)
						&& locked_wallet.tx_graph().get_tx(candidate.txid).is_none()
				})
			};
			if abandoned.is_empty() {
				continue;
			}
			let abandoned_txids: Vec<Txid> = abandoned.iter().map(|c| c.txid).collect();
			// The record's transaction and figures are only handed back while they still describe
			// an abandoned round; a record wallet sync has since moved on is left as it stands,
			// and only its history shrinks.
			let waits_on_abandoned = |record: &PaymentDetails| {
				record.status == PaymentStatus::Pending
					&& matches!(
						&record.kind,
						PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed, .. }
							if abandoned_txids.contains(txid)
					)
			};
			// A last remaining round without a contribution of ours means no remaining round has
			// one.
			let handed_back = remaining.last().filter(|round| round.amount_msat.is_some());

			// An entry with no payment record yet — nothing has observed a transaction of this
			// splice — has no record to hand back or remove: only its history shrinks, and with
			// the last round of ours it loses the rest of the history too. An entry left tracking
			// nothing goes.
			if entry.txid.is_none() {
				if handed_back.is_none() {
					self.withdraw_unshared_attributions(&entry, payment_id).await?;
				}
				let mut emptied = false;
				stores
					.mutate_tracked_payment(&payment_id, |existing| {
						let mut entry = existing?.clone();
						if handed_back.is_some() {
							entry.drop_candidates(&abandoned_txids);
						} else {
							entry.funding = None;
						}
						emptied = entry.is_empty();
						(!emptied).then_some(entry)
					})
					.await?;
				if emptied {
					stores.remove_tracked_payment(&payment_id).await?;
				}
				log_debug!(
					self.logger,
					"Dropped abandoned splice round(s) {:?} of unobserved funding payment {}",
					abandoned_txids,
					payment_id,
				);
				continue;
			}

			let mut current_txid = None;
			let mut record_channels = Vec::new();
			let mut history_only = false;
			match handed_back {
				Some(active) => {
					// Whether the record still waits on the dropped rounds is decided inside the
					// write's critical section, from the record found there.
					stores
						.mutate_payment(&payment_id, |existing| {
							let current = existing?;
							if !waits_on_abandoned(current) {
								history_only = true;
								current_txid = pending_onchain_txid(current);
								return None;
							}
							let mut update = PaymentDetailsUpdate::new(payment_id);
							update.txid = Some(active.txid);
							update.confirmation_status = Some(ConfirmationStatus::Unconfirmed);
							update.amount_msat = Some(active.amount_msat);
							update.fee_paid_msat = Some(active.fee_paid_msat);
							let mut updated = current.clone();
							updated.update(update);
							current_txid = Some(active.txid);
							Some(updated)
						})
						.await?;
				},
				None => {
					// A removal has no critical section to decide in, so the record is read first.
					let record = stores.payment(&payment_id).await?;
					if record.as_ref().map_or(true, waits_on_abandoned) {
						// Nothing of this node's was ever broadcast under the record, so it goes
						// rather than fail a payment for a transaction that never existed. The
						// payment record goes first: the entry keeps resolving the rounds' txids,
						// so a removal that fails midway is finished by the replayed event, as is the
						// attribution of the remaining rounds to the payment, taken back before the entry
						// for the same reason.
						stores.remove_payment(&payment_id).await?;
						self.withdraw_unshared_attributions(&entry, payment_id).await?;
						stores.remove_tracked_payment(&payment_id).await?;
						log_debug!(
							self.logger,
							"Dropped abandoned splice round(s) {:?} and removed funding payment {}: nothing of ours \
							was broadcast under it",
							abandoned_txids,
							payment_id,
						);
						continue;
					}
					// No round of ours remains, so the remaining rounds are the counterparty's
					// alone, and wallet sync's to record from its own view once they confirm, as
					// it would have had this node never joined: they lose their attribution to the
					// payment, and the entry its history, so that a confirmation
					// applied to the record takes no figures from the history either. The record
					// itself is left as it stands. The attribution goes before the entry's write,
					// so that a drop cut short is finished by the replayed event.
					self.withdraw_unshared_attributions(&entry, payment_id).await?;
					history_only = true;
					current_txid = record.as_ref().and_then(pending_onchain_txid);
					if let Some(PaymentKind::Onchain {
						tx_type: Some(TransactionType::InteractiveFunding { channels }),
						..
					}) = record.map(|record| record.kind)
					{
						record_channels = channels;
					}
				},
			}
			if history_only {
				// The record does not wait on the dropped rounds: wallet sync moved it on, or an
				// earlier drop was cut short between the two stores. Only its history shrinks, and
				// the entry catches up with the record's transaction while the record is still
				// pending.
				log_warn!(
					self.logger,
					"Funding payment {} does not wait on abandoned splice round(s) {:?}: \
					dropping them from its history only",
					payment_id,
					abandoned_txids,
				);
			}
			stores
				.mutate_tracked_payment(&payment_id, |existing| {
					let mut entry = existing?.clone();
					// With its history gone, the entry tracks the channels of the record's own
					// classification, if any.
					if handed_back.is_none() {
						let funding = entry.funding.get_or_insert_with(Default::default);
						funding.rounds.clear();
						funding.channels = record_channels;
					} else {
						entry.drop_candidates(&abandoned_txids);
					}
					if let Some(txid) = current_txid {
						entry.txid = Some(txid);
					}
					Some(entry)
				})
				.await?;
			log_debug!(
				self.logger,
				"Dropped abandoned splice round(s) {:?} from funding payment {}",
				abandoned_txids,
				payment_id,
			);
		}
		Ok(())
	}

	/// Takes back the attribution to the funding payment `payment_id` of the rounds in `entry`'s
	/// history this node didn't contribute to, the counterparty's rounds. The signing recorded it
	/// for such a round to be filed under the payment should it confirm; with no round of ours
	/// left under the payment, the round is the counterparty's transaction alone, for wallet sync
	/// to record from its own view as it would have had this node never joined. What else was
	/// recorded about the round stays, and the rounds of ours keep their
	/// figures: they say what the transaction would have been, which the drop does not change.
	async fn withdraw_unshared_attributions(
		&self, entry: &TrackedOnchainPayment, payment_id: PaymentId,
	) -> Result<(), Error> {
		for candidate in entry.candidates() {
			self.channel_tx_facts_store
				.mutate(&candidate.txid, |current| {
					let facts = current?;
					match &facts.local_figures {
						Some(figures)
							if figures.funding_payment_id == payment_id
								&& figures.amount_msat.is_none() =>
						{
							Some(ChannelTxFacts { local_figures: None, ..facts.clone() })
						},
						_ => None,
					}
				})
				.await?;
		}
		Ok(())
	}

	/// Drops the splice rounds recorded when signing that LDK no longer tracks once the node
	/// restarts. LDK reports the loss of a negotiation its last channel manager write carried
	/// mid-way, but a round committed, negotiated and signed since that write is gone without a
	/// report if the node stopped before the next one. `tracked_rounds` yields the rounds LDK
	/// tracks for a channel, as [`tracked_splice_rounds`] lists them, or `None` for a channel LDK
	/// no longer lists, which is left to its `ChannelClosed` event: LDK queues one for every
	/// channel it drops, and handling it takes back the rounds that are neither the closed
	/// channel's last funding nor watched by its monitor. Runs before events are processed again,
	/// so a round is not recorded while LDK's view is being read.
	pub(crate) async fn drop_splice_rounds_lost_across_restart(
		&self, tracked_rounds: impl Fn(ChannelId) -> Option<Vec<Txid>>,
	) -> Result<(), Error> {
		let channels: HashSet<ChannelId> = self
			.payment_stores
			.tracked_payments(|entry| {
				entry.candidates().iter().any(|candidate| candidate.awaiting_broadcast)
			})
			.await
			.iter()
			.flat_map(|entry| {
				entry
					.funding_channels()
					.iter()
					.map(|channel| channel.channel_id)
					.collect::<Vec<_>>()
			})
			.collect();
		for channel_id in channels {
			let Some(rounds) = tracked_rounds(channel_id) else {
				log_debug!(
					self.logger,
					"Leaving the signed splice rounds of channel {} to its ChannelClosed event",
					channel_id,
				);
				continue;
			};
			self.drop_abandoned_splice_rounds(channel_id, &rounds).await?;
		}
		Ok(())
	}

	/// Tags an incoming payjoin transaction as [`TransactionType::Payjoin`].
	///
	/// The sender broadcasts a payjoin, so we only learn the outcome once monitoring finds the
	/// transaction, possibly after wallet sync has already recorded or even graduated it. Like a
	/// late funding classification, this merges only the classification into an existing record
	/// and leaves its figures, status and confirmation state to wallet sync. If no record exists
	/// yet, one is created from `tx` and marked as pending.
	pub(crate) async fn classify_payjoin(
		&self, txid: Txid, tx: Option<&Transaction>,
	) -> Result<(), Error> {
		// Held across both stores, as wallet sync and the other classifiers do, so neither sees
		// the record and its tracker entry out of step.
		let stores = self.payment_stores.lock().await;

		// Wallet sync keeps a transaction that replaced another, as a payjoin replacing a
		// fallback the sender broadcast first, in the record of the one it replaced.
		let id = self.find_payment_by_txid(txid).await?.unwrap_or(PaymentId(txid.to_byte_array()));
		let (amount_msat, fee_paid_msat, direction) = match tx {
			Some(tx) => self.onchain_payment_fields(tx),
			// Wallet sync fills the values in on its next event for this txid.
			None => (None, None, PaymentDirection::Inbound),
		};
		let details = PaymentDetails::new(
			id,
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: Some(TransactionType::Payjoin),
			},
			amount_msat,
			fee_paid_msat,
			direction,
			PaymentStatus::Pending,
		);

		let mut classification = PaymentDetailsUpdate::new(id);
		classification.tx_type = Some(Some(TransactionType::Payjoin));

		stores
			.mutate_payment(&id, |existing| match existing {
				None => Some(details.clone()),
				// A record found through its conflicts has moved on to another transaction.
				Some(PaymentDetails { kind: PaymentKind::Onchain { txid: record_txid, .. }, .. })
					if *record_txid != txid =>
				{
					None
				},
				Some(current) => {
					let mut updated = current.clone();
					updated.update(classification).then_some(updated)
				},
			})
			.await?;

		// The record carries the classification, so the tracker entry only needs to exist while
		// the payment is pending.
		self.upsert_tracked_payment(&stores, details, Vec::new()).await
	}

	/// Removes the payjoin classification from the payment of `txid`, a spend of a payjoin
	/// sender's inputs that isn't the payjoin.
	///
	/// Wallet sync keeps the payjoin and a spend that replaced it in one record, which moves to
	/// the spend but keeps the classification [`Self::classify_payjoin`] gave the payjoin, as when
	/// a reorg lets the sender's fallback confirm in its place.
	pub(crate) async fn unclassify_payjoin(&self, txid: Txid) -> Result<(), Error> {
		let stores = self.payment_stores.lock().await;

		let Some(id) = self.find_payment_by_txid(txid).await? else {
			return Ok(());
		};
		stores
			.mutate_payment(&id, |existing| {
				let current = existing?;
				match current.kind {
					PaymentKind::Onchain {
						txid: record_txid,
						tx_type: Some(TransactionType::Payjoin),
						..
					} if record_txid == txid => {
						let mut updated = current.clone();
						if let PaymentKind::Onchain { ref mut tx_type, .. } = updated.kind {
							*tx_type = None;
						}
						Some(updated)
					},
					_ => None,
				}
			})
			.await?;
		Ok(())
	}

	/// The hash of the wallet's chain tip.
	pub(crate) fn best_block_hash(&self) -> bitcoin::BlockHash {
		self.inner.lock().expect("lock").latest_checkpoint().hash()
	}

	/// Reports whether a payjoin fallback transaction still needs broadcasting.
	///
	/// The fallback spends the sender's inputs and pays us, so wallet sync picks it up, as it does
	/// any competing spend of the sender's inputs that also pays us, such as the payjoin itself. A
	/// competing spend paying only others never enters the wallet's graph, so to the wallet it
	/// leaves the fallback unresolved.
	pub(crate) fn payjoin_fallback_status(
		&self, fallback_tx: &Transaction,
	) -> PayjoinFallbackStatus {
		let spends = self.spends_of_outpoints(fallback_tx.input.iter().map(|i| i.previous_output));
		// Most confirmed first, so only the first can be buried deep enough.
		match spends.into_iter().next() {
			Some((tx, confirmations)) if confirmations >= ANTI_REORG_DELAY => {
				if tx.compute_txid() == fallback_tx.compute_txid() {
					PayjoinFallbackStatus::Confirmed
				} else {
					PayjoinFallbackStatus::Conflicted(tx)
				}
			},
			_ => PayjoinFallbackStatus::Unresolved,
		}
	}

	/// Returns the transactions in the wallet that spend any of `outpoints`, each with its number
	/// of confirmations (0 while unconfirmed), most confirmed first.
	///
	/// Used to settle a payjoin: the payjoin, the sender's fallback, and any other spend of the
	/// sender's inputs that pays us all reach the wallet through sync. A spend paying only others
	/// never does.
	pub(crate) fn spends_of_outpoints(
		&self, outpoints: impl IntoIterator<Item = OutPoint>,
	) -> Vec<(Transaction, u32)> {
		let locked_wallet = self.inner.lock().expect("lock");
		let tip_height = locked_wallet.latest_checkpoint().height();

		let mut seen = HashSet::new();
		let mut spends = Vec::new();
		for outpoint in outpoints {
			for spender in locked_wallet.tx_graph().outspends(outpoint) {
				if !seen.insert(*spender) {
					continue;
				}
				// `get_tx` is canonical-only, so a spend that lost a conflict doesn't count.
				let Some(wallet_tx) = locked_wallet.get_tx(*spender) else {
					continue;
				};
				let confirmations = match wallet_tx.chain_position {
					ChainPosition::Confirmed { anchor, .. } => {
						tip_height.saturating_sub(anchor.block_id.height).saturating_add(1)
					},
					ChainPosition::Unconfirmed { .. } => 0,
				};
				spends.push((wallet_tx.tx_node.tx.as_ref().clone(), confirmations));
			}
		}
		spends.sort_by(|a, b| b.1.cmp(&a.1));
		spends
	}

	/// Merges duplicate records wallet sync created for this funding payment's candidates before
	/// they were recorded as such. Sync re-keys an event for a round it cannot attribute to the
	/// funding record — not yet a candidate, so the funding-status gate reports it foreign — to
	/// the round's txid-derived id, creating a duplicate whose pending entry then shadows the
	/// funding record in [`Self::find_payment_by_txid`]'s direct probe. Once the
	/// round is a recorded candidate, the duplicate's confirmation (if any) belongs on the
	/// funding record: adopt it, then remove the duplicate and its pending entry. When no
	/// classified funding record exists under `id` yet, the duplicate's record moves under it
	/// instead. A duplicate wallet sync has already failed is left alone: its failure is settled
	/// history the funding record never carries, failing it removed the pending entry that would
	/// shadow the funding record, and [`Self::resolve_interactive_funding_id`] passes it over, so
	/// it is the record of a round that lost rather than a duplicate view of one.
	///
	/// Runs once a record's candidate history is written, so the funding-status gate accepts the
	/// candidates it adopts, and under the writer's lock acquisition, so sync cannot interleave.
	/// It is idempotent, so a caller may re-run it after a failure. The caller must hold the
	/// [`PaymentStores`] lock, per [`Self::apply_funding_status_update_locked`]'s contract.
	async fn merge_duplicate_candidate_records(
		&self, stores: &PaymentStoresGuard<'_>, id: PaymentId, candidates: &[FundingTxCandidate],
	) -> Result<(), Error> {
		for candidate in candidates {
			let duplicate_id = PaymentId(candidate.txid.to_byte_array());
			if duplicate_id == id {
				continue;
			}
			let duplicate = match stores.payment(&duplicate_id).await? {
				Some(duplicate) if duplicate.status != PaymentStatus::Failed => duplicate,
				_ => continue,
			};
			// Only a duplicate view of one of this payment's rounds qualifies: a record wallet
			// sync created for the round before it was a candidate, whether left untyped,
			// classified as a plain funding, or classified as an interactive funding by the facts
			// the round's `SpliceNegotiated` event records. Its transaction is a later candidate
			// when sync saw a replacement of the round it was created for. Anything else keyed by
			// the txid-derived id is left alone.
			let (duplicate_txid, status, tx_type) = match &duplicate.kind {
				PaymentKind::Onchain {
					txid,
					status,
					tx_type:
						tx_type @ (None
						| Some(
							TransactionType::Funding { .. }
							| TransactionType::InteractiveFunding { .. },
						)),
				} if candidates.iter().any(|candidate| candidate.txid == *txid) => {
					(*txid, status.clone(), tx_type.clone())
				},
				_ => continue,
			};
			// Only a confirmation is worth adopting; an unconfirmed duplicate doesn't carry
			// anything the record needs — the actively-broadcast candidate stays the record's
			// current txid.
			if matches!(status, ConfirmationStatus::Confirmed { .. }) {
				let entry = stores.tracked_payment(&id).await?;
				match self
					.apply_funding_status_update_locked(
						stores,
						id,
						entry,
						duplicate_txid,
						status.clone(),
					)
					.await?
				{
					FundingStatusUpdate::Applied => {},
					// No classified funding record under `id` to adopt into: wallet sync
					// hasn't seen any of this payment's rounds yet, or has only seen rounds this
					// node didn't contribute to. The duplicate's record is the round's, so it moves
					// under `id`, as a pending record for graduation to settle, with the figures
					// the facts report for the round in place of the wallet's view of it when
					// they have an amount, as in [`Self::create_payment_from_tx`].
					FundingStatusUpdate::NotFunding => {
						let figures = self
							.channel_tx_facts_store
							.get(&duplicate_txid)
							.await?
							.and_then(|facts| facts.local_figures);
						let (amount_msat, fee_paid_msat, direction) = match figures {
							Some(figures) if figures.amount_msat.is_some() => {
								(figures.amount_msat, figures.fee_paid_msat, figures.direction)
							},
							_ => (
								duplicate.amount_msat,
								duplicate.fee_paid_msat,
								duplicate.direction,
							),
						};
						let payment = PaymentDetails::new(
							id,
							PaymentKind::Onchain { txid: duplicate_txid, status, tx_type },
							amount_msat,
							fee_paid_msat,
							direction,
							PaymentStatus::Pending,
						);
						stores.insert_or_update_payment(payment.clone()).await?;
						self.upsert_tracked_payment(stores, payment, Vec::new()).await?;
					},
					FundingStatusUpdate::Foreign => {
						debug_assert!(false, "a candidate is never foreign to its own payment");
						continue;
					},
				}
			}
			log_debug!(
				self.logger,
				"Merging duplicate payment record for funding transaction {}",
				duplicate_txid,
			);
			// Pending entry first: the retry of a failure between these two removals rediscovers
			// the duplicate through its payment record. Removed the other way around, the
			// leftover pending entry would be unreachable to the retry yet keep shadowing the
			// funding record in `find_payment_by_txid`'s direct probe.
			stores.remove_tracked_payment(&duplicate_id).await?;
			stores.remove_payment(&duplicate_id).await?;
		}
		Ok(())
	}

	/// Returns the wallet's view of a transaction as `(amount_msat, fee_msat, direction)`.
	pub(crate) fn onchain_payment_fields(
		&self, tx: &Transaction,
	) -> (Option<u64>, Option<u64>, PaymentDirection) {
		let locked_wallet = self.inner.lock().expect("lock");
		self.onchain_payment_fields_locked(&locked_wallet, tx)
	}

	/// [`Self::onchain_payment_fields`] against an already-locked wallet, so callers that hold the
	/// lock (e.g. [`Self::create_payment_from_tx`]) can reuse the derivation without re-locking.
	fn onchain_payment_fields_locked(
		&self, locked_wallet: &PersistedWallet<KVStoreWalletPersister>, tx: &Transaction,
	) -> (Option<u64>, Option<u64>, PaymentDirection) {
		let fee = locked_wallet.calculate_fee(tx).unwrap_or(Amount::ZERO);
		let (sent, received) = locked_wallet.sent_and_received(tx);
		let fee_sat = fee.to_sat();

		let (direction, amount_msat) = if sent > received {
			(
				PaymentDirection::Outbound,
				Some(
					(sent.to_sat().saturating_sub(fee_sat).saturating_sub(received.to_sat()))
						* 1000,
				),
			)
		} else {
			(
				PaymentDirection::Inbound,
				Some(
					received.to_sat().saturating_sub(sent.to_sat().saturating_sub(fee_sat)) * 1000,
				),
			)
		};

		(amount_msat, Some(fee_sat * 1000), direction)
	}

	/// Builds the payment record for `tx`, classifying what the transaction is from `provenance`.
	///
	/// The provenance is read by the caller rather than here, because reading it awaits the facts
	/// store while this runs under the wallet lock.
	fn create_payment_from_tx(
		&self, locked_wallet: &PersistedWallet<KVStoreWalletPersister>, txid: Txid,
		payment_id: PaymentId, tx: &Transaction, provenance: &TxProvenance,
		payment_status: PaymentStatus, confirmation_status: ConfirmationStatus,
	) -> PaymentDetails {
		let kind = PaymentKind::Onchain {
			txid,
			status: confirmation_status,
			tx_type: provenance.classify(tx),
		};

		// The figures a producer reported take precedence over the wallet's view: an
		// interactively negotiated funding spends an output both parties own, which the wallet
		// reads as this node having spent all of it. Figures that don't have an amount only attribute the
		// transaction to a payment: the signing writes them for the rounds this node didn't
		// contribute to, so that such a round confirms under the payment. This node didn't
		// contribute an input to it, so the wallet's view of it is left to stand.
		let (amount_msat, fee_paid_msat, direction) = match provenance.local_figures() {
			Some(figures) if figures.amount_msat.is_some() => {
				(figures.amount_msat, figures.fee_paid_msat, figures.direction)
			},
			_ => self.onchain_payment_fields_locked(locked_wallet, tx),
		};

		PaymentDetails::new(payment_id, kind, amount_msat, fee_paid_msat, direction, payment_status)
	}

	/// Inserts or refreshes the tracker entry tracking `payment` toward graduation. The
	/// entry is written only when it is new or the transaction, conflicts or channels it tracks
	/// change: a change of the record's status or confirmation alone is the record's to carry.
	///
	/// Every write of an on-chain payment record happens under the lock `stores` holds, so the
	/// record read here cannot go stale before the entry is written.
	async fn upsert_tracked_payment(
		&self, stores: &PaymentStoresGuard<'_>, payment: PaymentDetails,
		conflicting_txids: Vec<Txid>,
	) -> Result<(), Error> {
		let id = payment.id;
		// Only `Pending` payments belong in the payment tracker.
		let record = stores.payment(&id).await?.unwrap_or(payment);
		if record.status != PaymentStatus::Pending {
			return Ok(());
		}
		let (txid, channels) = match &record.kind {
			PaymentKind::Onchain { txid, tx_type, .. } => match tx_type {
				Some(TransactionType::InteractiveFunding { channels }) => (*txid, &channels[..]),
				_ => (*txid, &[][..]),
			},
			_ => return Ok(()),
		};
		stores
			.mutate_tracked_payment(&id, |existing| {
				let mut changed = existing.is_none();
				let mut entry = existing
					.cloned()
					.unwrap_or_else(|| TrackedOnchainPayment::new(id, txid, Vec::new()));
				changed |= entry.merge_observed(txid, conflicting_txids);
				changed |= entry.track_funding_channels(channels);
				changed.then_some(entry)
			})
			.await?;
		Ok(())
	}

	/// Removes the payment with the given id from the payment store, along with any tracker
	/// entry indexing its txids. An orphaned entry would keep resolving those txids to the removed
	/// record — routing later wallet-sync events to a payment that no longer exists — and nothing
	/// would ever clean it up, since graduation only removes entries whose record is still live.
	///
	/// What this node recorded about the transactions themselves stays behind: those facts
	/// describe transactions that happened, and classifying a later transaction — a close
	/// spending a funding output, say — still reads them.
	pub(crate) async fn remove_payment(&self, payment_id: &PaymentId) -> Result<(), Error> {
		// Hold the cross-store lock so the two-store removal cannot interleave with a sync arm's
		// or a funding-record writer's resolve-then-write sequence. The pending entry goes first: a failure
		// in between then leaves an unindexed record (benign, and the retry removes it) rather
		// than an entry indexing a removed record.
		let stores = self.payment_stores.lock().await;
		stores.remove_tracked_payment(payment_id).await?;
		stores.remove_payment(payment_id).await
	}

	/// The payment the transaction `target_txid` belongs to, as far as anything on record says.
	///
	/// A round of an interactive funding identifies its payment outright, in the facts the
	/// signing recorded about it — about the round it signed and about every other candidate of
	/// the history, including the rounds this node didn't contribute to. That is the only answer
	/// that holds before the payment record exists, and the only one left once the record
	/// graduated out of the payment tracker. Otherwise the payment tracker is asked, by the record's
	/// own transaction, by its candidate history and by the conflicts wallet sync listed for it.
	async fn find_payment_by_txid(&self, target_txid: Txid) -> Result<Option<PaymentId>, Error> {
		let self_facts = self.channel_tx_facts_store.get(&target_txid).await;
		Ok(self.find_payment_of_tx(target_txid, &self_facts).await?.0)
	}

	/// [`Self::find_payment_by_txid`] from an already made read of the transaction's own facts,
	/// returning the pending entry the payment was found through, if any. A failed read is
	/// logged and leaves the answer to the payment tracker.
	async fn find_payment_of_tx(
		&self, target_txid: Txid, self_facts: &Result<Option<ChannelTxFacts>, Error>,
	) -> Result<(Option<PaymentId>, Option<TrackedOnchainPayment>), Error> {
		match self_facts {
			Ok(facts) => {
				if let Some(figures) = facts.as_ref().and_then(|facts| facts.local_figures.as_ref())
				{
					return Ok((Some(figures.funding_payment_id), None));
				}
			},
			Err(e) => {
				log_error!(
					self.logger,
					"Failed to read what this node recorded about transaction {}: {}",
					target_txid,
					e,
				);
			},
		}

		let direct_payment_id = PaymentId(target_txid.to_byte_array());
		if let Some(entry) = self.payment_stores.tracked_payment(&direct_payment_id).await? {
			return Ok((Some(direct_payment_id), Some(entry)));
		}

		let owns = |p: &TrackedOnchainPayment| {
			p.txid == Some(target_txid)
				// A middle RBF round is not the record's current txid and may never have
				// received a `TxReplaced` event of its own, so map any of its candidate txids
				// (an earlier RBF round may confirm) back to the record.
				|| p.candidate(target_txid).is_some()
		};
		let mut matches = self
			.payment_stores
			.tracked_payments(|p| owns(p) || p.conflicting_txids.contains(&target_txid))
			.await;
		// An entry lists the transactions that replaced its own, so a transaction another entry
		// records as its own (a splice round that replaced a close, say) matches both. The entry
		// that owns it is its record; the conflict listing is only how a replaced round of a
		// record with no candidates (an ordinary payment's RBF history) maps back to its record.
		let index = matches.iter().position(|p| owns(p)).unwrap_or(0);
		if index < matches.len() {
			let entry = matches.swap_remove(index);
			return Ok((Some(entry.id()), Some(entry)));
		}

		Ok((None, None))
	}

	/// If `payment_id` refers to a classified funding payment, refreshes its confirmation status
	/// and the candidate txid the event refers to, while preserving the contribution-derived
	/// amount/fee and `tx_type` that wallet sync must not recompute from its own view: the wallet's
	/// `sent`/`received` don't capture our contribution to a shared funding output. Returns
	/// [`FundingStatusUpdate::Applied`] when it handled the payment, so the caller skips the
	/// default on-chain path — or [`FundingStatusUpdate::Foreign`] when the transaction is not
	/// part of the payment's funding history, so the caller records it under its own id.
	/// Graduation to `Succeeded` is left to `ChainTipChanged` after `ANTI_REORG_DELAY`.
	///
	/// The caller must hold the [`PaymentStores`] lock — from resolving `payment_id`
	/// through its own last write, not just across this call — so that a funding-record writer's
	/// two-store write pair cannot interleave with the caller's decision sequence. The `stores` guard
	/// proves the lock is held across this call; the rest of that contract is the caller's.
	/// `tracked_payment` is the entry under `payment_id`, read under the same hold of the lock.
	async fn apply_funding_status_update_locked(
		&self, stores: &PaymentStoresGuard<'_>, payment_id: PaymentId,
		tracked_payment: Option<TrackedOnchainPayment>, event_txid: Txid,
		confirmation_status: ConfirmationStatus,
	) -> Result<FundingStatusUpdate, Error> {
		// The caller's lock keeps the candidate history stable. The funding-type gate, the
		// candidate lookup, and the write then share the payment store's mutation lock: against a
		// separate payment `get`, a funding-record write merging in between would have its
		// `tx_type` and contribution figures clobbered by this stale snapshot.
		let mut outcome = FundingStatusUpdate::NotFunding;
		let mut handled = None;
		stores
			.mutate_payment(&payment_id, |existing| {
				let payment = existing?;
				let (current_txid, tx_type) = match &payment.kind {
					PaymentKind::Onchain {
						txid,
						tx_type:
							tx_type @ Some(
								TransactionType::Funding { .. }
								| TransactionType::InteractiveFunding { .. },
							),
						..
					} => (*txid, tx_type.clone()),
					_ => return None,
				};
				// Adopt the event's txid only when the transaction is part of this payment's
				// funding history: its current txid or a classified candidate. A conflicting
				// transaction that is neither — a close also spends the funding outpoint — must
				// not overwrite the record.
				let owns_event_tx = event_txid == current_txid
					|| tracked_payment.as_ref().is_some_and(|p| p.candidate(event_txid).is_some());
				if !owns_event_tx {
					outcome = FundingStatusUpdate::Foreign;
					return None;
				}
				// Report the figures of the candidate that actually confirmed, which need not be
				// the last one broadcast (an earlier, lower-fee candidate may win) and may carry
				// no figures at all (`None`) for a round we didn't contribute to. (`direction` is
				// invariant across a splice's candidates and cannot be changed through the store
				// anyway.)
				let mut target = payment.clone();
				if let Some(candidate) =
					tracked_payment.as_ref().and_then(|p| p.candidate(event_txid))
				{
					target.amount_msat = candidate.amount_msat;
					target.fee_paid_msat = candidate.fee_paid_msat;
				}
				target.kind =
					PaymentKind::Onchain { txid: event_txid, status: confirmation_status, tx_type };

				// Merge through the update machinery so its rules (e.g. which fields a merge may
				// touch) keep applying, and skip the write when nothing changed.
				let mut merged = payment.clone();
				if merged.update(target.to_update()) {
					handled = Some(merged.clone());
					Some(merged)
				} else {
					handled = Some(payment.clone());
					None
				}
			})
			.await?;
		let Some(payment) = handled else {
			return Ok(outcome);
		};
		// The confirmed candidate may have become the record's transaction, which the pending entry
		// then has to track; as on the default `TxConfirmed` path, the entry is written only if
		// that changes it. An empty conflicting-txids list leaves any stored conflicts intact.
		if payment.status == PaymentStatus::Pending {
			self.upsert_tracked_payment(stores, payment, Vec::new()).await?;
		}
		Ok(FundingStatusUpdate::Applied)
	}

	pub(crate) async fn bump_fee_rbf(
		&self, payment_id: PaymentId, fee_rate: Option<FeeRate>, cur_anchor_reserve_sats: u64,
	) -> Result<Txid, Error> {
		let payment = self.payment_stores.payment(&payment_id).await?.ok_or_else(|| {
			log_error!(self.logger, "Payment {} not found in payment store", payment_id);
			Error::InvalidPaymentId
		})?;

		let txid = match &payment.kind {
			PaymentKind::Onchain { txid, .. } => *txid,
			_ => {
				log_error!(
					self.logger,
					"Payment {} is not an on-chain payment, cannot be replaced via RBF",
					payment_id
				);
				return Err(Error::InvalidPaymentId);
			},
		};

		// The transaction and whether the wallet owns every input it spends, read before the
		// persister lock so what this node recorded about the transaction can be consulted
		// without holding it. `list_output` rather than `get_utxo`, so an output this very
		// transaction spends still counts as the wallet's.
		let owned_inputs = {
			let locked_wallet = self.inner.lock().expect("lock");
			let tx = locked_wallet.tx_details(txid).map(|details| details.tx.deref().clone());
			tx.map(|tx| {
				let owned: HashSet<OutPoint> =
					locked_wallet.list_output().map(|output| output.outpoint).collect();
				let all_owned = tx.input.iter().all(|input| owned.contains(&input.previous_output));
				(tx, all_owned)
			})
		};
		let Some((old_tx, all_inputs_owned)) = owned_inputs else {
			log_error!(self.logger, "Transaction {} not found in wallet", txid);
			return Err(Error::InvalidPaymentId);
		};

		// Only an ordinary payment of this wallet's may be replaced, decided positively rather
		// than by exclusion: what this node recorded must make nothing of the transaction, and
		// every input must be an output this wallet owns and can re-sign. A transaction absent
		// from every recorded fact is therefore still refused when it reaches beyond the
		// wallet's own coins, rather than passing for want of a reason to reject it.
		//
		// Anything a channel of this node's has a claim on is driven by LDK's funding, splice and
		// close lifecycle rather than by the on-chain wallet: replacing it would broadcast a
		// transaction LDK isn't tracking, and an interactively negotiated funding cannot be
		// re-signed by this node alone. Fee-bumping a pending splice goes through
		// `bump_channel_funding_fee` instead. A fact that cannot be read is no answer about the
		// transaction, and refuses the replacement with the error.
		let self_facts = self.channel_tx_facts_store.get(&txid).await?;
		let provenance = self.read_tx_provenance(self_facts, &old_tx).await?;
		if let Some(tx_type) = provenance.classify(&old_tx) {
			log_error!(
				self.logger,
				"Cannot RBF payment {} via bump_fee_rbf: {} is {:?}; a pending splice is fee-bumped with bump_channel_funding_fee",
				payment_id,
				txid,
				tx_type,
			);
			return Err(Error::InvalidPaymentId);
		}

		// The recorded facts can miss a channel's funding transaction: a report the facts store
		// had no room for, or failed to write, is dropped, and wallet sync then records the
		// transaction as an ordinary outbound payment. The node's channel outputs include the
		// funding output of every channel it has, so check them as well. If the channel state
		// cannot be consulted, refuse, since whether the transaction funds a channel is then
		// unknown.
		let Some(channel_outputs) =
			self.channel_liveness.get().and_then(|liveness| liveness.channel_outputs())
		else {
			log_error!(
				self.logger,
				"Cannot RBF payment {}: the node's channel state cannot be consulted for whether {} funds a channel",
				payment_id,
				txid,
			);
			return Err(Error::WalletOperationFailed);
		};
		if channel_outputs.iter().any(|output| output.txid == txid) {
			log_error!(
				self.logger,
				"Cannot RBF payment {} via bump_fee_rbf: an output of {} belongs to a channel of this node's; a pending splice is fee-bumped with bump_channel_funding_fee",
				payment_id,
				txid,
			);
			return Err(Error::InvalidPaymentId);
		}

		if !all_inputs_owned {
			log_error!(
				self.logger,
				"Cannot RBF payment {}: transaction {} spends inputs this wallet does not own",
				payment_id,
				txid,
			);
			return Err(Error::InvalidPaymentId);
		}

		if let PaymentKind::Onchain { status, .. } = &payment.kind {
			match status {
				ConfirmationStatus::Confirmed { .. } => {
					log_error!(
						self.logger,
						"Transaction {} is already confirmed and cannot be replaced via RBF",
						payment_id
					);
					return Err(Error::InvalidPaymentId);
				},
				ConfirmationStatus::Unconfirmed => {},
			}
		}

		if payment.direction != PaymentDirection::Outbound {
			log_error!(
				self.logger,
				"Cannot RBF payment {}: only outbound payments can be replaced",
				payment_id
			);
			return Err(Error::InvalidPaymentId);
		}

		let mut locked_persister = self.persister.lock().await;
		let mut locked_wallet = self.inner.lock().expect("lock");

		let old_fee_rate = locked_wallet.calculate_fee_rate(&old_tx).map_err(|e| {
			log_error!(self.logger, "Failed to calculate fee rate of transaction {}: {}", txid, e);
			Error::WalletOperationFailed
		})?;

		// BIP 125 requires the replacement to pay a higher fee rate than the original.
		// The minimum increase is the incremental relay fee.
		let min_required_fee_rate_sat_per_kwu =
			old_fee_rate.to_sat_per_kwu() + INCREMENTAL_RELAY_FEE_SAT_PER_1000_WEIGHT as u64;

		let confirmation_target = ConfirmationTarget::OnchainPayment;
		let estimated_fee_rate = self.fee_estimator.estimate_fee_rate(confirmation_target);

		// Use the higher of minimum RBF requirement or current network estimate
		let final_fee_rate_sat_per_kwu =
			min_required_fee_rate_sat_per_kwu.max(estimated_fee_rate.to_sat_per_kwu());
		let final_fee_rate =
			fee_rate.unwrap_or_else(|| FeeRate::from_sat_per_kwu(final_fee_rate_sat_per_kwu));

		let mut psbt = {
			let mut builder = locked_wallet.build_fee_bump(txid).map_err(|e| {
				log_error!(self.logger, "BDK fee bump failed for {}: {:?}", txid, e);
				match e {
					BuildFeeBumpError::TransactionNotFound(_) => Error::InvalidPaymentId,
					BuildFeeBumpError::TransactionConfirmed(_) => {
						log_error!(self.logger, "Payment {} is already confirmed", payment_id);
						Error::InvalidPaymentId
					},
					BuildFeeBumpError::IrreplaceableTransaction(_) => {
						Error::OnchainTxCreationFailed
					},
					BuildFeeBumpError::FeeRateUnavailable => Error::FeerateEstimationUpdateFailed,
					BuildFeeBumpError::UnknownUtxo(_) => Error::OnchainTxCreationFailed,
					BuildFeeBumpError::InvalidOutputIndex(_) => Error::OnchainTxCreationFailed,
				}
			})?;

			builder.fee_rate(final_fee_rate);

			match builder.finish() {
				Ok(psbt) => Ok(psbt),
				Err(CreateTxError::FeeRateTooLow { required: required_fee_rate }) => {
					if fee_rate.is_some() {
						log_error!(
							self.logger,
							"Provided fee rate {} is too low for RBF fee bump of txid {}, required minimum fee rate: {}",
							fee_rate.expect("fee rate is set"),
							txid,
							required_fee_rate
						);
						return Err(Error::InvalidFeeRate);
					}

					log_info!(self.logger, "BDK requires higher fee rate: {}", required_fee_rate);

					// BDK may require a higher fee rate than our estimate due to
					// differences in UTXO selection or transaction weight calculations.
					// We cap the retry at 1.5x our target fee rate as a safety bound
					// to avoid overpaying.
					let max_allowed_fee_rate = FeeRate::from_sat_per_kwu(
						final_fee_rate_sat_per_kwu.saturating_mul(3).saturating_div(2),
					);
					if required_fee_rate > max_allowed_fee_rate {
						log_error!( self.logger, "BDK required fee rate {} exceeds sanity cap {} (1.5x our estimate) for tx {}", required_fee_rate, max_allowed_fee_rate, txid );
						return Err(Error::InvalidFeeRate);
					}

					let mut builder = locked_wallet.build_fee_bump(txid).map_err(|e| {
						log_error!(self.logger, "BDK fee bump retry failed for {}: {:?}", txid, e);
						Error::InvalidFeeRate
					})?;

					builder.fee_rate(required_fee_rate);
					builder.finish().map_err(|e| {
						log_error!(
							self.logger,
							"Failed to finish PSBT with required fee rate: {:?}",
							e
						);
						Error::InvalidFeeRate
					})
				},
				Err(e) => {
					log_error!(self.logger, "Failed to create fee bump PSBT: {:?}", e);
					Err(Error::InvalidFeeRate)
				},
			}?
		};

		let old_fee_sats = locked_wallet
			.calculate_fee(&old_tx)
			.map_err(|e| {
				log_error!(self.logger, "Failed to calculate fee of transaction {}: {}", txid, e);
				Error::WalletOperationFailed
			})?
			.to_sat();
		let replacement_fee_sats = locked_wallet
			.calculate_fee(&psbt.unsigned_tx)
			.map_err(|e| {
				log_error!(
					self.logger,
					"Failed to calculate fee of replacement transaction for {}: {}",
					txid,
					e
				);
				Error::WalletOperationFailed
			})?
			.to_sat();
		let additional_fee_sats = replacement_fee_sats.saturating_sub(old_fee_sats);
		let spendable_amount_sats = self
			.get_balances_inner(&locked_wallet, cur_anchor_reserve_sats)
			.map(|(_, s)| s)
			.unwrap_or(0);
		if spendable_amount_sats < additional_fee_sats {
			log_error!(
				self.logger,
				"Unable to bump fee due to insufficient reserve-preserving funds. \
					Available: {}sats, required additional fee: {}sats, reserve: {}sats",
				spendable_amount_sats,
				additional_fee_sats,
				cur_anchor_reserve_sats,
			);
			return Err(Error::InsufficientFunds);
		}

		match locked_wallet.sign_with_signers(
			&mut psbt,
			&self.signers.each_ref(),
			SignOptions::default(),
		) {
			Ok(finalized) => {
				if !finalized {
					log_error!(self.logger, "Failed to finalize signing for fee bump of {}", txid);
					return Err(Error::OnchainTxCreationFailed);
				}
			},
			Err(err) => {
				log_error!(
					self.logger,
					"Failed to sign fee bump transaction for {}: {}",
					txid,
					err
				);
				return Err(err.into());
			},
		}

		let fee_bumped_tx = psbt.extract_tx().map_err(|e| {
			log_error!(self.logger, "Failed to extract fee bump transaction for {}: {}", txid, e);
			e
		})?;

		let new_txid = fee_bumped_tx.compute_txid();

		// See `send_to_address`: a further bump or send before the next sync builds on the
		// replacement rather than on the transaction it replaces.
		let seen_at = Self::next_seen_at(&locked_wallet, &fee_bumped_tx);
		locked_wallet.apply_unconfirmed_txs([(fee_bumped_tx.clone(), seen_at)]);

		let change_set = locked_wallet.take_staged().unwrap_or_default();
		drop(locked_wallet);

		// The replacement's provenance is only readable once the wallet lock is released, and
		// only knowable once the replacement exists: its inputs are what decides which facts the
		// classification rests on.
		let provenance = self.tx_provenance(new_txid, &fee_bumped_tx).await;
		let new_payment = {
			let locked_wallet = self.inner.lock().expect("lock");
			self.create_payment_from_tx(
				&locked_wallet,
				new_txid,
				payment.id,
				&fee_bumped_tx,
				&provenance,
				PaymentStatus::Pending,
				ConfirmationStatus::Unconfirmed,
			)
		};

		let recorded = async {
			locked_persister.persist_changeset(change_set).await.map_err(|e| {
				log_error!(
					self.logger,
					"Failed to persist wallet after fee bump of {}: {}",
					txid,
					e
				);
				Error::PersistenceFailed
			})?;

			// Taken after the persister, the order wallet sync takes the two locks in.
			let stores = self.payment_stores.lock().await;
			// Wallet sync maps a replaced transaction to its payment with `find_payment_by_txid`.
			// From the second bump on, the replaced `txid` matches only through the tracker
			// entry's `conflicting_txids`. A non-empty list in an update replaces the stored one,
			// so extend it rather than writing just `txid`.
			let mut conflicting_txids = stores
				.tracked_payment(&payment.id)
				.await?
				.map(|pending| pending.conflicting_txids)
				.unwrap_or_default();
			if !conflicting_txids.contains(&txid) {
				conflicting_txids.push(txid);
			}
			stores.insert_or_update_payment(new_payment.clone()).await?;
			self.upsert_tracked_payment(&stores, new_payment, conflicting_txids).await
		}
		.await;
		if let Err(e) = recorded {
			// The bump is reported as failed and the replacement is not broadcast, so the wallet
			// and the payment's record go back to the transaction it would have replaced.
			self.inner.lock().expect("lock").apply_evicted_txs([(new_txid, seen_at)]);
			let stores = self.payment_stores.lock().await;
			if let Err(e) = stores.insert_or_update_payment(payment).await {
				log_error!(self.logger, "Failed to restore the payment of a failed bump: {}", e);
			}
			return Err(e);
		}

		self.broadcaster.broadcast(fee_bumped_tx);

		log_info!(self.logger, "RBF successful: replaced {} with {}", txid, new_txid);

		Ok(new_txid)
	}

	/// Check if a script belongs to this wallet
	pub(crate) fn is_mine(&self, script: ScriptBuf) -> Result<bool, Error> {
		let locked_wallet = self.inner.lock().expect("lock");
		Ok(locked_wallet.is_mine(script))
	}

	/// Check if an outpoint belongs to this wallet.
	pub(crate) fn is_my_outpoint(&self, outpoint: &OutPoint) -> Result<bool, Error> {
		let locked_wallet = self.inner.lock().expect("lock");

		let script_pubkey = match locked_wallet.tx_details(outpoint.txid) {
			Some(details) => match details.tx.output.get(outpoint.vout as usize) {
				Some(txout) => txout.script_pubkey.clone(),
				None => return Ok(false),
			},
			None => return Ok(false),
		};

		Ok(locked_wallet.is_mine(script_pubkey))
	}

	#[allow(deprecated)]
	pub(crate) fn process_psbt(&self, mut psbt: Psbt) -> Result<Psbt, Error> {
		let locked_wallet = self.inner.lock().expect("lock");

		let sign_options = SignOptions { trust_witness_utxo: true, ..Default::default() };

		locked_wallet.sign(&mut psbt, sign_options).map_err(|e| {
			log_error!(self.logger, "Failed to sign PSBT: {}", e);
			Error::WalletOperationFailed
		})?;

		// Return the signed PSBT (not extracted transaction)
		Ok(psbt)
	}

	pub(crate) fn list_unspent_confirmed_utxos(&self) -> Result<Vec<Utxo>, Error> {
		self.list_confirmed_utxos_inner().map_err(|()| Error::WalletOperationFailed)
	}
}

/// Whether a `tx_add_input` message carrying `prevtx` fits a Lightning message.
///
/// The message announces an input of an interactively built transaction along with the whole
/// transaction the input spends from. Mirrors the check LDK applies to a funding contribution.
fn fits_tx_add_input(prevtx: &Transaction) -> bool {
	use lightning::util::ser::Writeable;
	const MESSAGE_TYPE_LEN: usize = 2;
	const MAX_MESSAGE_LEN: usize = u16::MAX as usize;
	let message_without_prevtx = TxAddInput {
		channel_id: ChannelId([0; 32]),
		serial_id: 0,
		prevtx: None,
		prevtx_out: 0,
		sequence: 0,
		shared_input_txid: None,
	};
	MESSAGE_TYPE_LEN + message_without_prevtx.serialized_length() + prevtx.serialized_length()
		<= MAX_MESSAGE_LEN
}

struct LocalStakeAggregate {
	amount_msat: Option<u64>,
	fee_paid_msat: Option<u64>,
	direction: PaymentDirection,
}

/// Aggregates our net stake across the channels of a single [`FundingCandidate`] by summing each
/// channel's signed [`FundingContribution::net_value`]. Returns no amount if we contributed to none
/// of them.
fn aggregate_local_stakes(candidate: &FundingCandidate) -> LocalStakeAggregate {
	let mut net_stake = SignedAmount::ZERO;
	let mut fee = Amount::ZERO;
	let mut have_contribution = false;
	for channel in &candidate.channels {
		if let Some(contribution) = channel.contribution.as_ref() {
			have_contribution = true;
			net_stake += contribution.net_value();
			// `estimated_fee` is our per-contributor share, so summing across channels is correct.
			fee += contribution.estimated_fee();
		}
	}
	if !have_contribution {
		return LocalStakeAggregate {
			amount_msat: None,
			fee_paid_msat: None,
			direction: PaymentDirection::Outbound,
		};
	}
	// Direction is from our on-chain wallet's perspective: a positive net stake funds the channel
	// (Outbound), while a negative one is a splice-out that returns funds to the wallet (Inbound).
	let direction = if net_stake >= SignedAmount::ZERO {
		PaymentDirection::Outbound
	} else {
		PaymentDirection::Inbound
	};
	LocalStakeAggregate {
		amount_msat: Some(net_stake.unsigned_abs().to_sat() * 1000),
		fee_paid_msat: Some(fee.to_sat() * 1000),
		direction,
	}
}

/// The transaction of `record` while it is a pending on-chain payment.
fn pending_onchain_txid(record: &PaymentDetails) -> Option<Txid> {
	match record.kind {
		PaymentKind::Onchain { txid, .. } if record.status == PaymentStatus::Pending => Some(txid),
		_ => None,
	}
}

/// Lists a channel's pending splice rounds that have a transaction — the negotiated predecessors
/// and the round awaiting signatures, in LDK's order, each with this node's contribution to it —
/// as the [`FundingCandidate`]s LDK hands the broadcaster for the round, for recording the round
/// when signing it. A contribution still queued behind the pending rounds has no transaction and
/// is left out; a channel with no pending splice yields nothing.
pub(crate) fn funding_candidates(
	details: Option<&SpliceDetails>, counterparty_node_id: PublicKey, channel_id: ChannelId,
) -> Vec<FundingCandidate> {
	details
		.map(|details| details.candidates.as_slice())
		.unwrap_or(&[])
		.iter()
		.filter_map(|candidate| {
			let txid = round_txid(candidate)?;
			Some(FundingCandidate {
				txid,
				channels: vec![ChannelFunding {
					counterparty_node_id,
					channel_id,
					purpose: FundingPurpose::Splice,
					contribution: candidate.contribution.clone(),
				}],
			})
		})
		.collect()
}

/// The transaction of a pending splice round, once it has one: a negotiated round's, or the
/// round awaiting signatures'.
fn round_txid(candidate: &SpliceCandidateDetails) -> Option<Txid> {
	match &candidate.status {
		SpliceCandidateStatus::Negotiated { txid, .. }
		| SpliceCandidateStatus::AwaitingSignatures { txid, .. } => Some(*txid),
		_ => None,
	}
}

/// The splice rounds LDK tracks for a channel, as [`Wallet::drop_abandoned_splice_rounds`] takes
/// them: the pending rounds with a transaction, as [`funding_candidates`] lists them, and the
/// channel's current funding. A zero-conf splice is promoted to the funding as soon as
/// `splice_locked` is exchanged, before its transaction confirms, so it leaves the pending rounds
/// while its record may still await the `SpliceNegotiated` event that marks it broadcast.
pub(crate) fn tracked_splice_rounds(
	details: Option<&SpliceDetails>, funding_txo: Option<LdkOutPoint>,
) -> Vec<Txid> {
	let mut tracked_rounds: Vec<Txid> = details
		.map(|details| details.candidates.as_slice())
		.unwrap_or(&[])
		.iter()
		.filter_map(round_txid)
		.collect();
	tracked_rounds.extend(funding_txo.map(|funding| funding.txid));
	tracked_rounds
}

/// The splice rounds LDK still tracks for a closed channel, as
/// [`Wallet::drop_abandoned_splice_rounds`] takes them: the channel's last funding — which a
/// zero-conf splice may have become before its transaction confirmed — and every transaction the
/// channel's monitor still watches. The channel manager forgets a pending round with the channel,
/// and what it reports for one awaiting the counterparty's signatures is queued after
/// `ChannelClosed`, but the monitor keeps watching every pending round the counterparty's
/// `commitment_signed` reached and the background processor has flushed to it — the monitor's
/// updates land after the manager's, deferred to that flush — until a sibling locks or the close
/// matures, and our signatures cannot have left the node before that update was persisted: such a
/// round may yet confirm and is left to wallet sync or `DiscardFunding` to resolve, while a round
/// the monitor never watched never had our signatures released. A round whose `commitment_signed`
/// the manager processed since the last flush therefore still looks unwatched here, and is dropped
/// from its record as a round that was never broadcast. That is the right outcome for the record:
/// our `tx_signatures` for a splice round are released only once the monitor update its
/// `commitment_signed` produced has been persisted, whichever side sends first, so the counterparty
/// has nothing it could broadcast. The watched transactions also include the funding and whatever
/// spent it on chain, which no recorded round is. A funding the channel moved on from before it
/// confirmed — a zero-conf splice a later splice built on — is neither the last funding nor
/// watched, and can confirm still; the funding payments keep such rounds themselves (see
/// [`Wallet::resolve_promoted_splice_round`]).
pub(crate) fn closed_channel_tracked_rounds(
	funding_txo: Option<LdkOutPoint>, watched_txids: impl IntoIterator<Item = Txid>,
) -> Vec<Txid> {
	let mut tracked_rounds: Vec<Txid> =
		funding_txo.map(|funding| funding.txid).into_iter().collect();
	for txid in watched_txids {
		if !tracked_rounds.contains(&txid) {
			tracked_rounds.push(txid);
		}
	}
	tracked_rounds
}

/// The occasion on which [`Wallet::fail_funding_payments_without_tracked_round_locked`] resolves
/// a channel's funding payments by the rounds LDK still tracks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FundingResolution {
	/// The channel closed.
	Close,
	/// LDK promoted the given splice round to the channel's funding.
	Promotion(Txid),
}

/// The outcome of [`Wallet::fail_unconfirmed_funding_payment_locked`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FundingPaymentFailure {
	/// The payment was failed and its pending entry removed.
	Failed,
	/// The payment was failed already — by a pass whose entry removal was lost to a crash — and
	/// only the lingering entry was removed.
	EntryRemoved,
	/// The record no longer waits on the transaction, and the pass left it unchanged.
	MovedOn,
}

/// Generates a fresh funding-record [`PaymentId`] from the OS entropy source. The record is found
/// through its transaction history ([`Wallet::find_payment_by_txid`]), so the id only has to be
/// unique.
fn random_payment_id() -> PaymentId {
	let mut bytes = [0u8; 32];
	getrandom::fill(&mut bytes).expect("getrandom failed");
	PaymentId(bytes)
}

/// The outcome of [`Wallet::apply_funding_status_update_locked`].
enum FundingStatusUpdate {
	/// The event's transaction belongs to the funding payment; its refreshed confirmation status
	/// was applied (or was already current).
	Applied,
	/// The resolved payment is not a classified funding payment; the caller's default on-chain
	/// handling applies under the resolved id.
	NotFunding,
	/// The event's transaction is not part of the funding payment's history — e.g. a close
	/// spending the same funding outpoint — so the funding record must not adopt it; the caller
	/// should record the transaction under its own txid-derived id.
	Foreign,
}

impl Listen for Wallet {
	fn filtered_block_connected(
		&self, _header: &bitcoin::block::Header,
		_txdata: &lightning::chain::transaction::TransactionData, _height: u32,
	) {
		debug_assert!(false, "Syncing filtered blocks is currently not supported");
		// As far as we can tell this would be a no-op anyways as we don't have to tell BDK about
		// the header chain of intermediate blocks. According to the BDK team, it's sufficient to
		// only connect full blocks starting from the last point of disagreement.
	}

	fn block_connected(&self, block: &bitcoin::Block, height: u32) {
		self.runtime.block_on(async {
			let mut locked_persister = self.persister.lock().await;
			let events = {
				let mut locked_wallet = self.inner.lock().expect("lock");

				let pre_checkpoint = locked_wallet.latest_checkpoint();
				if pre_checkpoint.height() != height - 1
					|| pre_checkpoint.hash() != block.header.prev_blockhash
				{
					log_debug!(
						self.logger,
						"Detected reorg while applying a connected block to on-chain wallet: new block with hash {} at height {}",
						block.header.block_hash(),
						height
					);
				}

				// In order to be able to reliably calculate fees the `Wallet` needs access to the previous
				// ouput data. To this end, we here insert any ouputs of transactions that LDK is intersted
				// in (e.g., funding transaction ouputs) into the wallet's transaction graph when we see
				// them, so it is reliably able to calculate fees for subsequent spends.
				//
				// FIXME: technically, we should also do this for mempool transactions. However, at the
				// current time fixing the edge case doesn't seem worth the additional conplexity /
				// additional overhead..
				let registered_txids = self.chain_source.registered_txids();
				for tx in &block.txdata {
					let txid = tx.compute_txid();
					if registered_txids.contains(&txid) {
						for (vout, txout) in tx.output.iter().enumerate() {
							let outpoint = OutPoint { txid, vout: vout as u32 };
							locked_wallet.insert_txout(outpoint, txout.clone());
						}
					}
				}

				match locked_wallet.apply_block_events(block, height) {
					Ok(events) => events,
					Err(e) => {
						log_error!(
							self.logger,
							"Failed to apply connected block to on-chain wallet: {}",
							e
						);
						return;
					},
				}
			};

			if let Err(e) = self.update_payment_store(events).await {
				log_error!(self.logger, "Failed to update payment store: {}", e);
				return;
			}

			let change_set = {
				let mut locked_wallet = self.inner.lock().expect("lock");
				Self::unlock_confirmed_spends(&mut locked_wallet);
				locked_wallet.take_staged().unwrap_or_default()
			};
			if let Err(e) = locked_persister.persist_changeset(change_set).await {
				log_error!(self.logger, "Failed to persist on-chain wallet: {}", e);
				return;
			}
		});
	}

	fn blocks_disconnected(&self, _fork_point_block: BlockLocator) {
		// This is a no-op as we don't have to tell BDK about disconnections. According to the BDK
		// team, it's sufficient in case of a reorg to always connect blocks starting from the last
		// point of disagreement.
	}
}

impl WalletSource for Wallet {
	fn list_confirmed_utxos<'a>(
		&'a self,
	) -> impl Future<Output = Result<Vec<Utxo>, ()>> + Send + 'a {
		async move { self.list_confirmed_utxos_inner() }
	}

	fn get_change_script<'a>(&'a self) -> impl Future<Output = Result<ScriptBuf, ()>> + Send + 'a {
		async move { self.get_change_script_inner().await }
	}

	fn get_prevtx<'a>(
		&'a self, outpoint: OutPoint,
	) -> impl Future<Output = Result<Transaction, ()>> + Send + 'a {
		async move {
			let locked_wallet = self.inner.lock().expect("lock");
			locked_wallet
				.tx_details(outpoint.txid)
				.map(|tx_details| tx_details.tx.deref().clone())
				.ok_or_else(|| {
					log_error!(
						self.logger,
						"Failed to get previous transaction for {}",
						outpoint.txid
					);
				})
		}
	}

	fn sign_psbt<'a>(
		&'a self, psbt: Psbt,
	) -> impl Future<Output = Result<Transaction, ()>> + Send + 'a {
		async move { self.sign_psbt_inner(psbt) }
	}
}

// Anchor bumping uses LdkWallet for coin selection, which wraps a WalletSource to implement
// CoinSelectionSource. Splicing uses this implementation of coin selection instead.
impl CoinSelectionSource for Wallet {
	fn select_confirmed_utxos<'a>(
		&'a self, claim_id: Option<ClaimId>, must_spend: Vec<Input>, must_pay_to: &'a [TxOut],
		target_feerate_sat_per_1000_weight: u32, _max_tx_weight: u64,
	) -> impl Future<Output = Result<CoinSelection, ()>> + Send + 'a {
		debug_assert!(claim_id.is_none());
		let fee_rate = FeeRate::from_sat_per_kwu(target_feerate_sat_per_1000_weight as u64);
		async move { self.select_confirmed_utxos(must_spend, must_pay_to, fee_rate).await }
	}

	fn sign_psbt<'a>(
		&'a self, psbt: Psbt,
	) -> impl Future<Output = Result<Transaction, ()>> + Send + 'a {
		debug_assert!(false);
		async move { self.sign_psbt_inner(psbt) }
	}
}

/// Similar to [`KeysManager`], but overrides the destination and shutdown scripts so they are
/// directly spendable by the BDK wallet.
pub(crate) struct WalletKeysManager {
	inner: KeysManager,
	wallet: Arc<Wallet>,
	logger: Arc<Logger>,
}

impl WalletKeysManager {
	/// Constructs a `WalletKeysManager` that overrides the destination and shutdown scripts.
	///
	/// See [`KeysManager::new`] for more information on `seed`, `starting_time_secs`, and
	/// `starting_time_nanos`.
	pub fn new(
		seed: &[u8; 32], starting_time_secs: u64, starting_time_nanos: u32, wallet: Arc<Wallet>,
		logger: Arc<Logger>,
	) -> Self {
		let inner = KeysManager::new(seed, starting_time_secs, starting_time_nanos, true);
		Self { inner, wallet, logger }
	}

	pub fn sign_message(&self, msg: &[u8]) -> String {
		message_signing::sign(msg, &self.inner.get_node_secret_key())
	}

	pub fn get_node_secret_key(&self) -> SecretKey {
		self.inner.get_node_secret_key()
	}

	pub fn verify_signature(&self, msg: &[u8], sig: &str, pkey: &PublicKey) -> bool {
		message_signing::verify(msg, sig, pkey)
	}
}

impl NodeSigner for WalletKeysManager {
	fn get_node_id(&self, recipient: Recipient) -> Result<PublicKey, ()> {
		self.inner.get_node_id(recipient)
	}

	fn ecdh(
		&self, recipient: Recipient, other_key: &PublicKey, tweak: Option<&Scalar>,
	) -> Result<SharedSecret, ()> {
		self.inner.ecdh(recipient, other_key, tweak)
	}

	fn get_expanded_key(&self) -> ExpandedKey {
		self.inner.get_expanded_key()
	}

	fn get_peer_storage_key(&self) -> PeerStorageKey {
		self.inner.get_peer_storage_key()
	}

	fn get_receive_auth_key(&self) -> lightning::sign::ReceiveAuthKey {
		self.inner.get_receive_auth_key()
	}

	fn sign_invoice(
		&self, invoice: &RawBolt11Invoice, recipient: Recipient,
	) -> Result<RecoverableSignature, ()> {
		self.inner.sign_invoice(invoice, recipient)
	}

	fn sign_gossip_message(&self, msg: UnsignedGossipMessage<'_>) -> Result<Signature, ()> {
		self.inner.sign_gossip_message(msg)
	}

	fn sign_bolt12_invoice(
		&self, invoice: &lightning::offers::invoice::UnsignedBolt12Invoice,
	) -> Result<bitcoin::secp256k1::schnorr::Signature, ()> {
		self.inner.sign_bolt12_invoice(invoice)
	}
	fn sign_message(&self, msg: &[u8]) -> Result<String, ()> {
		self.inner.sign_message(msg)
	}
}

impl OutputSpender for WalletKeysManager {
	/// See [`KeysManager::spend_spendable_outputs`] for documentation on this method.
	fn spend_spendable_outputs(
		&self, descriptors: &[&SpendableOutputDescriptor], outputs: Vec<TxOut>,
		change_destination_script: ScriptBuf, feerate_sat_per_1000_weight: u32,
		locktime: Option<LockTime>, secp_ctx: &Secp256k1<All>,
	) -> Result<Transaction, ()> {
		self.inner.spend_spendable_outputs(
			descriptors,
			outputs,
			change_destination_script,
			feerate_sat_per_1000_weight,
			locktime,
			secp_ctx,
		)
	}
}

impl EntropySource for WalletKeysManager {
	fn get_secure_random_bytes(&self) -> [u8; 32] {
		self.inner.get_secure_random_bytes()
	}
}

impl SignerProvider for WalletKeysManager {
	type EcdsaSigner = InMemorySigner;

	fn generate_channel_keys_id(&self, inbound: bool, user_channel_id: u128) -> [u8; 32] {
		self.inner.generate_channel_keys_id(inbound, user_channel_id)
	}

	fn derive_channel_signer(&self, channel_keys_id: [u8; 32]) -> Self::EcdsaSigner {
		self.inner.derive_channel_signer(channel_keys_id)
	}

	fn get_destination_script(&self, _channel_keys_id: [u8; 32]) -> Result<ScriptBuf, ()> {
		// LDK may invoke this callback on a runtime worker thread while holding channel locks.
		// It must not block on the runtime, or the runtime can deadlock.
		let address = self.wallet.pop_pooled_address().ok_or_else(|| {
			log_error!(self.logger, "Failed to retrieve a destination script: address pool empty");
		})?;
		Ok(address.script_pubkey())
	}

	fn get_shutdown_scriptpubkey(&self) -> Result<ShutdownScript, ()> {
		// LDK may invoke this callback on a runtime worker thread while holding channel locks.
		// It must not block on the runtime, or the runtime can deadlock.
		let address = self.wallet.pop_pooled_address().ok_or_else(|| {
			log_error!(self.logger, "Failed to retrieve a shutdown script: address pool empty");
		})?;

		match address.witness_program() {
			Some(program) => ShutdownScript::new_witness_program(&program).map_err(|e| {
				log_error!(self.logger, "Invalid shutdown script: {:?}", e);
			}),
			_ => {
				log_error!(
					self.logger,
					"Tried to use a non-witness address. This must never happen."
				);
				panic!("Tried to use a non-witness address. This must never happen.");
			},
		}
	}
}

impl ChangeDestinationSource for WalletKeysManager {
	fn get_change_destination_script<'a>(
		&'a self,
	) -> impl Future<Output = Result<ScriptBuf, ()>> + Send + 'a {
		async move {
			self.wallet
				.next_unused_internal_address()
				.await
				.map_err(|e| {
					log_error!(self.logger, "Failed to retrieve new address from wallet: {}", e);
				})
				.map(|addr| addr.script_pubkey())
				.map_err(|_| ())
		}
	}
}

/// Convert LDK's `Input::satisfaction_weight` to the value BDK's
/// [`bdk_wallet::TxBuilder::add_foreign_utxo`] expects.
///
/// LDK and BDK disagree on what `satisfaction_weight` includes for a SegWit input. LDK
/// treats it as the full weight of the spent input's `script_sig` and `witness` *each
/// with their lengths included* — i.e., the empty `script_sig` length byte (4 WU) and
/// the witness-elements-count varint (1 WU) are part of the value. BDK adds
/// `TxIn::default().segwit_weight()` internally, which already accounts for those same
/// 5 WU (an empty TxIn has a 1-byte empty `script_sig` length and a 1-byte empty
/// witness-count varint). Passing LDK's value directly to BDK therefore double-counts
/// 5 WU per foreign input, which inflates BDK's fee estimate and ultimately funnels the
/// surplus into the new funding output during splice negotiation.
fn ldk_to_bdk_satisfaction_weight(ldk_satisfaction_weight: u64) -> Weight {
	const EMPTY_SCRIPT_SIG_WEIGHT: u64 =
		1 /* empty script_sig length byte */ * WITNESS_SCALE_FACTOR as u64;
	const EMPTY_WITNESS_COUNT_WEIGHT: u64 = 1 /* witness elements count varint */;
	Weight::from_wu(
		ldk_satisfaction_weight
			.saturating_sub(EMPTY_SCRIPT_SIG_WEIGHT + EMPTY_WITNESS_COUNT_WEIGHT),
	)
}

#[cfg(all(test, any(feature = "chain-esplora", feature = "chain-electrum")))]
pub(crate) mod tests {
	use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

	use bdk_chain::{BlockId, CheckPoint, ConfirmationBlockTime, TxUpdate};
	use bdk_wallet::descriptor::IntoWalletDescriptor;
	use bdk_wallet::Wallet as BdkWallet;
	use bitcoin::hashes::Hash;
	use bitcoin::Network;
	use lightning::io;
	use lightning::ln::funding::FundingContribution;
	use lightning::util::persist::{KVStore, PageToken, PaginatedKVStore, PaginatedListResponse};

	use super::*;
	#[cfg(all(not(feature = "chain-esplora"), feature = "chain-electrum"))]
	use crate::config::ElectrumSyncConfig;
	#[cfg(feature = "chain-esplora")]
	use crate::config::EsploraSyncConfig;
	use crate::config::{
		CHANNEL_TX_FACTS_CACHE_CAPACITY, CHANNEL_TX_FACTS_MAX_RECORD_BYTES, PAYMENT_CACHE_CAPACITY,
	};
	use crate::io::test_utils::InMemoryStore;
	use crate::io::{
		BDK_WALLET_ADDRESS_POOL_KEY, BDK_WALLET_ADDRESS_POOL_PRIMARY_NAMESPACE,
		BDK_WALLET_ADDRESS_POOL_SECONDARY_NAMESPACE,
		CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE,
		CHANNEL_TX_FACTS_PERSISTENCE_SECONDARY_NAMESPACE,
		ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE,
		ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_SECONDARY_NAMESPACE,
		PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE, PAYMENT_INFO_PERSISTENCE_SECONDARY_NAMESPACE,
	};
	use crate::types::{DynStore, DynStoreWrapper, UserChannelId};
	use crate::wallet::provenance::{
		live_channels_of, ChannelOutput, ChannelOutputFact, ChannelOutputRole, LocalFundingFigures,
	};
	use crate::wallet::test_utils::{
		test_funding_contribution_with_outputs, test_funding_contribution_with_parts,
	};
	use crate::{NodeMetrics, PersistedNodeMetrics};

	const EXTERNAL_DESCRIPTOR: &str = "wpkh(tprv8ZgxMBicQKsPdy6LMhUtFHAgpocR8GC6QmwMSFpZs7h6Eziw3SpThFfczTDh5rW2krkqffa11UpX3XkeTTB2FvzZKWXqPY54Y6Rq4AQ5R8L/84'/1'/0'/0/*)";
	const INTERNAL_DESCRIPTOR: &str = "wpkh(tprv8ZgxMBicQKsPdy6LMhUtFHAgpocR8GC6QmwMSFpZs7h6Eziw3SpThFfczTDh5rW2krkqffa11UpX3XkeTTB2FvzZKWXqPY54Y6Rq4AQ5R8L/84'/1'/0'/1/*)";

	/// An in-memory store counting the reads it serves, by primary namespace, so tests can pin
	/// how many backend reads an operation costs.
	#[derive(Clone)]
	struct ReadCountingStore {
		inner: Arc<InMemoryStore>,
		reads: Arc<Mutex<Vec<String>>>,
	}

	impl ReadCountingStore {
		fn new() -> Self {
			Self { inner: Arc::new(InMemoryStore::new()), reads: Arc::new(Mutex::new(Vec::new())) }
		}

		/// The number of reads served from `primary_namespace` so far.
		fn reads(&self, primary_namespace: &str) -> usize {
			self.reads
				.lock()
				.unwrap()
				.iter()
				.filter(|namespace| *namespace == primary_namespace)
				.count()
		}
	}

	impl KVStore for ReadCountingStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
			self.reads.lock().unwrap().push(primary_namespace.to_string());
			KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			KVStore::write(&*self.inner, primary_namespace, secondary_namespace, key, buf)
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
			KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
		}
	}

	impl PaginatedKVStore for ReadCountingStore {
		fn list_paginated(
			&self, primary_namespace: &str, secondary_namespace: &str,
			page_token: Option<PageToken>,
		) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
		{
			PaginatedKVStore::list_paginated(
				&*self.inner,
				primary_namespace,
				secondary_namespace,
				page_token,
			)
		}
	}

	/// An in-memory store whose writes and reads can be made to fail on demand, all of them or
	/// those of one primary namespace, counting the failed writes so tests can wait for a write
	/// to have actually failed rather than guessing with a sleep.
	#[derive(Clone)]
	struct FailSwitchStore {
		inner: Arc<InMemoryStore>,
		fail_writes: Arc<AtomicBool>,
		failed_writes: Arc<AtomicUsize>,
		/// How many writes still go through once the write switch is on, for failing a sequence
		/// of writes part-way.
		writes_before_failing: Arc<AtomicUsize>,
		/// Whether reads fail, within the same namespace as the writes.
		fail_reads: Arc<AtomicBool>,
		/// When set, only writes and reads of this primary namespace fail while their switch is
		/// on.
		failing_namespace: Option<String>,
	}

	impl FailSwitchStore {
		fn new() -> Self {
			Self {
				inner: Arc::new(InMemoryStore::new()),
				fail_writes: Arc::new(AtomicBool::new(false)),
				failed_writes: Arc::new(AtomicUsize::new(0)),
				writes_before_failing: Arc::new(AtomicUsize::new(0)),
				fail_reads: Arc::new(AtomicBool::new(false)),
				failing_namespace: None,
			}
		}

		/// Like [`Self::new`], but only writes to and reads of `primary_namespace` fail.
		fn failing_only(primary_namespace: &str) -> Self {
			Self { failing_namespace: Some(primary_namespace.to_string()), ..Self::new() }
		}
	}

	impl KVStore for FailSwitchStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
			let inner = Arc::clone(&self.inner);
			let fail_reads = Arc::clone(&self.fail_reads);
			let may_fail =
				self.failing_namespace.as_deref().map_or(true, |ns| ns == primary_namespace);
			let primary_namespace = primary_namespace.to_string();
			let secondary_namespace = secondary_namespace.to_string();
			let key = key.to_string();
			async move {
				if may_fail && fail_reads.load(Ordering::Acquire) {
					return Err(io::Error::new(io::ErrorKind::Other, "reads disabled"));
				}
				KVStore::read(&*inner, &primary_namespace, &secondary_namespace, &key).await
			}
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			let inner = Arc::clone(&self.inner);
			let fail_writes = Arc::clone(&self.fail_writes);
			let failed_writes = Arc::clone(&self.failed_writes);
			let writes_before_failing = Arc::clone(&self.writes_before_failing);
			let may_fail =
				self.failing_namespace.as_deref().map_or(true, |ns| ns == primary_namespace);
			let primary_namespace = primary_namespace.to_string();
			let secondary_namespace = secondary_namespace.to_string();
			let key = key.to_string();
			async move {
				if may_fail && fail_writes.load(Ordering::Acquire) {
					let passed = loop {
						let remaining = writes_before_failing.load(Ordering::Acquire);
						if remaining == 0 {
							break false;
						}
						let claimed = writes_before_failing.compare_exchange(
							remaining,
							remaining - 1,
							Ordering::AcqRel,
							Ordering::Acquire,
						);
						if claimed.is_ok() {
							break true;
						}
					};
					if !passed {
						failed_writes.fetch_add(1, Ordering::AcqRel);
						return Err(io::Error::new(io::ErrorKind::Other, "writes disabled"));
					}
				}
				KVStore::write(&*inner, &primary_namespace, &secondary_namespace, &key, buf).await
			}
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
			KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
		}
	}

	impl PaginatedKVStore for FailSwitchStore {
		fn list_paginated(
			&self, primary_namespace: &str, secondary_namespace: &str,
			page_token: Option<PageToken>,
		) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
		{
			PaginatedKVStore::list_paginated(
				&*self.inner,
				primary_namespace,
				secondary_namespace,
				page_token,
			)
		}
	}

	/// An in-memory store that fails the next remove issued against an armed namespace, for
	/// exercising cleanup paths that must survive a failure between two removals.
	#[derive(Clone)]
	struct FailRemoveStore {
		inner: Arc<InMemoryStore>,
		fail_remove_in: Arc<std::sync::Mutex<Option<String>>>,
	}

	impl FailRemoveStore {
		fn new() -> Self {
			Self {
				inner: Arc::new(InMemoryStore::new()),
				fail_remove_in: Arc::new(std::sync::Mutex::new(None)),
			}
		}

		fn fail_next_remove_in(&self, primary_namespace: &str) {
			*self.fail_remove_in.lock().unwrap() = Some(primary_namespace.to_string());
		}
	}

	impl KVStore for FailRemoveStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
			KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			KVStore::write(&*self.inner, primary_namespace, secondary_namespace, key, buf)
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			let inner = Arc::clone(&self.inner);
			let armed = Arc::clone(&self.fail_remove_in);
			let primary_namespace = primary_namespace.to_string();
			let secondary_namespace = secondary_namespace.to_string();
			let key = key.to_string();
			async move {
				let fail = {
					let mut armed = armed.lock().unwrap();
					if armed.as_deref() == Some(primary_namespace.as_str()) {
						*armed = None;
						true
					} else {
						false
					}
				};
				if fail {
					return Err(io::Error::new(io::ErrorKind::Other, "removes disabled"));
				}
				KVStore::remove(&*inner, &primary_namespace, &secondary_namespace, &key, lazy).await
			}
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
			KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
		}
	}

	impl PaginatedKVStore for FailRemoveStore {
		fn list_paginated(
			&self, primary_namespace: &str, secondary_namespace: &str,
			page_token: Option<PageToken>,
		) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
		{
			PaginatedKVStore::list_paginated(
				&*self.inner,
				primary_namespace,
				secondary_namespace,
				page_token,
			)
		}
	}

	/// Constructs a `Wallet` around the given store, either creating a fresh BDK wallet or
	/// loading the one the store already holds.
	pub(crate) async fn new_test_wallet(store: Arc<DynStore>, load_existing: bool) -> Arc<Wallet> {
		let logger = Arc::new(Logger::new_log_facade());
		let mut config = Config::default();
		config.network = Network::Regtest;
		let config = Arc::new(config);

		let mut wallet_persister =
			KVStoreWalletPersister::new(Arc::clone(&store), Arc::clone(&logger));
		let secp_ctx = Secp256k1::new();
		let (descriptor, keymap) =
			EXTERNAL_DESCRIPTOR.into_wallet_descriptor(&secp_ctx, config.network.into()).unwrap();
		let (change_descriptor, change_keymap) =
			INTERNAL_DESCRIPTOR.into_wallet_descriptor(&secp_ctx, config.network.into()).unwrap();
		let signers = [
			SignersContainer::build(keymap, &descriptor, &secp_ctx),
			SignersContainer::build(change_keymap, &change_descriptor, &secp_ctx),
		];
		let bdk_wallet = if load_existing {
			BdkWallet::load()
				.descriptor(KeychainKind::External, Some(descriptor))
				.descriptor(KeychainKind::Internal, Some(change_descriptor))
				.check_network(Network::Regtest)
				.load_wallet_async(&mut wallet_persister)
				.await
				.unwrap()
				.unwrap()
		} else {
			BdkWallet::create(descriptor, change_descriptor)
				.network(Network::Regtest)
				.create_wallet_async(&mut wallet_persister)
				.await
				.unwrap()
		};

		let fee_estimator = Arc::new(OnchainFeeEstimator::new());
		let broadcaster = Arc::new(Broadcaster::new(Arc::clone(&logger)));
		let node_metrics = Arc::new(PersistedNodeMetrics::new(NodeMetrics::default()));
		#[cfg(feature = "chain-esplora")]
		let (chain_source, _) = ChainSource::new_esplora(
			"http://localhost:1".to_string(),
			HashMap::new(),
			EsploraSyncConfig::default(),
			Arc::clone(&fee_estimator),
			Arc::clone(&broadcaster),
			Arc::clone(&store),
			Arc::clone(&config),
			Arc::clone(&logger),
			node_metrics,
		)
		.unwrap();
		#[cfg(all(not(feature = "chain-esplora"), feature = "chain-electrum"))]
		let (chain_source, _) = ChainSource::new_electrum(
			"tcp://localhost:1".to_string(),
			ElectrumSyncConfig::default(),
			Arc::clone(&fee_estimator),
			Arc::clone(&broadcaster),
			Arc::clone(&store),
			Arc::clone(&config),
			Arc::clone(&logger),
			node_metrics,
		);
		let payment_store = Arc::new(PaymentStore::new(
			Vec::new(),
			KeepLeastRecentlyUsed::new(PAYMENT_CACHE_CAPACITY),
			PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
			PAYMENT_INFO_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
			Arc::clone(&store),
			Arc::clone(&logger),
		));
		let payment_tracker = Arc::new(OnchainPaymentTracker::new(
			Vec::new(),
			KeepAllEntries,
			ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
			ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
			Arc::clone(&store),
			Arc::clone(&logger),
		));
		let channel_tx_facts_store = Arc::new(ChannelTxFactsStore::new(
			Vec::new(),
			KeepLeastRecentlyUsed::new(CHANNEL_TX_FACTS_CACHE_CAPACITY),
			CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
			CHANNEL_TX_FACTS_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
			Arc::clone(&store),
			Arc::clone(&logger),
		));
		let runtime = Arc::new(Runtime::new(Arc::clone(&logger)).unwrap());

		let persisted_pool_indices = persist::read_address_pool(&*store, &*logger).await.unwrap();

		Arc::new(Wallet::new(
			bdk_wallet,
			signers,
			wallet_persister,
			persisted_pool_indices,
			broadcaster,
			fee_estimator,
			Arc::new(chain_source),
			payment_store,
			runtime,
			config,
			logger,
			payment_tracker,
			channel_tx_facts_store,
		))
	}

	fn pooled_indices(wallet: &Wallet) -> Vec<u32> {
		wallet.address_pool.lock().unwrap().available.iter().map(|(index, _)| *index).collect()
	}

	async fn entry_of(wallet: &Wallet, id: &PaymentId) -> Option<TrackedOnchainPayment> {
		wallet.payment_stores.payment_tracker().get(id).await.unwrap()
	}

	pub(crate) async fn record_of(wallet: &Wallet, id: &PaymentId) -> Option<PaymentDetails> {
		wallet.payment_stores.payment_store().get(id).await.unwrap()
	}

	/// Writes `details` as the payment record and an entry tracking it with the given conflicts,
	/// as wallet sync does for a pending payment.
	async fn track_pending(wallet: &Wallet, details: PaymentDetails, conflicting_txids: Vec<Txid>) {
		let stores = wallet.payment_stores.lock().await;
		stores.insert_or_update_payment(details.clone()).await.unwrap();
		wallet.upsert_tracked_payment(&stores, details, conflicting_txids).await.unwrap();
	}

	/// Records a funding payment the way the node does: the rounds this node signed supply the
	/// candidate history, wallet sync writes the payment record and its tracker entry once
	/// it observes the transaction, and the duplicates sync created for those rounds are merged
	/// into the record. Composes that sequence for tests that need a recorded funding payment to
	/// act on.
	async fn record_funding_payment(
		wallet: &Wallet, details: PaymentDetails, candidates: Vec<FundingTxCandidate>,
	) -> Result<(), Error> {
		let stores = wallet.payment_stores.lock().await;
		let id = details.id;
		if !candidates.is_empty() {
			stores
				.mutate_tracked_payment(&id, |existing| {
					let mut entry = existing.cloned().unwrap_or_else(|| {
						TrackedOnchainPayment::signed_rounds(id, Vec::new(), Vec::new())
					});
					entry.funding.get_or_insert_with(Default::default).rounds = candidates.clone();
					Some(entry)
				})
				.await?;
		}
		stores.insert_or_update_payment(details.clone()).await?;
		wallet.upsert_tracked_payment(&stores, details, Vec::new()).await?;
		wallet.merge_duplicate_candidate_records(&stores, id, &candidates).await
	}

	/// The transaction of the on-chain payment `details`.
	pub(crate) fn onchain_txid(details: &PaymentDetails) -> Txid {
		match details.kind {
			PaymentKind::Onchain { txid, .. } => txid,
			_ => panic!("not an on-chain payment: {:?}", details.kind),
		}
	}

	/// The channels of `details` if it is an interactive funding.
	fn details_channels(details: &PaymentDetails) -> Vec<Channel> {
		match &details.kind {
			PaymentKind::Onchain {
				tx_type: Some(TransactionType::InteractiveFunding { channels }),
				..
			} => channels.clone(),
			_ => Vec::new(),
		}
	}

	/// The entry wallet sync writes for the pending on-chain payment `details`.
	fn entry_for(details: &PaymentDetails, conflicting_txids: Vec<Txid>) -> TrackedOnchainPayment {
		let mut entry =
			TrackedOnchainPayment::new(details.id, onchain_txid(details), conflicting_txids);
		entry.track_funding_channels(&details_channels(details));
		entry
	}

	/// Writes `entry` where the store has no entry under its id yet.
	async fn insert_entry(wallet: &Wallet, entry: TrackedOnchainPayment) {
		assert!(entry_of(wallet, &entry.id).await.is_none());
		wallet.payment_stores.payment_tracker().insert(entry).await.unwrap();
	}

	/// Records that wallet sync saw `conflicting_txids` conflict with the payment's transaction.
	async fn set_conflicts(wallet: &Wallet, id: PaymentId, conflicting_txids: Vec<Txid>) {
		wallet
			.payment_stores
			.payment_tracker()
			.mutate(&id, |existing| {
				let mut entry = existing?.clone();
				let current_txid = entry.txid;
				let mut conflicting_txids = conflicting_txids;
				conflicting_txids.retain(|txid| Some(*txid) != current_txid);
				(entry.conflicting_txids != conflicting_txids).then(|| {
					entry.conflicting_txids = conflicting_txids;
					entry
				})
			})
			.await
			.unwrap();
	}

	fn funding_payment(id: PaymentId, txid: Txid, status: PaymentStatus) -> PaymentDetails {
		PaymentDetails::new(
			id,
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: Some(TransactionType::InteractiveFunding { channels: Vec::new() }),
			},
			Some(1_000_000),
			Some(500),
			PaymentDirection::Outbound,
			status,
		)
	}

	#[tokio::test]
	async fn sign_both_keychains_before_and_after_reload() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let mut wallet = new_test_wallet(Arc::clone(&store), false).await;
		let secp_ctx = Secp256k1::new();

		for reload in [false, true] {
			if reload {
				wallet = new_test_wallet(Arc::clone(&store), true).await;
			}

			let prevouts = {
				let locked_wallet = wallet.inner.lock().unwrap();
				[KeychainKind::External, KeychainKind::Internal].map(|keychain| TxOut {
					value: Amount::from_sat(100_000),
					script_pubkey: locked_wallet.peek_address(keychain, 0).address.script_pubkey(),
				})
			};
			let unsigned_tx = Transaction {
				version: bitcoin::transaction::Version::TWO,
				lock_time: LockTime::ZERO,
				input: (0..2)
					.map(|vout| bitcoin::TxIn {
						previous_output: OutPoint { txid: Txid::from_byte_array([42; 32]), vout },
						..Default::default()
					})
					.collect(),
				output: vec![TxOut {
					value: Amount::from_sat(199_000),
					script_pubkey: prevouts[0].script_pubkey.clone(),
				}],
			};
			let mut psbt = Psbt::from_unsigned_tx(unsigned_tx).unwrap();
			for (input, prevout) in psbt.inputs.iter_mut().zip(&prevouts) {
				// LDK supplies witness UTXOs without the full previous transactions.
				input.witness_utxo = Some(prevout.clone());
			}

			let tx = wallet.sign_psbt_inner(psbt).unwrap();
			let mut sighash_cache = bitcoin::sighash::SighashCache::new(&tx);
			for (index, (input, prevout)) in tx.input.iter().zip(&prevouts).enumerate() {
				assert_eq!(input.witness.len(), 2, "both keychains must be finalized");
				let signature = bitcoin::ecdsa::Signature::from_slice(&input.witness[0]).unwrap();
				let public_key = bitcoin::PublicKey::from_slice(&input.witness[1]).unwrap();
				assert_eq!(
					ScriptBuf::new_p2wpkh(&public_key.wpubkey_hash().unwrap()),
					prevout.script_pubkey
				);
				assert_eq!(signature.sighash_type, bitcoin::sighash::EcdsaSighashType::All);
				assert!(input.witness[0].len() <= 71, "ECDSA signatures must use low R");
				let sighash = sighash_cache
					.p2wpkh_signature_hash(
						index,
						&prevout.script_pubkey,
						prevout.value,
						signature.sighash_type,
					)
					.unwrap();
				secp_ctx
					.verify_ecdsa(
						&bitcoin::secp256k1::Message::from_digest(sighash.to_byte_array()),
						&signature.signature,
						&public_key.inner,
					)
					.unwrap();
			}
		}
	}

	#[tokio::test]
	async fn sign_owned_inputs_requires_wallet_finalization() {
		assert_signing_requires_every_wallet_signer(|wallet, psbt| {
			wallet.sign_owned_inputs(psbt.unsigned_tx)
		})
		.await;
	}

	#[tokio::test]
	async fn sign_psbt_requires_wallet_finalization() {
		assert_signing_requires_every_wallet_signer(|wallet, psbt| wallet.sign_psbt_inner(psbt))
			.await;
	}

	/// Checks that `sign` finalizes the inputs of both keychains while leaving foreign inputs
	/// unsigned, and that it fails if the signer of either keychain is missing.
	async fn assert_signing_requires_every_wallet_signer(
		sign: impl Fn(&Wallet, Psbt) -> Result<Transaction, ()>,
	) {
		let (wallet, psbt) = mixed_input_psbt().await;
		let tx = sign(&wallet, psbt).unwrap();
		assert_eq!(tx.input[0].witness.len(), 2, "external input must be finalized");
		assert_eq!(tx.input[1].witness.len(), 2, "internal input must be finalized");
		assert!(tx.input[2].witness.is_empty(), "foreign inputs may remain unsigned");

		// Signers are indexed by keychain: external first, internal second.
		for missing_signers in [&[1][..], &[0], &[0, 1]] {
			let (mut wallet, psbt) = mixed_input_psbt().await;
			for &index in missing_signers {
				Arc::get_mut(&mut wallet).unwrap().signers[index] = SignersContainer::new();
			}
			assert!(
				sign(&wallet, psbt).is_err(),
				"an unfinished wallet input must fail signing (missing signers: {missing_signers:?})"
			);
		}
	}

	/// A PSBT spending an external and an internal wallet output, and a foreign output awaiting
	/// its owner's signature.
	async fn mixed_input_psbt() -> (Arc<Wallet>, Psbt) {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let external_funding_tx = wallet_paying_tx(&wallet, 42);
		insert_confirmed_tx(&wallet, external_funding_tx.clone(), 1);
		let mut internal_funding_tx = wallet_paying_tx(&wallet, 44);
		internal_funding_tx.output[0].script_pubkey = wallet
			.inner
			.lock()
			.unwrap()
			.reveal_next_address(KeychainKind::Internal)
			.address
			.script_pubkey();
		insert_confirmed_tx(&wallet, internal_funding_tx.clone(), 1);
		let foreign_output =
			TxOut { value: Amount::from_sat(90_000), script_pubkey: ScriptBuf::new().to_p2wsh() };
		let unsigned_tx = Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: [
				OutPoint { txid: external_funding_tx.compute_txid(), vout: 0 },
				OutPoint { txid: internal_funding_tx.compute_txid(), vout: 0 },
				OutPoint { txid: Txid::from_byte_array([43; 32]), vout: 0 },
			]
			.into_iter()
			.map(|previous_output| bitcoin::TxIn { previous_output, ..Default::default() })
			.collect(),
			output: vec![TxOut {
				value: Amount::from_sat(269_000),
				script_pubkey: foreign_output.script_pubkey.clone(),
			}],
		};
		let mut psbt = Psbt::from_unsigned_tx(unsigned_tx).unwrap();
		psbt.inputs[0].witness_utxo = Some(external_funding_tx.output[0].clone());
		psbt.inputs[1].witness_utxo = Some(internal_funding_tx.output[0].clone());
		psbt.inputs[2].witness_utxo = Some(foreign_output);
		(wallet, psbt)
	}

	#[tokio::test]
	async fn refill_publishes_addresses_only_after_their_reveal_is_persisted() {
		let fail_store = FailSwitchStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		wallet.refill_address_pool().await.unwrap();
		assert_eq!(pooled_indices(&wallet).len(), ADDRESS_POOL_TARGET_SIZE);

		// Simulate a handout, then make wallet writes fail: the refill must not publish the
		// address it revealed, as a crash would leave its script unwatched by incremental syncs.
		wallet.address_pool.lock().unwrap().available.pop_front().unwrap();
		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(wallet.refill_address_pool().await.is_err());
		let unpersisted_index = ADDRESS_POOL_TARGET_SIZE as u32;
		let indices = pooled_indices(&wallet);
		assert_eq!(indices.len(), ADDRESS_POOL_TARGET_SIZE - 1);
		assert!(!indices.contains(&unpersisted_index));

		// Once persistence recovers, the next refill publishes the retained reveal without
		// burning another derivation index.
		fail_store.fail_writes.store(false, Ordering::Release);
		wallet.refill_address_pool().await.unwrap();
		let indices = pooled_indices(&wallet);
		assert_eq!(indices.len(), ADDRESS_POOL_TARGET_SIZE);
		assert!(indices.contains(&unpersisted_index));
		let last_revealed = wallet.inner.lock().unwrap().derivation_index(KeychainKind::External);
		assert_eq!(last_revealed, Some(unpersisted_index));
	}

	#[tokio::test]
	async fn pool_reloads_across_restarts_without_burning_indices() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));

		let (popped_address, indices_before) = {
			let wallet = new_test_wallet(Arc::clone(&store), false).await;
			wallet.refill_address_pool().await.unwrap();
			// Simulate a handout and a completed refill before the restart.
			let (_, popped_address) =
				wallet.address_pool.lock().unwrap().available.pop_front().unwrap();
			wallet.refill_address_pool().await.unwrap();
			(popped_address, pooled_indices(&wallet))
		};

		let wallet = new_test_wallet(Arc::clone(&store), true).await;
		wallet.refill_address_pool().await.unwrap();

		// The pool is rebuilt from the persisted record: the restart neither reveals fresh
		// indices (widening what incremental syncs must watch) nor re-hands-out the address
		// popped before the restart.
		assert_eq!(pooled_indices(&wallet), indices_before);
		let last_revealed = wallet.inner.lock().unwrap().derivation_index(KeychainKind::External);
		assert_eq!(last_revealed, Some(ADDRESS_POOL_TARGET_SIZE as u32));
		let pool = wallet.address_pool.lock().unwrap();
		assert!(!pool.available.iter().any(|(_, address)| *address == popped_address));
	}

	#[tokio::test]
	async fn loading_drops_pool_indices_the_wallet_never_revealed() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		{
			let wallet = new_test_wallet(Arc::clone(&store), false).await;
			wallet.refill_address_pool().await.unwrap();
		}

		// Corrupt the persisted record with an index the wallet never revealed.
		let logger = Arc::new(Logger::new_log_facade());
		let mut persister = KVStoreWalletPersister::new(Arc::clone(&store), logger);
		persister.persist_address_pool(vec![5, 100]).await.unwrap();

		let wallet = new_test_wallet(Arc::clone(&store), true).await;
		wallet.refill_address_pool().await.unwrap();

		// Index 5 was revealed before the restart and is kept; the never-revealed index 100
		// must be dropped, as no sync path would watch its script. The initial refill then
		// tops the pool back up with fresh reveals.
		let indices = pooled_indices(&wallet);
		assert_eq!(indices.len(), ADDRESS_POOL_TARGET_SIZE);
		assert!(indices.contains(&5));
		assert!(!indices.contains(&100));
	}

	#[tokio::test]
	async fn signer_provider_callbacks_fail_closed_when_pool_is_empty() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let logger = Arc::new(Logger::new_log_facade());
		let keys_manager = WalletKeysManager::new(&[7u8; 32], 42, 42, Arc::clone(&wallet), logger);

		// Before the pool is filled it is empty: the sync callbacks must fail closed rather
		// than hand out an address whose reveal was never persisted.
		assert!(keys_manager.get_destination_script([0u8; 32]).is_err());
		assert!(keys_manager.get_shutdown_scriptpubkey().is_err());

		wallet.refill_address_pool().await.unwrap();
		assert!(keys_manager.get_destination_script([0u8; 32]).is_ok());
		assert!(keys_manager.get_shutdown_scriptpubkey().is_ok());
	}

	/// An in-memory store that snapshots its full contents after every completed write, letting
	/// tests reload the wallet from any crash point.
	#[derive(Clone)]
	struct SnapshotStore {
		data: Arc<Mutex<HashMap<(String, String, String), Vec<u8>>>>,
		snapshots: Arc<Mutex<Vec<HashMap<(String, String, String), Vec<u8>>>>>,
	}

	impl SnapshotStore {
		fn new() -> Self {
			Self {
				data: Arc::new(Mutex::new(HashMap::new())),
				snapshots: Arc::new(Mutex::new(Vec::new())),
			}
		}

		fn from_contents(data: HashMap<(String, String, String), Vec<u8>>) -> Self {
			Self { data: Arc::new(Mutex::new(data)), snapshots: Arc::new(Mutex::new(Vec::new())) }
		}
	}

	impl KVStore for SnapshotStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
			let res = self
				.data
				.lock()
				.unwrap()
				.get(&(
					primary_namespace.to_string(),
					secondary_namespace.to_string(),
					key.to_string(),
				))
				.cloned()
				.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not found"));
			async move { res }
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			let mut data = self.data.lock().unwrap();
			data.insert(
				(primary_namespace.to_string(), secondary_namespace.to_string(), key.to_string()),
				buf,
			);
			self.snapshots.lock().unwrap().push(data.clone());
			async move { Ok(()) }
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, _lazy: bool,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			let mut data = self.data.lock().unwrap();
			data.remove(&(
				primary_namespace.to_string(),
				secondary_namespace.to_string(),
				key.to_string(),
			));
			self.snapshots.lock().unwrap().push(data.clone());
			async move { Ok(()) }
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
			let keys = self
				.data
				.lock()
				.unwrap()
				.keys()
				.filter(|(primary, secondary, _)| {
					primary == primary_namespace && secondary == secondary_namespace
				})
				.map(|(_, _, key)| key.clone())
				.collect::<Vec<_>>();
			async move { Ok(keys) }
		}
	}

	impl PaginatedKVStore for SnapshotStore {
		fn list_paginated(
			&self, primary_namespace: &str, secondary_namespace: &str,
			_page_token: Option<PageToken>,
		) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
		{
			let keys = self
				.data
				.lock()
				.unwrap()
				.keys()
				.filter(|(primary, secondary, _)| {
					primary == primary_namespace && secondary == secondary_namespace
				})
				.map(|(_, _, key)| key.clone())
				.collect::<Vec<_>>();
			async move { Ok(PaginatedListResponse { keys, next_page_token: None }) }
		}
	}

	#[tokio::test]
	async fn pool_survives_a_crash_at_any_point_during_refill() {
		let snapshot_store = SnapshotStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(snapshot_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		// Only replay crash points from wallet creation onwards; earlier snapshots hold a
		// half-created wallet, which is the builder's concern rather than the pool's.
		let baseline = snapshot_store.snapshots.lock().unwrap().len();

		wallet.refill_address_pool().await.unwrap();
		// Simulate a handout plus the refill it schedules.
		wallet.address_pool.lock().unwrap().available.pop_front().unwrap();
		wallet.refill_address_pool().await.unwrap();
		let final_derivation =
			wallet.inner.lock().unwrap().derivation_index(KeychainKind::External).unwrap();

		// Reload the wallet from every intermediate store state. No crash point may leave the
		// pool unfillable or burn indices: a reload revealing past `final_derivation` means some
		// reveal was durable while absent from the pool record, stranding its index as
		// revealed-but-unused forever.
		let snapshots = snapshot_store.snapshots.lock().unwrap().clone();
		assert!(snapshots.len() > baseline);
		for snapshot in snapshots.into_iter().skip(baseline) {
			let store: Arc<DynStore> =
				Arc::new(DynStoreWrapper(SnapshotStore::from_contents(snapshot)));
			let wallet = new_test_wallet(Arc::clone(&store), true).await;
			wallet.refill_address_pool().await.unwrap();
			assert_eq!(pooled_indices(&wallet).len(), ADDRESS_POOL_TARGET_SIZE);
			let derivation =
				wallet.inner.lock().unwrap().derivation_index(KeychainKind::External).unwrap();
			assert!(derivation <= final_derivation);
		}
	}

	/// An in-memory store whose writes can be made to park until aborted or released,
	/// signalling when a write has entered the gate, and whose writes can be made to fail,
	/// counting the failures.
	#[derive(Clone)]
	struct GatedStore {
		inner: Arc<InMemoryStore>,
		gate_writes: Arc<AtomicBool>,
		fail_writes: Arc<AtomicBool>,
		failed_writes: Arc<AtomicUsize>,
		write_entered: Arc<tokio::sync::Notify>,
		release: Arc<tokio::sync::Notify>,
	}

	impl GatedStore {
		fn new() -> Self {
			Self {
				inner: Arc::new(InMemoryStore::new()),
				gate_writes: Arc::new(AtomicBool::new(false)),
				fail_writes: Arc::new(AtomicBool::new(false)),
				failed_writes: Arc::new(AtomicUsize::new(0)),
				write_entered: Arc::new(tokio::sync::Notify::new()),
				release: Arc::new(tokio::sync::Notify::new()),
			}
		}
	}

	impl KVStore for GatedStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
			KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			let inner = Arc::clone(&self.inner);
			let gate_writes = Arc::clone(&self.gate_writes);
			let fail_writes = Arc::clone(&self.fail_writes);
			let failed_writes = Arc::clone(&self.failed_writes);
			let write_entered = Arc::clone(&self.write_entered);
			let release = Arc::clone(&self.release);
			let primary_namespace = primary_namespace.to_string();
			let secondary_namespace = secondary_namespace.to_string();
			let key = key.to_string();
			async move {
				if gate_writes.load(Ordering::Acquire) {
					write_entered.notify_one();
					release.notified().await;
				}
				if fail_writes.load(Ordering::Acquire) {
					failed_writes.fetch_add(1, Ordering::AcqRel);
					return Err(io::Error::new(io::ErrorKind::Other, "write failed"));
				}
				KVStore::write(&*inner, &primary_namespace, &secondary_namespace, &key, buf).await
			}
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
			KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
		}
	}

	impl PaginatedKVStore for GatedStore {
		fn list_paginated(
			&self, primary_namespace: &str, secondary_namespace: &str,
			page_token: Option<PageToken>,
		) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
		{
			PaginatedKVStore::list_paginated(
				&*self.inner,
				primary_namespace,
				secondary_namespace,
				page_token,
			)
		}
	}

	#[tokio::test]
	async fn aborting_a_refill_mid_persist_loses_no_reveals() {
		let gated_store = GatedStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(gated_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		wallet.refill_address_pool().await.unwrap();

		// Simulate two handouts, then a refill that is aborted (as node shutdown aborts
		// cancellable tasks) while parked on its first store write.
		wallet.address_pool.lock().unwrap().available.pop_front().unwrap();
		wallet.address_pool.lock().unwrap().available.pop_front().unwrap();
		gated_store.gate_writes.store(true, Ordering::Release);
		let refill_wallet = Arc::clone(&wallet);
		let refill_task = tokio::spawn(async move {
			let _ = refill_wallet.refill_address_pool().await;
		});
		gated_store.write_entered.notified().await;
		refill_task.abort();
		assert!(refill_task.await.unwrap_err().is_cancelled());
		gated_store.gate_writes.store(false, Ordering::Release);

		// The aborted refill had already revealed replacements and taken them out of the
		// wallet's staged change set. Those reveals must survive the abort: everything a later
		// refill publishes has to be covered by persisted wallet state, or a crash would leave
		// handed-out scripts unwatched by incremental syncs.
		wallet.refill_address_pool().await.unwrap();
		let indices = pooled_indices(&wallet);
		assert_eq!(indices.len(), ADDRESS_POOL_TARGET_SIZE);
		let max_pooled = *indices.iter().max().unwrap();

		let reloaded = new_test_wallet(Arc::clone(&store), true).await;
		let persisted_last_revealed =
			reloaded.inner.lock().unwrap().derivation_index(KeychainKind::External).unwrap();
		assert!(
			persisted_last_revealed >= max_pooled,
			"pooled index {} exceeds the persisted last revealed index {}",
			max_pooled,
			persisted_last_revealed
		);
	}

	#[tokio::test]
	async fn get_new_address_pops_the_oldest_pooled_address_and_persists_the_dequeue() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		wallet.refill_address_pool().await.unwrap();

		let (front_index, front_address) =
			wallet.address_pool.lock().unwrap().available.front().cloned().unwrap();
		assert_eq!(front_index, 0);

		// The handout comes from the pool front (the oldest revealed index) rather than minting
		// a fresh index past the pool's unused tail, keeping the window of revealed-but-unused
		// scripts compact for a from-seed restore's full scan.
		let address = wallet.get_new_address().await.unwrap();
		assert_eq!(address, front_address);
		let indices = pooled_indices(&wallet);
		assert_eq!(indices.len(), ADDRESS_POOL_TARGET_SIZE);
		assert!(!indices.contains(&front_index));

		// The dequeue must be durable before the address is returned: a wallet reloaded from
		// the store may not pool (and later re-hand-out) the returned address.
		let reloaded = new_test_wallet(Arc::clone(&store), true).await;
		reloaded.refill_address_pool().await.unwrap();
		let reloaded_indices = pooled_indices(&reloaded);
		assert!(!reloaded_indices.contains(&front_index));
		assert_eq!(reloaded_indices, pooled_indices(&wallet));
	}

	#[tokio::test]
	async fn get_new_address_fails_closed_and_returns_the_address_to_the_pool() {
		let fail_store = FailSwitchStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		wallet.refill_address_pool().await.unwrap();

		let (front_index, front_address) =
			wallet.address_pool.lock().unwrap().available.front().cloned().unwrap();

		// While persistence is unavailable no address is handed out, and the popped address
		// returns to the pool front: its index is neither skipped nor left unreachable.
		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(wallet.get_new_address().await.is_err());
		let (index, address) =
			wallet.address_pool.lock().unwrap().available.front().cloned().unwrap();
		assert_eq!(index, front_index);
		assert_eq!(address, front_address);
		assert_eq!(pooled_indices(&wallet).len(), ADDRESS_POOL_TARGET_SIZE);

		// Once persistence recovers, the very address the failed call popped is handed out.
		fail_store.fail_writes.store(false, Ordering::Release);
		assert_eq!(wallet.get_new_address().await.unwrap(), front_address);
	}

	#[tokio::test]
	async fn get_new_address_refills_an_empty_pool_before_handing_out() {
		let fail_store = FailSwitchStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		// With the pool empty and persistence down, the call must fail closed rather than hand
		// out an address whose reveal isn't durable.
		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(wallet.get_new_address().await.is_err());

		// With persistence available it fills the pool inline and serves from it.
		fail_store.fail_writes.store(false, Ordering::Release);
		let address = wallet.get_new_address().await.unwrap();
		let expected = wallet.inner.lock().unwrap().peek_address(KeychainKind::External, 0).address;
		assert_eq!(address, expected);
		assert_eq!(pooled_indices(&wallet).len(), ADDRESS_POOL_TARGET_SIZE);
	}

	#[tokio::test]
	async fn get_new_address_never_reuses_across_restarts_after_an_overfull_pool() {
		let fail_store = FailSwitchStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		wallet.refill_address_pool().await.unwrap();

		// A failed handout returns the popped address to the pool while the refill retains its
		// unpublished reveal; the next successful refill then records and publishes all
		// seventeen indices, filling the pool past its target size.
		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(wallet.get_new_address().await.is_err());
		fail_store.fail_writes.store(false, Ordering::Release);
		wallet.refill_address_pool().await.unwrap();
		assert!(pooled_indices(&wallet).len() > ADDRESS_POOL_TARGET_SIZE);

		// Handing out from the overfull pool must still durably exclude the returned address
		// from the pool record before returning: a wallet reloaded from the store may never
		// hand it out again.
		let address = wallet.get_new_address().await.unwrap();

		let reloaded = new_test_wallet(Arc::clone(&store), true).await;
		reloaded.refill_address_pool().await.unwrap();
		let reloaded_pool = reloaded.address_pool.lock().unwrap();
		assert!(!reloaded_pool.available.iter().any(|(_, pooled)| *pooled == address));
	}

	/// An in-memory store that can fail all writes except the address-pool record's.
	#[derive(Clone)]
	struct RecordOnlyStore {
		inner: Arc<InMemoryStore>,
		fail_non_record_writes: Arc<AtomicBool>,
	}

	impl RecordOnlyStore {
		fn new() -> Self {
			Self {
				inner: Arc::new(InMemoryStore::new()),
				fail_non_record_writes: Arc::new(AtomicBool::new(false)),
			}
		}
	}

	impl KVStore for RecordOnlyStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
			KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			let inner = Arc::clone(&self.inner);
			let fail_non_record_writes = Arc::clone(&self.fail_non_record_writes);
			let primary_namespace = primary_namespace.to_string();
			let secondary_namespace = secondary_namespace.to_string();
			let key = key.to_string();
			async move {
				if fail_non_record_writes.load(Ordering::Acquire)
					&& key != BDK_WALLET_ADDRESS_POOL_KEY
				{
					return Err(io::Error::new(io::ErrorKind::Other, "writes disabled"));
				}
				KVStore::write(&*inner, &primary_namespace, &secondary_namespace, &key, buf).await
			}
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
			KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
		}
	}

	impl PaginatedKVStore for RecordOnlyStore {
		fn list_paginated(
			&self, primary_namespace: &str, secondary_namespace: &str,
			page_token: Option<PageToken>,
		) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
		{
			PaginatedKVStore::list_paginated(
				&*self.inner,
				primary_namespace,
				secondary_namespace,
				page_token,
			)
		}
	}

	#[tokio::test]
	async fn failed_get_new_address_leaves_the_pool_record_covering_the_pool() {
		let record_store = RecordOnlyStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(record_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		wallet.refill_address_pool().await.unwrap();
		let (front_index, _) =
			wallet.address_pool.lock().unwrap().available.front().cloned().unwrap();

		// Fail everything but the pool record: the handout's record write succeeds (durably
		// excluding the popped index) while the reveal flush fails, so the call fails and the
		// address goes back into the pool. Its index must not be stranded by that partial
		// failure: a crash right here reloads the pool from the record, and a durably revealed
		// index missing from it would never be pooled or handed out again.
		record_store.fail_non_record_writes.store(true, Ordering::Release);
		assert!(wallet.get_new_address().await.is_err());
		record_store.fail_non_record_writes.store(false, Ordering::Release);

		let reloaded = new_test_wallet(Arc::clone(&store), true).await;
		reloaded.refill_address_pool().await.unwrap();
		assert!(pooled_indices(&reloaded).contains(&front_index));
	}

	#[tokio::test]
	async fn loading_fails_on_an_undecodable_pool_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		{
			let wallet = new_test_wallet(Arc::clone(&store), false).await;
			wallet.refill_address_pool().await.unwrap();
		}

		// Corrupt the record itself: silently starting with an empty pool would reveal fresh
		// indices past the old pooled ones, so the read must fail instead.
		KVStore::write(
			&*store,
			BDK_WALLET_ADDRESS_POOL_PRIMARY_NAMESPACE,
			BDK_WALLET_ADDRESS_POOL_SECONDARY_NAMESPACE,
			BDK_WALLET_ADDRESS_POOL_KEY,
			vec![0x00, 0xff],
		)
		.await
		.unwrap();

		let logger = Logger::new_log_facade();
		let err = persist::read_address_pool(&*store, &logger).await.unwrap_err();
		assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
	}

	#[tokio::test]
	async fn loading_starts_a_fresh_pool_on_a_deleted_pool_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		wallet.refill_address_pool().await.unwrap();
		let last_revealed =
			wallet.inner.lock().unwrap().derivation_index(KeychainKind::External).unwrap();
		drop(wallet);

		// A missing record is indistinguishable from a wallet that predates the pool, whose
		// revealed indices were all handed out, so loading reveals a fresh pool past them.
		KVStore::remove(
			&*store,
			BDK_WALLET_ADDRESS_POOL_PRIMARY_NAMESPACE,
			BDK_WALLET_ADDRESS_POOL_SECONDARY_NAMESPACE,
			BDK_WALLET_ADDRESS_POOL_KEY,
			false,
		)
		.await
		.unwrap();

		let logger = Logger::new_log_facade();
		assert!(persist::read_address_pool(&*store, &logger).await.unwrap().is_empty());

		let wallet = new_test_wallet(Arc::clone(&store), true).await;
		wallet.refill_address_pool().await.unwrap();
		let expected: Vec<u32> =
			(last_revealed + 1..=last_revealed + ADDRESS_POOL_TARGET_SIZE as u32).collect();
		assert_eq!(pooled_indices(&wallet), expected);
	}

	/// An in-memory store whose pool-record writes can be made to fail while wallet-changeset
	/// writes succeed.
	#[derive(Clone)]
	struct RecordFailStore {
		inner: Arc<InMemoryStore>,
		fail_record_writes: Arc<AtomicBool>,
	}

	impl RecordFailStore {
		fn new() -> Self {
			Self {
				inner: Arc::new(InMemoryStore::new()),
				fail_record_writes: Arc::new(AtomicBool::new(false)),
			}
		}
	}

	impl KVStore for RecordFailStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
			KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			let inner = Arc::clone(&self.inner);
			let fail_record_writes = Arc::clone(&self.fail_record_writes);
			let primary_namespace = primary_namespace.to_string();
			let secondary_namespace = secondary_namespace.to_string();
			let key = key.to_string();
			async move {
				if fail_record_writes.load(Ordering::Acquire) && key == BDK_WALLET_ADDRESS_POOL_KEY
				{
					return Err(io::Error::new(io::ErrorKind::Other, "writes disabled"));
				}
				KVStore::write(&*inner, &primary_namespace, &secondary_namespace, &key, buf).await
			}
		}

		fn remove(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
		) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
			KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
		}

		fn list(
			&self, primary_namespace: &str, secondary_namespace: &str,
		) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
			KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
		}
	}

	impl PaginatedKVStore for RecordFailStore {
		fn list_paginated(
			&self, primary_namespace: &str, secondary_namespace: &str,
			page_token: Option<PageToken>,
		) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
		{
			PaginatedKVStore::list_paginated(
				&*self.inner,
				primary_namespace,
				secondary_namespace,
				page_token,
			)
		}
	}

	#[tokio::test]
	async fn crash_after_a_failed_record_write_re_derives_the_same_indices() {
		let record_store = RecordFailStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(record_store.clone()));
		{
			let wallet = new_test_wallet(Arc::clone(&store), false).await;

			// Fail only the record write: the fill's reveals must not become durable without
			// record coverage, as a crash would then leave indices that no path ever pools or
			// hands out again — permanently skipping them in the keychain.
			record_store.fail_record_writes.store(true, Ordering::Release);
			assert!(wallet.refill_address_pool().await.is_err());
		}

		record_store.fail_record_writes.store(false, Ordering::Release);
		let reloaded = new_test_wallet(Arc::clone(&store), true).await;
		reloaded.refill_address_pool().await.unwrap();
		let indices = pooled_indices(&reloaded);
		assert_eq!(indices.len(), ADDRESS_POOL_TARGET_SIZE);
		assert!(
			indices.contains(&0),
			"the failed fill's indices must be re-derived, not skipped: {:?}",
			indices
		);
	}

	#[tokio::test]
	async fn oldest_address_still_leads_the_pool_after_concurrent_failed_handouts() {
		let gated_store = GatedStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(gated_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		wallet.refill_address_pool().await.unwrap();
		let (_, oldest_address) =
			wallet.address_pool.lock().unwrap().available.front().cloned().unwrap();

		// First handout pops index 0 and parks inside its refill's record write, holding the
		// refill lock.
		gated_store.gate_writes.store(true, Ordering::Release);
		gated_store.fail_writes.store(true, Ordering::Release);
		let first_wallet = Arc::clone(&wallet);
		let first_handout = tokio::spawn(async move { first_wallet.get_new_address().await });
		gated_store.write_entered.notified().await;

		// Second handout pops index 1 while the first is parked, then queues on the refill lock.
		let second_wallet = Arc::clone(&wallet);
		let second_handout = tokio::spawn(async move { second_wallet.get_new_address().await });
		while wallet.address_pool.lock().unwrap().available.len() > ADDRESS_POOL_TARGET_SIZE - 2 {
			tokio::task::yield_now().await;
		}

		// Both handouts now fail and return their indices to the pool, completing out of pop
		// order: index 0 first, index 1 second.
		gated_store.gate_writes.store(false, Ordering::Release);
		gated_store.release.notify_one();
		assert!(first_handout.await.unwrap().is_err());
		assert!(second_handout.await.unwrap().is_err());
		gated_store.fail_writes.store(false, Ordering::Release);

		// The pushed-back indices must not swap the pool out of index order: the next handout
		// has to serve the oldest revealed index, or a lower unused index would be left sitting
		// behind a handed-out (potentially funded) one, where a from-seed restore's stop gap
		// could strand it.
		let handed_out = wallet.get_new_address().await.unwrap();
		assert_eq!(
			handed_out,
			oldest_address,
			"the oldest pooled address must be handed out first, pool: {:?}",
			pooled_indices(&wallet)
		);
	}

	fn dummy_tx() -> Transaction {
		Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: Vec::new(),
			output: Vec::new(),
		}
	}

	fn confirmed_block_time(height: u32) -> ConfirmationBlockTime {
		ConfirmationBlockTime {
			block_id: BlockId { height, hash: bitcoin::BlockHash::from_byte_array([9u8; 32]) },
			confirmation_time: 100,
		}
	}

	fn interactive_funding_details(
		id: PaymentId, txid: Txid, amount_msat: Option<u64>, fee_paid_msat: Option<u64>,
	) -> PaymentDetails {
		let kind = PaymentKind::Onchain {
			txid,
			status: ConfirmationStatus::Unconfirmed,
			tx_type: Some(TransactionType::InteractiveFunding { channels: vec![] }),
		};
		PaymentDetails::new(
			id,
			kind,
			amount_msat,
			fee_paid_msat,
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		)
	}

	fn confirmed_status() -> ConfirmationStatus {
		ConfirmationStatus::Confirmed {
			block_hash: bitcoin::BlockHash::from_byte_array([8u8; 32]),
			height: 100,
			timestamp: 1,
		}
	}

	/// Inserts `tx` into the BDK wallet as canonically confirmed at `height`, extending the
	/// local chain to that height.
	pub(crate) fn insert_confirmed_tx(wallet: &Wallet, tx: Transaction, height: u32) {
		let txid = tx.compute_txid();
		let mut locked = wallet.inner.lock().unwrap();
		let block =
			BlockId { height, hash: bitcoin::BlockHash::from_byte_array([height as u8; 32]) };
		let chain = locked.latest_checkpoint().insert(block);
		let mut tx_update = bdk_chain::TxUpdate::default();
		tx_update.txs = vec![Arc::new(tx)];
		tx_update.anchors =
			[(ConfirmationBlockTime { block_id: block, confirmation_time: 100 }, txid)].into();
		locked
			.apply_update(Update { tx_update, chain: Some(chain), ..Default::default() })
			.unwrap();
	}

	/// Signs the inputs of `tx` that spend outputs of the wallet's, leaving its other inputs as
	/// they are. BDK only takes in an unconfirmed transaction if its spends of the wallet's
	/// outputs are validly signed, as they are in any transaction a chain source relays.
	fn sign_wallet_inputs(wallet: &Wallet, tx: Transaction) -> Transaction {
		let locked = wallet.inner.lock().unwrap();
		let mut psbt = Psbt::from_unsigned_tx(tx).unwrap();
		let mut wallet_inputs = Vec::new();
		for (index, txin) in psbt.unsigned_tx.input.iter().enumerate() {
			let Some(txout) = locked.tx_graph().get_txout(txin.previous_output) else {
				continue;
			};
			if locked.is_mine(txout.script_pubkey.clone()) {
				psbt.inputs[index].witness_utxo = Some(txout.clone());
				wallet_inputs.push(index);
			}
		}

		let mut sign_options = SignOptions::default();
		sign_options.trust_witness_utxo = true;
		locked.sign_with_signers(&mut psbt, &wallet.signers.each_ref(), sign_options).unwrap();
		for index in wallet_inputs {
			assert!(psbt.inputs[index].final_script_witness.is_some());
		}
		psbt.extract_tx_unchecked_fee_rate()
	}

	/// Inserts `tx` into the BDK wallet as canonically unconfirmed (seen in the mempool), with
	/// its spends of the wallet's outputs signed.
	pub(crate) fn insert_unconfirmed_tx(wallet: &Wallet, tx: Transaction) {
		let tx = sign_wallet_inputs(wallet, tx);
		let txid = tx.compute_txid();
		let mut locked = wallet.inner.lock().unwrap();
		let mut tx_update = bdk_chain::TxUpdate::default();
		tx_update.txs = vec![Arc::new(tx)];
		tx_update.seen_ats = [(txid, 100)].into();
		locked.apply_update(Update { tx_update, ..Default::default() }).unwrap();
		assert!(
			locked.tx_graph().get_tx(txid).is_some(),
			"the wallet must take the transaction in"
		);
	}

	/// Lets the BDK wallet see each of `txs` in the mempool at the time given with it, one after
	/// the other, with its spends of the wallet's outputs signed.
	fn apply_unconfirmed_txs(wallet: &Wallet, txs: impl IntoIterator<Item = (Transaction, u64)>) {
		for (tx, seen_at) in txs {
			let tx = sign_wallet_inputs(wallet, tx);
			let txid = tx.compute_txid();
			let mut locked = wallet.inner.lock().unwrap();
			locked.apply_unconfirmed_txs([(tx, seen_at)]);
			assert!(
				locked.tx_graph().get_tx(txid).is_some(),
				"the wallet must take the transaction in"
			);
		}
	}

	/// Marks `txid` as evicted from the mempool after it was seen, so the BDK wallet still has
	/// the transaction but no longer considers it canonical.
	fn evict_tx(wallet: &Wallet, txid: Txid) {
		let mut locked = wallet.inner.lock().unwrap();
		let mut tx_update = bdk_chain::TxUpdate::default();
		tx_update.evicted_ats = [(txid, 101)].into();
		locked.apply_update(Update { tx_update, ..Default::default() }).unwrap();
	}

	/// Builds a transaction paying a wallet address, spending an outpoint derived from
	/// `input_byte` (distinct bytes yield non-conflicting transactions).
	fn wallet_paying_tx(wallet: &Wallet, input_byte: u8) -> Transaction {
		let script_pubkey = wallet
			.inner
			.lock()
			.unwrap()
			.reveal_next_address(KeychainKind::External)
			.address
			.script_pubkey();
		Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: vec![bitcoin::TxIn {
				previous_output: OutPoint {
					txid: Txid::from_byte_array([input_byte; 32]),
					vout: 0,
				},
				..Default::default()
			}],
			output: vec![TxOut { value: Amount::from_sat(90_000), script_pubkey }],
		}
	}

	/// A counterparty and channel for splice rounds in tests.
	fn test_counterparty_and_channel() -> (PublicKey, ChannelId) {
		let counterparty_node_id = PublicKey::from_str(
			"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
		)
		.unwrap();
		(counterparty_node_id, ChannelId([7u8; 32]))
	}

	/// Builds one [`FundingCandidate`] per `(txid, contribution)` round of a single channel, in
	/// the given order — the shape LDK hands both the signing-time recording and the broadcaster.
	fn splice_candidates(
		counterparty_node_id: PublicKey, channel_id: ChannelId,
		rounds: &[(Txid, Option<FundingContribution>)],
	) -> Vec<FundingCandidate> {
		use lightning::chain::chaininterface::{ChannelFunding, FundingPurpose};
		rounds
			.iter()
			.map(|(txid, contribution)| FundingCandidate {
				txid: *txid,
				channels: vec![ChannelFunding {
					counterparty_node_id,
					channel_id,
					purpose: FundingPurpose::Splice,
					contribution: contribution.clone(),
				}],
			})
			.collect()
	}

	/// Lets wallet sync observe `tx` as an unconfirmed wallet transaction: the wallet takes it in
	/// and the sync event it yields is handled.
	pub(crate) async fn observe_unconfirmed(wallet: &Wallet, tx: &Transaction) {
		insert_unconfirmed_tx(wallet, tx.clone());
		let event = WalletEvent::TxUnconfirmed {
			txid: tx.compute_txid(),
			tx: Arc::new(tx.clone()),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
	}

	/// Lets wallet sync observe `tx` confirmed at `height`, replacing `replaced` if given: the
	/// wallet takes it in and the sync events it yields are handled.
	#[cfg(feature = "chain-esplora")]
	pub(crate) async fn observe_confirmed(
		wallet: &Wallet, tx: &Transaction, height: u32, replaced: Option<&Transaction>,
	) {
		insert_confirmed_tx(wallet, tx.clone(), height);
		let txid = tx.compute_txid();
		let mut events = vec![WalletEvent::TxConfirmed {
			txid,
			tx: Arc::new(tx.clone()),
			block_time: confirmed_block_time(height),
			old_block_time: None,
		}];
		if let Some(replaced) = replaced {
			let conflicts = replaced
				.input
				.iter()
				.enumerate()
				.filter(|(_, txin)| {
					tx.input.iter().any(|spend| spend.previous_output == txin.previous_output)
				})
				.map(|(vin, _)| (vin, txid))
				.collect();
			events.push(WalletEvent::TxReplaced {
				txid: replaced.compute_txid(),
				tx: Arc::new(replaced.clone()),
				conflicts,
			});
		}
		wallet.update_payment_store(events).await.unwrap();
	}

	/// Records the payment wallet sync creates for `tx` without the wallet taking the transaction
	/// in, for the tests that need the record of a round while the wallet's graph must not contain
	/// it: a round the wallet has seen is a round no drop may take back.
	async fn record_unseen_round(wallet: &Wallet, tx: &Transaction) {
		let event = WalletEvent::TxUnconfirmed {
			txid: tx.compute_txid(),
			tx: Arc::new(tx.clone()),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
	}

	/// Signs a splice round and lets wallet sync observe its transaction, as the node does: the
	/// signing records what the round is and this node's share of it, and the transaction's
	/// arrival is what creates the payment record.
	async fn sign_and_observe_round(
		wallet: &Wallet, tx: &Transaction, candidates: &[FundingCandidate],
	) {
		wallet.record_signed_funding(tx, candidates).await.unwrap();
		observe_unconfirmed(wallet, tx).await;
	}

	/// A splice-out round returning `value_sat` to an external address at an estimated fee of
	/// `fee_sat`, so `value_sat + fee_sat` leaves the channel: the contribution as LDK would
	/// negotiate it, and the transaction carrying it,
	/// which also pays a wallet address so the wallet sees movement (spending an outpoint derived
	/// from `input_byte`).
	fn splice_out_round(
		wallet: &Wallet, input_byte: u8, value_sat: u64, fee_sat: u64,
	) -> (Transaction, FundingContribution) {
		let splice_out =
			TxOut { value: Amount::from_sat(value_sat), script_pubkey: ScriptBuf::new() };
		let contribution =
			test_funding_contribution_with_outputs(fee_sat, 253, std::slice::from_ref(&splice_out));
		let mut tx = wallet_paying_tx(wallet, input_byte);
		tx.output.push(splice_out);
		(tx, contribution)
	}

	/// A splice-out round of ours to an external address: a contribution of this node's that
	/// moves no wallet funds, which the signing declines to record.
	fn external_splice_out_round(
		input_byte: u8, value_sat: u64, fee_sat: u64,
	) -> (Transaction, FundingContribution) {
		let splice_out =
			TxOut { value: Amount::from_sat(value_sat), script_pubkey: ScriptBuf::new() };
		let contribution =
			test_funding_contribution_with_outputs(fee_sat, 253, std::slice::from_ref(&splice_out));
		let tx = Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: vec![bitcoin::TxIn {
				previous_output: OutPoint {
					txid: Txid::from_byte_array([input_byte; 32]),
					vout: 0,
				},
				..Default::default()
			}],
			output: vec![splice_out],
		};
		(tx, contribution)
	}

	/// The signing event of a recorded round, replayed, is a no-op: the round is on record, so
	/// the store is not written.
	#[tokio::test]
	async fn a_replayed_signing_writes_nothing() {
		let fail_store = FailSwitchStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();

		fail_store.fail_writes.store(true, Ordering::Release);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		assert_eq!(
			fail_store.failed_writes.load(Ordering::Acquire),
			0,
			"a replayed signing must produce no new write"
		);
	}

	/// Signing a round writes no payment record. It records what the round is, this node's share
	/// of it and the funding payment it belongs to, and leaves the record itself to whoever first
	/// observes the transaction.
	#[tokio::test]
	async fn signing_a_round_writes_no_payment_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();

		assert!(wallet
			.payment_stores
			.payment_store()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
		let id = wallet
			.find_payment_by_txid(txid)
			.await
			.unwrap()
			.expect("the round identifies its payment");
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert!(entry.txid.is_none());
		assert!(entry.candidate(txid).expect("candidate").awaiting_broadcast);
		assert_eq!(
			entry.funding_channels(),
			&[Channel { counterparty_node_id, channel_id }],
			"the entry lists the channel of the splice it tracks before its payment record exists",
		);
		let facts = wallet.channel_tx_facts(&txid).await.expect("the round's facts are on record");
		assert_eq!(
			facts.self_role,
			Some(TransactionType::InteractiveFunding {
				channels: vec![Channel { counterparty_node_id, channel_id }],
			}),
		);
		let figures = facts.local_figures.expect("this node's share is on record");
		assert_eq!(figures.funding_payment_id, id);
		assert_eq!(figures.amount_msat, Some(500_300_000));
		assert_eq!(figures.fee_paid_msat, Some(300_000));
		assert_eq!(
			figures.direction,
			PaymentDirection::Inbound,
			"a splice-out returns funds to the wallet"
		);
	}

	/// A round this node is about to sign is measured however full the store is. The number of
	/// records the store admits bounds what a counterparty drives; a round this node chose to
	/// sign is admitted beside them, because without this node's share on record whoever first
	/// observes the transaction records it with the wallet's view of a funding output both
	/// parties own — the whole of it read as this node's spend, a figure that is never corrected.
	#[tokio::test]
	async fn a_full_store_still_measures_a_round_this_node_signs() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);

		// The store contains as many records as it may, so a transaction a capped producer reports
		// on is refused room.
		wallet.facts_retention.walk_completed(CHANNEL_TX_FACTS_MAX_RECORDS);
		assert_eq!(
			wallet
				.record_channel_tx_facts(ChannelTxFacts::new(Txid::from_byte_array([77u8; 32])))
				.await
				.unwrap(),
			FactsRecordOutcome::Incomplete,
		);

		assert_eq!(
			wallet.record_signed_funding(&tx, &candidates).await.unwrap(),
			SignedFundingRecord::Recorded,
			"a round this node signs is measured however full the store is",
		);
		let id = wallet
			.find_payment_by_txid(txid)
			.await
			.unwrap()
			.expect("the round's facts identify its payment");
		assert!(
			entry_of(&wallet, &id).await.expect("entry").candidate(txid).is_some(),
			"the signed round is in the channel's candidate history",
		);

		// Our signatures leave the node and the counterparty broadcasts: wallet sync is the first
		// to see the transaction, and files it under this node's share of the round rather than
		// under the wallet's view of a funding output both parties own.
		observe_unconfirmed(&wallet, &tx).await;

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1);
		assert_eq!(payments[0].id, id);
		assert_eq!(payments[0].amount_msat, Some(500_300_000));
		assert_eq!(payments[0].fee_paid_msat, Some(300_000));
	}

	/// A round whose facts are refused for a reason that is never undone is not signed, and is
	/// reported unmeasurable so the caller cancels it. The record this round would merge into is
	/// already as large as one record may be, which later reports cannot shrink, so replaying the
	/// signing event would meet the same refusal forever while every event queued behind it waited.
	#[tokio::test]
	async fn a_round_this_node_cannot_measure_is_not_signed() {
		use lightning::util::ser::Writeable;

		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);

		// How large the transaction's record would be once the signing added what the round is
		// and this node's share of it.
		let signed_length = |facts: &ChannelTxFacts| {
			facts
				.clone()
				.with_self_role(TransactionType::InteractiveFunding {
					channels: vec![channel.clone()],
				})
				.with_local_figures(LocalFundingFigures {
					funding_payment_id: PaymentId([0u8; 32]),
					amount_msat: Some(500_300_000),
					fee_paid_msat: Some(300_000),
					direction: PaymentDirection::Inbound,
				})
				.serialized_length()
		};
		// Grow the transaction's record to the largest one that may be stored, in coarse steps
		// first and single outputs after so the search stays cheap.
		let mut crowded = ChannelTxFacts::new(txid);
		let mut vout = 0u32;
		for step in [128u32, 1] {
			loop {
				let grown = crowded.clone().with_outputs(
					&channel,
					None,
					ChannelOutputRole::Htlc,
					vout..vout + step,
				);
				if grown.serialized_length() > CHANNEL_TX_FACTS_MAX_RECORD_BYTES {
					break;
				}
				crowded = grown;
				vout += step;
			}
		}
		assert!(
			signed_length(&crowded) > CHANNEL_TX_FACTS_MAX_RECORD_BYTES,
			"the record must leave no room for what the signing adds",
		);
		assert_eq!(
			wallet.record_channel_tx_facts(crowded).await.unwrap(),
			FactsRecordOutcome::Recorded,
		);

		assert_eq!(
			wallet.record_signed_funding(&tx, &candidates).await.unwrap(),
			SignedFundingRecord::Unmeasurable,
			"a round this node cannot measure must be cancelled rather than replayed",
		);
		assert!(
			wallet.channel_tx_facts(&txid).await.expect("the record stays").local_figures.is_none(),
			"this node's share was not recorded, which is what the refusal means",
		);
		assert!(
			wallet
				.payment_stores
				.payment_tracker()
				.list_filter(|entry| entry.candidate(txid).is_some())
				.await
				.is_empty(),
			"a round the signing refused must not be left in a candidate history",
		);
	}

	/// A signing event replayed after its tracker write was lost re-derives the round's
	/// figures, from a contribution LDK may have adjusted the fee fields of since. The round's
	/// facts are immutable, so the replay adopts what is on record instead of offering a second
	/// answer the facts would refuse — which would leave the event replaying forever.
	#[tokio::test]
	async fn a_replayed_signing_adopts_the_recorded_figures() {
		let fail_store =
			FailSwitchStore::failing_only(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(wallet.record_signed_funding(&tx, &candidates).await.is_err());
		fail_store.fail_writes.store(false, Ordering::Release);

		// LDK re-offers the event with the round's contribution carrying a different estimated
		// fee, which would derive a different share of the same transaction.
		let splice_out = tx.output.last().expect("the splice-out output").clone();
		let adjusted = test_funding_contribution_with_outputs(900, 253, &[splice_out]);
		let adjusted_candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(adjusted))]);
		wallet.record_signed_funding(&tx, &adjusted_candidates).await.unwrap();

		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		let figures = wallet
			.channel_tx_facts(&txid)
			.await
			.expect("facts")
			.local_figures
			.expect("this node\'s share");
		assert_eq!(figures.funding_payment_id, id);
		assert_eq!(figures.fee_paid_msat, Some(300_000), "the recorded share stands");
		let entry = entry_of(&wallet, &id).await.expect("entry");
		let round = entry.candidate(txid).expect("candidate");
		assert!(round.awaiting_broadcast);
		assert_eq!(
			(round.amount_msat, round.fee_paid_msat),
			(figures.amount_msat, figures.fee_paid_msat),
			"the entry reports the figures the facts record",
		);
	}

	/// A later signing lists the earlier rounds of the history again, from a contribution LDK may
	/// have adjusted the fee fields of since. The rounds already recorded keep their figures,
	/// which their immutable facts carry too, so a confirmation reports the same figures whether
	/// it is applied from the entry or recorded from the facts.
	#[tokio::test]
	async fn a_later_signing_keeps_the_recorded_figures_of_earlier_rounds() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx1, contribution1) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid1 = tx1.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid1, Some(contribution1))]);
		wallet.record_signed_funding(&tx1, &candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(txid1).await.unwrap().expect("id");

		// The fee bump lists the first round with an adjusted estimated fee.
		let splice_out = tx1.output.last().expect("the splice-out output").clone();
		let adjusted = test_funding_contribution_with_outputs(900, 253, &[splice_out]);
		let (tx2, contribution2) = splice_out_round(&wallet, 2, 500_000, 600);
		let txid2 = tx2.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid1, Some(adjusted)), (txid2, Some(contribution2))],
		);
		wallet.record_signed_funding(&tx2, &candidates).await.unwrap();

		let figures = wallet
			.channel_tx_facts(&txid1)
			.await
			.expect("facts")
			.local_figures
			.expect("this node's share");
		assert_eq!(figures.fee_paid_msat, Some(300_000));
		let entry = entry_of(&wallet, &id).await.expect("entry");
		let round = entry.candidate(txid1).expect("candidate");
		assert!(!round.awaiting_broadcast, "the later signing clears the earlier round's mark");
		assert_eq!(
			(round.amount_msat, round.fee_paid_msat),
			(figures.amount_msat, figures.fee_paid_msat),
			"the entry keeps the figures the facts record",
		);
		assert!(entry.candidate(txid2).expect("candidate").awaiting_broadcast);
	}

	/// The counterparty broadcasts the round it has our signatures for before this node has
	/// any payment record for it — the guarantee the signing-time recording exists for. Wallet
	/// sync must file the transaction under the funding payment the signing recorded, resolved
	/// through the round's recorded facts, instead of minting a second record under the
	/// transaction's own id.
	#[tokio::test]
	async fn a_counterparty_broadcast_does_not_duplicate_the_funding_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let id = wallet
			.find_payment_by_txid(txid)
			.await
			.unwrap()
			.expect("the signing identifies the round's payment");

		// Our signatures leave the node and the counterparty broadcasts: wallet sync is the first
		// to see the transaction.
		observe_unconfirmed(&wallet, &tx).await;

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the broadcast must not mint a second record");
		assert_eq!(payments[0].id, id);
		assert_ne!(
			id,
			PaymentId(txid.to_byte_array()),
			"the record is under the id the signing chose, not the transaction's own"
		);
		assert!(matches!(
			payments[0].kind,
			PaymentKind::Onchain {
				txid: t,
				tx_type: Some(TransactionType::InteractiveFunding { .. }),
				..
			} if t == txid
		));
		// This node's share of the round, not the wallet's view of a funding output both parties
		// own.
		assert_eq!(payments[0].amount_msat, Some(500_300_000));
		assert_eq!(payments[0].fee_paid_msat, Some(300_000));
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.txid, Some(onchain_txid(&payments[0])));
		assert!(entry.candidate(txid).expect("candidate").awaiting_broadcast);
	}

	/// The counterparty's broadcast may also be observed late: after an offline stretch, the round
	/// is already confirmed through [`ANTI_REORG_DELAY`] the first time wallet sync sees it. The
	/// record is then written settled and never graduates, so the entry that tracked the signed
	/// round has to go with it rather than outlive the payment it tracked.
	#[tokio::test]
	async fn a_round_first_observed_confirmed_to_depth_settles_its_entry() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		wallet.record_broadcast_splice_round(channel_id, txid).await.unwrap();
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");

		// The wallet takes the transaction in with the chain already past the reorg depth.
		let confirmation_height = 100;
		insert_confirmed_tx(&wallet, tx.clone(), confirmation_height);
		{
			let mut locked = wallet.inner.lock().unwrap();
			let height = confirmation_height + ANTI_REORG_DELAY;
			let block =
				BlockId { height, hash: bitcoin::BlockHash::from_byte_array([height as u8; 32]) };
			let chain = locked.latest_checkpoint().insert(block);
			locked.apply_update(Update { chain: Some(chain), ..Default::default() }).unwrap();
		}
		let event = WalletEvent::TxConfirmed {
			txid,
			tx: Arc::new(tx),
			block_time: confirmed_block_time(confirmation_height),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &id).await.expect("record");
		assert_eq!(payment.status, PaymentStatus::Succeeded);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain {
				txid: t,
				tx_type: Some(TransactionType::InteractiveFunding { .. }),
				..
			} if t == txid
		));
		assert_eq!(payment.amount_msat, Some(500_300_000));
		assert!(
			entry_of(&wallet, &id).await.is_none(),
			"a settled payment leaves the entry nothing to track",
		);
	}

	/// An event about an earlier round of a funding payment that has graduated out of the pending
	/// store still reaches the record. The stores cannot say so by then — the entry that contained
	/// the candidate history is gone, and the record lists the round that confirmed — but the
	/// round's facts still identify the payment it belonged to.
	#[tokio::test]
	async fn a_graduated_records_earlier_round_still_identifies_its_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		sign_and_observe_round(&wallet, &bump_tx, &bump_candidates).await;
		let id = wallet.find_payment_by_txid(bump_txid).await.unwrap().expect("id");

		// Graduation: the record settles and its pending entry, with the candidate history, goes.
		let mut graduated = PaymentDetailsUpdate::new(id);
		graduated.status = Some(PaymentStatus::Succeeded);
		wallet.payment_stores.payment_store().update(graduated).await.unwrap();
		wallet.payment_stores.payment_tracker().remove(&id).await.unwrap();

		assert_eq!(wallet.find_payment_by_txid(bump_txid).await.unwrap(), Some(id));
		assert_eq!(
			wallet.find_payment_by_txid(txid).await.unwrap(),
			Some(id),
			"the replaced round still identifies the payment it was a candidate of",
		);
	}

	/// A round this node didn't contribute to is still a candidate of the payment, and
	/// may be the one that confirms. Once the record graduates, the entry that listed the round
	/// as a candidate is gone, so the round's facts must identify the payment, as a signed
	/// round's do.
	#[tokio::test]
	async fn a_graduated_records_counterparty_round_still_identifies_its_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		// The counterparty's round, then one of ours signed with it in the history.
		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (txid, Some(contribution))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");

		// Graduation: the record settles and its pending entry, with the candidate history, goes.
		let mut graduated = PaymentDetailsUpdate::new(id);
		graduated.status = Some(PaymentStatus::Succeeded);
		wallet.payment_stores.payment_store().update(graduated).await.unwrap();
		wallet.payment_stores.payment_tracker().remove(&id).await.unwrap();

		assert_eq!(wallet.find_payment_by_txid(counterparty_txid).await.unwrap(), Some(id));
		assert_eq!(wallet.find_payment_by_txid(txid).await.unwrap(), Some(id));
	}

	/// The counterparty's round is the one that confirms: the record adopts it as its transaction
	/// before graduating, and the round still identifies the payment afterwards.
	#[tokio::test]
	async fn a_graduated_record_is_identified_by_the_counterparty_round_it_adopted() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (txid, Some(contribution))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");

		let confirmation_height = 100;
		insert_confirmed_tx(&wallet, counterparty_tx.clone(), confirmation_height);
		let event = WalletEvent::TxConfirmed {
			txid: counterparty_txid,
			tx: Arc::new(counterparty_tx),
			block_time: confirmed_block_time(confirmation_height),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
		let payment = record_of(&wallet, &id).await.expect("record");
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Confirmed { .. }, .. }
				if txid == counterparty_txid
		));
		assert_eq!(payment.amount_msat, None);

		let mut graduated = PaymentDetailsUpdate::new(id);
		graduated.status = Some(PaymentStatus::Succeeded);
		wallet.payment_stores.payment_store().update(graduated).await.unwrap();
		wallet.payment_stores.payment_tracker().remove(&id).await.unwrap();

		assert_eq!(wallet.find_payment_by_txid(counterparty_txid).await.unwrap(), Some(id));
	}

	/// A fee bump joins the record of the round it replaces: that round is on record, so the
	/// history decides the id.
	#[tokio::test]
	async fn signing_a_bump_joins_the_replaced_rounds_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("record");

		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		sign_and_observe_round(&wallet, &bump_tx, &bump_candidates).await;

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the bump must join the first round's record");
		assert_eq!(payments[0].id, id);
		assert!(matches!(payments[0].kind, PaymentKind::Onchain { txid: t, .. } if t == bump_txid));
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(
			entry.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(),
			vec![txid, bump_txid]
		);
	}

	/// A fee bump of a round whose payment wallet sync failed — the round lost to a conflicting
	/// spend confirmed while the channel stayed open, so LDK still tracks it and offers the bump —
	/// is signed with the failed round among its candidates. The failed record takes no round: its
	/// status is never revisited, so the bump would go untracked under it. The bump gets a record
	/// of its own.
	#[tokio::test]
	async fn signing_a_bump_of_a_failed_round_gets_a_record_of_its_own() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let failed_id = wallet.find_payment_by_txid(txid).await.unwrap().expect("record");
		// Wallet sync failed the payment and removed its entry.
		wallet
			.payment_stores
			.payment_store()
			.mutate(&failed_id, |existing| {
				let mut update = PaymentDetailsUpdate::new(failed_id);
				update.status = Some(PaymentStatus::Failed);
				let mut updated = existing?.clone();
				updated.update(update).then_some(updated)
			})
			.await
			.unwrap();
		wallet.payment_stores.payment_tracker().remove(&failed_id).await.unwrap();

		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		sign_and_observe_round(&wallet, &bump_tx, &bump_candidates).await;

		let bump_id = wallet.find_payment_by_txid(bump_txid).await.unwrap().expect("a record");
		assert_ne!(bump_id, failed_id);
		let payment = record_of(&wallet, &bump_id).await.expect("record");
		assert_eq!(payment.status, PaymentStatus::Pending);
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == bump_txid));
		let entry = entry_of(&wallet, &bump_id).await.expect("entry");
		assert_eq!(entry.txid, Some(onchain_txid(&payment)));
		assert!(entry.candidate(bump_txid).expect("candidate").awaiting_broadcast);
		let failed = record_of(&wallet, &failed_id).await.expect("the failed record stays");
		assert_eq!(failed.status, PaymentStatus::Failed);
		assert!(matches!(failed.kind, PaymentKind::Onchain { txid: t, .. } if t == txid));
		assert!(entry_of(&wallet, &failed_id).await.is_none());
	}

	/// The bump's history carries a round this node contributed nothing to over from the failed
	/// record, whose signing attributed the round to the failed payment. Facts are immutable, so
	/// the bump's record lists the round as a candidate and leaves its facts as they are, rather
	/// than failing the signing over a second attribution.
	#[tokio::test]
	async fn a_bump_of_a_failed_round_leaves_a_counterparty_rounds_facts_as_they_are() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let failed_id = wallet.find_payment_by_txid(txid).await.unwrap().expect("record");
		// Wallet sync failed the payment and removed its entry.
		wallet
			.payment_stores
			.payment_store()
			.mutate(&failed_id, |existing| {
				let mut update = PaymentDetailsUpdate::new(failed_id);
				update.status = Some(PaymentStatus::Failed);
				let mut updated = existing?.clone();
				updated.update(update).then_some(updated)
			})
			.await
			.unwrap();
		wallet.payment_stores.payment_tracker().remove(&failed_id).await.unwrap();

		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 3, 498_000, 1_100);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[
				(counterparty_txid, None),
				(txid, Some(contribution)),
				(bump_txid, Some(bump_contribution)),
			],
		);
		wallet
			.record_signed_funding(&bump_tx, &bump_candidates)
			.await
			.expect("the signing is recorded");

		let bump_id = wallet.find_payment_by_txid(bump_txid).await.unwrap().expect("a record");
		assert_ne!(bump_id, failed_id);
		let figures = wallet
			.channel_tx_facts(&counterparty_txid)
			.await
			.expect("facts")
			.local_figures
			.expect("figures");
		assert_eq!(figures.funding_payment_id, failed_id);
		let entry = entry_of(&wallet, &bump_id).await.expect("entry");
		assert!(entry.candidate(counterparty_txid).is_some());
	}

	/// Once LDK reports a round recorded at signing negotiated, there is nothing to add but the
	/// broadcast itself: the round's awaiting-broadcast mark is cleared and the record left as
	/// written.
	#[tokio::test]
	async fn negotiation_of_a_signed_round_marks_it_broadcast() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let prior_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(prior_txid, None), (txid, Some(contribution))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(prior_txid).await.unwrap().expect("id");
		let payment = record_of(&wallet, &id).await.expect("payment");
		let record = entry_of(&wallet, &id).await.expect("record");
		assert!(record.candidate(txid).unwrap().awaiting_broadcast);

		wallet.record_broadcast_splice_round(channel_id, txid).await.unwrap();

		assert_eq!(record_of(&wallet, &id).await, Some(payment));
		let record = entry_of(&wallet, &id).await.expect("record");
		assert_eq!(
			record.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(),
			vec![prior_txid, txid]
		);
		assert!(!record.candidate(txid).unwrap().awaiting_broadcast);
		assert_eq!(record.candidate(txid).unwrap().amount_msat, Some(500_300_000));
	}

	/// A replayed `SpliceNegotiated` event refers to a round already marked broadcast; the store
	/// is not written.
	#[tokio::test]
	async fn marking_a_broadcast_round_again_writes_nothing() {
		let fail_store = FailSwitchStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		wallet.record_broadcast_splice_round(channel_id, txid).await.unwrap();

		fail_store.fail_writes.store(true, Ordering::Release);
		wallet.record_broadcast_splice_round(channel_id, txid).await.unwrap();
		assert_eq!(
			fail_store.failed_writes.load(Ordering::Acquire),
			0,
			"marking a round broadcast again must produce no new write"
		);
	}

	/// A round no funding payment tracks — this node contributed nothing to it, so signing never
	/// recorded it — has no mark to clear, and the clearing writes nothing.
	#[tokio::test]
	async fn marking_an_unrecorded_round_broadcast_writes_nothing() {
		let fail_store = FailSwitchStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_counterparty_node_id, channel_id) = test_counterparty_and_channel();

		fail_store.fail_writes.store(true, Ordering::Release);
		let txid = Txid::from_byte_array([0xAA; 32]);
		wallet.record_broadcast_splice_round(channel_id, txid).await.unwrap();
		assert_eq!(fail_store.failed_writes.load(Ordering::Acquire), 0);
		assert!(wallet
			.payment_stores
			.payment_store()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
	}

	/// A replayed signing event re-offers a transaction already recorded, and the recording writes
	/// nothing.
	#[tokio::test]
	async fn signing_a_recorded_round_again_writes_nothing() {
		let fail_store = FailSwitchStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();

		fail_store.fail_writes.store(true, Ordering::Release);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		assert_eq!(
			fail_store.failed_writes.load(Ordering::Acquire),
			0,
			"a replayed signing must produce no new write"
		);
	}

	/// A signed round absent from the channel's pending splice history was reset between the
	/// event's emission and its handling (the counterparty aborted): LDK will refuse the signed
	/// transaction, so the round is not recorded — not even when the history contains another
	/// round this node contributed to.
	#[tokio::test]
	async fn signing_skips_a_round_missing_from_the_splice_history() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let other_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(other_txid, Some(contribution))],
		);

		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		wallet.record_signed_funding(&tx, &[]).await.unwrap();
		assert!(wallet
			.payment_stores
			.payment_store()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
		assert!(wallet
			.payment_stores
			.payment_tracker()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
	}

	/// A round this node did not contribute to is not its payment: the signing-time recording
	/// declines it.
	#[tokio::test]
	async fn signing_skips_a_round_without_a_local_contribution() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, _contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(tx.compute_txid(), None)]);

		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		assert!(wallet
			.payment_stores
			.payment_store()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
		assert!(wallet
			.payment_stores
			.payment_tracker()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
	}

	/// A splice-out to an external address moves no wallet funds; the signing-time recording
	/// declines it — wallet sync cannot observe it either, so there is no race to close.
	#[tokio::test]
	async fn signing_skips_a_wallet_untouched_transaction() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let splice_out =
			TxOut { value: Amount::from_sat(500_000), script_pubkey: ScriptBuf::new() };
		let contribution =
			test_funding_contribution_with_outputs(300, 253, std::slice::from_ref(&splice_out));
		let tx = Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: vec![bitcoin::TxIn {
				previous_output: OutPoint { txid: Txid::from_byte_array([1u8; 32]), vout: 0 },
				..Default::default()
			}],
			output: vec![splice_out],
		};
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(tx.compute_txid(), Some(contribution))],
		);

		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		assert!(wallet
			.payment_stores
			.payment_store()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
		assert!(wallet
			.payment_stores
			.payment_tracker()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
	}

	/// The signing write merges LDK's history into the recorded one instead of replacing it: a
	/// recorded round LDK no longer lists survives the write, since dropping the rounds LDK
	/// abandoned is [`Wallet::drop_abandoned_splice_rounds`]'s job, once LDK reports the failure.
	#[tokio::test]
	async fn signing_merges_ldk_history_into_the_recorded_one() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let prior_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(prior_txid, None), (txid, Some(contribution))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;

		let (next_tx, next_contribution) = splice_out_round(&wallet, 2, 400_000, 700);
		let next_txid = next_tx.compute_txid();
		let next_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(prior_txid, None), (next_txid, Some(next_contribution))],
		);
		sign_and_observe_round(&wallet, &next_tx, &next_candidates).await;

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1);
		let id = payments[0].id;
		assert_eq!(wallet.find_payment_by_txid(prior_txid).await.unwrap(), Some(id));
		assert!(
			matches!(&payments[0].kind, PaymentKind::Onchain { txid: t, .. } if *t == next_txid)
		);
		assert_eq!(payments[0].amount_msat, Some(400_700_000));
		let record = entry_of(&wallet, &id).await.expect("record");
		assert_eq!(
			record.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(),
			vec![prior_txid, txid, next_txid]
		);
		assert_eq!(record.candidate(txid).unwrap().amount_msat, Some(500_300_000));
		assert_eq!(record.candidate(next_txid).unwrap().amount_msat, Some(400_700_000));
	}

	/// LDK abandoned a signed first round (the counterparty aborted before the signatures were
	/// exchanged) and reports the failure: the round was never broadcast, so its entry goes rather
	/// than wait on a transaction that will never exist — while another channel's entry is left
	/// alone.
	#[tokio::test]
	async fn dropping_an_abandoned_first_round_removes_its_entry() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let other_channel_id = ChannelId([8u8; 32]);

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let (other_tx, other_contribution) = splice_out_round(&wallet, 2, 400_000, 700);
		let other_txid = other_tx.compute_txid();
		let other_candidates = splice_candidates(
			counterparty_node_id,
			other_channel_id,
			&[(other_txid, Some(other_contribution))],
		);
		wallet.record_signed_funding(&other_tx, &other_candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		let other_id = wallet.find_payment_by_txid(other_txid).await.unwrap().expect("other id");

		wallet.drop_abandoned_splice_rounds(channel_id, &[]).await.unwrap();

		assert!(record_of(&wallet, &id).await.is_none());
		assert!(entry_of(&wallet, &id).await.is_none());
		// The round's provenance fact outlives the drop — it says what the transaction would have
		// been, which a drop does not change — so the txid still identifies the payment it belonged
		// to, and the stores no longer have a record under that payment.
		assert_eq!(wallet.find_payment_by_txid(txid).await.unwrap(), Some(id));
		let other = entry_of(&wallet, &other_id).await.expect("the other channel's entry stays");
		assert!(other.candidate(other_txid).is_some());
		assert_eq!(wallet.find_payment_by_txid(other_txid).await.unwrap(), Some(other_id));
	}

	/// LDK abandoned a signed fee bump while the round it replaces stays pending: the bump leaves
	/// the recorded history and the record tracks the original round again, figures included.
	#[tokio::test]
	async fn dropping_an_abandoned_bump_restores_the_prior_round() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");

		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		wallet.record_signed_funding(&bump_tx, &bump_candidates).await.unwrap();
		record_unseen_round(&wallet, &bump_tx).await;
		let payment = record_of(&wallet, &id).await.expect("payment");
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == bump_txid));

		wallet.drop_abandoned_splice_rounds(channel_id, &[txid]).await.unwrap();

		let record = entry_of(&wallet, &id).await.expect("record");
		assert_eq!(record.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![txid]);
		let payment = record_of(&wallet, &id).await.expect("payment");
		assert!(
			matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == txid),
			"the original round must be the actively-tracked transaction again"
		);
		assert_eq!(payment.amount_msat, Some(500_300_000));
		assert_eq!(payment.fee_paid_msat, Some(300_000));
		assert_eq!(record.txid, Some(onchain_txid(&payment)));
		assert_eq!(wallet.find_payment_by_txid(txid).await.unwrap(), Some(id));
	}

	/// A round awaiting broadcast that the wallet has nonetheless seen — the counterparty broadcast
	/// it with our signatures while LDK still waited on its own, and the channel then closed — may
	/// still confirm and keeps its place, even once evicted from the mempool: the lookup is not
	/// canonical-only.
	#[tokio::test]
	async fn dropping_keeps_a_round_the_wallet_has_seen() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		evict_tx(&wallet, txid);
		assert!(wallet.inner.lock().unwrap().get_tx(txid).is_none(), "evicted: not canonical");
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");

		wallet.drop_abandoned_splice_rounds(channel_id, &[]).await.unwrap();

		let record = entry_of(&wallet, &id).await.expect("record");
		assert_eq!(record.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![txid]);
		let payment = record_of(&wallet, &id).await.expect("payment");
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == txid));
		assert_eq!(payment.status, PaymentStatus::Pending);
	}

	/// The channel force-closed with a negotiated round unconfirmed and a fee bump of it signed
	/// but never exchanged, before wallet sync picked the negotiated round up: LDK lists neither
	/// anymore, but the negotiated round was handed to the broadcaster and may still confirm, so
	/// only the bump is dropped.
	#[tokio::test]
	async fn dropping_keeps_rounds_handed_to_the_broadcaster() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		wallet.record_broadcast_splice_round(channel_id, txid).await.unwrap();
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");

		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		wallet.record_signed_funding(&bump_tx, &bump_candidates).await.unwrap();

		wallet.drop_abandoned_splice_rounds(channel_id, &[]).await.unwrap();

		let record = entry_of(&wallet, &id).await.expect("record");
		assert_eq!(record.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![txid]);
		let kept = record.candidate(txid).expect("the negotiated round keeps its place");
		assert_eq!(kept.amount_msat, Some(500_300_000));
		assert_eq!(kept.fee_paid_msat, Some(300_000));
		assert!(!kept.awaiting_broadcast);
		// Wallet sync has not picked the round up, so there is no payment record either way.
		assert!(record_of(&wallet, &id).await.is_none());
	}

	/// LDK abandoned the only round this node contributed to, an RBF of a counterparty-initiated
	/// round it did not: what remains is not this node's payment, so the record goes instead of
	/// being handed to a round the wallet will never observe.
	#[tokio::test]
	async fn dropping_the_last_contributed_round_removes_the_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let prior_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(prior_txid, None), (txid, Some(contribution))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		record_unseen_round(&wallet, &tx).await;
		let id = wallet.find_payment_by_txid(prior_txid).await.unwrap().expect("id");
		assert!(record_of(&wallet, &id).await.is_some());

		wallet.drop_abandoned_splice_rounds(channel_id, &[prior_txid]).await.unwrap();

		assert!(record_of(&wallet, &id).await.is_none());
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// LDK abandoned the only round this node contributed to, an RBF of a counterparty-initiated
	/// round wallet sync had recorded from its own view, in the record the signing adopted for the
	/// payment. The record is of the counterparty's round alone now, so the round loses its
	/// attribution to the payment and the entry its history, and the round's confirmation is
	/// recorded by the wallet's view again rather than by the share of ours — none — the signing
	/// recorded for it.
	#[tokio::test]
	async fn dropping_the_last_contributed_round_leaves_a_counterparty_round_to_wallet_sync() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		observe_unconfirmed(&wallet, &counterparty_tx).await;
		let observed_id = PaymentId(counterparty_txid.to_byte_array());
		let observed = record_of(&wallet, &observed_id)
			.await
			.expect("wallet sync recorded the counterparty's round");

		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (tx.compute_txid(), Some(contribution))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(tx.compute_txid()).await.unwrap().expect("id");
		assert_eq!(id, observed_id);
		assert_eq!(wallet.find_payment_by_txid(counterparty_txid).await.unwrap(), Some(id));

		wallet.drop_abandoned_splice_rounds(channel_id, &[counterparty_txid]).await.unwrap();

		let kept = record_of(&wallet, &id).await.expect("kept");
		assert_eq!(kept.amount_msat, observed.amount_msat);
		assert_eq!(kept.direction, observed.direction);
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert!(entry.candidates().is_empty());
		assert!(entry.funding_channels().is_empty());
		assert!(wallet
			.channel_tx_facts(&counterparty_txid)
			.await
			.and_then(|facts| facts.local_figures)
			.is_none());

		insert_confirmed_tx(&wallet, counterparty_tx.clone(), 100);
		let event = WalletEvent::TxConfirmed {
			txid: counterparty_txid,
			tx: Arc::new(counterparty_tx),
			block_time: confirmed_block_time(100),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1);
		let payment = &payments[0];
		assert_eq!(payment.id, observed_id);
		assert_eq!(payment.amount_msat, observed.amount_msat);
		assert_eq!(payment.fee_paid_msat, observed.fee_paid_msat);
		assert_eq!(payment.direction, observed.direction);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Confirmed { .. }, .. }
				if txid == counterparty_txid
		));
	}

	/// The same with a record already classified as interactive funding when the round confirms:
	/// the confirmation is applied to the record from the entry's history, which the drop cleared,
	/// so the record keeps the wallet's view rather than taking the share of ours — none — the
	/// history listed for the round.
	#[tokio::test]
	async fn dropping_the_last_contributed_round_leaves_a_typed_record_its_wallet_view() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		let channel = Channel { counterparty_node_id, channel_id };
		wallet
			.record_channel_tx_facts(
				ChannelTxFacts::new(counterparty_txid).with_self_role(
					TransactionType::InteractiveFunding { channels: vec![channel] },
				),
			)
			.await
			.unwrap();
		observe_unconfirmed(&wallet, &counterparty_tx).await;
		let id = PaymentId(counterparty_txid.to_byte_array());
		let observed = record_of(&wallet, &id).await.expect("observed");
		assert!(matches!(
			observed.kind,
			PaymentKind::Onchain { tx_type: Some(TransactionType::InteractiveFunding { .. }), .. }
		));

		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (tx.compute_txid(), Some(contribution))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		assert_eq!(wallet.find_payment_by_txid(tx.compute_txid()).await.unwrap(), Some(id));

		wallet.drop_abandoned_splice_rounds(channel_id, &[counterparty_txid]).await.unwrap();

		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert!(entry.candidates().is_empty());
		assert_eq!(entry.funding_channels(), &details_channels(&observed));
		assert!(tracks_channel(&entry, channel_id));

		insert_confirmed_tx(&wallet, counterparty_tx.clone(), 100);
		let event = WalletEvent::TxConfirmed {
			txid: counterparty_txid,
			tx: Arc::new(counterparty_tx),
			block_time: confirmed_block_time(100),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1);
		let payment = &payments[0];
		assert_eq!(payment.id, id);
		assert_eq!(payment.amount_msat, observed.amount_msat);
		assert_eq!(payment.fee_paid_msat, observed.fee_paid_msat);
		assert_eq!(payment.direction, observed.direction);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Confirmed { .. }, .. }
				if txid == counterparty_txid
		));
	}

	/// A second round of the counterparty's, observed after the signing, is recorded by the
	/// wallet's view while it is pending, and by the wallet's view again when it confirms after the
	/// drop.
	#[tokio::test]
	async fn dropping_the_last_contributed_round_lets_a_later_counterparty_round_confirm_by_the_wallet_view(
	) {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (first_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let first_txid = first_tx.compute_txid();
		observe_unconfirmed(&wallet, &first_tx).await;
		let id = PaymentId(first_txid.to_byte_array());

		let (second_tx, _) = splice_out_round(&wallet, 2, 499_500, 500);
		let second_txid = second_tx.compute_txid();
		let (tx, contribution) = splice_out_round(&wallet, 3, 499_000, 700);
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(first_txid, None), (second_txid, None), (tx.compute_txid(), Some(contribution))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		assert_eq!(wallet.find_payment_by_txid(tx.compute_txid()).await.unwrap(), Some(id));
		let (amount_msat, fee_paid_msat, direction) = {
			let locked_wallet = wallet.inner.lock().unwrap();
			wallet.onchain_payment_fields_locked(&locked_wallet, &second_tx)
		};
		observe_unconfirmed(&wallet, &second_tx).await;
		let replaced = record_of(&wallet, &id).await.expect("record");
		assert_eq!(replaced.amount_msat, amount_msat);
		assert_eq!(replaced.fee_paid_msat, fee_paid_msat);
		assert!(matches!(replaced.kind, PaymentKind::Onchain { txid, .. } if txid == second_txid));

		wallet.drop_abandoned_splice_rounds(channel_id, &[first_txid, second_txid]).await.unwrap();

		for txid in [first_txid, second_txid] {
			assert!(wallet
				.channel_tx_facts(&txid)
				.await
				.and_then(|facts| facts.local_figures)
				.is_none());
		}

		insert_confirmed_tx(&wallet, second_tx.clone(), 100);
		let event = WalletEvent::TxConfirmed {
			txid: second_txid,
			tx: Arc::new(second_tx),
			block_time: confirmed_block_time(100),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1);
		let payment = &payments[0];
		assert_eq!(payment.id, id);
		assert_eq!(payment.amount_msat, amount_msat);
		assert_eq!(payment.fee_paid_msat, fee_paid_msat);
		assert_eq!(payment.direction, direction);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Confirmed { .. }, .. }
				if txid == second_txid
		));
	}

	/// A round of the counterparty's that wallet sync first sees after the signing is recorded by
	/// the wallet's view, under the payment: the figures the signing wrote for it only attribute it
	/// to the payment.
	#[tokio::test]
	async fn a_counterparty_round_observed_after_the_signing_is_recorded_by_the_wallet_view() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (tx.compute_txid(), Some(contribution))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(tx.compute_txid()).await.unwrap().expect("id");

		let (amount_msat, fee_paid_msat, direction) = {
			let locked_wallet = wallet.inner.lock().unwrap();
			wallet.onchain_payment_fields_locked(&locked_wallet, &counterparty_tx)
		};
		assert!(amount_msat.is_some_and(|amount| amount > 0));
		observe_unconfirmed(&wallet, &counterparty_tx).await;

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1);
		let payment = &payments[0];
		assert_eq!(payment.id, id);
		assert_eq!(payment.amount_msat, amount_msat);
		assert_eq!(payment.fee_paid_msat, fee_paid_msat);
		assert_eq!(payment.direction, direction);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed, .. }
				if txid == counterparty_txid
		));
		assert_eq!(wallet.find_payment_by_txid(counterparty_txid).await.unwrap(), Some(id));
	}

	/// The same before wallet sync has seen the counterparty's round: the entry goes without a
	/// record, and the round is recorded by the wallet's view once it is seen.
	#[tokio::test]
	async fn dropping_the_last_contributed_round_of_an_unobserved_entry_hands_back_the_rest() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (tx.compute_txid(), Some(contribution))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(tx.compute_txid()).await.unwrap().expect("id");
		assert_eq!(wallet.find_payment_by_txid(counterparty_txid).await.unwrap(), Some(id));

		wallet.drop_abandoned_splice_rounds(channel_id, &[counterparty_txid]).await.unwrap();

		assert!(entry_of(&wallet, &id).await.is_none());
		assert!(wallet
			.channel_tx_facts(&counterparty_txid)
			.await
			.and_then(|facts| facts.local_figures)
			.is_none());

		insert_confirmed_tx(&wallet, counterparty_tx.clone(), 100);
		let event = WalletEvent::TxConfirmed {
			txid: counterparty_txid,
			tx: Arc::new(counterparty_tx),
			block_time: confirmed_block_time(100),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1);
		let payment = &payments[0];
		assert_eq!(payment.id, PaymentId(counterparty_txid.to_byte_array()));
		assert_eq!(payment.amount_msat, Some(90_000_000));
		assert_eq!(payment.direction, PaymentDirection::Inbound);
	}

	/// The record moved on before the drop: wallet sync confirmed the original round while its
	/// bump awaited signatures, then LDK abandoned the bump. The confirmed record is left as it
	/// stands; only the bump leaves the recorded history.
	#[tokio::test]
	async fn dropping_leaves_a_record_that_moved_on() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");

		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		wallet.record_signed_funding(&bump_tx, &bump_candidates).await.unwrap();

		insert_confirmed_tx(&wallet, tx.clone(), 105);
		let event = WalletEvent::TxConfirmed {
			txid,
			tx: Arc::new(tx),
			block_time: confirmed_block_time(105),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
		let payment = record_of(&wallet, &id).await.expect("payment");
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid: t, status: ConfirmationStatus::Confirmed { .. }, .. }
				if t == txid
		));

		wallet.drop_abandoned_splice_rounds(channel_id, &[txid]).await.unwrap();

		assert_eq!(record_of(&wallet, &id).await, Some(payment.clone()));
		let record = entry_of(&wallet, &id).await.expect("record");
		assert_eq!(record.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![txid]);
		assert_eq!(record.txid, Some(onchain_txid(&payment)));
		assert!(record.candidate(bump_txid).is_none());
	}

	/// The record moved on to a bump the entry does not list, so the entry still lists only the
	/// original round. Abandoning that round, with no round of ours remaining, leaves the record
	/// as it stands and only shrinks the entry's history, its copy of the record catching up.
	#[tokio::test]
	async fn dropping_the_last_round_leaves_a_record_that_moved_on() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		record_unseen_round(&wallet, &tx).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");

		// Wallet sync moved the record onto a bump the entry does not list.
		let (bump_tx, _bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let mut moved_on = PaymentDetailsUpdate::new(id);
		moved_on.txid = Some(bump_txid);
		wallet.payment_stores.payment_store().update(moved_on).await.unwrap();
		let payment = record_of(&wallet, &id).await.expect("payment");

		wallet.drop_abandoned_splice_rounds(channel_id, &[]).await.unwrap();

		assert_eq!(record_of(&wallet, &id).await, Some(payment.clone()));
		let record = entry_of(&wallet, &id).await.expect("record");
		assert!(record.candidates().is_empty());
		assert_eq!(record.txid, Some(onchain_txid(&payment)));
	}

	/// A removal that was cut short between the two stores — the payment record went, the pending
	/// entry stayed — is finished by the replayed drop: the entry alone still resolves the round's
	/// txid, so it is what the replayed event finds and removes.
	#[tokio::test]
	async fn a_cut_short_removal_is_finished_by_the_replayed_drop() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		record_unseen_round(&wallet, &tx).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		wallet.payment_stores.payment_store().remove(&id).await.unwrap();
		assert!(entry_of(&wallet, &id).await.is_some());

		wallet.drop_abandoned_splice_rounds(channel_id, &[]).await.unwrap();

		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// A hand-back that was cut short between the two stores — the payment record tracks the
	/// original round again, the pending entry still lists the bump and mirrors the record as it
	/// was — is finished by the replayed drop: the bump leaves the history and the entry's copy of
	/// the record catches up with the record.
	#[tokio::test]
	async fn a_cut_short_hand_back_is_finished_by_the_replayed_drop() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		wallet.record_signed_funding(&bump_tx, &bump_candidates).await.unwrap();
		record_unseen_round(&wallet, &bump_tx).await;

		// The first half of the hand-back: the payment record alone tracks the original round.
		let mut update = PaymentDetailsUpdate::new(id);
		update.txid = Some(txid);
		update.confirmation_status = Some(ConfirmationStatus::Unconfirmed);
		update.amount_msat = Some(Some(500_300_000));
		update.fee_paid_msat = Some(Some(300_000));
		wallet.payment_stores.payment_store().update(update).await.unwrap();
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.txid, Some(bump_txid));

		wallet.drop_abandoned_splice_rounds(channel_id, &[txid]).await.unwrap();

		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![txid]);
		let payment = record_of(&wallet, &id).await.expect("payment");
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == txid));
		assert_eq!(payment.amount_msat, Some(500_300_000));
		assert_eq!(entry.txid, Some(onchain_txid(&payment)));
		assert!(entry.candidate(bump_txid).is_none());
	}

	/// The rounds LDK tracks for a channel are its pending rounds with a transaction and its
	/// current funding, which a zero-conf splice becomes before its transaction confirms.
	#[test]
	fn tracked_splice_rounds_include_the_current_funding() {
		let pending_txid = Txid::from_byte_array([0xAA; 32]);
		let funding_txid = Txid::from_byte_array([0xBB; 32]);
		let details = SpliceDetails {
			candidates: vec![
				SpliceCandidateDetails {
					status: SpliceCandidateStatus::AwaitingSignatures {
						is_initiator: true,
						funding_feerate_sat_per_1000_weight: 253,
						new_channel_value_satoshis: 110_000,
						txid: pending_txid,
					},
					contribution: None,
				},
				SpliceCandidateDetails {
					status: SpliceCandidateStatus::WaitingOnLock,
					contribution: None,
				},
			],
			confirmed_candidate: None,
			received_splice_locked_txid: None,
		};
		let funding = LdkOutPoint { txid: funding_txid, index: 0 };

		assert_eq!(
			tracked_splice_rounds(Some(&details), Some(funding)),
			vec![pending_txid, funding_txid]
		);
		assert_eq!(tracked_splice_rounds(None, Some(funding)), vec![funding_txid]);
		assert!(tracked_splice_rounds(None, None).is_empty());
	}

	/// The rounds a closed channel may still see confirm are its last funding and every transaction
	/// its monitor still watches: a splice round the counterparty committed to stays watched once
	/// the channel manager has forgotten it with the channel. Without a monitor, only the funding
	/// is listed.
	#[test]
	fn closed_channel_tracked_rounds_include_the_watched_transactions() {
		let funding_txid = Txid::from_byte_array([0xBB; 32]);
		let watched_txid = Txid::from_byte_array([0xCC; 32]);
		let funding = LdkOutPoint { txid: funding_txid, index: 0 };

		assert_eq!(
			closed_channel_tracked_rounds(Some(funding), [funding_txid, watched_txid]),
			vec![funding_txid, watched_txid]
		);
		assert_eq!(closed_channel_tracked_rounds(Some(funding), []), vec![funding_txid]);
		assert_eq!(closed_channel_tracked_rounds(None, [watched_txid]), vec![watched_txid]);
		assert!(closed_channel_tracked_rounds(None, []).is_empty());
	}

	/// The node restarted with a signed round LDK never wrote out — it stopped between LDK handing
	/// the round out for signing and its next channel manager write, and the round was committed
	/// after the last one — so LDK does not track it and will not report it failed: the startup
	/// sweep drops it, while a round LDK still tracks stays, and so does the round of a channel LDK
	/// no longer lists, which is left to the channel's `ChannelClosed` event.
	#[tokio::test]
	async fn startup_drops_the_rounds_ldk_no_longer_tracks() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let other_channel_id = ChannelId([8u8; 32]);
		let closed_channel_id = ChannelId([9u8; 32]);

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let (other_tx, other_contribution) = splice_out_round(&wallet, 2, 400_000, 700);
		let other_txid = other_tx.compute_txid();
		let other_candidates = splice_candidates(
			counterparty_node_id,
			other_channel_id,
			&[(other_txid, Some(other_contribution))],
		);
		sign_and_observe_round(&wallet, &other_tx, &other_candidates).await;
		let (closed_tx, closed_contribution) = splice_out_round(&wallet, 3, 300_000, 500);
		let closed_txid = closed_tx.compute_txid();
		let closed_candidates = splice_candidates(
			counterparty_node_id,
			closed_channel_id,
			&[(closed_txid, Some(closed_contribution))],
		);
		sign_and_observe_round(&wallet, &closed_tx, &closed_candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		let other_id = wallet.find_payment_by_txid(other_txid).await.unwrap().expect("other id");
		let closed_id = wallet.find_payment_by_txid(closed_txid).await.unwrap().expect("closed id");

		wallet
			.drop_splice_rounds_lost_across_restart(|channel| {
				if channel == other_channel_id {
					Some(vec![other_txid])
				} else if channel == closed_channel_id {
					None
				} else {
					Some(Vec::new())
				}
			})
			.await
			.unwrap();

		assert!(record_of(&wallet, &id).await.is_none());
		assert!(entry_of(&wallet, &id).await.is_none());
		assert!(record_of(&wallet, &other_id).await.is_some());
		assert!(entry_of(&wallet, &other_id).await.is_some());
		assert!(record_of(&wallet, &closed_id).await.is_some());
		assert!(entry_of(&wallet, &closed_id).await.is_some());
	}

	/// A record that graduated while its pending entry lingers — the entry's removal is still
	/// owed — loses the dropped round from its history, while the entry keeps tracking the
	/// record's transaction for the chain-tip pass to remove it.
	#[tokio::test]
	async fn dropping_leaves_the_entry_of_a_graduated_record_pending() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		wallet.record_signed_funding(&bump_tx, &bump_candidates).await.unwrap();
		record_unseen_round(&wallet, &bump_tx).await;

		let mut update = PaymentDetailsUpdate::new(id);
		update.status = Some(PaymentStatus::Succeeded);
		wallet.payment_stores.payment_store().update(update).await.unwrap();

		wallet.drop_abandoned_splice_rounds(channel_id, &[txid]).await.unwrap();

		let payment = record_of(&wallet, &id).await.expect("payment");
		assert_eq!(payment.status, PaymentStatus::Succeeded);
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == bump_txid));
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![txid]);
		assert_eq!(entry.txid, Some(bump_txid));
	}

	/// The signing write fails at the payment tracker: no payment record is minted for a round
	/// nothing may broadcast, no entry is left half-written, and the replayed event records the
	/// round in full once the store recovers.
	#[tokio::test]
	async fn a_failed_first_round_signing_write_leaves_no_half_written_record() {
		let fail_store =
			FailSwitchStore::failing_only(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);

		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(wallet.record_signed_funding(&tx, &candidates).await.is_err());
		assert_eq!(fail_store.failed_writes.load(Ordering::Acquire), 1);
		assert!(wallet
			.payment_stores
			.payment_store()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
		// The round's facts landed before the entry, so the transaction identifies its payment
		// already, before any entry tracks it.
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		assert!(entry_of(&wallet, &id).await.is_none());

		fail_store.fail_writes.store(false, Ordering::Release);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		assert_eq!(wallet.find_payment_by_txid(txid).await.unwrap(), Some(id));
		let record = entry_of(&wallet, &id).await.expect("record");
		assert_eq!(record.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![txid]);
		assert!(record.candidate(txid).expect("candidate").awaiting_broadcast);
		// Wallet sync creates the payment record when it observes the transaction.
		observe_unconfirmed(&wallet, &tx).await;
		let payment = record_of(&wallet, &id).await.expect("payment");
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == txid));
	}

	/// The same failure while signing a fee bump: the record of the round it replaces is left
	/// exactly as it stands, and the recorded history still ends at that round.
	#[tokio::test]
	async fn a_failed_bump_signing_write_leaves_the_prior_round_tracked() {
		let fail_store =
			FailSwitchStore::failing_only(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		let prior = record_of(&wallet, &id).await.expect("payment");

		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_id = PaymentId(bump_txid.to_byte_array());
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution)), (bump_txid, Some(bump_contribution))],
		);
		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(wallet.record_signed_funding(&bump_tx, &bump_candidates).await.is_err());
		assert_eq!(fail_store.failed_writes.load(Ordering::Acquire), 1);

		assert_eq!(record_of(&wallet, &id).await, Some(prior));
		let record = entry_of(&wallet, &id).await.expect("record");
		assert_eq!(record.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![txid]);
		assert!(record_of(&wallet, &bump_id).await.is_none());
	}

	/// The candidates handed to the signing-time recording are the channel's pending splice
	/// rounds that have a transaction — negotiated predecessors and the round awaiting
	/// signatures, in LDK's order, each with this node's contribution to it. A contribution
	/// still queued behind the pending rounds has no transaction and is left out.
	#[test]
	fn funding_candidates_list_the_rounds_with_a_transaction() {
		use lightning::chain::chaininterface::FundingPurpose;
		use lightning::ln::channel_state::{
			SpliceCandidateDetails, SpliceCandidateStatus, SpliceDetails,
		};

		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let prior_txid = Txid::from_byte_array([9u8; 32]);
		let signing_txid = Txid::from_byte_array([10u8; 32]);
		let contribution = test_funding_contribution_with_outputs(0, 253, &[]);
		let details = SpliceDetails {
			candidates: vec![
				SpliceCandidateDetails {
					contribution: None,
					status: SpliceCandidateStatus::Negotiated {
						txid: prior_txid,
						new_channel_value_satoshis: 100_000,
					},
				},
				SpliceCandidateDetails {
					contribution: Some(contribution.clone()),
					status: SpliceCandidateStatus::AwaitingSignatures {
						is_initiator: true,
						funding_feerate_sat_per_1000_weight: 253,
						new_channel_value_satoshis: 110_000,
						txid: signing_txid,
					},
				},
				SpliceCandidateDetails {
					contribution: Some(test_funding_contribution_with_outputs(0, 500, &[])),
					status: SpliceCandidateStatus::WaitingOnLock,
				},
			],
			confirmed_candidate: None,
			received_splice_locked_txid: None,
		};

		let candidates = funding_candidates(Some(&details), counterparty_node_id, channel_id);

		assert_eq!(candidates.len(), 2);
		assert_eq!(candidates[0].txid, prior_txid);
		assert_eq!(candidates[0].channels.len(), 1);
		assert_eq!(candidates[0].channels[0].contribution, None);
		assert_eq!(candidates[1].txid, signing_txid);
		assert_eq!(candidates[1].channels.len(), 1);
		assert_eq!(candidates[1].channels[0].counterparty_node_id, counterparty_node_id);
		assert_eq!(candidates[1].channels[0].channel_id, channel_id);
		assert_eq!(candidates[1].channels[0].purpose, FundingPurpose::Splice);
		assert_eq!(candidates[1].channels[0].contribution, Some(contribution));

		assert!(funding_candidates(None, counterparty_node_id, channel_id).is_empty());
	}

	/// Graduation must decide from the live record and write only the status: a tracker
	/// snapshot taken before a concurrent classification landed must not roll the record's
	/// figures back when the payment graduates to `Succeeded`.
	#[tokio::test]
	async fn graduation_preserves_classified_figures() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let txid = Txid::from_byte_array([4u8; 32]);
		let payment_id = PaymentId(txid.to_byte_array());
		let confirmed = ConfirmationStatus::Confirmed {
			block_hash: bitcoin::BlockHash::from_byte_array([9u8; 32]),
			height: 5,
			timestamp: 100,
		};
		let tx_type = Some(TransactionType::InteractiveFunding { channels: vec![] });

		// The live record carries the classification: contribution-derived figures, confirmed.
		let mut recorded =
			interactive_funding_details(payment_id, txid, Some(2_000_000), Some(999));
		recorded.kind = PaymentKind::Onchain { txid, status: confirmed, tx_type: tx_type.clone() };
		recorded.latest_update_timestamp = 0;
		wallet.payment_stores.payment_store().insert_or_update(recorded).await.unwrap();

		// The pending entry embeds a stale snapshot: wallet-derived figures recorded before the
		// classification above landed.
		let mut stale = interactive_funding_details(payment_id, txid, Some(0), Some(0));
		stale.kind = PaymentKind::Onchain { txid, status: confirmed, tx_type };
		let entry = entry_for(&stale, Vec::new());
		insert_entry(&wallet, entry).await;

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged { old_tip: block_id(9), new_tip: block_id(10) };
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Succeeded);
		assert_eq!(
			payment.amount_msat,
			Some(2_000_000),
			"graduation must not roll figures back to the snapshot's"
		);
		assert_eq!(payment.fee_paid_msat, Some(999));
		assert!(payment.latest_update_timestamp > 0, "the graduation write must timestamp");
		assert!(entry_of(&wallet, &payment_id).await.is_none());
	}

	/// When the live record has diverged from the tracker snapshot — here the snapshot
	/// says Confirmed at graduation depth while the record says Unconfirmed — graduation must
	/// decline and keep the entry rather than force-writing `Succeeded` from stale state. The
	/// seeded divergence is synthetic (no current production writer downgrades a record's
	/// confirmation); the test pins the hardening that comes with deciding from the live record.
	#[tokio::test]
	async fn graduation_declines_on_diverged_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let txid = Txid::from_byte_array([5u8; 32]);
		let payment_id = PaymentId(txid.to_byte_array());
		let confirmed = ConfirmationStatus::Confirmed {
			block_hash: bitcoin::BlockHash::from_byte_array([9u8; 32]),
			height: 5,
			timestamp: 100,
		};

		// The live record is Unconfirmed...
		let recorded = interactive_funding_details(payment_id, txid, Some(2_000_000), Some(999));
		wallet.payment_stores.payment_store().insert_or_update(recorded).await.unwrap();

		// ...while the pending entry's snapshot claims a graduation-deep confirmation.
		let mut snapshot =
			interactive_funding_details(payment_id, txid, Some(2_000_000), Some(999));
		snapshot.kind = PaymentKind::Onchain {
			txid,
			status: confirmed,
			tx_type: Some(TransactionType::InteractiveFunding { channels: vec![] }),
		};
		let entry = entry_for(&snapshot, Vec::new());
		insert_entry(&wallet, entry).await;

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged { old_tip: block_id(9), new_tip: block_id(10) };
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(
			payment.status,
			PaymentStatus::Pending,
			"a diverged snapshot must not force-graduate the record"
		);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { status: ConfirmationStatus::Unconfirmed, .. }
		));
		assert!(
			entry_of(&wallet, &payment_id).await.is_some(),
			"the entry must survive for future events to drive"
		);
	}

	/// A confirmation and a reorg back to unconfirmed change only the payment record: the entry
	/// tracks the same transaction throughout, so neither writes the payment tracker, and the record
	/// still graduates and returns to `Pending`. A reorg after graduation tracks it again.
	#[tokio::test]
	async fn status_changes_leave_the_payment_tracker_unwritten() {
		let fail_store =
			FailSwitchStore::failing_only(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let tx = wallet_paying_tx(&wallet, 1);
		let txid = tx.compute_txid();
		let id = PaymentId(txid.to_byte_array());
		observe_unconfirmed(&wallet, &tx).await;
		assert!(entry_of(&wallet, &id).await.is_some());

		fail_store.fail_writes.store(true, Ordering::Release);
		let height = 10;
		let confirmed = WalletEvent::TxConfirmed {
			txid,
			tx: Arc::new(tx.clone()),
			block_time: confirmed_block_time(height),
			old_block_time: None,
		};
		let unconfirmed = WalletEvent::TxUnconfirmed {
			txid,
			tx: Arc::new(tx.clone()),
			old_block_time: Some(confirmed_block_time(height)),
		};
		insert_confirmed_tx(&wallet, tx.clone(), height);
		assert!(wallet.update_payment_store(vec![confirmed.clone()]).await.is_ok());
		let record = record_of(&wallet, &id).await.expect("record");
		assert_eq!(record.status, PaymentStatus::Pending);
		assert!(matches!(
			record.kind,
			PaymentKind::Onchain { status: ConfirmationStatus::Confirmed { .. }, .. }
		));

		assert!(wallet.update_payment_store(vec![unconfirmed.clone()]).await.is_ok());
		let record = record_of(&wallet, &id).await.expect("record");
		assert_eq!(record.status, PaymentStatus::Pending);
		assert!(matches!(
			record.kind,
			PaymentKind::Onchain { status: ConfirmationStatus::Unconfirmed, .. }
		));

		assert!(wallet.update_payment_store(vec![confirmed]).await.is_ok());
		assert_eq!(fail_store.failed_writes.load(Ordering::Acquire), 0);
		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let tip = WalletEvent::ChainTipChanged {
			old_tip: block_id(height),
			new_tip: block_id(height + ANTI_REORG_DELAY - 1),
		};
		assert!(wallet.update_payment_store(vec![tip]).await.is_ok());
		assert_eq!(record_of(&wallet, &id).await.expect("record").status, PaymentStatus::Succeeded);
		assert!(entry_of(&wallet, &id).await.is_none());

		fail_store.fail_writes.store(false, Ordering::Release);
		wallet.update_payment_store(vec![unconfirmed]).await.unwrap();
		assert_eq!(record_of(&wallet, &id).await.expect("record").status, PaymentStatus::Pending);
		assert!(entry_of(&wallet, &id).await.is_some(), "a reorged-out payment is tracked again");
	}

	/// A transaction already known to be an interactive funding when wallet sync first sees it gets
	/// an entry tracking the funding's channels.
	#[tokio::test]
	async fn observing_a_classified_funding_tracks_the_channels() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };

		let (tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(txid).with_self_role(
				TransactionType::InteractiveFunding { channels: vec![channel.clone()] },
			))
			.await
			.unwrap();
		observe_unconfirmed(&wallet, &tx).await;

		let id = PaymentId(txid.to_byte_array());
		let record = record_of(&wallet, &id).await.expect("record");
		assert_eq!(details_channels(&record), vec![channel.clone()]);
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.funding_channels(), &[channel]);
		assert!(tracks_channel(&entry, channel_id));
	}

	/// A record the chain-tip pass classifies as an interactive funding gets its entry tracking the
	/// funding's channels, and its transaction is no longer one of this node's plain sends for the
	/// wallet to return to its view.
	#[tokio::test]
	async fn a_late_funding_classification_tracks_the_channels() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };

		let (spend, id) = replaceable_spend(&wallet, 0x31, None).await;
		let txid = spend.compute_txid();
		assert!(wallet.pending_send_txids().await.iter().any(|(t, _)| *t == txid));

		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(txid).with_self_role(
				TransactionType::InteractiveFunding { channels: vec![channel.clone()] },
			))
			.await
			.unwrap();
		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let tip = WalletEvent::ChainTipChanged { old_tip: block_id(5), new_tip: block_id(6) };
		wallet.update_payment_store(vec![tip]).await.unwrap();

		assert!(matches!(
			record_of(&wallet, &id).await.expect("record").kind,
			PaymentKind::Onchain { tx_type: Some(TransactionType::InteractiveFunding { .. }), .. }
		));
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.funding_channels(), &[channel]);
		assert!(tracks_channel(&entry, channel_id));
		assert!(
			!wallet.pending_send_txids().await.iter().any(|(t, _)| *t == txid),
			"a funding transaction is LDK's to rebroadcast",
		);
	}

	/// The chain-tip pass removes the entry of a record that settled while the entry lingered.
	#[tokio::test]
	async fn the_tip_pass_removes_the_entry_of_a_settled_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let txid = Txid::from_byte_array([0x41; 32]);
		let id = PaymentId(txid.to_byte_array());
		let payment = PaymentDetails::new(
			id,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed, tx_type: None },
			Some(1_000),
			Some(100),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		track_pending(&wallet, payment, Vec::new()).await;
		let mut update = PaymentDetailsUpdate::new(id);
		update.status = Some(PaymentStatus::Succeeded);
		wallet.payment_stores.payment_store().update(update).await.unwrap();

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let tip = WalletEvent::ChainTipChanged { old_tip: block_id(5), new_tip: block_id(6) };
		wallet.update_payment_store(vec![tip]).await.unwrap();

		assert_eq!(record_of(&wallet, &id).await.expect("record").status, PaymentStatus::Succeeded);
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// A record the chain-tip pass cannot read is skipped for this tip, and the pass goes on with
	/// the other entries.
	#[tokio::test]
	async fn an_unreadable_record_does_not_stop_the_tip_pass() {
		let fail_store = FailSwitchStore::failing_only(PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let confirmed_at = |byte: u8| {
			let txid = Txid::from_byte_array([byte; 32]);
			let mut payment = PaymentDetails::new(
				PaymentId(txid.to_byte_array()),
				PaymentKind::Onchain { txid, status: confirmed_status(), tx_type: None },
				Some(1_000),
				Some(100),
				PaymentDirection::Outbound,
				PaymentStatus::Pending,
			);
			payment.latest_update_timestamp = 0;
			payment
		};
		let (unreadable, readable) = (confirmed_at(0x51), confirmed_at(0x52));
		track_pending(&wallet, unreadable.clone(), Vec::new()).await;
		track_pending(&wallet, readable.clone(), Vec::new()).await;

		// A restarted wallet has nothing cached, so its reads reach the store; only the readable
		// record is read into the cache before reads start failing.
		let restarted = new_test_wallet(Arc::clone(&store), true).await;
		for id in [unreadable.id, readable.id] {
			insert_entry(&restarted, entry_of(&wallet, &id).await.expect("entry")).await;
		}
		assert!(record_of(&restarted, &readable.id).await.is_some());
		fail_store.fail_reads.store(true, Ordering::Release);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let tip = WalletEvent::ChainTipChanged {
			old_tip: block_id(100),
			new_tip: block_id(100 + ANTI_REORG_DELAY - 1),
		};
		assert!(restarted.update_payment_store(vec![tip]).await.is_ok());
		fail_store.fail_reads.store(false, Ordering::Release);

		assert_eq!(
			record_of(&restarted, &readable.id).await.expect("record").status,
			PaymentStatus::Succeeded
		);
		assert!(entry_of(&restarted, &readable.id).await.is_none());
		assert_eq!(
			record_of(&restarted, &unreadable.id).await.expect("record").status,
			PaymentStatus::Pending
		);
		assert!(entry_of(&restarted, &unreadable.id).await.is_some());
	}

	/// A middle RBF candidate must map back to the funding record: it is neither the record's
	/// id (here the txid-derived id of the first candidate), nor its current txid (the active
	/// candidate), nor in `conflicting_txids` (it never got a `TxReplaced` event of its own).
	#[tokio::test]
	async fn find_payment_by_txid_maps_candidate_txids() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let txid1 = Txid::from_byte_array([1u8; 32]);
		let txid2 = Txid::from_byte_array([2u8; 32]);
		let txid3 = Txid::from_byte_array([3u8; 32]);
		let payment_id = PaymentId(txid1.to_byte_array());
		let candidates = vec![
			FundingTxCandidate {
				txid: txid1,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: txid2,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(600),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: txid3,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(700),
				awaiting_broadcast: false,
			},
		];
		let details = interactive_funding_details(payment_id, txid3, Some(1_000_000), Some(700));
		let mut entry = entry_for(&details, Vec::new());
		entry.funding.get_or_insert_with(Default::default).rounds = candidates;
		insert_entry(&wallet, entry).await;

		// The first candidate resolves via the txid-derived id and the active candidate via the
		// record's current txid; the middle one must resolve through the candidate history.
		assert_eq!(wallet.find_payment_by_txid(txid1).await.unwrap(), Some(payment_id));
		assert_eq!(wallet.find_payment_by_txid(txid3).await.unwrap(), Some(payment_id));
		assert_eq!(wallet.find_payment_by_txid(txid2).await.unwrap(), Some(payment_id));
	}

	/// Removing a payment must also drop its tracker entry. The entry indexes the
	/// payment's txids (current, conflicting, and candidates), so leaving it behind keeps
	/// resolving those txids to the removed record — routing later wallet events to a payment
	/// that no longer exists — and nothing else ever cleans it up, since graduation only
	/// removes entries whose record is still live.
	#[tokio::test]
	async fn remove_payment_drops_pending_entry() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let txid = Txid::from_byte_array([1u8; 32]);
		let conflicting_txid = Txid::from_byte_array([2u8; 32]);
		let payment_id = PaymentId(txid.to_byte_array());

		// A Pending outbound on-chain payment with a recorded conflict (e.g. an RBF round).
		let details = PaymentDetails::new(
			payment_id,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed, tx_type: None },
			Some(1_000),
			Some(100),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		track_pending(&wallet, details, vec![conflicting_txid]).await;

		wallet.remove_payment(&payment_id).await.unwrap();

		assert!(record_of(&wallet, &payment_id).await.is_none());
		assert!(entry_of(&wallet, &payment_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(txid).await.unwrap(), None);
		assert_eq!(wallet.find_payment_by_txid(conflicting_txid).await.unwrap(), None);

		// A replacement event for the removed transaction must skip rather than resolve to the
		// removed record: the `TxReplaced` arm asserts the resolved record exists.
		let event = WalletEvent::TxReplaced {
			txid,
			tx: Arc::new(dummy_tx()),
			conflicts: vec![(0, conflicting_txid)],
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
		assert!(record_of(&wallet, &payment_id).await.is_none());
	}

	/// A round's facts identify its payment for as long as they are kept, which outlasts the
	/// record: they describe a transaction that happened, so `remove_payment` leaves them behind.
	/// A later wallet event for that transaction therefore resolves to an id whose record is
	/// gone, and has to skip — failing would abandon the rest of the batch and the wallet's own
	/// view of the chain with it.
	#[tokio::test]
	async fn a_replacement_of_a_removed_payments_transaction_is_skipped() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		// A signed splice round the wallet has observed: the facts identify its payment and sync
		// has created the record.
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let payment_id = wallet
			.find_payment_by_txid(txid)
			.await
			.unwrap()
			.expect("the round identifies its payment");
		assert!(record_of(&wallet, &payment_id).await.is_some());

		wallet.remove_payment(&payment_id).await.unwrap();
		assert_eq!(
			wallet.find_payment_by_txid(txid).await.unwrap(),
			Some(payment_id),
			"the round's facts still identify the payment the user removed",
		);

		// The user fee-bumps the splice, so the wallet reports the signed round replaced. A
		// second event in the same batch pins that the batch goes on being handled.
		let other = wallet_paying_tx(&wallet, 2);
		let other_txid = other.compute_txid();
		insert_unconfirmed_tx(&wallet, other.clone());
		let events = vec![
			WalletEvent::TxReplaced {
				txid,
				tx: Arc::new(tx.clone()),
				conflicts: vec![(0, Txid::from_byte_array([0xB1; 32]))],
			},
			WalletEvent::TxUnconfirmed {
				txid: other_txid,
				tx: Arc::new(other),
				old_block_time: None,
			},
		];
		wallet.update_payment_store(events).await.unwrap();

		assert!(
			record_of(&wallet, &payment_id).await.is_none(),
			"a removed payment must not come back",
		);
		assert!(entry_of(&wallet, &payment_id).await.is_none());
		assert!(
			wallet
				.payment_stores
				.payment_store()
				.get(&PaymentId(other_txid.to_byte_array()))
				.await
				.unwrap()
				.is_some(),
			"the rest of the batch must still be handled",
		);
	}

	/// Payments without a tracker entry — lightning payments, and on-chain payments that
	/// already graduated — must remove cleanly: the unconditional tracker removal relies
	/// on removing a missing key being a no-op.
	#[tokio::test]
	async fn remove_payment_without_pending_entry() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let payment_id = PaymentId([9u8; 32]);
		let details = PaymentDetails::new(
			payment_id,
			PaymentKind::Bolt11 {
				hash: lightning_types::payment::PaymentHash([0u8; 32]),
				preimage: None,
				secret: None,
				counterparty_skimmed_fee_msat: None,
			},
			Some(1_000),
			None,
			PaymentDirection::Outbound,
			PaymentStatus::Succeeded,
		);
		wallet.payment_stores.payment_store().insert_or_update(details).await.unwrap();

		wallet.remove_payment(&payment_id).await.unwrap();
		assert!(record_of(&wallet, &payment_id).await.is_none());

		// Removing an id known to neither store is also a no-op rather than an error.
		wallet.remove_payment(&PaymentId([8u8; 32])).await.unwrap();
	}

	/// A cooperative close conflicts with a pending splice's funding transaction — both spend the
	/// pre-splice funding outpoint — so sync records the close among the splice record's
	/// conflicting txids, and the close's confirmation then resolves to the splice's PaymentId.
	/// The funding record must not adopt the close's txid and confirmation as its own: the close
	/// is not a round of the splice. It must land on a record keyed by the close's own id.
	#[tokio::test]
	async fn funding_record_does_not_adopt_a_conflicting_close() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let funding_outpoint =
			bitcoin::OutPoint { txid: Txid::from_byte_array([3u8; 32]), vout: 0 };

		// The close pays the shutdown script, which is a wallet address.
		let script_pubkey = wallet
			.inner
			.lock()
			.unwrap()
			.reveal_next_address(KeychainKind::External)
			.address
			.script_pubkey();
		let close_tx = Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: vec![bitcoin::TxIn {
				previous_output: funding_outpoint,
				script_sig: bitcoin::ScriptBuf::new(),
				sequence: bitcoin::Sequence::MAX,
				witness: bitcoin::Witness::new(),
			}],
			output: vec![TxOut { value: Amount::from_sat(90_000), script_pubkey }],
		};
		let close_txid = close_tx.compute_txid();

		let splice_txid = Txid::from_byte_array([2u8; 32]);
		let payment_id = PaymentId([21u8; 32]);
		let candidates = vec![FundingTxCandidate {
			txid: splice_txid,
			amount_msat: Some(1_000_000),
			fee_paid_msat: Some(500),
			awaiting_broadcast: false,
		}];
		let details =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		record_funding_payment(&wallet, details, candidates).await.unwrap();

		// Sync saw the close double-spend the splice's funding transaction.
		set_conflicts(&wallet, payment_id, vec![close_txid]).await;

		let event = WalletEvent::TxConfirmed {
			txid: close_txid,
			tx: Arc::new(close_tx),
			block_time: confirmed_block_time(5),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let funding = record_of(&wallet, &payment_id).await.unwrap();
		match &funding.kind {
			PaymentKind::Onchain { txid, status, tx_type } => {
				assert_eq!(*txid, splice_txid, "the record must not adopt the close's txid");
				assert!(matches!(status, ConfirmationStatus::Unconfirmed));
				assert!(matches!(tx_type, Some(TransactionType::InteractiveFunding { .. })));
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
		assert_eq!(funding.amount_msat, Some(1_000_000));
		assert_eq!(funding.fee_paid_msat, Some(500));

		let close = wallet
			.payment_stores
			.payment_store()
			.get(&PaymentId(close_txid.to_byte_array()))
			.await
			.unwrap()
			.unwrap();
		match &close.kind {
			PaymentKind::Onchain { txid, status, .. } => {
				assert_eq!(*txid, close_txid);
				assert!(matches!(status, ConfirmationStatus::Confirmed { .. }));
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
	}

	/// The mirror image of [`funding_record_does_not_adopt_a_conflicting_close`]: a cooperative
	/// close that a splice round replaces lists the round among its conflicting txids, so the
	/// round's confirmation resolves to the close's entry as readily as to the splice's, which
	/// records the round as its own. It must land on the splice's record whichever entry the
	/// pending cache lists first: the close's record is not the round's, and merging the round
	/// into it leaves the splice's payment pending for good. Several closes and several fresh
	/// wallets, each with its own cache order, make the splice's entry unlikely to come first
	/// every time.
	#[tokio::test]
	async fn close_record_does_not_adopt_a_conflicting_splice_round() {
		let secp = bitcoin::secp256k1::Secp256k1::new();
		let counterparty_node_id = bitcoin::secp256k1::PublicKey::from_secret_key(
			&secp,
			&bitcoin::secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap(),
		);
		let channel_id = lightning::ln::types::ChannelId::from_bytes([4u8; 32]);

		for _ in 0..12 {
			let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
			let wallet = new_test_wallet(store, false).await;

			// The round pays a wallet address, so the wallet's view of it carries figures of its own.
			let script_pubkey = wallet
				.inner
				.lock()
				.unwrap()
				.reveal_next_address(KeychainKind::External)
				.address
				.script_pubkey();
			let splice_tx = Transaction {
				version: bitcoin::transaction::Version::TWO,
				lock_time: LockTime::ZERO,
				input: vec![bitcoin::TxIn {
					previous_output: bitcoin::OutPoint {
						txid: Txid::from_byte_array([3u8; 32]),
						vout: 0,
					},
					script_sig: bitcoin::ScriptBuf::new(),
					sequence: bitcoin::Sequence::MAX,
					witness: bitcoin::Witness::new(),
				}],
				output: vec![TxOut { value: Amount::from_sat(90_000), script_pubkey }],
			};
			let splice_txid = splice_tx.compute_txid();
			// Keyed away from the round's txid, as a later round of a splice is.
			let payment_id = PaymentId([21u8; 32]);
			let candidates = vec![FundingTxCandidate {
				txid: splice_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			}];
			let details =
				interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
			record_funding_payment(&wallet, details, candidates).await.unwrap();

			// Each close was recorded at broadcast, seen unconfirmed, then replaced by the round:
			// what the `TxReplaced` arm leaves behind.
			let close_txids: Vec<Txid> =
				(7u8..11).map(|byte| Txid::from_byte_array([byte; 32])).collect();
			for close_txid in &close_txids {
				let close_details = PaymentDetails::new(
					PaymentId(close_txid.to_byte_array()),
					PaymentKind::Onchain {
						txid: *close_txid,
						status: ConfirmationStatus::Unconfirmed,
						tx_type: Some(TransactionType::CooperativeClose {
							counterparty_node_id,
							channel_id,
						}),
					},
					Some(50_000_000),
					Some(1_000),
					PaymentDirection::Inbound,
					PaymentStatus::Pending,
				);
				track_pending(&wallet, close_details, vec![splice_txid]).await;
			}

			assert_eq!(
				wallet.find_payment_by_txid(splice_txid).await.unwrap(),
				Some(payment_id),
				"the round resolved to a record that only lists it as a conflict"
			);

			let event = WalletEvent::TxConfirmed {
				txid: splice_txid,
				tx: Arc::new(splice_tx),
				block_time: confirmed_block_time(5),
				old_block_time: None,
			};
			wallet.update_payment_store(vec![event]).await.unwrap();

			let funding = record_of(&wallet, &payment_id).await.unwrap();
			match &funding.kind {
				PaymentKind::Onchain { txid, status, tx_type } => {
					assert_eq!(*txid, splice_txid);
					assert!(matches!(status, ConfirmationStatus::Confirmed { .. }));
					assert!(matches!(tx_type, Some(TransactionType::InteractiveFunding { .. })));
				},
				kind => panic!("unexpected kind {:?}", kind),
			}
			assert_eq!(funding.amount_msat, Some(1_000_000));
			assert_eq!(funding.fee_paid_msat, Some(500));

			for close_txid in &close_txids {
				let close = wallet
					.payment_stores
					.payment_store()
					.get(&PaymentId(close_txid.to_byte_array()))
					.await
					.unwrap()
					.unwrap();
				match &close.kind {
					PaymentKind::Onchain { txid, status, tx_type } => {
						assert_eq!(
							*txid, *close_txid,
							"the close's record adopted the round's txid"
						);
						assert!(matches!(status, ConfirmationStatus::Unconfirmed));
						assert!(matches!(tx_type, Some(TransactionType::CooperativeClose { .. })));
					},
					kind => panic!("unexpected kind {:?}", kind),
				}
				assert_eq!(close.amount_msat, Some(50_000_000));
				assert_eq!(close.fee_paid_msat, Some(1_000));
			}
		}
	}

	/// Continues the story above: once the conflicting close confirms through the anti-reorg
	/// depth, the splice's funding transaction can never confirm — its shared input is spent for
	/// good. The record must fail rather than stay `Pending` forever, and removing the pending
	/// entry stops the lost transaction's rebroadcast on every tip change.
	#[tokio::test]
	async fn funding_payment_fails_once_a_foreign_conflict_confirms_to_depth() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		// The splice round and the close spend the same input.
		let splice_tx = wallet_paying_tx(&wallet, 3);
		let splice_txid = splice_tx.compute_txid();
		let close_tx = wallet_paying_tx(&wallet, 3);
		let close_txid = close_tx.compute_txid();

		let payment_id = PaymentId([21u8; 32]);
		let candidates = vec![FundingTxCandidate {
			txid: splice_txid,
			amount_msat: Some(1_000_000),
			fee_paid_msat: Some(500),
			awaiting_broadcast: false,
		}];
		let details =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		record_funding_payment(&wallet, details, candidates).await.unwrap();
		set_conflicts(&wallet, payment_id, vec![close_txid]).await;

		// The round was seen in the mempool; the close is canonically confirmed, so the round,
		// having lost the conflict, is no longer canonical.
		insert_unconfirmed_tx(&wallet, splice_tx);
		insert_confirmed_tx(&wallet, close_tx, 5);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed);
		match &payment.kind {
			PaymentKind::Onchain { txid, status, tx_type } => {
				assert_eq!(*txid, splice_txid, "failing must not adopt the conflict's txid");
				assert!(matches!(status, ConfirmationStatus::Unconfirmed));
				assert!(matches!(tx_type, Some(TransactionType::InteractiveFunding { .. })));
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
		assert_eq!(payment.amount_msat, Some(1_000_000));
		assert_eq!(payment.fee_paid_msat, Some(500));
		assert!(
			entry_of(&wallet, &payment_id).await.is_none(),
			"the entry must go so the lost transaction stops being rebroadcast"
		);
	}

	/// A round that fell out of the mempool has not lost: BDK drops an evicted transaction from
	/// the canonical set just as it drops one displaced by a confirmed conflict, but an evicted
	/// round can be rebroadcast and confirm. With one round double-spent by a close confirmed to
	/// depth and the other merely evicted, the record must stay `Pending`; it is lost only once
	/// a transaction confirmed to depth spends an input of every round.
	#[tokio::test]
	async fn funding_payment_survives_while_an_evicted_candidate_can_still_confirm() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		// Two rounds of one negotiation, both seen in the mempool.
		let first_round = wallet_paying_tx(&wallet, 1);
		let first_txid = first_round.compute_txid();
		let second_round = wallet_paying_tx(&wallet, 2);
		let second_txid = second_round.compute_txid();
		insert_unconfirmed_tx(&wallet, first_round);
		insert_unconfirmed_tx(&wallet, second_round);

		let payment_id = PaymentId([22u8; 32]);
		let candidates = vec![
			FundingTxCandidate {
				txid: first_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: second_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(600),
				awaiting_broadcast: false,
			},
		];
		let details =
			interactive_funding_details(payment_id, second_txid, Some(1_000_000), Some(600));
		record_funding_payment(&wallet, details, candidates).await.unwrap();

		// A close double-spends the first round's input and confirms through the anti-reorg
		// depth, while the second round merely drops out of the mempool.
		let close_tx = wallet_paying_tx(&wallet, 1);
		let close_txid = close_tx.compute_txid();
		set_conflicts(&wallet, payment_id, vec![close_txid]).await;
		insert_confirmed_tx(&wallet, close_tx, 5);
		evict_tx(&wallet, second_txid);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Pending, "the evicted round can still confirm");
		let entry = entry_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(entry.candidates().len(), 2, "both rounds stay on record");

		// A second close spends the evicted round's input and confirms to depth too: no round
		// can confirm now. The second close never displaced a canonical round, so it is absent
		// from the conflict list; the loss is read from the wallet's transaction graph.
		let second_close = wallet_paying_tx(&wallet, 2);
		insert_confirmed_tx(&wallet, second_close, 6);
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(5 + ANTI_REORG_DELAY - 1),
			new_tip: block_id(6 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(entry_of(&wallet, &payment_id).await.is_none());
	}

	/// A round the wallet never saw has not lost either: the wallet's graph learns a transaction
	/// from sync alone, and the counterparty has the same signed round and may broadcast it.
	/// With the round that added an input double-spent by a close confirmed to depth and an
	/// earlier round unseen, the record must stay `Pending`; it is lost once the earlier round is
	/// seen and a transaction confirmed to depth spends an input of it too.
	#[tokio::test]
	async fn funding_payment_survives_while_an_unseen_candidate_can_still_confirm() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		// Two rounds of one negotiation: the first was never seen in the mempool, the second
		// added an input and was.
		let first_tx = wallet_paying_tx(&wallet, 1);
		let first_txid = first_tx.compute_txid();
		let second_tx = wallet_paying_tx(&wallet, 2);
		let second_txid = second_tx.compute_txid();
		insert_unconfirmed_tx(&wallet, second_tx);

		let payment_id = PaymentId([21u8; 32]);
		let candidates = vec![
			FundingTxCandidate {
				txid: first_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: second_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(600),
				awaiting_broadcast: false,
			},
		];
		let details =
			interactive_funding_details(payment_id, second_txid, Some(1_000_000), Some(600));
		record_funding_payment(&wallet, details, candidates).await.unwrap();

		// A close double-spends the input only the second round added and confirms through the
		// anti-reorg depth.
		let close_tx = wallet_paying_tx(&wallet, 2);
		let close_txid = close_tx.compute_txid();
		set_conflicts(&wallet, payment_id, vec![close_txid]).await;
		insert_confirmed_tx(&wallet, close_tx, 5);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Pending, "the unseen round can still confirm");
		let entry = entry_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(entry.candidates().len(), 2, "both rounds stay on record");

		// The first round turns up in the mempool, and a second close spends its input and
		// confirms to depth too: no round can confirm now.
		insert_unconfirmed_tx(&wallet, first_tx);
		let second_close = wallet_paying_tx(&wallet, 1);
		insert_confirmed_tx(&wallet, second_close, 6);
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(5 + ANTI_REORG_DELAY - 1),
			new_tip: block_id(6 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(entry_of(&wallet, &payment_id).await.is_none());
	}

	/// An unseen round that confirms after all is adopted by its record like any other
	/// candidate — which a record failed while the round was unseen could never do.
	#[tokio::test]
	async fn funding_payment_adopts_an_unseen_candidate_once_it_confirms() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let first_tx = wallet_paying_tx(&wallet, 1);
		let first_txid = first_tx.compute_txid();
		let second_tx = wallet_paying_tx(&wallet, 2);
		let second_txid = second_tx.compute_txid();
		insert_unconfirmed_tx(&wallet, second_tx);

		let payment_id = PaymentId([21u8; 32]);
		let candidates = vec![
			FundingTxCandidate {
				txid: first_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: second_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(600),
				awaiting_broadcast: false,
			},
		];
		let details =
			interactive_funding_details(payment_id, second_txid, Some(1_000_000), Some(600));
		record_funding_payment(&wallet, details, candidates).await.unwrap();

		let close_tx = wallet_paying_tx(&wallet, 2);
		let close_txid = close_tx.compute_txid();
		set_conflicts(&wallet, payment_id, vec![close_txid]).await;
		insert_confirmed_tx(&wallet, close_tx, 5);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		// The first round confirms.
		insert_confirmed_tx(&wallet, first_tx.clone(), 6);
		let event = WalletEvent::TxConfirmed {
			txid: first_txid,
			tx: Arc::new(first_tx),
			block_time: confirmed_block_time(6),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Pending);
		match &payment.kind {
			PaymentKind::Onchain { txid, status, tx_type } => {
				assert_eq!(*txid, first_txid, "the record adopts the round that confirmed");
				assert!(matches!(status, ConfirmationStatus::Confirmed { height: 6, .. }));
				assert!(matches!(tx_type, Some(TransactionType::InteractiveFunding { .. })));
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
		assert_eq!(payment.fee_paid_msat, Some(500), "with the fee of that round");
		assert!(
			wallet
				.payment_stores
				.payment_store()
				.get(&PaymentId(first_txid.to_byte_array()))
				.await
				.unwrap()
				.is_none(),
			"the round is not recorded a second time"
		);
		let entry = entry_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(entry.txid, Some(first_txid), "the entry tracks the round that confirmed");
	}

	/// A confirmed conflict that is one of the record's own candidates is RBF resolution, not a
	/// loss: classification adopts it into the record, so the failure pass must leave the record
	/// alone.
	#[tokio::test]
	async fn funding_payment_survives_a_confirmed_conflict_that_is_a_candidate() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let bumped_tx = wallet_paying_tx(&wallet, 3);
		let bumped_txid = bumped_tx.compute_txid();

		let splice_txid = Txid::from_byte_array([2u8; 32]);
		let payment_id = PaymentId([21u8; 32]);
		let candidates = vec![
			FundingTxCandidate {
				txid: splice_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: bumped_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(600),
				awaiting_broadcast: false,
			},
		];
		let details =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		record_funding_payment(&wallet, details, candidates).await.unwrap();
		set_conflicts(&wallet, payment_id, vec![bumped_txid]).await;

		insert_confirmed_tx(&wallet, bumped_tx, 5);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Pending);
		assert!(
			entry_of(&wallet, &payment_id).await.is_some(),
			"the entry must survive for classification to adopt the confirmed candidate"
		);
	}

	/// A foreign conflict that has confirmed but not yet through the anti-reorg depth may still
	/// be reorged out, letting the funding transaction confirm after all; the record must stay
	/// pending until the conflict's confirmation is final.
	#[tokio::test]
	async fn funding_payment_survives_a_foreign_conflict_short_of_depth() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let close_tx = wallet_paying_tx(&wallet, 3);
		let close_txid = close_tx.compute_txid();

		let splice_txid = Txid::from_byte_array([2u8; 32]);
		let payment_id = PaymentId([21u8; 32]);
		let candidates = vec![FundingTxCandidate {
			txid: splice_txid,
			amount_msat: Some(1_000_000),
			fee_paid_msat: Some(500),
			awaiting_broadcast: false,
		}];
		let details =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		record_funding_payment(&wallet, details, candidates).await.unwrap();
		set_conflicts(&wallet, payment_id, vec![close_txid]).await;

		insert_confirmed_tx(&wallet, close_tx, 5);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 2),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Pending);
		assert!(entry_of(&wallet, &payment_id).await.is_some());
	}

	/// A conflict may double-spend only one round of the negotiation — e.g. it shares an input
	/// with an RBF attempt but not with the original candidate. While any candidate is still
	/// canonical it can still confirm, so the record must stay pending.
	#[tokio::test]
	async fn funding_payment_survives_while_a_candidate_can_still_confirm() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let conflict_tx = wallet_paying_tx(&wallet, 3);
		let conflict_txid = conflict_tx.compute_txid();
		// A live candidate: spends a different outpoint, so the conflict didn't kill it.
		let live_candidate_tx = wallet_paying_tx(&wallet, 4);
		let live_candidate_txid = live_candidate_tx.compute_txid();

		let splice_txid = Txid::from_byte_array([2u8; 32]);
		let payment_id = PaymentId([21u8; 32]);
		let candidates = vec![
			FundingTxCandidate {
				txid: splice_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: live_candidate_txid,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(600),
				awaiting_broadcast: false,
			},
		];
		let details =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		record_funding_payment(&wallet, details, candidates).await.unwrap();
		set_conflicts(&wallet, payment_id, vec![conflict_txid]).await;

		insert_confirmed_tx(&wallet, conflict_tx, 5);
		insert_unconfirmed_tx(&wallet, live_candidate_tx);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Pending);
		assert!(
			entry_of(&wallet, &payment_id).await.is_some(),
			"a candidate can still confirm, so the record must stay pending"
		);
	}

	/// The failure write pair is record first, entry second: a crash in between leaves a
	/// `Failed` record with a lingering entry. The next tip pass must finish the job — remove
	/// the entry without disturbing the record — from the record's status alone: the wallet
	/// here never saw the round, as after a crash that also lost the wallet's changeset.
	#[tokio::test]
	async fn a_failed_funding_payment_with_a_lingering_entry_is_cleaned_up() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let close_tx = wallet_paying_tx(&wallet, 3);
		let close_txid = close_tx.compute_txid();

		let splice_txid = Txid::from_byte_array([2u8; 32]);
		let payment_id = PaymentId([21u8; 32]);
		let mut recorded =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		recorded.status = PaymentStatus::Failed;
		recorded.latest_update_timestamp = 7;
		wallet.payment_stores.payment_store().insert_or_update(recorded).await.unwrap();

		// The entry embeds the pre-failure snapshot, as a crash between the two writes leaves it.
		let snapshot =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		let candidates = vec![FundingTxCandidate {
			txid: splice_txid,
			amount_msat: Some(1_000_000),
			fee_paid_msat: Some(500),
			awaiting_broadcast: false,
		}];
		let mut entry = entry_for(&snapshot, vec![close_txid]);
		entry.funding.get_or_insert_with(Default::default).rounds = candidates;
		insert_entry(&wallet, entry).await;

		insert_confirmed_tx(&wallet, close_tx, 5);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert_eq!(payment.latest_update_timestamp, 7, "the repair pass must not rewrite");
		assert!(
			entry_of(&wallet, &payment_id).await.is_none(),
			"the lingering entry must be removed"
		);
	}

	/// A crash between the failure's record write and its entry removal loses the wallet
	/// changeset too, so the restart's catch-up sync replays the same events: `TxReplaced` for
	/// the lost funding transaction resolves through the lingering entry to the already-`Failed`
	/// record. Re-embedding that record would stamp `Failed` into the entry and hide it from the
	/// pending listing that repairs it; the replay must instead finish the interrupted removal.
	#[tokio::test]
	async fn replayed_replacement_finishes_an_interrupted_failure() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let close_tx = wallet_paying_tx(&wallet, 3);
		let close_txid = close_tx.compute_txid();

		let splice_txid = Txid::from_byte_array([2u8; 32]);
		let payment_id = PaymentId([21u8; 32]);
		let mut recorded =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		recorded.status = PaymentStatus::Failed;
		recorded.latest_update_timestamp = 7;
		wallet.payment_stores.payment_store().insert_or_update(recorded).await.unwrap();

		let snapshot =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		let candidates = vec![FundingTxCandidate {
			txid: splice_txid,
			amount_msat: Some(1_000_000),
			fee_paid_msat: Some(500),
			awaiting_broadcast: false,
		}];
		let mut entry = entry_for(&snapshot, vec![close_txid]);
		entry.funding.get_or_insert_with(Default::default).rounds = candidates;
		insert_entry(&wallet, entry).await;

		insert_confirmed_tx(&wallet, close_tx, 5);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let events = vec![
			WalletEvent::TxReplaced {
				txid: splice_txid,
				tx: Arc::new(dummy_tx()),
				conflicts: vec![(0, close_txid)],
			},
			WalletEvent::ChainTipChanged {
				old_tip: block_id(9),
				new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
			},
		];
		wallet.update_payment_store(events).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert_eq!(payment.latest_update_timestamp, 7, "the replay must not rewrite the record");
		assert!(
			entry_of(&wallet, &payment_id).await.is_none(),
			"the replay must finish the interrupted entry removal"
		);
	}

	/// Recording a transaction the payment store does not know costs two reads of it: the
	/// funding-status check looks the resolved id up, and the generic write merges against the
	/// store. Nothing in between re-reads what the funding-status check has already seen.
	#[tokio::test]
	async fn unknown_transaction_is_recorded_after_two_payment_store_reads() {
		let counting_store = ReadCountingStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(counting_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let tx = wallet_paying_tx(&wallet, 1);
		let txid = tx.compute_txid();
		let reads_before = counting_store.reads(PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE);
		let event = WalletEvent::TxUnconfirmed { txid, tx: Arc::new(tx), old_block_time: None };
		wallet.update_payment_store(vec![event]).await.unwrap();
		let reads = counting_store.reads(PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE) - reads_before;

		let payment_id = PaymentId(txid.to_byte_array());
		assert!(record_of(&wallet, &payment_id).await.is_some());
		assert_eq!(reads, 2, "recording an unknown transaction re-read the payment store");
	}

	/// A transaction nothing is on record about has no facts, and an absent record is not cached,
	/// so every read of its facts reaches the store. Resolving its payment and recording it from
	/// its provenance share one read of its own facts; only its parents' facts are read besides.
	#[tokio::test]
	async fn an_ordinary_transaction_has_its_own_facts_read_once_per_wallet_event() {
		let counting_store = ReadCountingStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(counting_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let tx = wallet_paying_tx(&wallet, 1);
		let txid = tx.compute_txid();
		let parents: HashSet<Txid> =
			tx.input.iter().map(|input| input.previous_output.txid).collect();
		let reads_before = counting_store.reads(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE);
		let event = WalletEvent::TxUnconfirmed { txid, tx: Arc::new(tx), old_block_time: None };
		wallet.update_payment_store(vec![event]).await.unwrap();
		let reads =
			counting_store.reads(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE) - reads_before;

		assert!(record_of(&wallet, &PaymentId(txid.to_byte_array())).await.is_some());
		assert_eq!(reads, 1 + parents.len(), "the event read the transaction's own facts twice");
	}

	/// After a restart emptied the facts cache, the read of a listed splice round's facts fails.
	/// The round still resolves to its funding payment through the pending entry listing it: a
	/// wallet event for it is not recorded from the wallet's view, under the round's own id or
	/// the payment's, while no record exists yet, and once the record exists the event updates
	/// it, needing no facts.
	#[tokio::test]
	async fn a_listed_round_whose_facts_cannot_be_read_resolves_through_its_entry() {
		let fail_store =
			FailSwitchStore::failing_only(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		let txid_id = PaymentId(txid.to_byte_array());
		assert_ne!(id, txid_id);
		let entry = entry_of(&wallet, &id).await.expect("entry");

		// No record yet: the event fails rather than record the round from the wallet's view.
		let restarted = new_test_wallet(Arc::clone(&store), true).await;
		insert_entry(&restarted, entry.clone()).await;
		insert_unconfirmed_tx(&restarted, tx.clone());
		let unconfirmed =
			WalletEvent::TxUnconfirmed { txid, tx: Arc::new(tx.clone()), old_block_time: None };
		fail_store.fail_reads.store(true, Ordering::Release);
		let result = restarted.update_payment_store(vec![unconfirmed.clone()]).await;
		fail_store.fail_reads.store(false, Ordering::Release);
		assert!(matches!(result, Err(Error::PersistenceFailed)), "{:?}", result);
		assert!(record_of(&restarted, &id).await.is_none());
		assert!(record_of(&restarted, &txid_id).await.is_none());

		// With the reads back the record is written from the round's facts.
		restarted.update_payment_store(vec![unconfirmed]).await.unwrap();
		let recorded = record_of(&restarted, &id).await.expect("record");
		assert_eq!(recorded.amount_msat, Some(500_300_000));

		// The record exists: the confirmation resolves through the entry and updates it.
		let reloaded = new_test_wallet(Arc::clone(&store), true).await;
		insert_entry(&reloaded, entry_of(&restarted, &id).await.expect("entry")).await;
		let confirmed = WalletEvent::TxConfirmed {
			txid,
			tx: Arc::new(tx),
			block_time: confirmed_block_time(100),
			old_block_time: None,
		};
		fail_store.fail_reads.store(true, Ordering::Release);
		let result = reloaded.update_payment_store(vec![confirmed]).await;
		fail_store.fail_reads.store(false, Ordering::Release);
		assert!(result.is_ok(), "{:?}", result);
		let payment = record_of(&reloaded, &id).await.expect("record");
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid: t, status: ConfirmationStatus::Confirmed { .. }, .. }
				if t == txid
		));
		assert_eq!(payment.amount_msat, Some(500_300_000));
		assert!(record_of(&reloaded, &txid_id).await.is_none());
	}

	/// A funding record wallet sync created for a round this node had not recorded keeps the
	/// txid-derived id of its first candidate. Once the payment settles and its entry is removed, a
	/// wallet event for that candidate no longer resolves through the candidate history — the
	/// fallback keys it by its own txid, colliding with the record's id. Recording the event there
	/// would merge a fresh wallet-view `Pending` payment into the terminal record; such events must
	/// be skipped.
	#[tokio::test]
	async fn candidate_event_does_not_resurrect_a_settled_funding_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		// The record keeps the txid-derived id of its first candidate r1, as one created for an
		// unrecorded round does; its txid rotated to the RBF round r2. The payment failed and its
		// pending entry is gone.
		let r1 = Txid::from_byte_array([2u8; 32]);
		let r2 = Txid::from_byte_array([4u8; 32]);
		let payment_id = PaymentId(r1.to_byte_array());
		let mut recorded = interactive_funding_details(payment_id, r2, Some(1_000_000), Some(600));
		recorded.status = PaymentStatus::Failed;
		recorded.latest_update_timestamp = 7;
		wallet.payment_stores.payment_store().insert_or_update(recorded).await.unwrap();

		// r1 reappears in the mempool after the failure...
		let event =
			WalletEvent::TxUnconfirmed { txid: r1, tx: Arc::new(dummy_tx()), old_block_time: None };
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed, "the record must not resurrect");
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid, .. } if txid == r2));
		assert_eq!(payment.latest_update_timestamp, 7);
		assert!(entry_of(&wallet, &payment_id).await.is_none());

		// ...and even confirms: the record settled as `Failed` and must stay that way.
		let event = WalletEvent::TxConfirmed {
			txid: r1,
			tx: Arc::new(dummy_tx()),
			block_time: confirmed_block_time(5),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed, "the record must not resurrect");
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid, .. } if txid == r2));
		assert_eq!(payment.latest_update_timestamp, 7);
		assert!(entry_of(&wallet, &payment_id).await.is_none());
	}

	/// The same collision through a conflict list: a pending entry listing a settled funding
	/// record's transaction as a conflict of its own round resolves an event for that transaction
	/// to the entry's record, which finds it foreign, and the fallback to the transaction's own id
	/// lands on the settled record. That id is read before anything is written under it.
	#[tokio::test]
	async fn conflict_listed_event_does_not_resurrect_a_settled_funding_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		// A settled funding record under the txid-derived id of r1, its pending entry gone.
		let r1 = Txid::from_byte_array([2u8; 32]);
		let settled_id = PaymentId(r1.to_byte_array());
		let mut settled = interactive_funding_details(settled_id, r1, Some(1_000_000), Some(600));
		settled.status = PaymentStatus::Failed;
		settled.latest_update_timestamp = 7;
		wallet.payment_stores.payment_store().insert_or_update(settled).await.unwrap();

		// A live funding record whose entry lists r1 as a conflict of its round r2.
		let r2 = Txid::from_byte_array([4u8; 32]);
		let live_id = PaymentId(r2.to_byte_array());
		let live = interactive_funding_details(live_id, r2, Some(2_000_000), Some(700));
		track_pending(&wallet, live.clone(), vec![r1]).await;
		assert_eq!(wallet.find_payment_by_txid(r1).await.unwrap(), Some(live_id));

		let event =
			WalletEvent::TxUnconfirmed { txid: r1, tx: Arc::new(dummy_tx()), old_block_time: None };
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &settled_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed, "the settled record must not resurrect");
		assert_eq!(payment.latest_update_timestamp, 7);
		assert!(entry_of(&wallet, &settled_id).await.is_none());
		assert_eq!(record_of(&wallet, &live_id).await, Some(live));
	}

	/// The failure transition must apply regardless of the payment's direction: a splice-out
	/// records as `Inbound` (funds return to the wallet) and dies to a conflicting close the
	/// same way an outbound one does.
	#[tokio::test]
	async fn inbound_funding_payment_fails_once_a_foreign_conflict_confirms_to_depth() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		// The splice round and the close spend the same input.
		let splice_tx = wallet_paying_tx(&wallet, 3);
		let splice_txid = splice_tx.compute_txid();
		let close_tx = wallet_paying_tx(&wallet, 3);
		let close_txid = close_tx.compute_txid();

		let payment_id = PaymentId([21u8; 32]);
		let candidates = vec![FundingTxCandidate {
			txid: splice_txid,
			amount_msat: Some(1_000_000),
			fee_paid_msat: Some(500),
			awaiting_broadcast: false,
		}];
		let mut details =
			interactive_funding_details(payment_id, splice_txid, Some(1_000_000), Some(500));
		details.direction = PaymentDirection::Inbound;
		record_funding_payment(&wallet, details, candidates).await.unwrap();
		set_conflicts(&wallet, payment_id, vec![close_txid]).await;

		insert_unconfirmed_tx(&wallet, splice_tx);
		insert_confirmed_tx(&wallet, close_tx, 5);

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id(9),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(entry_of(&wallet, &payment_id).await.is_none());
	}

	/// Wallet sync can record a genuine replacement round before it is recorded as a candidate:
	/// the counterparty broadcast a round this node did not contribute to, which is recorded only
	/// when this node signs a later round of the splice. The funding-status gate then routes the
	/// round's confirmation to a duplicate record keyed by the round's txid, whose pending entry
	/// shadows the funding record in `find_payment_by_txid`'s direct probe. Once the round is
	/// recorded as a candidate, the write must merge the duplicate — adopt its confirmation and
	/// remove it — so a single record tracks the splice.
	#[tokio::test]
	async fn recording_a_round_merges_duplicate_records_for_its_candidates() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let funding_id = PaymentId([21u8; 32]);
		let txid1 = Txid::from_byte_array([1u8; 32]);
		let txid2 = Txid::from_byte_array([2u8; 32]);

		// Round 1 recorded normally.
		let round1 = vec![FundingTxCandidate {
			txid: txid1,
			amount_msat: Some(1_000_000),
			fee_paid_msat: Some(500),
			awaiting_broadcast: false,
		}];
		let details = interactive_funding_details(funding_id, txid1, Some(1_000_000), Some(500));
		record_funding_payment(&wallet, details, round1).await.unwrap();

		// Wallet sync recorded round 2's confirmation while the round was not yet a candidate: a
		// duplicate untyped record under the txid-derived id, plus its pending entry.
		let duplicate_id = PaymentId(txid2.to_byte_array());
		let duplicate = PaymentDetails::new(
			duplicate_id,
			PaymentKind::Onchain { txid: txid2, status: confirmed_status(), tx_type: None },
			Some(999_000),
			Some(999),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		track_pending(&wallet, duplicate, Vec::new()).await;
		assert_eq!(wallet.find_payment_by_txid(txid2).await.unwrap(), Some(duplicate_id));

		// Round 2 is recorded as a candidate, with the history of a later round this node signs.
		let rounds = vec![
			FundingTxCandidate {
				txid: txid1,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: txid2,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(400),
				awaiting_broadcast: false,
			},
		];
		let details = interactive_funding_details(funding_id, txid2, Some(1_000_000), Some(400));
		record_funding_payment(&wallet, details, rounds).await.unwrap();

		// One record: the funding record carries the duplicate's confirmation and the confirmed
		// candidate's figures; the duplicate and its pending entry are gone, so the round's txid
		// resolves to the funding record again.
		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the duplicate must be merged away");
		let payment = &payments[0];
		assert_eq!(payment.id, funding_id);
		assert_eq!(payment.amount_msat, Some(1_000_000));
		assert_eq!(payment.fee_paid_msat, Some(400));
		match &payment.kind {
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Confirmed { .. },
				tx_type: Some(TransactionType::InteractiveFunding { .. }),
			} => assert_eq!(*txid, txid2),
			kind => panic!("unexpected kind {:?}", kind),
		}
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(txid2).await.unwrap(), Some(funding_id));
	}

	/// A duplicate for an *unconfirmed* round carries no state the funding record needs: the
	/// merge removes it without touching the record's active txid or figures, and the round's
	/// txid maps back to the funding record through its candidate history.
	#[tokio::test]
	async fn recording_drops_unconfirmed_duplicates_without_adopting_their_txid() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let funding_id = PaymentId([21u8; 32]);
		let txid1 = Txid::from_byte_array([1u8; 32]);
		let txid2 = Txid::from_byte_array([2u8; 32]);

		// Wallet sync saw round 1 — still unconfirmed — before any round was recorded.
		let duplicate_id = PaymentId(txid1.to_byte_array());
		let duplicate = PaymentDetails::new(
			duplicate_id,
			PaymentKind::Onchain {
				txid: txid1,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: None,
			},
			Some(999_000),
			Some(999),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		track_pending(&wallet, duplicate, Vec::new()).await;

		// Round 2 is the active broadcast; its record lists both rounds.
		let rounds = vec![
			FundingTxCandidate {
				txid: txid1,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: txid2,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(400),
				awaiting_broadcast: false,
			},
		];
		let details = interactive_funding_details(funding_id, txid2, Some(1_000_000), Some(400));
		record_funding_payment(&wallet, details, rounds).await.unwrap();

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the duplicate must be merged away");
		let payment = &payments[0];
		assert_eq!(payment.id, funding_id);
		// The record keeps tracking the actively-broadcast round; a duplicate that never confirmed
		// has nothing to adopt.
		match &payment.kind {
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed, .. } => {
				assert_eq!(*txid, txid2)
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
		assert_eq!(payment.fee_paid_msat, Some(400));
		assert_eq!(wallet.find_payment_by_txid(txid1).await.unwrap(), Some(funding_id));
	}

	/// A duplicate wallet sync has already failed is settled history, not a view of the round the
	/// funding record takes over: the merge doesn't adopt its failure, and the bump that lists
	/// the round among its candidates is filed under a record of its own, which doesn't have a
	/// payment record until wallet sync observes the bump. The merge leaves the failed duplicate
	/// alone. Failing it removed its pending entry, so it no longer shadows the funding record,
	/// and the round's txid still maps to the funding record through its candidate history.
	#[tokio::test]
	async fn recording_keeps_a_failed_duplicate() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		let funding_id = PaymentId([21u8; 32]);
		let txid1 = Txid::from_byte_array([1u8; 32]);
		let txid2 = Txid::from_byte_array([2u8; 32]);

		// Wallet sync recorded round 1 before it was a candidate, then failed it: the round lost
		// to a conflicting spend. Failing it removed its pending entry.
		let duplicate_id = PaymentId(txid1.to_byte_array());
		let duplicate = PaymentDetails::new(
			duplicate_id,
			PaymentKind::Onchain {
				txid: txid1,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: None,
			},
			Some(999_000),
			Some(999),
			PaymentDirection::Outbound,
			PaymentStatus::Failed,
		);
		wallet.payment_stores.payment_store().insert_or_update(duplicate).await.unwrap();

		// A bump of the round is recorded under a record of its own, with both rounds as its
		// candidates.
		let rounds = vec![
			FundingTxCandidate {
				txid: txid1,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: txid2,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(400),
				awaiting_broadcast: false,
			},
		];
		let details = interactive_funding_details(funding_id, txid2, Some(1_000_000), Some(400));
		record_funding_payment(&wallet, details, rounds).await.unwrap();

		let failed = record_of(&wallet, &duplicate_id).await.expect("the failed record stays");
		assert_eq!(failed.status, PaymentStatus::Failed);
		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 2, "the funding record is added beside the failed one");
		assert!(payments.iter().any(|payment| payment.id == funding_id));
		assert_eq!(wallet.find_payment_by_txid(txid1).await.unwrap(), Some(funding_id));
	}

	/// Removing the duplicate is two store writes, and the failure between them must leave a
	/// state a re-run of the merge (a replayed `SpliceNegotiated` event) can finish cleaning up.
	/// If the payment record went first, a failure on the pending-entry removal would orphan that
	/// entry where the re-run can no longer discover it (the record lookup misses), and it would
	/// keep shadowing the funding record in `find_payment_by_txid`'s direct probe — re-creating
	/// the duplicate problem with no further merge coming to fix it.
	#[tokio::test]
	async fn a_rerun_merge_completes_a_partially_failed_duplicate_removal() {
		let fail_store = FailRemoveStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(store, false).await;

		let funding_id = PaymentId([21u8; 32]);
		let txid1 = Txid::from_byte_array([1u8; 32]);
		let txid2 = Txid::from_byte_array([2u8; 32]);

		// Round 1 recorded normally.
		let round1 = vec![FundingTxCandidate {
			txid: txid1,
			amount_msat: Some(1_000_000),
			fee_paid_msat: Some(500),
			awaiting_broadcast: false,
		}];
		let details = interactive_funding_details(funding_id, txid1, Some(1_000_000), Some(500));
		record_funding_payment(&wallet, details, round1).await.unwrap();

		// Wallet sync recorded round 2's confirmation while the round was not yet a candidate.
		let duplicate_id = PaymentId(txid2.to_byte_array());
		let duplicate = PaymentDetails::new(
			duplicate_id,
			PaymentKind::Onchain { txid: txid2, status: confirmed_status(), tx_type: None },
			Some(999_000),
			Some(999),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		track_pending(&wallet, duplicate, Vec::new()).await;

		// Round 2 is recorded as a candidate, but one of the duplicate's two removals fails.
		let rounds = vec![
			FundingTxCandidate {
				txid: txid1,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(500),
				awaiting_broadcast: false,
			},
			FundingTxCandidate {
				txid: txid2,
				amount_msat: Some(1_000_000),
				fee_paid_msat: Some(400),
				awaiting_broadcast: false,
			},
		];
		let details = interactive_funding_details(funding_id, txid2, Some(1_000_000), Some(400));
		fail_store.fail_next_remove_in(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		let res = record_funding_payment(&wallet, details.clone(), rounds.clone()).await;
		assert!(res.is_err(), "the injected remove failure must surface");

		// The merge re-runs with the record's next write; it must finish the cleanup.
		record_funding_payment(&wallet, details, rounds).await.unwrap();

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the duplicate must be merged away");
		assert_eq!(payments[0].id, funding_id);
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(txid2).await.unwrap(), Some(funding_id));
	}

	/// Arms `store` so that the signing's first facts write lands and its next one fails, which
	/// leaves the signed round's facts carrying the payment's id with nothing else recorded, and
	/// runs the signing to that failure. Wallet sync may record the other rounds of the history
	/// before the event is replayed, under their own ids: the facts already fix the id, so the
	/// replay cannot adopt theirs.
	async fn sign_with_the_candidate_facts_write_failing(
		wallet: &Wallet, store: &FailSwitchStore, tx: &Transaction, candidates: &[FundingCandidate],
	) -> PaymentId {
		store.writes_before_failing.store(1, Ordering::Release);
		store.fail_writes.store(true, Ordering::Release);
		let result = wallet.record_signed_funding(tx, candidates).await;
		store.fail_writes.store(false, Ordering::Release);
		assert!(matches!(result, Err(Error::PersistenceFailed)), "{:?}", result);
		let txid = tx.compute_txid();
		let id = wallet
			.channel_tx_facts(&txid)
			.await
			.and_then(|facts| facts.local_figures)
			.expect("the signed round's facts landed")
			.funding_payment_id;
		for candidate in candidates.iter().filter(|candidate| candidate.txid != txid) {
			assert!(wallet.channel_tx_facts(&candidate.txid).await.is_none());
		}
		assert!(entry_of(&wallet, &id).await.is_none());
		id
	}

	/// A counterparty round that wallet sync recorded, under its own txid-derived id, between a
	/// signing's failed write and its replay confirms before the replay: a confirmed duplicate
	/// while no record exists under the payment's id yet. The merge records the confirmation
	/// under the payment's id, by the wallet's view of the round, and the duplicate goes.
	#[tokio::test]
	async fn a_confirmed_duplicate_is_merged_before_the_payment_record_exists() {
		let fail_store =
			FailSwitchStore::failing_only(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		let (amount_msat, fee_paid_msat, direction) = {
			let locked_wallet = wallet.inner.lock().unwrap();
			wallet.onchain_payment_fields_locked(&locked_wallet, &counterparty_tx)
		};
		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (txid, Some(contribution))],
		);
		let id =
			sign_with_the_candidate_facts_write_failing(&wallet, &fail_store, &tx, &candidates)
				.await;

		// The counterparty's round confirms before the replay; wallet sync files it on its own.
		let confirmation_height = 100;
		insert_confirmed_tx(&wallet, counterparty_tx.clone(), confirmation_height);
		let event = WalletEvent::TxConfirmed {
			txid: counterparty_txid,
			tx: Arc::new(counterparty_tx),
			block_time: confirmed_block_time(confirmation_height),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
		let duplicate_id = PaymentId(counterparty_txid.to_byte_array());
		assert_ne!(duplicate_id, id);
		assert!(record_of(&wallet, &duplicate_id).await.is_some());

		wallet.record_signed_funding(&tx, &candidates).await.unwrap();

		// One record, under the payment's id, with the round's confirmation and the wallet's view of it.
		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the duplicate must be merged away");
		let payment = &payments[0];
		assert_eq!(payment.id, id);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Confirmed { .. }, .. }
				if txid == counterparty_txid
		));
		assert_eq!(payment.amount_msat, amount_msat);
		assert_eq!(payment.fee_paid_msat, fee_paid_msat);
		assert_eq!(payment.direction, direction);
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.txid, Some(onchain_txid(payment)));
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(counterparty_txid).await.unwrap(), Some(id));
	}

	/// An unconfirmed duplicate merged away while no record exists under the payment's id yet (a
	/// counterparty round wallet sync recorded between a signing's failed write and its replay)
	/// loses nothing: the round is a candidate of the entry and its facts carry the payment's id,
	/// so its next event is recorded under that id, and a replacement in between is a logged skip.
	#[tokio::test]
	async fn an_unconfirmed_duplicate_merged_before_the_payment_record_exists_is_recorded_by_its_next_event(
	) {
		let fail_store =
			FailSwitchStore::failing_only(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let (counterparty_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let counterparty_txid = counterparty_tx.compute_txid();
		let (tx, contribution) = splice_out_round(&wallet, 2, 499_000, 700);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (txid, Some(contribution))],
		);
		let id =
			sign_with_the_candidate_facts_write_failing(&wallet, &fail_store, &tx, &candidates)
				.await;

		// Wallet sync sees the counterparty's round, unconfirmed, before the replay: a duplicate.
		observe_unconfirmed(&wallet, &counterparty_tx).await;
		let duplicate_id = PaymentId(counterparty_txid.to_byte_array());
		assert_ne!(id, duplicate_id);
		assert!(record_of(&wallet, &duplicate_id).await.is_some());

		// The replay completes the write and merges the duplicate away; our round is not
		// observed, so no payment record exists under the payment's id.
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		assert!(wallet
			.payment_stores
			.payment_store()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(counterparty_txid).await.unwrap(), Some(id));
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert!(entry.candidate(counterparty_txid).is_some());

		// A replacement or eviction of the counterparty's round is harmless without a record.
		let replaced = WalletEvent::TxReplaced {
			txid: counterparty_txid,
			tx: Arc::new(counterparty_tx.clone()),
			conflicts: vec![(0, txid)],
		};
		wallet.update_payment_store(vec![replaced]).await.unwrap();
		assert!(wallet
			.payment_stores
			.payment_store()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());

		// The counterparty's round confirms after all: recorded under the payment's id.
		let confirmation_height = 100;
		insert_confirmed_tx(&wallet, counterparty_tx.clone(), confirmation_height);
		let event = WalletEvent::TxConfirmed {
			txid: counterparty_txid,
			tx: Arc::new(counterparty_tx),
			block_time: confirmed_block_time(confirmation_height),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "{:?}", payments);
		assert_eq!(payments[0].id, id);
		assert!(
			matches!(
				payments[0].kind,
				PaymentKind::Onchain { txid, status: ConfirmationStatus::Confirmed { .. }, .. }
					if txid == counterparty_txid
			),
			"{:?}",
			payments[0].kind
		);
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.txid, Some(onchain_txid(&payments[0])));
		assert!(record_of(&wallet, &duplicate_id).await.is_none());
	}

	/// A counterparty round's record is classified as an interactive funding by the facts its
	/// `SpliceNegotiated` event records, whether wallet sync wrote the record before or after them.
	/// It is a duplicate view of one of the payment's rounds all the same: once a later signing
	/// attributes the round to the payment, the round's events route there, so a duplicate left in
	/// place would stay pending forever.
	#[tokio::test]
	async fn recording_merges_a_duplicate_classified_as_an_interactive_funding() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		// Our first round, signed and observed: the payment's record.
		let (first_tx, first) = splice_out_round(&wallet, 1, 500_000, 300);
		let first_txid = first_tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(first_txid, Some(first.clone()))],
		);
		sign_and_observe_round(&wallet, &first_tx, &candidates).await;
		let id = wallet.find_payment_by_txid(first_txid).await.unwrap().expect("id");

		// The counterparty's bump of it: its `SpliceNegotiated` facts land, then sync sees it.
		let (counterparty_tx, _) = splice_out_round(&wallet, 2, 500_000, 400);
		let counterparty_txid = counterparty_tx.compute_txid();
		let channel = Channel { counterparty_node_id, channel_id };
		wallet
			.record_channel_tx_facts(
				ChannelTxFacts::new(counterparty_txid).with_self_role(
					TransactionType::InteractiveFunding { channels: vec![channel] },
				),
			)
			.await
			.unwrap();
		observe_unconfirmed(&wallet, &counterparty_tx).await;
		let duplicate_id = PaymentId(counterparty_txid.to_byte_array());
		assert_ne!(duplicate_id, id);
		let duplicate = record_of(&wallet, &duplicate_id).await.expect("a record of its own");
		assert!(matches!(
			duplicate.kind,
			PaymentKind::Onchain { tx_type: Some(TransactionType::InteractiveFunding { .. }), .. }
		));

		// Our bump of the counterparty's round, signed with the whole history.
		let (bump_tx, bump) = splice_out_round(&wallet, 3, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(first_txid, Some(first)), (counterparty_txid, None), (bump_txid, Some(bump))],
		);
		wallet.record_signed_funding(&bump_tx, &candidates).await.unwrap();

		assert_eq!(wallet.find_payment_by_txid(counterparty_txid).await.unwrap(), Some(id));
		assert!(
			record_of(&wallet, &duplicate_id).await.is_none(),
			"the duplicate must be merged away"
		);
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1);
		assert_eq!(payments[0].id, id);
	}

	/// Two counterparty rounds wallet sync recorded between a signing's failed write and its
	/// replay share one record: under the first round's txid-derived id, with the second round,
	/// which replaced the first, as its transaction. The merge recognizes the record by that
	/// transaction, a candidate too, not only by the round whose id it carries.
	#[tokio::test]
	async fn a_duplicate_whose_transaction_was_replaced_is_merged_by_its_current_round() {
		let fail_store =
			FailSwitchStore::failing_only(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		let (first_tx, _) = splice_out_round(&wallet, 1, 500_000, 300);
		let first_txid = first_tx.compute_txid();
		let (replacement_tx, _) = splice_out_round(&wallet, 1, 499_000, 600);
		let replacement_txid = replacement_tx.compute_txid();
		let (tx, contribution) = splice_out_round(&wallet, 2, 498_000, 900);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(first_txid, None), (replacement_txid, None), (txid, Some(contribution))],
		);
		let id =
			sign_with_the_candidate_facts_write_failing(&wallet, &fail_store, &tx, &candidates)
				.await;

		// The counterparty's round, then its replacement, each in a sync pass of its own.
		observe_unconfirmed(&wallet, &first_tx).await;
		insert_unconfirmed_tx(&wallet, replacement_tx.clone());
		let events = vec![
			WalletEvent::TxReplaced {
				txid: first_txid,
				tx: Arc::new(first_tx),
				conflicts: vec![(0, replacement_txid)],
			},
			WalletEvent::TxUnconfirmed {
				txid: replacement_txid,
				tx: Arc::new(replacement_tx),
				old_block_time: None,
			},
		];
		wallet.update_payment_store(events).await.unwrap();
		let duplicate_id = PaymentId(first_txid.to_byte_array());
		assert_ne!(duplicate_id, id);
		let duplicate = record_of(&wallet, &duplicate_id)
			.await
			.expect("the replacement is filed under the first round's record");
		assert!(matches!(
			duplicate.kind,
			PaymentKind::Onchain { txid, .. } if txid == replacement_txid
		));
		assert!(wallet
			.payment_stores
			.payment_store()
			.get(&PaymentId(replacement_txid.to_byte_array()))
			.await
			.unwrap()
			.is_none());

		sign_and_observe_round(&wallet, &tx, &candidates).await;

		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the duplicate must be merged away");
		assert_eq!(payments[0].id, id);
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(first_txid).await.unwrap(), Some(id));
		assert_eq!(wallet.find_payment_by_txid(replacement_txid).await.unwrap(), Some(id));
	}

	/// Signing a later round merges the duplicates of earlier rounds as a courtesy: the signed
	/// round itself can have no duplicate yet, as our signatures have not left the node, and the
	/// round's own `SpliceNegotiated` event re-runs the merge, replaying on failure. A merge
	/// failure must therefore not fail the signing, whose record is complete once both stores are
	/// written, and must not leave the record half rolled back.
	#[tokio::test]
	async fn signing_survives_a_failed_duplicate_merge() {
		let fail_store = FailRemoveStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(store, false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		// Round 1 is recorded at signing; round 2 is a counterparty-initiated replacement the
		// wallet observed before it was recorded as a candidate, filed as an untyped duplicate.
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("record");
		let (replacement_tx, _) = splice_out_round(&wallet, 2, 500_000, 500);
		let replacement_txid = replacement_tx.compute_txid();
		let duplicate_id = PaymentId(replacement_txid.to_byte_array());
		let duplicate = PaymentDetails::new(
			duplicate_id,
			PaymentKind::Onchain {
				txid: replacement_txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: None,
			},
			Some(999_000),
			Some(999),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		track_pending(&wallet, duplicate.clone(), Vec::new()).await;

		// This node signs round 3, a bump of the replacement, but the duplicate's removal fails.
		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 3, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[
				(txid, Some(contribution)),
				(replacement_txid, None),
				(bump_txid, Some(bump_contribution)),
			],
		);
		fail_store.fail_next_remove_in(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		wallet.record_signed_funding(&bump_tx, &bump_candidates).await.unwrap();

		// The signing is recorded in full and the duplicate is left as it was.
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(
			entry.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(),
			vec![txid, replacement_txid, bump_txid]
		);
		assert!(entry.candidate(bump_txid).expect("candidate").awaiting_broadcast);
		// The signing writes no payment record: the one wallet sync made for the first round
		// still describes that round, and the entry still tracks it.
		let payment = record_of(&wallet, &id).await.expect("payment");
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == txid));
		assert_eq!(entry.txid, Some(onchain_txid(&payment)));
		assert_eq!(record_of(&wallet, &duplicate_id).await, Some(duplicate));
		assert!(entry_of(&wallet, &duplicate_id).await.is_some());

		// The bump's `SpliceNegotiated` event merges the duplicate away.
		wallet.record_broadcast_splice_round(channel_id, bump_txid).await.unwrap();
		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the duplicate must be merged away");
		assert_eq!(payments[0].id, id);
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(replacement_txid).await.unwrap(), Some(id));
	}

	/// A duplicate merge failing under the `SpliceNegotiated` write must fail that write: the
	/// replay it triggers is the merge's only re-run. The mark, cleared before the merge, stays
	/// cleared and the duplicate is left as it was; the replayed write finds the round marked
	/// already and merges the duplicate away.
	#[tokio::test]
	async fn a_failed_duplicate_merge_fails_the_negotiation_write_until_its_replay() {
		let fail_store = FailRemoveStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(store, false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		// Round 1 is recorded at signing; round 2 is a counterparty-initiated replacement the
		// wallet observed before it was recorded as a candidate, filed as an untyped duplicate;
		// round 3, a bump this node signs, records round 2 as a candidate, but the signing's
		// merge of the duplicate fails and is left to the bump's `SpliceNegotiated` event.
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("record");
		let (replacement_tx, _) = splice_out_round(&wallet, 2, 500_000, 500);
		let replacement_txid = replacement_tx.compute_txid();
		let duplicate_id = PaymentId(replacement_txid.to_byte_array());
		let duplicate = PaymentDetails::new(
			duplicate_id,
			PaymentKind::Onchain {
				txid: replacement_txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: None,
			},
			Some(999_000),
			Some(999),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		track_pending(&wallet, duplicate.clone(), Vec::new()).await;
		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 3, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[
				(txid, Some(contribution)),
				(replacement_txid, None),
				(bump_txid, Some(bump_contribution)),
			],
		);
		fail_store.fail_next_remove_in(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		wallet.record_signed_funding(&bump_tx, &bump_candidates).await.unwrap();

		// The event's write meets the same failure: it must surface, so the event is replayed,
		// with the mark cleared and the duplicate untouched.
		fail_store.fail_next_remove_in(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		let res = wallet.record_broadcast_splice_round(channel_id, bump_txid).await;
		assert!(res.is_err(), "a failed merge must fail the write");
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert!(!entry.candidate(bump_txid).expect("candidate").awaiting_broadcast);
		assert_eq!(record_of(&wallet, &duplicate_id).await, Some(duplicate));
		assert!(entry_of(&wallet, &duplicate_id).await.is_some());

		// The replayed write finds the round marked already and merges the duplicate away.
		wallet.record_broadcast_splice_round(channel_id, bump_txid).await.unwrap();
		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the duplicate must be merged away");
		assert_eq!(payments[0].id, id);
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(replacement_txid).await.unwrap(), Some(id));
	}

	/// A merge cut short between adopting a confirmed duplicate's confirmation and removing the
	/// duplicate leaves the funding record confirmed on the duplicate's transaction, the pending
	/// entry at its prior status and the duplicate untouched, and a re-run completes the removal:
	/// the merge is idempotent, so the record's next write or a replayed `SpliceNegotiated` event
	/// can finish what a failure cut short. The failure injected is the payment tracker's, which the
	/// adoption writes after the payment store.
	#[tokio::test]
	async fn a_torn_duplicate_merge_is_completed_by_a_rerun() {
		let fail_store =
			FailSwitchStore::failing_only(ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(store, false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();

		// Round 1 is recorded at signing, round 2 is a counterparty-initiated replacement, and
		// round 3 is this node's bump of it, recorded with the channel's history when signed.
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(txid, Some(contribution.clone()))],
		);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("record");
		let (replacement_tx, _) = splice_out_round(&wallet, 2, 500_000, 500);
		let replacement_txid = replacement_tx.compute_txid();
		let (bump_tx, bump_contribution) = splice_out_round(&wallet, 3, 499_000, 700);
		let bump_txid = bump_tx.compute_txid();
		let bump_candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[
				(txid, Some(contribution)),
				(replacement_txid, None),
				(bump_txid, Some(bump_contribution)),
			],
		);
		wallet.record_signed_funding(&bump_tx, &bump_candidates).await.unwrap();

		// Wallet sync filed the replacement's confirmation under an untyped record of its own, a
		// duplicate of the funding record that already lists the replacement as a candidate.
		let duplicate_id = PaymentId(replacement_txid.to_byte_array());
		let duplicate = PaymentDetails::new(
			duplicate_id,
			PaymentKind::Onchain {
				txid: replacement_txid,
				status: confirmed_status(),
				tx_type: None,
			},
			Some(999_000),
			Some(999),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		wallet.payment_stores.payment_store().insert_or_update(duplicate.clone()).await.unwrap();
		let duplicate_entry = entry_for(&duplicate, Vec::new());
		insert_entry(&wallet, duplicate_entry.clone()).await;
		let entry_before = entry_of(&wallet, &id).await.expect("entry");
		let rounds = entry_before.candidates().to_vec();

		// The merge adopts the confirmation onto the payment record, then fails to mirror it onto
		// the pending entry and stops short of removing the duplicate.
		fail_store.fail_writes.store(true, Ordering::Release);
		{
			let guard = wallet.payment_stores.lock().await;
			let res = wallet.merge_duplicate_candidate_records(&guard, id, &rounds).await;
			assert!(res.is_err(), "the injected tracker failure must surface");
		}
		fail_store.fail_writes.store(false, Ordering::Release);
		let payment = record_of(&wallet, &id).await.expect("payment");
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid: t, status: ConfirmationStatus::Confirmed { .. }, .. }
				if t == replacement_txid
		));
		assert_eq!(entry_of(&wallet, &id).await, Some(entry_before));
		assert_eq!(record_of(&wallet, &duplicate_id).await, Some(duplicate));
		assert_eq!(entry_of(&wallet, &duplicate_id).await, Some(duplicate_entry));

		// A re-run finds the confirmation adopted, mirrors it, and removes the duplicate.
		{
			let guard = wallet.payment_stores.lock().await;
			wallet.merge_duplicate_candidate_records(&guard, id, &rounds).await.unwrap();
		}
		let entry = entry_of(&wallet, &id).await.expect("entry");
		assert_eq!(entry.txid, Some(onchain_txid(&payment)));
		let payments = wallet.payment_stores.payment_store().list_page(None).await.unwrap().objects;
		assert_eq!(payments.len(), 1, "the duplicate must be merged away");
		assert_eq!(payments[0].id, id);
		assert!(entry_of(&wallet, &duplicate_id).await.is_none());
		assert_eq!(wallet.find_payment_by_txid(replacement_txid).await.unwrap(), Some(id));
	}

	#[tokio::test]
	async fn max_funding_waits_for_truc_output_confirmation() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let change_script = wallet
			.inner
			.lock()
			.unwrap()
			.reveal_next_address(KeychainKind::Internal)
			.address
			.script_pubkey();
		let fee_rate = FeeRate::from_sat_per_kwu(250);

		// Both outputs are trusted change, but our v2 funding transactions can only spend
		// the v2 output while the v3 (TRUC) parent remains unconfirmed.
		let mut regular_tx = wallet_paying_tx(&wallet, 42);
		regular_tx.output[0].script_pubkey = change_script.clone();
		insert_unconfirmed_tx(&wallet, regular_tx);
		let max_without_truc = wallet.get_max_funding_amount(0, fee_rate).unwrap();
		assert!(max_without_truc > 0);

		let mut truc_tx = wallet_paying_tx(&wallet, 43);
		truc_tx.version = bitcoin::transaction::Version(3);
		truc_tx.output[0].script_pubkey = change_script;
		insert_unconfirmed_tx(&wallet, truc_tx.clone());
		assert_eq!(
			wallet.get_max_funding_amount(0, fee_rate).unwrap(),
			max_without_truc,
			"unconfirmed TRUC outputs must not increase the v2 funding amount"
		);

		insert_confirmed_tx(&wallet, truc_tx, 1);
		assert!(
			wallet.get_max_funding_amount(0, fee_rate).unwrap() > max_without_truc,
			"confirmed TRUC outputs must become available for funding"
		);
	}

	#[tokio::test]
	async fn max_funding_estimate_keeps_reserved_change_address_used() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let (funding_tx, block_id) = {
			let mut locked_wallet = wallet.inner.lock().unwrap();
			let outputs = vec![TxOut {
				value: Amount::from_sat(200_000),
				script_pubkey: locked_wallet
					.reveal_next_address(KeychainKind::External)
					.address
					.script_pubkey(),
			}];
			let funding_tx = Transaction {
				version: bitcoin::transaction::Version::TWO,
				lock_time: LockTime::ZERO,
				input: Vec::new(),
				output: outputs,
			};
			let block_id = BlockId {
				height: locked_wallet.latest_checkpoint().height() + 1,
				hash: bitcoin::BlockHash::from_byte_array([42; 32]),
			};
			(funding_tx, block_id)
		};
		let funding_txid = funding_tx.compute_txid();
		let mut tx_update = TxUpdate::default();
		tx_update.txs = vec![Arc::new(funding_tx)];
		tx_update.anchors =
			[(ConfirmationBlockTime { block_id, confirmation_time: 1 }, funding_txid)].into();
		let chain = CheckPoint::from_block_ids([
			wallet.inner.lock().unwrap().latest_checkpoint().block_id(),
			block_id,
		])
		.unwrap();
		wallet
			.apply_update(Update { tx_update, chain: Some(chain), ..Default::default() })
			.await
			.unwrap();

		// Reserve the first change address the way BDK does for a pending transaction whose
		// change output the wallet has not indexed yet.
		{
			let mut locked_wallet = wallet.inner.lock().unwrap();
			assert_eq!(locked_wallet.reveal_next_address(KeychainKind::Internal).index, 0);
			assert!(locked_wallet.mark_used(KeychainKind::Internal, 0));
		}

		// The reserve must exceed the dust limit so the estimate includes the anchor reserve
		// output, which is what pays to the reserved change address.
		let anchor_reserve_sats = 25_000;
		assert!(anchor_reserve_sats > DUST_LIMIT_SATS);
		wallet.get_max_funding_amount(anchor_reserve_sats, FeeRate::from_sat_per_kwu(250)).unwrap();

		let mut locked_wallet = wallet.inner.lock().unwrap();
		assert!(
			locked_wallet.spk_index().is_used(KeychainKind::Internal, 0),
			"estimating the max funding amount must not free a reserved change address",
		);
		assert_ne!(locked_wallet.next_unused_address(KeychainKind::Internal).index, 0);
	}

	/// A previous transaction with a P2WPKH output at index 0 for a contribution input to spend;
	/// `seed` varies the output script, and with it the txid.
	fn test_prevtx(seed: u8) -> Transaction {
		Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: vec![bitcoin::TxIn::default()],
			output: vec![TxOut {
				value: Amount::from_sat(10_000),
				script_pubkey: ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([seed; 20])),
			}],
		}
	}

	/// Records `rounds` as their signing did — the last round signed, the others negotiated
	/// before — then marks the signed round as broadcast, as its `SpliceNegotiated` event would.
	/// Returns the record's id.
	async fn record_broadcast_rounds(
		wallet: &Wallet, tx: &Transaction, rounds: &[(Txid, Option<FundingContribution>)],
	) -> PaymentId {
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let candidates = splice_candidates(counterparty_node_id, channel_id, rounds);
		sign_and_observe_round(wallet, tx, &candidates).await;
		wallet.record_broadcast_splice_round(channel_id, tx.compute_txid()).await.unwrap();
		wallet.find_payment_by_txid(tx.compute_txid()).await.unwrap().expect("recorded")
	}

	/// The close finds no round of ours tracked — the channel closed on a commitment transaction
	/// and the monitor watches the round no longer — so the only round's payment is failed and its
	/// entry removed. The record keeps describing the round.
	#[tokio::test]
	async fn closing_without_a_tracked_round_of_ours_fails_the_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let id = record_broadcast_rounds(&wallet, &tx, &[(txid, Some(contribution))]).await;

		wallet.resolve_closed_channel_splice_rounds(channel_id, &[]).await.unwrap();

		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid: recorded, status: ConfirmationStatus::Unconfirmed, .. }
				if recorded == txid
		));
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// Signs a round and records its broadcast without wallet sync ever observing its
	/// transaction, so the entry tracking it carries no payment record.
	async fn record_unobserved_broadcast_round(
		wallet: &Wallet, tx: &Transaction, rounds: &[(Txid, Option<FundingContribution>)],
	) -> PaymentId {
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let candidates = splice_candidates(counterparty_node_id, channel_id, rounds);
		wallet.record_signed_funding(tx, &candidates).await.unwrap();
		wallet.record_broadcast_splice_round(channel_id, tx.compute_txid()).await.unwrap();
		wallet.find_payment_by_txid(tx.compute_txid()).await.unwrap().expect("recorded")
	}

	/// Asserts that the attempt the unobserved round `txid` of ours belonged to is on record under
	/// `id` as a failed payment carrying the share of the round the signing recorded.
	async fn assert_failed_unobserved_round(wallet: &Wallet, id: PaymentId, txid: Txid) {
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let payment = record_of(&wallet, &id).await.expect("the attempt is on record");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert_eq!(
			payment.kind,
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: Some(TransactionType::InteractiveFunding {
					channels: vec![Channel { counterparty_node_id, channel_id }],
				}),
			}
		);
		assert_eq!(payment.amount_msat, Some(500_300_000));
		assert_eq!(payment.fee_paid_msat, Some(300_000));
		assert_eq!(payment.direction, PaymentDirection::Inbound);
	}

	/// The close may find the entry of a round of ours nothing has observed: LDK released our
	/// signatures, but wallet sync never saw the transaction before the channel closed on a
	/// commitment transaction and the monitor stopped watching the round. The round can no longer
	/// confirm, so the attempt is failed under a record written for it now, from the share of the
	/// round the signing recorded, and the entry goes.
	#[tokio::test]
	async fn closing_without_a_tracked_round_of_ours_fails_an_unobserved_round() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let id =
			record_unobserved_broadcast_round(&wallet, &tx, &[(txid, Some(contribution))]).await;

		wallet.resolve_closed_channel_splice_rounds(channel_id, &[]).await.unwrap();

		assert_failed_unobserved_round(&wallet, id, txid).await;
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// The entry of an unobserved round stays while the monitor watches the round: the
	/// counterparty may have our signatures and broadcast it, and wallet sync resolves it should
	/// it confirm.
	#[tokio::test]
	async fn closing_with_the_round_tracked_keeps_an_unobserved_entry() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let id =
			record_unobserved_broadcast_round(&wallet, &tx, &[(txid, Some(contribution))]).await;

		wallet.resolve_closed_channel_splice_rounds(channel_id, &[txid]).await.unwrap();

		assert!(
			record_of(&wallet, &id).await.is_none(),
			"the round can still confirm, so nothing is failed",
		);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert!(entry.txid.is_none());
		assert!(entry.candidate(txid).is_some());
	}

	/// The entry of an unobserved round stays once LDK promoted the round to the channel's
	/// funding, whatever the monitor watches by the close: a zero-conf splice locks before its
	/// transaction confirms, and the round can still confirm once the channel has closed.
	#[tokio::test]
	async fn closing_keeps_an_unobserved_entry_whose_round_locked() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let id =
			record_unobserved_broadcast_round(&wallet, &tx, &[(txid, Some(contribution))]).await;
		wallet.resolve_promoted_splice_round(channel_id, txid, Some(&[txid])).await.unwrap();

		wallet.resolve_closed_channel_splice_rounds(channel_id, &[]).await.unwrap();

		assert!(
			record_of(&wallet, &id).await.is_none(),
			"the locked round can still confirm, so nothing is failed",
		);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert!(entry.txid.is_none());
		assert!(entry.candidate(txid).is_some());
		assert_eq!(entry.locked_rounds(), &[txid]);
	}

	/// Signs an external splice-out round of ours, which the signing declines to record, then a
	/// bump of it that pays the wallet, recorded with the external round in its history as a
	/// round of ours by its contribution. Returns the external round's txid and the entry's id.
	async fn record_unobserved_bump_of_an_external_splice_out(
		wallet: &Wallet,
	) -> (Txid, PaymentId) {
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let (external_tx, external_contribution) = external_splice_out_round(1, 500_000, 300);
		let external_txid = external_tx.compute_txid();
		let (tx, contribution) = splice_out_round(wallet, 2, 500_000, 300);
		let txid = tx.compute_txid();
		let rounds = [(external_txid, Some(external_contribution)), (txid, Some(contribution))];
		let candidates = splice_candidates(counterparty_node_id, channel_id, &rounds);

		wallet.record_signed_funding(&external_tx, &candidates[..1]).await.unwrap();
		assert!(wallet
			.payment_stores
			.payment_tracker()
			.list_page(None)
			.await
			.unwrap()
			.objects
			.is_empty());
		assert!(
			wallet.channel_tx_facts_store.get(&external_txid).await.unwrap().is_none(),
			"no facts for the round"
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("recorded");
		let entry = entry_of(&wallet, &id).await.expect("the entry");
		assert!(entry.txid.is_none());
		assert!(entry.candidate(external_txid).is_some_and(|round| round.amount_msat.is_some()));
		(external_txid, id)
	}

	/// A round of ours may have no share on record: the signing records nothing for a round that
	/// moves no wallet funds, a splice-out to an external address, yet a later round signed with
	/// it in the history lists it as ours by its contribution. Left the newest round of ours once
	/// that later round is dropped, it was never a payment of the wallet's, so at the close there
	/// is nothing to fail: the entry goes without a record.
	#[tokio::test]
	async fn closing_drops_an_unobserved_round_that_moved_no_wallet_funds_without_a_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (external_txid, id) = record_unobserved_bump_of_an_external_splice_out(&wallet).await;

		// The bump is abandoned before broadcast and the channel closes on a commitment
		// transaction; the external round is all the entry has left.
		wallet.resolve_closed_channel_splice_rounds(channel_id, &[]).await.unwrap();

		assert!(
			record_of(&wallet, &id).await.is_none(),
			"round {} was never a payment of the wallet's, so there is nothing to fail",
			external_txid,
		);
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// A failed read of the round's facts is no answer about its share: the close fails for the
	/// event to be replayed, and the entry keeps the round whose share could not be read rather
	/// than going without a record. The drop pass, which reads no facts, has taken the abandoned
	/// bump out of the entry before the read, so the replay finds the external round alone and
	/// drops it without a record, as the close would have at the first attempt.
	#[tokio::test]
	async fn closing_leaves_an_unobserved_round_whose_facts_cannot_be_read_for_a_replay() {
		let fail_store =
			FailSwitchStore::failing_only(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (external_txid, id) = record_unobserved_bump_of_an_external_splice_out(&wallet).await;

		fail_store.fail_reads.store(true, Ordering::Release);
		let result = wallet.resolve_closed_channel_splice_rounds(channel_id, &[]).await;
		assert!(matches!(result, Err(Error::PersistenceFailed)), "{:?}", result);

		assert!(record_of(&wallet, &id).await.is_none());
		fail_store.fail_reads.store(false, Ordering::Release);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		let listed: Vec<Txid> = entry.candidates().iter().map(|round| round.txid).collect();
		assert_eq!(listed, vec![external_txid], "the abandoned bump is dropped before the read");
		assert!(entry.candidate(external_txid).is_some_and(|round| round.amount_msat.is_some()));

		// The replay, with the reads back: the external round alone is left, and it goes without
		// a record.
		wallet.resolve_closed_channel_splice_rounds(channel_id, &[]).await.unwrap();
		assert!(record_of(&wallet, &id).await.is_none());
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// A sibling round this node did not contribute to, in the entry's history from the signing
	/// of the round of ours that bumped it, locks before wallet sync observed the round of ours
	/// LDK released, so no round of ours can confirm anymore. The promotion is recorded on the
	/// entry, and a locked round not ours keeps nothing: the attempt is failed under a record
	/// written for it now, and the entry goes.
	#[tokio::test]
	async fn promoting_a_round_not_ours_fails_an_unobserved_round() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let sibling_txid = Txid::from_byte_array([0xBB; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let rounds = [(sibling_txid, None), (txid, Some(contribution))];
		let id = record_unobserved_broadcast_round(&wallet, &tx, &rounds).await;

		wallet
			.resolve_promoted_splice_round(channel_id, sibling_txid, Some(&[sibling_txid]))
			.await
			.unwrap();

		assert_failed_unobserved_round(&wallet, id, txid).await;
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// LDK promoted a round of ours and discarded the counterparty's round it replaced with the
	/// promotion, so the payment stays as it is, the promotion recorded and the discarded round
	/// still in its history.
	#[tokio::test]
	async fn promoting_a_round_of_ours_keeps_its_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let counterparty_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let rounds = [(counterparty_txid, None), (txid, Some(contribution))];
		let id = record_broadcast_rounds(&wallet, &tx, &rounds).await;

		wallet.resolve_promoted_splice_round(channel_id, txid, Some(&[txid])).await.unwrap();

		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Pending);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert_eq!(entry.candidates().len(), 2);
		assert_eq!(entry.locked_rounds(), &[txid]);
	}

	/// LDK promoted a sibling this node did not contribute to — the counterparty's round locked on
	/// a channel that stays open, and the channel manager lists it as the funding and no pending
	/// round by the time the event is handled — so our round cannot confirm anymore and the
	/// payment is failed, although the channel still has a round of the splice. The channel's
	/// monitor, updated only later, may still watch our round; it is not consulted. The record
	/// keeps describing our round.
	#[tokio::test]
	async fn promoting_a_round_not_ours_fails_the_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let counterparty_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let rounds = [(counterparty_txid, None), (txid, Some(contribution))];
		let id = record_broadcast_rounds(&wallet, &tx, &rounds).await;

		wallet
			.resolve_promoted_splice_round(
				channel_id,
				counterparty_txid,
				Some(&[counterparty_txid]),
			)
			.await
			.unwrap();

		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid: recorded, status: ConfirmationStatus::Unconfirmed, .. }
				if recorded == txid
		));
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// Wallet sync moved the record onto the counterparty's round before LDK promoted it, so the
	/// promoted round is the record's own transaction. It is recorded without a stake all the
	/// same, so it is no round of ours, and the payment is failed as it is when the record still
	/// points at our round.
	#[tokio::test]
	async fn promoting_a_round_not_ours_the_record_adopted_fails_the_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let counterparty_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let rounds = [(counterparty_txid, None), (tx.compute_txid(), Some(contribution))];
		let id = record_broadcast_rounds(&wallet, &tx, &rounds).await;
		let event = WalletEvent::TxUnconfirmed {
			txid: counterparty_txid,
			tx: Arc::new(dummy_tx()),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
		let payment = record_of(&wallet, &id).await.unwrap();
		assert!(
			matches!(payment.kind, PaymentKind::Onchain { txid, .. } if txid == counterparty_txid)
		);

		wallet
			.resolve_promoted_splice_round(
				channel_id,
				counterparty_txid,
				Some(&[counterparty_txid]),
			)
			.await
			.unwrap();

		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed, .. }
				if txid == counterparty_txid
		));
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// The same at a close whose monitor watches the counterparty's round the record moved onto:
	/// the record pointing at a round recorded without a stake does not make it a round of ours.
	#[tokio::test]
	async fn closing_with_a_tracked_round_not_ours_the_record_adopted_fails_the_payment() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let counterparty_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let rounds = [(counterparty_txid, None), (tx.compute_txid(), Some(contribution))];
		let id = record_broadcast_rounds(&wallet, &tx, &rounds).await;
		let event = WalletEvent::TxUnconfirmed {
			txid: counterparty_txid,
			tx: Arc::new(dummy_tx()),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
		let payment = record_of(&wallet, &id).await.unwrap();
		assert!(
			matches!(payment.kind, PaymentKind::Onchain { txid, .. } if txid == counterparty_txid)
		);

		wallet
			.resolve_closed_channel_splice_rounds(channel_id, &[counterparty_txid])
			.await
			.unwrap();

		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed, .. }
				if txid == counterparty_txid
		));
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// A round of ours nothing had broadcast when the counterparty's round locked — our
	/// signatures were never exchanged — is dropped with the promotion, and its record with it,
	/// rather than failed: no transaction of ours ever existed to fail a payment for.
	#[tokio::test]
	async fn promoting_a_round_drops_a_round_nothing_broadcast() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let counterparty_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(counterparty_txid, None), (txid, Some(contribution))],
		);
		wallet.record_signed_funding(&tx, &candidates).await.unwrap();
		record_unseen_round(&wallet, &tx).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		assert!(record_of(&wallet, &id).await.is_some(), "the round was recorded");

		wallet
			.resolve_promoted_splice_round(
				channel_id,
				counterparty_txid,
				Some(&[counterparty_txid]),
			)
			.await
			.unwrap();

		assert!(record_of(&wallet, &id).await.is_none());
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// Failing the payment writes the record before it removes the entry; a replay after the
	/// removal was lost finds the record failed already and finishes the removal.
	#[tokio::test]
	async fn promoting_a_round_finishes_a_failure_cut_short() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let counterparty_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let rounds = [(counterparty_txid, None), (txid, Some(contribution))];
		let id = record_broadcast_rounds(&wallet, &tx, &rounds).await;
		wallet
			.payment_stores
			.payment_store()
			.mutate(&id, |existing| {
				let mut update = PaymentDetailsUpdate::new(id);
				update.status = Some(PaymentStatus::Failed);
				let mut updated = existing?.clone();
				updated.update(update).then_some(updated)
			})
			.await
			.unwrap();
		assert!(entry_of(&wallet, &id).await.is_some());

		wallet
			.resolve_promoted_splice_round(
				channel_id,
				counterparty_txid,
				Some(&[counterparty_txid]),
			)
			.await
			.unwrap();

		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// A promotion reported for a channel the manager no longer lists — the channel closed before
	/// the event was handled — records the round and leaves the payments to the close, which
	/// resolves them by the rounds the monitor watches: here these include no round of ours, the
	/// promoted round being the counterparty's, so the payment is failed then. Recording the
	/// counterparty's round does not keep it.
	#[tokio::test]
	async fn promoting_a_round_on_an_unlisted_channel_records_it_alone() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let counterparty_txid = Txid::from_byte_array([0xAA; 32]);
		let (tx, contribution) = splice_out_round(&wallet, 1, 500_000, 300);
		let txid = tx.compute_txid();
		let rounds = [(counterparty_txid, None), (txid, Some(contribution))];
		let id = record_broadcast_rounds(&wallet, &tx, &rounds).await;

		wallet.resolve_promoted_splice_round(channel_id, counterparty_txid, None).await.unwrap();
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Pending);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert_eq!(entry.locked_rounds(), &[counterparty_txid]);

		wallet
			.resolve_closed_channel_splice_rounds(channel_id, &[counterparty_txid])
			.await
			.unwrap();
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// A payment whose round LDK promoted before is kept when a later splice's round is promoted
	/// — the round can still confirm, the later one descending from it — while the later round's
	/// payment is kept for the round LDK still tracks. The close after that keeps both as well.
	#[tokio::test]
	async fn a_later_promotion_keeps_a_payment_whose_round_locked_before() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (first_tx, first) = splice_in_round(&wallet, 1);
		let first_txid = first_tx.compute_txid();
		let first_id =
			record_broadcast_rounds(&wallet, &first_tx, &[(first_txid, Some(first))]).await;
		wallet
			.resolve_promoted_splice_round(channel_id, first_txid, Some(&[first_txid]))
			.await
			.unwrap();

		let (second_tx, second) = splice_in_round(&wallet, 2);
		let second_txid = second_tx.compute_txid();
		let second_id =
			record_broadcast_rounds(&wallet, &second_tx, &[(second_txid, Some(second))]).await;
		wallet
			.resolve_promoted_splice_round(channel_id, second_txid, Some(&[second_txid]))
			.await
			.unwrap();

		for (id, locked) in [(first_id, first_txid), (second_id, second_txid)] {
			let payment = record_of(&wallet, &id).await.expect("the record stays");
			assert_eq!(payment.status, PaymentStatus::Pending);
			let entry = entry_of(&wallet, &id).await.expect("the entry stays");
			assert_eq!(entry.locked_rounds(), &[locked]);
		}

		wallet.resolve_closed_channel_splice_rounds(channel_id, &[second_txid]).await.unwrap();
		for id in [first_id, second_id] {
			let payment = record_of(&wallet, &id).await.expect("the record stays");
			assert_eq!(payment.status, PaymentStatus::Pending);
			assert!(entry_of(&wallet, &id).await.is_some());
		}
	}

	/// A fee bump nothing broadcast is dropped when the round it was to replace is promoted — the
	/// counterparty's `splice_locked` for the round arrived as the bump was signed — and the
	/// record is handed back to the promoted round, figures included, with the promotion recorded.
	#[tokio::test]
	async fn promoting_a_round_drops_an_abandoned_bump_and_hands_the_record_back() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let (first_tx, first) = splice_out_round(&wallet, 1, 500_000, 300);
		let (bump_tx, bump) = splice_out_round(&wallet, 2, 500_000, 600);
		let (first_txid, bump_txid) = (first_tx.compute_txid(), bump_tx.compute_txid());
		let id =
			record_broadcast_rounds(&wallet, &first_tx, &[(first_txid, Some(first.clone()))]).await;
		let payment = record_of(&wallet, &id).await.expect("the record exists");
		let first_figures = (payment.amount_msat, payment.fee_paid_msat);
		let candidates = splice_candidates(
			counterparty_node_id,
			channel_id,
			&[(first_txid, Some(first)), (bump_txid, Some(bump))],
		);
		wallet.record_signed_funding(&bump_tx, &candidates).await.unwrap();
		record_unseen_round(&wallet, &bump_tx).await;
		let payment = record_of(&wallet, &id).await.expect("the record exists");
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid, .. } if txid == bump_txid));
		assert_ne!((payment.amount_msat, payment.fee_paid_msat), first_figures);

		wallet
			.resolve_promoted_splice_round(channel_id, first_txid, Some(&[first_txid]))
			.await
			.unwrap();

		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Pending);
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid, .. } if txid == first_txid));
		assert_eq!((payment.amount_msat, payment.fee_paid_msat), first_figures);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert_eq!(entry.candidates().iter().map(|c| c.txid).collect::<Vec<_>>(), vec![first_txid]);
		assert_eq!(entry.locked_rounds(), &[first_txid]);
	}

	/// A zero-conf splice round of ours locked before its transaction confirmed and a later splice
	/// built on it, so at the close the monitor has settled on the later round as the funding and
	/// watches neither. The promotion LDK reported keeps the payment: the round can still confirm,
	/// the later round descending from it. Reporting the promotion again — a replayed
	/// `ChannelReady` — records it once and keeps the payment, and reporting one for a round absent
	/// from every funding payment's record leaves the records as they are and keeps the payment
	/// for the round recorded before.
	#[tokio::test]
	async fn closing_keeps_a_payment_whose_round_locked() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_in_round(&wallet, 1);
		let txid = tx.compute_txid();
		let id = record_broadcast_rounds(&wallet, &tx, &[(txid, Some(contribution))]).await;
		let later_funding_txid = Txid::from_byte_array([0xF1; 32]);
		for locked in [txid, txid, later_funding_txid] {
			wallet
				.resolve_promoted_splice_round(channel_id, locked, Some(&[locked]))
				.await
				.unwrap();
		}
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert_eq!(entry.locked_rounds(), &[txid]);

		wallet
			.resolve_closed_channel_splice_rounds(channel_id, &[later_funding_txid])
			.await
			.unwrap();
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Pending);
		assert!(entry_of(&wallet, &id).await.is_some(), "the entry stays");
	}

	/// A promoted round whose `SpliceNegotiated` event is still unhandled when the channel closes
	/// is not taken back as abandoned: LDK broadcast it as the signatures were exchanged, before it
	/// locked.
	#[tokio::test]
	async fn closing_keeps_a_locked_round_whose_negotiation_event_is_unhandled() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_in_round(&wallet, 1);
		let txid = tx.compute_txid();
		let candidates =
			splice_candidates(counterparty_node_id, channel_id, &[(txid, Some(contribution))]);
		sign_and_observe_round(&wallet, &tx, &candidates).await;
		let id = wallet.find_payment_by_txid(txid).await.unwrap().expect("id");
		wallet.resolve_promoted_splice_round(channel_id, txid, Some(&[txid])).await.unwrap();

		let later_funding_txid = Txid::from_byte_array([0xF1; 32]);
		wallet
			.resolve_closed_channel_splice_rounds(channel_id, &[later_funding_txid])
			.await
			.unwrap();
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Pending);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert!(entry.candidate(txid).is_some_and(|round| round.awaiting_broadcast));
	}

	/// A splice-in round spending output 0 of `test_prevtx(seed)`: the contribution as LDK would
	/// negotiate it, its input its only part, and the transaction carrying it, which also pays a
	/// wallet address so the wallet sees movement. Rounds with distinct seeds have distinct parts,
	/// as a fee bump that had to select other inputs has.
	fn splice_in_round(wallet: &Wallet, seed: u8) -> (Transaction, FundingContribution) {
		let prevtx = test_prevtx(seed);
		let contribution = test_funding_contribution_with_parts(
			300,
			253,
			253,
			std::slice::from_ref(&prevtx),
			&[],
			None,
		);
		(wallet_paying_tx(wallet, seed), contribution)
	}

	/// Both broadcast rounds of ours were discarded while the channel manager still listed the
	/// channel — the monitor's events reached the handler ahead of the channel's close — and an
	/// event for a listed channel only drops the rounds nothing broadcast, so the payment is left.
	/// The close that follows finds no round of ours the monitor watches and fails it.
	#[tokio::test]
	async fn rounds_discarded_while_the_channel_is_listed_fail_at_close() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (first_tx, first) = splice_in_round(&wallet, 1);
		let (bump_tx, bump) = splice_in_round(&wallet, 2);
		let (first_txid, bump_txid) = (first_tx.compute_txid(), bump_tx.compute_txid());
		let rounds = [(first_txid, Some(first)), (bump_txid, Some(bump))];
		let id = record_broadcast_rounds(&wallet, &bump_tx, &rounds).await;
		let funding_txid = Txid::from_byte_array([0xF0; 32]);
		// The listed channel's pending rounds and funding, as LDK still reports them.
		let tracked_rounds = [first_txid, bump_txid, funding_txid];
		for _ in 0..2 {
			wallet.drop_abandoned_splice_rounds(channel_id, &tracked_rounds).await.unwrap();
		}
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Pending);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert_eq!(entry.candidates().len(), 2);

		// At the close the monitor has settled on the funding and watches neither round.
		wallet.resolve_closed_channel_splice_rounds(channel_id, &[funding_txid]).await.unwrap();
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: Some(TransactionType::InteractiveFunding { .. }),
			} if txid == bump_txid
		));
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// The close leaves a payment alone while the monitor watches a round of ours in its record:
	/// the round may yet confirm, and wallet sync or the monitor's `DiscardFunding` resolves it.
	#[tokio::test]
	async fn closing_keeps_a_payment_whose_round_the_monitor_watches() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (first_tx, first) = splice_in_round(&wallet, 1);
		let (bump_tx, bump) = splice_in_round(&wallet, 2);
		let (first_txid, bump_txid) = (first_tx.compute_txid(), bump_tx.compute_txid());
		let rounds = [(first_txid, Some(first)), (bump_txid, Some(bump))];
		let id = record_broadcast_rounds(&wallet, &bump_tx, &rounds).await;
		let funding_txid = Txid::from_byte_array([0xF0; 32]);
		wallet
			.resolve_closed_channel_splice_rounds(channel_id, &[funding_txid, bump_txid])
			.await
			.unwrap();
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Pending);
		let entry = entry_of(&wallet, &id).await.expect("the entry stays");
		assert_eq!(entry.candidates().len(), 2);
	}

	/// The close does not touch a payment that no longer waits on an unconfirmed round: one whose
	/// round confirmed keeps its state, and the entry a graduation cut short left behind is left
	/// to the replayed graduation.
	#[tokio::test]
	async fn closing_leaves_a_confirmed_payment_alone() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_in_round(&wallet, 1);
		let txid = tx.compute_txid();
		let id = record_broadcast_rounds(&wallet, &tx, &[(txid, Some(contribution))]).await;
		let confirmed = ConfirmationStatus::Confirmed {
			block_hash: bitcoin::BlockHash::all_zeros(),
			height: 100,
			timestamp: 1_700_000_000,
		};
		wallet
			.payment_stores
			.payment_store()
			.mutate(&id, |existing| {
				let mut updated = existing?.clone();
				if let PaymentKind::Onchain { status, .. } = &mut updated.kind {
					*status = confirmed;
				}
				updated.status = PaymentStatus::Succeeded;
				Some(updated)
			})
			.await
			.unwrap();
		wallet.resolve_closed_channel_splice_rounds(channel_id, &[]).await.unwrap();
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Succeeded);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { status: ConfirmationStatus::Confirmed { .. }, .. }
		));
		assert!(entry_of(&wallet, &id).await.is_some());
	}

	/// Failing the payment writes the record before it removes the entry; the close replayed after
	/// the removal was lost finds the record failed already and finishes the removal.
	#[tokio::test]
	async fn closing_finishes_a_failure_cut_short() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (tx, contribution) = splice_in_round(&wallet, 1);
		let txid = tx.compute_txid();
		let id = record_broadcast_rounds(&wallet, &tx, &[(txid, Some(contribution))]).await;
		wallet
			.payment_stores
			.payment_store()
			.mutate(&id, |existing| {
				let mut update = PaymentDetailsUpdate::new(id);
				update.status = Some(PaymentStatus::Failed);
				let mut updated = existing?.clone();
				updated.update(update).then_some(updated)
			})
			.await
			.unwrap();
		wallet.resolve_closed_channel_splice_rounds(channel_id, &[]).await.unwrap();
		let payment = record_of(&wallet, &id).await.expect("the record stays");
		assert_eq!(payment.status, PaymentStatus::Failed);
		assert!(entry_of(&wallet, &id).await.is_none());
	}

	/// The close resolves every record of the channel — two splices signed under different
	/// first-candidate ids, as two negotiations from the same coins are — each by the rounds the
	/// monitor watches, which include no round of ours here, so both are failed.
	#[tokio::test]
	async fn closing_resolves_every_record_of_the_channel() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_, channel_id) = test_counterparty_and_channel();
		let (first_tx, contribution) = splice_in_round(&wallet, 1);
		let (second_tx, _) = splice_in_round(&wallet, 2);
		let (first_txid, second_txid) = (first_tx.compute_txid(), second_tx.compute_txid());
		let first_id = record_broadcast_rounds(
			&wallet,
			&first_tx,
			&[(first_txid, Some(contribution.clone()))],
		)
		.await;
		let second_id =
			record_broadcast_rounds(&wallet, &second_tx, &[(second_txid, Some(contribution))])
				.await;
		let funding_txid = Txid::from_byte_array([0xF0; 32]);
		wallet.resolve_closed_channel_splice_rounds(channel_id, &[funding_txid]).await.unwrap();
		for id in [first_id, second_id] {
			let payment = record_of(&wallet, &id).await.expect("the record stays");
			assert_eq!(payment.status, PaymentStatus::Failed);
			assert!(entry_of(&wallet, &id).await.is_none());
		}
	}

	/// The facts a channel would record for a splice candidate: the pre-splice funding output it
	/// spends, the new funding output it creates, and this node's share of it.
	fn splice_candidate_facts(
		txid: Txid, spends: Txid, channel: &Channel, figures: LocalFundingFigures,
	) -> (ChannelTxFacts, ChannelTxFacts) {
		let spent = ChannelTxFacts::new(spends).with_outputs(
			channel,
			None,
			ChannelOutputRole::Funding,
			[0],
		);
		let created =
			ChannelTxFacts::new(txid).with_outputs(channel, None, ChannelOutputRole::Funding, [0]);
		(spent, ChannelTxFacts { local_figures: Some(figures), ..created })
	}

	#[tokio::test]
	async fn a_reported_share_of_a_transaction_outranks_the_wallets_view() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let tx = wallet_paying_tx(&wallet, 4);
		let txid = tx.compute_txid();
		insert_unconfirmed_tx(&wallet, tx.clone());

		let figures = LocalFundingFigures {
			funding_payment_id: PaymentId([31u8; 32]),
			amount_msat: Some(77_000),
			fee_paid_msat: Some(1_100),
			direction: PaymentDirection::Outbound,
		};
		// The wallet reads a shared funding input as wholly this node's, so its view of the
		// transaction is a different one, which is the point of preferring the reported share.
		assert_ne!(
			wallet.onchain_payment_fields(&tx),
			(figures.amount_msat, figures.fee_paid_msat, figures.direction),
		);

		let (spent, created) = splice_candidate_facts(
			txid,
			tx.input[0].previous_output.txid,
			&channel,
			figures.clone(),
		);
		wallet.record_channel_tx_facts(spent).await.unwrap();
		wallet.record_channel_tx_facts(created).await.unwrap();

		let event =
			WalletEvent::TxUnconfirmed { txid, tx: Arc::new(tx.clone()), old_block_time: None };
		wallet.update_payment_store(vec![event]).await.unwrap();

		// The reported share identifies the funding payment the transaction belongs to, so the
		// record is filed under that payment rather than under the transaction's own id.
		assert!(wallet
			.payment_stores
			.payment_store()
			.get(&PaymentId(txid.to_byte_array()))
			.await
			.unwrap()
			.is_none());
		let payment = record_of(&wallet, &figures.funding_payment_id)
			.await
			.expect("wallet sync records the transaction");
		assert_eq!(payment.amount_msat, figures.amount_msat);
		assert_eq!(payment.fee_paid_msat, figures.fee_paid_msat);
		assert_eq!(payment.direction, figures.direction);
		match payment.kind {
			PaymentKind::Onchain {
				tx_type: Some(TransactionType::InteractiveFunding { channels }),
				..
			} => {
				assert_eq!(channels, vec![channel]);
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
	}

	/// Wallet sync first sees a transaction after a restart emptied the facts store's cache, and
	/// the read of its facts fails. A record written from the wallet's view instead, which
	/// misreads a shared funding input as wholly this node's, is wrong until a sync pass writes it
	/// again, and graduation and a later classification change its status and type only: once
	/// classified or settled, its amount and fee are never written again. So the pass fails,
	/// whether the transaction is seen unconfirmed, confirmed or confirmed past the reorg depth,
	/// and the confirmation replayed after a restart records the transaction from its facts.
	#[tokio::test]
	async fn a_settled_record_is_not_written_from_facts_that_cannot_be_read() {
		let fail_store =
			FailSwitchStore::failing_only(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let counterparty_node_id = PublicKey::from_str(
			"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
		)
		.unwrap();
		let channel = Channel { counterparty_node_id, channel_id: ChannelId([7u8; 32]) };
		let figures = LocalFundingFigures {
			funding_payment_id: PaymentId([31u8; 32]),
			amount_msat: Some(77_000),
			fee_paid_msat: Some(1_100),
			direction: PaymentDirection::Outbound,
		};

		// The channel reports the round before the restart. The facts outlive the wallet; the
		// cache of them does not.
		let tx = {
			let wallet = new_test_wallet(Arc::clone(&store), false).await;
			let tx = wallet_paying_tx(&wallet, 4);
			let (spent, created) = splice_candidate_facts(
				tx.compute_txid(),
				tx.input[0].previous_output.txid,
				&channel,
				figures.clone(),
			);
			wallet.record_channel_tx_facts(spent).await.unwrap();
			wallet.record_channel_tx_facts(created).await.unwrap();
			tx
		};
		let txid = tx.compute_txid();
		let wallet = new_test_wallet(Arc::clone(&store), true).await;

		// The wallet takes the transaction in with the chain already past the reorg depth.
		let confirmation_height = 100;
		let tip_height = confirmation_height + ANTI_REORG_DELAY;
		insert_confirmed_tx(&wallet, tx.clone(), confirmation_height);
		{
			let mut locked = wallet.inner.lock().unwrap();
			let block = BlockId {
				height: tip_height,
				hash: bitcoin::BlockHash::from_byte_array([tip_height as u8; 32]),
			};
			let chain = locked.latest_checkpoint().insert(block);
			locked.apply_update(Update { chain: Some(chain), ..Default::default() }).unwrap();
		}
		let unconfirmed =
			|| WalletEvent::TxUnconfirmed { txid, tx: Arc::new(tx.clone()), old_block_time: None };
		let confirmed_at = |height| WalletEvent::TxConfirmed {
			txid,
			tx: Arc::new(tx.clone()),
			block_time: confirmed_block_time(height),
			old_block_time: None,
		};
		let payment_id = PaymentId(txid.to_byte_array());

		fail_store.fail_reads.store(true, Ordering::Release);
		for event in [unconfirmed(), confirmed_at(tip_height), confirmed_at(confirmation_height)] {
			let result = wallet.update_payment_store(vec![event]).await;
			assert!(matches!(result, Err(Error::PersistenceFailed)), "{:?}", result);
			assert!(
				record_of(&wallet, &payment_id).await.is_none(),
				"a record written now would carry the wallet's view of the amount for good",
			);
		}

		// The replay with the reads back records the transaction as the channel reported it,
		// under the funding payment the report identifies.
		fail_store.fail_reads.store(false, Ordering::Release);
		wallet.update_payment_store(vec![confirmed_at(confirmation_height)]).await.unwrap();
		assert!(record_of(&wallet, &payment_id).await.is_none());
		let payment = record_of(&wallet, &figures.funding_payment_id).await.expect("record");
		assert_eq!(payment.status, PaymentStatus::Succeeded);
		assert_eq!(payment.amount_msat, figures.amount_msat);
		assert_eq!(payment.fee_paid_msat, figures.fee_paid_msat);
		assert_eq!(payment.direction, figures.direction);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { tx_type: Some(TransactionType::InteractiveFunding { .. }), .. }
		));
	}

	/// The chain-tip pass classifies only records still pending, and a channel's report can land
	/// after its record graduated: LDK matures a claim's outputs at the tip the claim's record
	/// graduates at. The event handler classifies the record as it records the report.
	#[tokio::test]
	async fn a_graduated_record_is_classified_as_its_facts_arrive() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let counterparty_node_id = PublicKey::from_str(
			"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
		)
		.unwrap();
		let channel_id = ChannelId([7u8; 32]);
		let channel = Channel { counterparty_node_id, channel_id };
		// A claim the channel monitor made is replaceable, which is what tells it apart from a
		// cooperative close paying the wallet directly.
		let mut claim = wallet_paying_tx(&wallet, 4);
		claim.input[0].sequence = Sequence::ENABLE_RBF_NO_LOCKTIME;
		let claim_txid = claim.compute_txid();
		insert_confirmed_tx(&wallet, claim.clone(), 5);

		// Wallet sync records the claim and graduates it before the channel reports it.
		let confirmed = WalletEvent::TxConfirmed {
			txid: claim_txid,
			tx: Arc::new(claim.clone()),
			block_time: confirmed_block_time(5),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![confirmed]).await.unwrap();
		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let graduated = WalletEvent::ChainTipChanged {
			old_tip: block_id(5),
			new_tip: block_id(5 + ANTI_REORG_DELAY - 1),
		};
		wallet.update_payment_store(vec![graduated]).await.unwrap();

		let payment_id = PaymentId(claim_txid.to_byte_array());
		let unclassified =
			record_of(&wallet, &payment_id).await.expect("wallet sync records the transaction");
		assert_eq!(unclassified.status, PaymentStatus::Succeeded);
		assert!(
			matches!(unclassified.kind, PaymentKind::Onchain { tx_type: None, .. }),
			"no channel has reported the transaction yet, so it cannot be classified: {:?}",
			unclassified.kind,
		);

		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(claim_txid).with_outputs(
				&channel,
				None,
				ChannelOutputRole::Direct,
				[0],
			))
			.await
			.unwrap();
		wallet.classify_recorded_transaction(claim_txid).await;

		let classified = record_of(&wallet, &payment_id).await.expect("the record stays");
		assert!(
			matches!(
				classified.kind,
				PaymentKind::Onchain {
					tx_type: Some(TransactionType::Claim { counterparty_node_id: cp, channel_id: ch }),
					..
				} if cp == counterparty_node_id && ch == channel_id
			),
			"the graduated record is classified as the facts arrive: {:?}",
			classified.kind,
		);
	}

	/// A coin of the wallet's and an unconfirmed, replaceable spend of it, plus `foreign_input`
	/// when given, recorded as the wallet's outbound payment with nothing reported about it.
	async fn replaceable_spend(
		wallet: &Wallet, coin_byte: u8, foreign_input: Option<OutPoint>,
	) -> (Transaction, PaymentId) {
		let coin = wallet_paying_tx(wallet, coin_byte);
		let coin_txid = coin.compute_txid();
		insert_confirmed_tx(wallet, coin, 5);

		let spending = |previous_output| bitcoin::TxIn {
			previous_output,
			sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
			..Default::default()
		};
		let mut input = vec![spending(OutPoint { txid: coin_txid, vout: 0 })];
		input.extend(foreign_input.map(spending));
		let spend = Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input,
			output: vec![TxOut {
				value: Amount::from_sat(80_000),
				script_pubkey: bitcoin::ScriptBuf::new_op_return(&[]),
			}],
		};
		let txid = spend.compute_txid();
		insert_unconfirmed_tx(wallet, spend.clone());
		let seen =
			WalletEvent::TxUnconfirmed { txid, tx: Arc::new(spend.clone()), old_block_time: None };
		wallet.update_payment_store(vec![seen]).await.unwrap();

		let payment_id = PaymentId(txid.to_byte_array());
		let recorded = record_of(&wallet, &payment_id).await.unwrap();
		assert_eq!(recorded.direction, PaymentDirection::Outbound);
		assert!(matches!(
			recorded.kind,
			PaymentKind::Onchain { tx_type: None, status: ConfirmationStatus::Unconfirmed, .. }
		));
		(spend, payment_id)
	}

	/// A transaction a channel reported is driven by LDK's funding and close lifecycle, whatever
	/// its payment record says of it: the fee bump refuses it from the facts.
	#[tokio::test]
	async fn an_on_chain_fee_bump_refuses_a_transaction_a_channel_reported() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (spend, payment_id) = replaceable_spend(&wallet, 0x21, None).await;

		let counterparty_node_id = PublicKey::from_str(
			"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
		)
		.unwrap();
		let channel = Channel { counterparty_node_id, channel_id: ChannelId([7u8; 32]) };
		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(spend.compute_txid()).with_outputs(
				&channel,
				Some(crate::UserChannelId(1)),
				ChannelOutputRole::Funding,
				[0],
			))
			.await
			.unwrap();

		assert!(matches!(
			wallet.bump_fee_rbf(payment_id, None, 0).await,
			Err(Error::InvalidPaymentId)
		));
	}

	/// A transaction reaching beyond the wallet's own coins is refused although no channel
	/// reported it or owns an output of it: this node alone cannot re-sign it.
	#[tokio::test]
	async fn an_on_chain_fee_bump_refuses_a_transaction_spending_a_coin_the_wallet_does_not_own() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		wallet.set_channel_liveness(TestLiveness::empty());
		let foreign = OutPoint { txid: Txid::from_byte_array([0x31; 32]), vout: 1 };
		let (_spend, payment_id) = replaceable_spend(&wallet, 0x22, Some(foreign)).await;

		assert!(matches!(
			wallet.bump_fee_rbf(payment_id, None, 0).await,
			Err(Error::InvalidPaymentId)
		));
	}

	/// A fact that cannot be read is no answer about the transaction: the fee bump refuses it
	/// with the error rather than passing it for want of a reason to refuse.
	#[tokio::test]
	async fn an_on_chain_fee_bump_refuses_a_transaction_whose_facts_cannot_be_read() {
		let fail_store =
			FailSwitchStore::failing_only(CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_spend, payment_id) = replaceable_spend(&wallet, 0x23, None).await;

		fail_store.fail_reads.store(true, Ordering::Release);
		let result = wallet.bump_fee_rbf(payment_id, None, 0).await;
		assert!(matches!(result, Err(Error::PersistenceFailed)), "{:?}", result);
	}

	/// The facts store had no room for a channel's report of its funding transaction, so the
	/// transaction is on record as an ordinary outbound payment. The node's channel state still
	/// lists the channel's funding output, and the fee bump refuses the transaction on that
	/// ground.
	#[tokio::test]
	async fn an_on_chain_fee_bump_refuses_a_transaction_whose_output_belongs_to_a_channel() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (spend, payment_id) = replaceable_spend(&wallet, 0x24, None).await;
		let txid = spend.compute_txid();
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };

		// The store was found full before the channel reported its funding, so the report left
		// no record of the transaction.
		wallet.facts_retention.walk_completed(CHANNEL_TX_FACTS_MAX_RECORDS);
		assert_eq!(
			wallet
				.record_channel_tx_facts(ChannelTxFacts::new(txid).with_outputs(
					&channel,
					Some(UserChannelId(1)),
					ChannelOutputRole::Funding,
					[0],
				))
				.await
				.unwrap(),
			FactsRecordOutcome::Incomplete,
		);
		assert!(wallet.channel_tx_facts(&txid).await.is_none());

		wallet.set_channel_liveness(TestLiveness::of(TestChannelState {
			channel_outputs: vec![ChannelOutput {
				channel,
				user_channel_id: Some(UserChannelId(1)),
				role: ChannelOutputRole::Funding,
				txid,
				vout: 0,
			}],
			..Default::default()
		}));

		assert!(matches!(
			wallet.bump_fee_rbf(payment_id, None, 0).await,
			Err(Error::InvalidPaymentId)
		));
	}

	/// The node's channel state lists an output of some transaction other than the one the fee
	/// bump is asked to replace. That is no reason to refuse: the fee bump goes on to attempt
	/// the replacement.
	#[tokio::test]
	async fn an_on_chain_fee_bump_passes_a_transaction_that_funds_no_channel() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_spend, payment_id) = replaceable_spend(&wallet, 0x26, None).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		wallet.set_channel_liveness(TestLiveness::of(TestChannelState {
			channel_outputs: vec![ChannelOutput {
				channel: Channel { counterparty_node_id, channel_id },
				user_channel_id: Some(UserChannelId(1)),
				role: ChannelOutputRole::Funding,
				txid: Txid::from_byte_array([0x36; 32]),
				vout: 0,
			}],
			..Default::default()
		}));

		let result = wallet.bump_fee_rbf(payment_id, None, 0).await;
		assert!(
			!matches!(result, Err(Error::InvalidPaymentId) | Err(Error::WalletOperationFailed)),
			"the replacement itself must be attempted: {:?}",
			result
		);
	}

	/// While the node's channel state cannot be consulted, whether the transaction the fee bump
	/// is asked to replace funds a channel is unknown: the fee bump refuses rather than
	/// proceeding for want of an answer.
	#[tokio::test]
	async fn an_on_chain_fee_bump_refuses_while_the_channel_state_cannot_be_consulted() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (_spend, payment_id) = replaceable_spend(&wallet, 0x25, None).await;
		wallet.set_channel_liveness(TestLiveness::unreachable());

		let result = wallet.bump_fee_rbf(payment_id, None, 0).await;
		assert!(matches!(result, Err(Error::WalletOperationFailed)), "{:?}", result);
	}

	#[tokio::test]
	async fn an_unclassified_transaction_is_classified_once_its_facts_arrive() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let sweep = wallet_paying_tx(&wallet, 3);
		let sweep_txid = sweep.compute_txid();
		let swept = sweep.input[0].previous_output.txid;
		insert_unconfirmed_tx(&wallet, sweep.clone());

		// Wallet sync sees the sweep before the channel gets to report what it resolved.
		let event = WalletEvent::TxUnconfirmed {
			txid: sweep_txid,
			tx: Arc::new(sweep.clone()),
			old_block_time: None,
		};
		wallet.update_payment_store(vec![event]).await.unwrap();

		let payment_id = PaymentId(sweep_txid.to_byte_array());
		let unclassified =
			record_of(&wallet, &payment_id).await.expect("wallet sync records the transaction");
		assert!(
			matches!(unclassified.kind, PaymentKind::Onchain { tx_type: None, .. }),
			"the transaction has no recorded facts yet, so it cannot be classified: {:?}",
			unclassified.kind,
		);

		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(swept).with_outputs(
				&channel,
				None,
				ChannelOutputRole::Spendable,
				[0],
			))
			.await
			.unwrap();

		let block_id =
			|height| BlockId { height, hash: bitcoin::BlockHash::from_byte_array([7u8; 32]) };
		let event = WalletEvent::ChainTipChanged { old_tip: block_id(1), new_tip: block_id(2) };
		wallet.update_payment_store(vec![event]).await.unwrap();

		let classified = record_of(&wallet, &payment_id).await.expect("the record stays");
		match classified.kind {
			PaymentKind::Onchain { tx_type: Some(TransactionType::Sweep { channels }), .. } => {
				assert_eq!(channels, vec![channel]);
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
	}

	/// The funding output a channel reports is what classifies the transaction that opens it; the
	/// report does not have to say so separately.
	#[tokio::test]
	async fn a_funding_transaction_is_classified_by_the_output_it_creates() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let funding = wallet_paying_tx(&wallet, 5);
		let funding_txid = funding.compute_txid();
		insert_unconfirmed_tx(&wallet, funding.clone());

		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(funding_txid).with_outputs(
				&channel,
				None,
				ChannelOutputRole::Funding,
				[0],
			))
			.await
			.unwrap();
		observe_unconfirmed(&wallet, &funding).await;

		let payment = wallet
			.payment_stores
			.payment_store()
			.get(&PaymentId(funding_txid.to_byte_array()))
			.await
			.unwrap()
			.expect("wallet sync records the funding transaction");
		match payment.kind {
			PaymentKind::Onchain {
				tx_type: Some(TransactionType::Funding { channels }), ..
			} => {
				assert_eq!(channels, vec![channel]);
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
	}

	/// One transaction can open several channels, each of which reports only the output that funds
	/// it. The reports of one transaction are kept together, so the payment lists every channel
	/// opened — which a report stating outright what the transaction is could not do, as the second
	/// channel's would contradict the first's.
	#[tokio::test]
	async fn a_batched_funding_lists_every_channel_it_opens() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let first = Channel { counterparty_node_id, channel_id };
		let second = Channel { counterparty_node_id, channel_id: ChannelId([8u8; 32]) };

		let mut funding = wallet_paying_tx(&wallet, 6);
		funding.output.push(funding.output[0].clone());
		let funding_txid = funding.compute_txid();
		insert_unconfirmed_tx(&wallet, funding.clone());

		for (vout, channel) in [(0u32, &first), (1, &second)] {
			wallet
				.record_channel_tx_facts(ChannelTxFacts::new(funding_txid).with_outputs(
					channel,
					None,
					ChannelOutputRole::Funding,
					[vout],
				))
				.await
				.unwrap();
		}
		observe_unconfirmed(&wallet, &funding).await;

		let payment = wallet
			.payment_stores
			.payment_store()
			.get(&PaymentId(funding_txid.to_byte_array()))
			.await
			.unwrap()
			.expect("wallet sync records the funding transaction");
		match payment.kind {
			PaymentKind::Onchain {
				tx_type: Some(TransactionType::Funding { channels }), ..
			} => {
				assert_eq!(channels, vec![first, second]);
			},
			kind => panic!("unexpected kind {:?}", kind),
		}
	}

	/// The node's channel state as a test dictates it: the channels its channel manager lists,
	/// the monitors its chain monitor has, and the outputs its sweeper tracks, for retention; and
	/// its channel outputs, for the startup pass.
	#[derive(Default)]
	struct TestChannelState {
		channels: Vec<ChannelId>,
		monitors: Vec<ChannelId>,
		tracked_outputs: Vec<Option<ChannelId>>,
		channel_outputs: Vec<ChannelOutput>,
	}

	/// A stand-in for the node's channel state. Its contents are set whether or not it can be
	/// consulted; it cannot be while the node is built and while it is torn down.
	struct TestLiveness {
		state: Mutex<TestChannelState>,
		reachable: AtomicBool,
	}

	impl TestLiveness {
		fn of(state: TestChannelState) -> Arc<Self> {
			Arc::new(Self { state: Mutex::new(state), reachable: AtomicBool::new(true) })
		}

		fn empty() -> Arc<Self> {
			Self::of(TestChannelState::default())
		}

		/// Has `state` but does not answer for it until [`Self::reach`] is called.
		fn unreachable_of(state: TestChannelState) -> Arc<Self> {
			Arc::new(Self { state: Mutex::new(state), reachable: AtomicBool::new(false) })
		}

		fn unreachable() -> Arc<Self> {
			Self::unreachable_of(TestChannelState::default())
		}

		fn reach(&self) {
			self.reachable.store(true, Ordering::Release);
		}
	}

	impl ChannelLiveness for TestLiveness {
		fn live_channels(&self) -> Option<HashSet<ChannelId>> {
			if !self.reachable.load(Ordering::Acquire) {
				return None;
			}
			let state = self.state.lock().unwrap();
			Some(live_channels_of(
				state.channels.iter().copied(),
				state.monitors.iter().copied(),
				state.tracked_outputs.iter().copied(),
			))
		}

		fn channel_outputs(&self) -> Option<Vec<ChannelOutput>> {
			if !self.reachable.load(Ordering::Acquire) {
				return None;
			}
			Some(self.state.lock().unwrap().channel_outputs.clone())
		}
	}

	fn block_id_at(height: u32) -> BlockId {
		let mut hash = [0u8; 32];
		hash[..4].copy_from_slice(&height.to_le_bytes());
		BlockId { height, hash: bitcoin::BlockHash::from_byte_array(hash) }
	}

	/// Builds a transaction spending `outpoint` into the wallet.
	pub(crate) fn tx_spending(wallet: &Wallet, outpoint: OutPoint) -> Transaction {
		let script_pubkey = wallet
			.inner
			.lock()
			.unwrap()
			.reveal_next_address(KeychainKind::External)
			.address
			.script_pubkey();
		Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: vec![bitcoin::TxIn { previous_output: outpoint, ..Default::default() }],
			output: vec![TxOut { value: Amount::from_sat(90_000), script_pubkey }],
		}
	}

	/// A wallet that recorded a channel's funding transaction and has since seen that funding
	/// spent by a transaction confirmed at height 10, which no pending payment refers to.
	/// Everything but the node's channel state and the chain tip is then in the state that lets
	/// the recorded facts go.
	async fn wallet_with_a_spent_funding(
		store: Arc<DynStore>, channel: &Channel,
	) -> (Arc<Wallet>, Txid) {
		let wallet = new_test_wallet(store, false).await;
		let funding_txid = Txid::from_byte_array([41u8; 32]);
		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(funding_txid).with_outputs(
				channel,
				None,
				ChannelOutputRole::Funding,
				[0],
			))
			.await
			.unwrap();
		let close = tx_spending(&wallet, OutPoint { txid: funding_txid, vout: 0 });
		insert_confirmed_tx(&wallet, close, 10);
		(wallet, funding_txid)
	}

	/// Moves the wallet's chain tip to `height` without running the chain tip pass.
	pub(crate) fn set_chain_tip(wallet: &Wallet, height: u32) {
		let mut locked = wallet.inner.lock().unwrap();
		let chain = locked.latest_checkpoint().insert(block_id_at(height));
		locked.apply_update(Update { chain: Some(chain), ..Default::default() }).unwrap();
	}

	/// Runs the chain tip pass at `height`, which is where recorded facts are dropped.
	async fn chain_tip_changed(wallet: &Wallet, height: u32) {
		set_chain_tip(wallet, height);
		let event = WalletEvent::ChainTipChanged {
			old_tip: block_id_at(height - 1),
			new_tip: block_id_at(height),
		};
		wallet.update_payment_store(vec![event]).await.unwrap();
	}

	/// A chain tip far enough past both the age cap and the burial of the spend above.
	const LONG_AFTER: u32 = 100_000;

	#[tokio::test]
	async fn startup_records_the_channel_outputs_not_reported_by_a_producer() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let open = Channel { counterparty_node_id, channel_id };
		let closed = Channel { counterparty_node_id, channel_id: ChannelId([8u8; 32]) };
		let open_funding_txid = Txid::from_byte_array([41u8; 32]);
		let closed_funding_txid = Txid::from_byte_array([42u8; 32]);
		let resolved_txid = Txid::from_byte_array([43u8; 32]);

		// The open channel's funding was reported when the channel was opened, as every
		// channel's is on a node that recorded facts all along.
		let reported = ChannelTxFacts::new(open_funding_txid).with_outputs(
			&open,
			Some(UserChannelId(7)),
			ChannelOutputRole::Funding,
			[0],
		);
		wallet.record_channel_tx_facts(reported).await.unwrap();
		let reported = wallet.channel_tx_facts(&open_funding_txid).await.expect("reported");
		// The pass runs at a later tip, at which a rewrite of the report would re-date it.
		set_chain_tip(&wallet, reported.recorded_at_height + 7);

		let funding = |channel: &Channel, user_channel_id, txid, vout| ChannelOutput {
			channel: channel.clone(),
			user_channel_id,
			role: ChannelOutputRole::Funding,
			txid,
			vout,
		};
		wallet.set_channel_liveness(TestLiveness::of(TestChannelState {
			channel_outputs: vec![
				// The open channel, listed by the channel manager and by its monitor.
				funding(&open, Some(UserChannelId(7)), open_funding_txid, 0),
				funding(&open, None, open_funding_txid, 0),
				// A channel closed before this node recorded facts, which only its monitor still
				// watches, and an output it resolved to this node that the sweeper tracks.
				funding(&closed, None, closed_funding_txid, 1),
				ChannelOutput {
					channel: closed.clone(),
					user_channel_id: None,
					role: ChannelOutputRole::Spendable,
					txid: resolved_txid,
					vout: 2,
				},
			],
			..Default::default()
		}));

		wallet.record_channel_outputs().await;

		let open_facts = wallet.channel_tx_facts(&open_funding_txid).await.expect("kept");
		assert_eq!(open_facts, reported, "what was reported stays as it was, dated as it was");
		let closed_facts =
			wallet.channel_tx_facts(&closed_funding_txid).await.expect("recorded at startup");
		assert_eq!(closed_facts.recorded_at_height, reported.recorded_at_height + 7);
		assert_eq!(
			closed_facts.outputs,
			vec![ChannelOutputFact {
				vout: 1,
				role: ChannelOutputRole::Funding,
				counterparty_node_id,
				channel_id: closed.channel_id,
				user_channel_id: None,
			}]
		);
		let resolved_facts =
			wallet.channel_tx_facts(&resolved_txid).await.expect("recorded at startup");
		assert_eq!(
			resolved_facts
				.outputs
				.iter()
				.map(|output| (output.vout, output.role))
				.collect::<Vec<_>>(),
			vec![(2, ChannelOutputRole::Spendable)]
		);

		// Which is what lets the wallet say what the closed channel's closing transaction is.
		let close = tx_spending(&wallet, OutPoint { txid: closed_funding_txid, vout: 1 });
		assert_eq!(
			wallet.tx_provenance(close.compute_txid(), &close).await.classify(&close),
			Some(TransactionType::CooperativeClose {
				counterparty_node_id,
				channel_id: closed.channel_id,
			})
		);
	}

	/// The channel state has an output not reported by a producer, but cannot be consulted: nothing
	/// is recorded, and the output is recorded by the pass once the state can be.
	#[tokio::test]
	async fn startup_records_nothing_while_the_channel_state_is_unreachable() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let funding_txid = Txid::from_byte_array([44u8; 32]);
		let liveness = TestLiveness::unreachable_of(TestChannelState {
			channel_outputs: vec![ChannelOutput {
				channel: Channel { counterparty_node_id, channel_id },
				user_channel_id: None,
				role: ChannelOutputRole::Funding,
				txid: funding_txid,
				vout: 0,
			}],
			..Default::default()
		});
		wallet.set_channel_liveness(liveness.clone());

		wallet.record_channel_outputs().await;

		let keys = store
			.list_async(
				CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE,
				CHANNEL_TX_FACTS_PERSISTENCE_SECONDARY_NAMESPACE,
			)
			.await
			.unwrap();
		assert!(keys.is_empty(), "the state was not consulted");

		liveness.reach();
		wallet.record_channel_outputs().await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_some());
	}

	#[tokio::test]
	async fn the_facts_of_a_resolved_channel_are_reclaimed() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let (wallet, funding_txid) =
			wallet_with_a_spent_funding(Arc::clone(&store), &channel).await;
		wallet.set_channel_liveness(TestLiveness::empty());

		chain_tip_changed(&wallet, LONG_AFTER).await;

		assert!(
			wallet.channel_tx_facts(&funding_txid).await.is_none(),
			"the channel is no longer live and its funding is long spent",
		);
		// The walk went all the way round, so the store's size is known from here on.
		assert_eq!(wallet.facts_retention.counted(), Some(0));
	}

	#[tokio::test]
	async fn the_facts_of_a_live_channel_are_kept() {
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };

		let live_channel_states = [
			(
				"the channel manager lists it",
				TestChannelState { channels: vec![channel_id], ..Default::default() },
			),
			(
				"the chain monitor still has a monitor for it",
				TestChannelState { monitors: vec![channel_id], ..Default::default() },
			),
			(
				"the sweeper tracks an output of it",
				TestChannelState { tracked_outputs: vec![Some(channel_id)], ..Default::default() },
			),
		];

		for (why, state) in live_channel_states {
			let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
			let (wallet, funding_txid) =
				wallet_with_a_spent_funding(Arc::clone(&store), &channel).await;
			wallet.set_channel_liveness(TestLiveness::of(state));

			chain_tip_changed(&wallet, LONG_AFTER).await;

			assert!(
				wallet.channel_tx_facts(&funding_txid).await.is_some(),
				"the facts are still needed: {}",
				why,
			);
		}
	}

	#[tokio::test]
	async fn nothing_is_dropped_while_the_nodes_channels_cannot_be_consulted() {
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };

		// Before the node's channel state is handed over, which is how the wallet starts out.
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (wallet, funding_txid) =
			wallet_with_a_spent_funding(Arc::clone(&store), &channel).await;
		chain_tip_changed(&wallet, LONG_AFTER).await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_some());

		// And once it can no longer be reached, as while the node is torn down.
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (wallet, funding_txid) =
			wallet_with_a_spent_funding(Arc::clone(&store), &channel).await;
		wallet.set_channel_liveness(TestLiveness::unreachable());
		chain_tip_changed(&wallet, LONG_AFTER).await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_some());
	}

	#[tokio::test]
	async fn the_facts_of_a_channel_are_kept_until_the_age_cap() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let (wallet, funding_txid) =
			wallet_with_a_spent_funding(Arc::clone(&store), &channel).await;
		wallet.set_channel_liveness(TestLiveness::empty());

		// The facts were recorded at height 0, before the spend moved the wallet's tip.
		chain_tip_changed(&wallet, CHANNEL_TX_FACTS_RETENTION_BLOCKS - 1).await;
		assert!(
			wallet.channel_tx_facts(&funding_txid).await.is_some(),
			"a block short of the cap is short of it",
		);

		chain_tip_changed(&wallet, CHANNEL_TX_FACTS_RETENTION_BLOCKS).await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_none());
	}

	/// A wallet that recorded a channel's funding transaction and has seen no spend of it.
	async fn wallet_with_an_unspent_funding(
		store: Arc<DynStore>, channel: &Channel,
	) -> (Arc<Wallet>, Txid) {
		let wallet = new_test_wallet(store, false).await;
		let funding_txid = Txid::from_byte_array([43u8; 32]);
		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(funding_txid).with_outputs(
				channel,
				None,
				ChannelOutputRole::Funding,
				[0],
			))
			.await
			.unwrap();
		(wallet, funding_txid)
	}

	/// A commitment transaction that pays none of the wallet's scripts never enters the wallet's
	/// graph, so the funding it spent looks unspent to the wallet for good. Once the channel is
	/// no longer live, the facts will never get a transaction to classify.
	#[tokio::test]
	async fn the_facts_of_a_funding_spent_outside_the_wallets_view_are_dropped() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let (wallet, funding_txid) =
			wallet_with_an_unspent_funding(Arc::clone(&store), &channel).await;

		// While the chain monitor still watches the channel, the channel may yet produce a
		// transaction to classify.
		let liveness =
			TestLiveness::of(TestChannelState { monitors: vec![channel_id], ..Default::default() });
		wallet.set_channel_liveness(liveness.clone());
		chain_tip_changed(&wallet, LONG_AFTER).await;
		assert!(
			wallet.channel_tx_facts(&funding_txid).await.is_some(),
			"the channel is still live",
		);

		*liveness.state.lock().unwrap() = TestChannelState::default();
		chain_tip_changed(&wallet, LONG_AFTER + 1).await;
		assert!(
			wallet.channel_tx_facts(&funding_txid).await.is_none(),
			"the wallet never saw a spend to classify and the channel cannot produce one",
		);
	}

	#[tokio::test]
	async fn the_facts_of_a_funding_whose_spend_is_still_shallow_are_kept() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let (wallet, funding_txid) =
			wallet_with_an_unspent_funding(Arc::clone(&store), &channel).await;
		wallet.set_channel_liveness(TestLiveness::empty());

		// A spend that has yet to be buried twice over may still be reorganized out.
		let close = tx_spending(&wallet, OutPoint { txid: funding_txid, vout: 0 });
		insert_confirmed_tx(&wallet, close, LONG_AFTER - 2 * ANTI_REORG_DELAY + 1);
		chain_tip_changed(&wallet, LONG_AFTER).await;
		assert!(
			wallet.channel_tx_facts(&funding_txid).await.is_some(),
			"a block short of twice the reorg delay is short of it",
		);

		chain_tip_changed(&wallet, LONG_AFTER + 1).await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_none());
	}

	#[tokio::test]
	async fn the_facts_of_a_funding_whose_spender_is_still_pending_are_kept() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let (wallet, funding_txid) =
			wallet_with_a_spent_funding(Arc::clone(&store), &channel).await;
		wallet.set_channel_liveness(TestLiveness::empty());

		// The spend is long buried, but its payment is still pending: the facts of what it
		// spends are kept for as long as the payment tracker refers to it, whatever its record
		// already says of it.
		let close_txid = {
			let locked = wallet.inner.lock().unwrap();
			*locked
				.tx_graph()
				.outspends(OutPoint { txid: funding_txid, vout: 0 })
				.iter()
				.next()
				.expect("the funding is spent")
		};
		let id = PaymentId([46u8; 32]);
		let entry = entry_for(&funding_payment(id, close_txid, PaymentStatus::Pending), Vec::new());
		wallet.payment_stores.payment_tracker().insert(entry).await.unwrap();

		chain_tip_changed(&wallet, LONG_AFTER).await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_some());

		wallet.payment_stores.payment_tracker().remove(&id).await.unwrap();
		chain_tip_changed(&wallet, LONG_AFTER + 1).await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_none());
	}

	#[tokio::test]
	async fn the_facts_a_pending_payment_still_needs_are_kept() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let (wallet, funding_txid) =
			wallet_with_a_spent_funding(Arc::clone(&store), &channel).await;
		wallet.set_channel_liveness(TestLiveness::empty());

		// A pending record listing the funding transaction among its candidates: its
		// classification can still be written, and these facts are what would write it.
		let id = PaymentId([44u8; 32]);
		let mut entry = entry_for(
			&funding_payment(id, Txid::from_byte_array([45u8; 32]), PaymentStatus::Pending),
			Vec::new(),
		);
		entry.funding.get_or_insert_with(Default::default).rounds = vec![FundingTxCandidate {
			txid: funding_txid,
			amount_msat: Some(1_000),
			fee_paid_msat: Some(10),
			awaiting_broadcast: false,
		}];
		wallet.payment_stores.payment_tracker().insert(entry).await.unwrap();

		chain_tip_changed(&wallet, LONG_AFTER).await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_some());

		// Once the payment is no longer pending, nothing refers to the transaction anymore.
		wallet.payment_stores.payment_tracker().remove(&id).await.unwrap();
		chain_tip_changed(&wallet, LONG_AFTER + 1).await;
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_none());
	}

	#[tokio::test]
	async fn a_record_a_producer_changed_since_the_check_is_not_dropped() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };
		let (wallet, funding_txid) =
			wallet_with_a_spent_funding(Arc::clone(&store), &channel).await;

		let evaluated = wallet.channel_tx_facts(&funding_txid).await.expect("recorded above");

		// A producer reports a further output of the same transaction between the decision and
		// the removal — the way a channel comes back into play for a record the pass already
		// found disposable, since whatever makes it live again reports what it resolved.
		let reopened = Channel { counterparty_node_id, channel_id: ChannelId([9u8; 32]) };
		wallet
			.record_channel_tx_facts(ChannelTxFacts::new(funding_txid).with_outputs(
				&reopened,
				None,
				ChannelOutputRole::Spendable,
				[1],
			))
			.await
			.unwrap();

		assert!(!wallet.drop_recorded_facts(evaluated).await.unwrap());
		let kept = wallet.channel_tx_facts(&funding_txid).await.expect("the record stays");
		assert_eq!(kept.outputs.len(), 2);
	}

	#[tokio::test]
	async fn a_full_store_leaves_a_new_transaction_undescribed() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };

		let admitted = Txid::from_byte_array([46u8; 32]);
		assert_eq!(
			wallet
				.record_channel_tx_facts(ChannelTxFacts::new(admitted).with_outputs(
					&channel,
					None,
					ChannelOutputRole::Funding,
					[0],
				))
				.await
				.unwrap(),
			FactsRecordOutcome::Recorded,
		);

		// A walk of the store found it as full as it may get.
		wallet.facts_retention.walk_completed(CHANNEL_TX_FACTS_MAX_RECORDS);

		// What the node already took on is still kept up to date...
		assert_eq!(
			wallet
				.record_channel_tx_facts(ChannelTxFacts::new(admitted).with_outputs(
					&channel,
					None,
					ChannelOutputRole::Anchor,
					[1],
				))
				.await
				.unwrap(),
			FactsRecordOutcome::Recorded,
		);
		let kept = wallet.channel_tx_facts(&admitted).await.expect("the record stays");
		assert_eq!(kept.outputs.len(), 2);

		// ...while a transaction without a record in the store is refused, and said to be refused.
		let refused = Txid::from_byte_array([47u8; 32]);
		assert_eq!(
			wallet
				.record_channel_tx_facts(ChannelTxFacts::new(refused).with_outputs(
					&channel,
					None,
					ChannelOutputRole::Funding,
					[0],
				))
				.await
				.unwrap(),
			FactsRecordOutcome::Incomplete,
		);
		assert!(wallet.channel_tx_facts(&refused).await.is_none());

		// The cost of the refusal is a transaction reported without a classification, rather
		// than one reported as something it may not be.
		let close = tx_spending(&wallet, OutPoint { txid: refused, vout: 0 });
		let close_txid = close.compute_txid();
		insert_unconfirmed_tx(&wallet, close.clone());
		wallet
			.update_payment_store(vec![WalletEvent::TxUnconfirmed {
				txid: close_txid,
				tx: Arc::new(close),
				old_block_time: None,
			}])
			.await
			.unwrap();
		let payment = wallet
			.payment_stores
			.payment_store()
			.get(&PaymentId(close_txid.to_byte_array()))
			.await
			.unwrap()
			.expect("wallet sync records the transaction");
		assert!(
			matches!(payment.kind, PaymentKind::Onchain { tx_type: None, .. }),
			"unexpected kind {:?}",
			payment.kind,
		);
	}

	/// The funding transaction this node builds for a channel it opens is described however full
	/// the store is. The number of records the store admits bounds what a counterparty drives; a
	/// channel this node chose to fund is admitted beside them, because without the funding
	/// output on record the funding transaction and every transaction spending it, the channel's
	/// close among them, is reported without a classification.
	#[tokio::test]
	async fn a_full_store_still_describes_a_funding_this_node_builds() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let (counterparty_node_id, channel_id) = test_counterparty_and_channel();
		let channel = Channel { counterparty_node_id, channel_id };

		// The store contains as many records as it may, so a transaction a capped producer
		// reports on is refused room.
		wallet.facts_retention.walk_completed(CHANNEL_TX_FACTS_MAX_RECORDS);
		assert_eq!(
			wallet
				.record_channel_tx_facts(ChannelTxFacts::new(Txid::from_byte_array([48u8; 32])))
				.await
				.unwrap(),
			FactsRecordOutcome::Incomplete,
		);

		let funding_txid = Txid::from_byte_array([49u8; 32]);
		assert_eq!(
			wallet
				.record_own_funding_tx_facts(ChannelTxFacts::new(funding_txid).with_outputs(
					&channel,
					None,
					ChannelOutputRole::Funding,
					[0],
				))
				.await
				.unwrap(),
			FactsRecordOutcome::Recorded,
			"a funding this node builds is described however full the store is",
		);
		assert!(wallet.channel_tx_facts(&funding_txid).await.is_some());

		// A close spending the funding output is classified from the record.
		let close = tx_spending(&wallet, OutPoint { txid: funding_txid, vout: 0 });
		let close_txid = close.compute_txid();
		insert_unconfirmed_tx(&wallet, close.clone());
		wallet
			.update_payment_store(vec![WalletEvent::TxUnconfirmed {
				txid: close_txid,
				tx: Arc::new(close),
				old_block_time: None,
			}])
			.await
			.unwrap();
		let payment = wallet
			.payment_stores
			.payment_store()
			.get(&PaymentId(close_txid.to_byte_array()))
			.await
			.unwrap()
			.expect("wallet sync records the transaction");
		assert!(
			matches!(
				payment.kind,
				PaymentKind::Onchain {
					tx_type: Some(TransactionType::CooperativeClose { .. }),
					..
				}
			),
			"unexpected kind {:?}",
			payment.kind,
		);
	}

	#[tokio::test]
	async fn a_payment_that_already_advanced_gets_no_pending_entry() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;

		let id = PaymentId([23u8; 32]);
		let txid = Txid::from_byte_array([24u8; 32]);
		// Wallet sync confirmed the payment through `ANTI_REORG_DELAY` before a writer with a
		// `Pending` copy read earlier got to the payment tracker: the payment graduated, so no entry
		// belongs there.
		wallet
			.payment_stores
			.payment_store()
			.insert(funding_payment(id, txid, PaymentStatus::Succeeded))
			.await
			.unwrap();

		let stores = wallet.payment_stores.lock().await;
		wallet
			.upsert_tracked_payment(
				&stores,
				funding_payment(id, txid, PaymentStatus::Pending),
				Vec::new(),
			)
			.await
			.unwrap();
		drop(stores);

		assert!(entry_of(&wallet, &id).await.is_none());
	}

	#[tokio::test]
	async fn reserved_internal_address_is_skipped_until_released() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;

		// Handing out an address does not by itself make it used, so it is handed out again.
		let address = wallet.next_unused_internal_address().await.unwrap();
		assert_eq!(wallet.next_unused_internal_address().await.unwrap(), address);

		// Reserving it does, so other change-address consumers move on to the next one.
		let reserved = wallet.reserve_internal_address().await.unwrap();
		assert_eq!(reserved, address);
		let next = wallet.next_unused_internal_address().await.unwrap();
		assert_ne!(next, reserved);

		// Releasing the output paying it frees it again.
		let output = TxOut { value: Amount::ZERO, script_pubkey: reserved.script_pubkey() };
		wallet.release_outputs(vec![output]).await.unwrap();
		assert_eq!(wallet.next_unused_internal_address().await.unwrap(), reserved);
	}

	#[tokio::test]
	async fn confirmed_funding_inputs_exclude_unconfirmed_outputs() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let (confirmed_tx, unconfirmed_tx, block_id) = {
			let mut locked_wallet = wallet.inner.lock().unwrap();
			let mut pay_to_wallet = |value_sats| Transaction {
				version: bitcoin::transaction::Version::TWO,
				lock_time: LockTime::ZERO,
				input: Vec::new(),
				output: vec![TxOut {
					value: Amount::from_sat(value_sats),
					script_pubkey: locked_wallet
						.reveal_next_address(KeychainKind::External)
						.address
						.script_pubkey(),
				}],
			};
			let confirmed_tx = pay_to_wallet(200_000);
			let unconfirmed_tx = pay_to_wallet(100_000);
			let block_id = BlockId {
				height: locked_wallet.latest_checkpoint().height() + 1,
				hash: bitcoin::BlockHash::from_byte_array([42; 32]),
			};
			(confirmed_tx, unconfirmed_tx, block_id)
		};
		let confirmed_txid = confirmed_tx.compute_txid();
		let mut tx_update = TxUpdate::default();
		tx_update.txs = vec![Arc::new(confirmed_tx), Arc::new(unconfirmed_tx.clone())];
		tx_update.anchors =
			[(ConfirmationBlockTime { block_id, confirmation_time: 1 }, confirmed_txid)].into();
		tx_update.seen_ats = [(unconfirmed_tx.compute_txid(), 1)].into();
		let chain = CheckPoint::from_block_ids([
			wallet.inner.lock().unwrap().latest_checkpoint().block_id(),
			block_id,
		])
		.unwrap();
		wallet
			.apply_update(Update { tx_update, chain: Some(chain), ..Default::default() })
			.await
			.unwrap();

		// Both outputs count towards the balance, but only the confirmed one is usable as a
		// funding input.
		assert_eq!(wallet.inner.lock().unwrap().balance().total(), Amount::from_sat(300_000));
		let inputs = wallet.list_confirmed_funding_inputs().unwrap();
		assert_eq!(inputs.len(), 1);
		assert_eq!(inputs[0].outpoint(), OutPoint { txid: confirmed_txid, vout: 0 });
		assert_eq!(inputs[0].output().value, Amount::from_sat(200_000));
	}

	/// Records `txid` as the transaction of a pending send of this node.
	async fn record_pending_send(wallet: &Wallet, txid: Txid) {
		let payment = PaymentDetails::new(
			PaymentId(txid.to_byte_array()),
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Unconfirmed, tx_type: None },
			Some(89_000_000),
			Some(1_000_000),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		wallet.payment_stores.payment_store().insert(payment.clone()).await.unwrap();
		wallet
			.payment_stores
			.payment_tracker()
			.insert(entry_for(&payment, Vec::new()))
			.await
			.unwrap();
	}

	/// Lets a wallet sync report `txid` as gone from the chain source's mempool.
	async fn sync_evicting(wallet: &Wallet, txid: Txid, evicted_at: u64) {
		let mut tx_update = bdk_chain::TxUpdate::default();
		tx_update.evicted_ats = [(txid, evicted_at)].into();
		wallet.apply_update(Update { tx_update, ..Default::default() }).await.unwrap();
	}

	fn is_in_wallet_view(wallet: &Wallet, txid: Txid) -> bool {
		wallet.inner.lock().unwrap().get_tx(txid).is_some()
	}

	/// A chain source that has yet to see a send the node just made reports it as gone, which
	/// must not free the send's inputs for another spend.
	#[tokio::test]
	async fn a_sync_evicting_a_pending_send_returns_it_to_the_wallet() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let coin = wallet_paying_tx(&wallet, 1);
		let other_coin = wallet_paying_tx(&wallet, 2);
		let send = tx_spending(&wallet, OutPoint::new(coin.compute_txid(), 0));
		let unrelated = tx_spending(&wallet, OutPoint::new(other_coin.compute_txid(), 0));
		insert_confirmed_tx(&wallet, coin, 1);
		insert_confirmed_tx(&wallet, other_coin, 2);
		insert_unconfirmed_tx(&wallet, send.clone());
		insert_unconfirmed_tx(&wallet, unrelated.clone());
		record_pending_send(&wallet, send.compute_txid()).await;

		sync_evicting(&wallet, send.compute_txid(), 101).await;
		sync_evicting(&wallet, unrelated.compute_txid(), 101).await;

		assert!(is_in_wallet_view(&wallet, send.compute_txid()));
		assert!(!is_in_wallet_view(&wallet, unrelated.compute_txid()));
	}

	/// A send spending the change of another returns with it, whichever of the two is looked at
	/// first.
	#[tokio::test]
	async fn evicted_sends_return_along_with_the_sends_they_spend() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let coin = wallet_paying_tx(&wallet, 1);
		let parent = tx_spending(&wallet, OutPoint::new(coin.compute_txid(), 0));
		let child = tx_spending(&wallet, OutPoint::new(parent.compute_txid(), 0));
		let (parent_txid, child_txid) = (parent.compute_txid(), child.compute_txid());
		insert_confirmed_tx(&wallet, coin, 1);
		insert_unconfirmed_tx(&wallet, parent);
		insert_unconfirmed_tx(&wallet, child);
		evict_tx(&wallet, parent_txid);
		evict_tx(&wallet, child_txid);
		assert!(!is_in_wallet_view(&wallet, parent_txid));

		Wallet::restore_evicted_sends(
			&mut wallet.inner.lock().unwrap(),
			&[(child_txid, Vec::new()), (parent_txid, Vec::new())],
		);

		assert!(is_in_wallet_view(&wallet, parent_txid));
		assert!(is_in_wallet_view(&wallet, child_txid));
	}

	/// Returning an evicted send must not overrule what the chain source reported about other
	/// transactions: neither one the send conflicts with, nor the replacement of its parent.
	#[tokio::test]
	async fn an_evicted_send_does_not_return_over_other_transactions() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let coin = wallet_paying_tx(&wallet, 1);
		let parent = tx_spending(&wallet, OutPoint::new(coin.compute_txid(), 0));
		let mut parent_replacement = parent.clone();
		parent_replacement.output[0].value = Amount::from_sat(89_000);
		let child = tx_spending(&wallet, OutPoint::new(parent.compute_txid(), 0));
		insert_confirmed_tx(&wallet, coin, 1);
		apply_unconfirmed_txs(
			&wallet,
			[(parent.clone(), 100), (child.clone(), 100), (parent_replacement.clone(), 101)],
		);
		for tx in [&parent, &child] {
			record_pending_send(&wallet, tx.compute_txid()).await;
		}
		assert!(!is_in_wallet_view(&wallet, parent.compute_txid()));
		assert!(!is_in_wallet_view(&wallet, child.compute_txid()));

		sync_evicting(&wallet, child.compute_txid(), 102).await;

		assert!(is_in_wallet_view(&wallet, parent_replacement.compute_txid()));
		assert!(!is_in_wallet_view(&wallet, parent.compute_txid()));
		assert!(!is_in_wallet_view(&wallet, child.compute_txid()));
	}

	/// A payment record without its transaction in the wallet could neither be bumped nor would a
	/// sync ever resolve it, whereas a transaction without a record is evicted by the next sync.
	#[tokio::test]
	async fn a_crash_during_a_send_leaves_no_payment_without_its_transaction() {
		let snapshot_store = SnapshotStore::new();
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(snapshot_store.clone()));
		let wallet = new_test_wallet(store, false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);
		let baseline = snapshot_store.snapshots.lock().unwrap().len();

		let address = bitcoin::Address::p2wpkh(
			&bitcoin::CompressedPublicKey::from_slice(&[2; 33]).unwrap(),
			Network::Regtest,
		);
		let amount = OnchainSendAmount::ExactRetainingReserve {
			amount_sats: 50_000,
			cur_anchor_reserve_sats: 0,
		};
		let fee_rate = Some(FeeRate::from_sat_per_kwu(500));
		let txid = wallet.send_to_address(&address, amount, fee_rate).await.unwrap();

		let snapshots = snapshot_store.snapshots.lock().unwrap().clone();
		assert!(snapshots.len() > baseline);
		let mut recorded_at_some_point = false;
		for snapshot in snapshots.into_iter().skip(baseline) {
			let is_recorded = snapshot.keys().any(|(primary_namespace, _, _)| {
				primary_namespace == PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE
					|| primary_namespace == ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE
			});
			recorded_at_some_point |= is_recorded;
			let store: Arc<DynStore> =
				Arc::new(DynStoreWrapper(SnapshotStore::from_contents(snapshot)));
			let wallet = new_test_wallet(store, true).await;
			assert!(
				!is_recorded || is_in_wallet_view(&wallet, txid),
				"a crash point holds the payment record of a transaction the wallet lacks"
			);
		}
		assert!(recorded_at_some_point);
	}

	/// A chain source that has yet to see a fee bump still reports the transaction it replaced.
	/// That must not take the wallet and the payment back to the replaced transaction.
	#[tokio::test]
	async fn an_evicted_fee_bump_returns_over_the_transaction_it_replaced() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let coin = wallet_paying_tx(&wallet, 1);
		let original = tx_spending(&wallet, OutPoint::new(coin.compute_txid(), 0));
		let mut bump = original.clone();
		bump.output[0].value = Amount::from_sat(89_000);
		let (original_txid, bump_txid) = (original.compute_txid(), bump.compute_txid());
		insert_confirmed_tx(&wallet, coin, 1);
		apply_unconfirmed_txs(&wallet, [(original, 100), (bump, 101)]);
		let payment_id = PaymentId(original_txid.to_byte_array());
		let payment = PaymentDetails::new(
			payment_id,
			PaymentKind::Onchain {
				txid: bump_txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: None,
			},
			Some(89_000_000),
			Some(2_000_000),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		wallet.payment_stores.payment_store().insert(payment.clone()).await.unwrap();
		wallet
			.payment_stores
			.payment_tracker()
			.insert(entry_for(&payment, vec![original_txid]))
			.await
			.unwrap();

		let mut tx_update = bdk_chain::TxUpdate::default();
		tx_update.seen_ats = [(original_txid, 102)].into();
		tx_update.evicted_ats = [(bump_txid, 102)].into();
		wallet.apply_update(Update { tx_update, ..Default::default() }).await.unwrap();

		assert!(is_in_wallet_view(&wallet, bump_txid));
		assert!(!is_in_wallet_view(&wallet, original_txid));
		let entry = wallet.payment_stores.tracked_payment(&payment_id).await.unwrap().unwrap();
		assert_eq!(entry.txid, Some(onchain_txid(&payment)));
	}

	/// A fee bump cannot return over the transaction it replaced once that one confirmed, and
	/// the sync finding it confirmed must still come back.
	#[tokio::test]
	async fn an_evicted_fee_bump_does_not_return_over_a_confirmed_transaction() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let coin = wallet_paying_tx(&wallet, 1);
		let original = tx_spending(&wallet, OutPoint::new(coin.compute_txid(), 0));
		let mut bump = original.clone();
		bump.output[0].value = Amount::from_sat(89_000);
		let (original_txid, bump_txid) = (original.compute_txid(), bump.compute_txid());
		insert_confirmed_tx(&wallet, coin, 1);
		apply_unconfirmed_txs(&wallet, [(original.clone(), 100), (bump, 101)]);
		let payment = PaymentDetails::new(
			PaymentId(original_txid.to_byte_array()),
			PaymentKind::Onchain {
				txid: bump_txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: None,
			},
			Some(89_000_000),
			Some(2_000_000),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		wallet.payment_stores.payment_store().insert(payment.clone()).await.unwrap();
		wallet
			.payment_stores
			.payment_tracker()
			.insert(entry_for(&payment, vec![original_txid]))
			.await
			.unwrap();

		insert_confirmed_tx(&wallet, original, 2);
		sync_evicting(&wallet, bump_txid, 102).await;

		assert!(is_in_wallet_view(&wallet, original_txid));
		assert!(!is_in_wallet_view(&wallet, bump_txid));
	}

	/// A second bump must add the replaced txid to the tracker entry's `conflicting_txids`.
	/// The payment id is derived from the first txid and the payment's txid is the newest one,
	/// so wallet sync's `TxReplaced` event for an earlier replacement resolves the payment
	/// only through that list. Without it, the event finds no payment and is skipped.
	#[allow(deprecated)]
	#[tokio::test]
	async fn bump_fee_rbf_keeps_replaced_txid_mapped() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		wallet.set_channel_liveness(TestLiveness::empty());

		// A confirmed output funds the wallet...
		{
			let mut locked_wallet = wallet.inner.lock().unwrap();
			let funding_tx = Transaction {
				version: bitcoin::transaction::Version::TWO,
				lock_time: LockTime::ZERO,
				input: Vec::new(),
				output: vec![TxOut {
					value: Amount::from_sat(200_000),
					script_pubkey: locked_wallet
						.reveal_next_address(KeychainKind::External)
						.address
						.script_pubkey(),
				}],
			};
			let funding_txid = funding_tx.compute_txid();
			let block_id = BlockId {
				height: locked_wallet.latest_checkpoint().height() + 1,
				hash: bitcoin::BlockHash::from_byte_array([42; 32]),
			};
			let mut tx_update = TxUpdate::default();
			tx_update.txs = vec![Arc::new(funding_tx)];
			tx_update.anchors =
				[(ConfirmationBlockTime { block_id, confirmation_time: 1 }, funding_txid)].into();
			let chain = CheckPoint::from_block_ids([
				locked_wallet.latest_checkpoint().block_id(),
				block_id,
			])
			.unwrap();
			locked_wallet
				.apply_update(Update { tx_update, chain: Some(chain), ..Default::default() })
				.unwrap();
		}

		// ...which the wallet spends in a replaceable payment sitting in the mempool. This
		// transaction (B) has already replaced the original (A).
		let tx_b = {
			let mut locked_wallet = wallet.inner.lock().unwrap();
			let recipient = ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([0x42u8; 20]));
			let mut builder = locked_wallet.build_tx();
			builder
				.add_recipient(recipient, Amount::from_sat(100_000))
				.fee_rate(FeeRate::from_sat_per_kwu(500));
			builder.finish().unwrap().unsigned_tx
		};
		apply_unconfirmed_txs(&wallet, [(tx_b.clone(), 1)]);
		let txid_b = tx_b.compute_txid();

		// The stores hold what the first bump (A -> B) and its sync left behind: the payment id
		// is derived from A, the payment's txid is B, and `conflicting_txids` holds A.
		let txid_a = Txid::from_byte_array([0xaa; 32]);
		let payment_id = PaymentId(txid_a.to_byte_array());
		let details = PaymentDetails::new(
			payment_id,
			PaymentKind::Onchain {
				txid: txid_b,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: None,
			},
			Some(100_000_000),
			Some(1_000),
			PaymentDirection::Outbound,
			PaymentStatus::Pending,
		);
		wallet.payment_stores.payment_store().insert(details.clone()).await.unwrap();
		let entry = entry_for(&details, vec![txid_a]);
		wallet.payment_stores.payment_tracker().insert(entry).await.unwrap();

		// Bump again: B -> C.
		let txid_c = wallet.bump_fee_rbf(payment_id, None, 0).await.unwrap();

		let payment = wallet.payment_stores.payment(&payment_id).await.unwrap().unwrap();
		assert!(matches!(payment.kind, PaymentKind::Onchain { txid, .. } if txid == txid_c));

		// `PaymentId(txid_b)` is not the payment id and the payment's txid is C, so B must be in
		// `conflicting_txids` for wallet sync to find the payment.
		let entry = wallet.payment_stores.tracked_payment(&payment_id).await.unwrap().unwrap();
		assert_eq!(entry.conflicting_txids, vec![txid_a, txid_b]);
		assert_eq!(wallet.find_payment_by_txid(txid_b).await.unwrap(), Some(payment_id));
	}

	/// Builds a channel funding transaction of `amount_sat` from the wallet's coins.
	async fn test_funding_tx(wallet: &Wallet, amount_sat: u64) -> Result<Transaction, Error> {
		let funding_script = ScriptBuf::new_p2wsh(&bitcoin::WScriptHash::from_byte_array([7; 32]));
		wallet
			.create_funding_transaction(
				funding_script,
				Amount::from_sat(amount_sat),
				ConfirmationTarget::ChannelFunding,
				LockTime::ZERO,
				None,
			)
			.await
	}

	fn locked_outpoint_count(wallet: &Wallet) -> usize {
		wallet.inner.lock().unwrap().list_locked_outpoints().count()
	}

	fn spent_outpoints(tx: &Transaction) -> Vec<OutPoint> {
		tx.input.iter().map(|txin| txin.previous_output).collect()
	}

	fn all_locked(wallet: &Wallet, outpoints: &[OutPoint]) -> bool {
		let locked_wallet = wallet.inner.lock().unwrap();
		outpoints.iter().all(|outpoint| locked_wallet.is_outpoint_locked(*outpoint))
	}

	fn none_locked(wallet: &Wallet, outpoints: &[OutPoint]) -> bool {
		let locked_wallet = wallet.inner.lock().unwrap();
		outpoints.iter().all(|outpoint| !locked_wallet.is_outpoint_locked(*outpoint))
	}

	/// The wallet has not seen a funding transaction it built, so only the locks on its inputs
	/// keep a second funding transaction from spending them too.
	#[tokio::test]
	async fn funding_transactions_built_back_to_back_spend_distinct_inputs() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 2), 2);

		let first = spent_outpoints(&test_funding_tx(&wallet, 50_000).await.unwrap());
		let second = spent_outpoints(&test_funding_tx(&wallet, 50_000).await.unwrap());
		assert!(first.iter().all(|outpoint| !second.contains(outpoint)));
		assert!(all_locked(&wallet, &first) && all_locked(&wallet, &second));

		// Both coins are spoken for.
		assert!(test_funding_tx(&wallet, 50_000).await.is_err());
		assert_eq!(wallet.get_balances(0).unwrap(), (180_000, 0));
		assert_eq!(wallet.list_confirmed_utxos_inner().unwrap().len(), 2);
		assert!(wallet.list_confirmed_funding_inputs().unwrap().is_empty());

		drop(wallet);
		let wallet = new_test_wallet(store, true).await;
		assert!(all_locked(&wallet, &first) && all_locked(&wallet, &second));
	}

	#[tokio::test]
	async fn an_unused_funding_transaction_returns_its_inputs() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);

		let unused = test_funding_tx(&wallet, 50_000).await.unwrap();
		let inputs = spent_outpoints(&unused);
		wallet.release_inputs_and_outputs(inputs.clone(), unused.output).await.unwrap();

		drop(wallet);
		let wallet = new_test_wallet(store, true).await;
		assert!(none_locked(&wallet, &inputs));
		assert_eq!(spent_outpoints(&test_funding_tx(&wallet, 50_000).await.unwrap()), inputs);
	}

	/// A funding transaction seen unconfirmed can still be evicted, which would free its inputs
	/// were they not locked. Its confirmation is what makes the locks redundant.
	#[tokio::test]
	async fn funding_input_locks_last_until_the_funding_confirms() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);

		let funding_tx = test_funding_tx(&wallet, 50_000).await.unwrap();
		let funding_txid = funding_tx.compute_txid();
		let inputs = spent_outpoints(&funding_tx);

		let mut tx_update = bdk_chain::TxUpdate::default();
		tx_update.txs = vec![Arc::new(funding_tx)];
		tx_update.seen_ats = [(funding_txid, 100)].into();
		wallet.apply_update(Update { tx_update, ..Default::default() }).await.unwrap();
		assert!(all_locked(&wallet, &inputs));

		sync_evicting(&wallet, funding_txid, 101).await;
		assert!(all_locked(&wallet, &inputs));
		assert!(test_funding_tx(&wallet, 50_000).await.is_err());

		let block = block_id_at(2);
		let chain = wallet.inner.lock().unwrap().latest_checkpoint().insert(block);
		let mut tx_update = bdk_chain::TxUpdate::default();
		tx_update.anchors =
			[(ConfirmationBlockTime { block_id: block, confirmation_time: 100 }, funding_txid)]
				.into();
		wallet
			.apply_update(Update { tx_update, chain: Some(chain), ..Default::default() })
			.await
			.unwrap();
		assert!(none_locked(&wallet, &inputs));
	}

	#[tokio::test]
	async fn only_unreferenced_locks_are_unlocked() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 2), 2);
		let kept = spent_outpoints(&test_funding_tx(&wallet, 50_000).await.unwrap());
		let dropped = spent_outpoints(&test_funding_tx(&wallet, 50_000).await.unwrap());

		wallet.unlock_unreferenced_outpoints(|outpoint| kept.contains(outpoint)).await.unwrap();

		drop(wallet);
		let wallet = new_test_wallet(store, true).await;
		assert!(all_locked(&wallet, &kept));
		assert!(none_locked(&wallet, &dropped));
	}

	/// LDK holds a splice coin selection through a negotiation the wallet sees nothing of, so only
	/// the locks keep a second selection from choosing the same inputs.
	#[tokio::test]
	async fn splice_coin_selection_locks_inputs_until_discarded() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 2), 2);

		let payment = TxOut {
			value: Amount::from_sat(50_000),
			script_pubkey: ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([1; 20])),
		};
		let fee_rate = FeeRate::from_sat_per_kwu(250);
		let selected_outpoints = |selection: &CoinSelection| -> Vec<OutPoint> {
			selection.confirmed_utxos.iter().map(|utxo| utxo.outpoint()).collect()
		};

		let first =
			Wallet::select_confirmed_utxos(&wallet, Vec::new(), &[payment.clone()], fee_rate)
				.await
				.unwrap();
		let first_outpoints = selected_outpoints(&first);
		assert!(!first_outpoints.is_empty());

		drop(wallet);
		let wallet = new_test_wallet(Arc::clone(&store), true).await;
		assert!(all_locked(&wallet, &first_outpoints));
		let second =
			Wallet::select_confirmed_utxos(&wallet, Vec::new(), &[payment.clone()], fee_rate)
				.await
				.unwrap();
		assert!(selected_outpoints(&second)
			.iter()
			.all(|outpoint| !first_outpoints.contains(outpoint)));

		// What a `DiscardFunding` event returns of the first selection.
		wallet
			.release_inputs_and_outputs(
				first_outpoints.clone(),
				first.change_output.into_iter().collect(),
			)
			.await
			.unwrap();

		drop(wallet);
		let wallet = new_test_wallet(store, true).await;
		assert!(none_locked(&wallet, &first_outpoints));
		let third = Wallet::select_confirmed_utxos(&wallet, Vec::new(), &[payment], fee_rate)
			.await
			.unwrap();
		assert_eq!(selected_outpoints(&third), first_outpoints);
	}

	/// The anchor reserve check of a splice must not depend on whether wallet sync has seen the
	/// splice transaction yet, so neither may the funds it checks against.
	#[tokio::test]
	async fn confirmed_unlocked_amount_does_not_depend_on_seeing_a_splice() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 2), 2);
		assert_eq!(wallet.get_confirmed_unlocked_amount_sats(), 180_000);

		// Coin selection for a splice locks the inputs it picks.
		let payment = TxOut {
			value: Amount::from_sat(50_000),
			script_pubkey: ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([1; 20])),
		};
		let fee_rate = FeeRate::from_sat_per_kwu(250);
		let selection =
			Wallet::select_confirmed_utxos(&wallet, Vec::new(), &[payment.clone()], fee_rate)
				.await
				.unwrap();
		let inputs_sats: u64 =
			selection.confirmed_utxos.iter().map(|utxo| utxo.output().value.to_sat()).sum();
		let change_output = selection.change_output.clone().expect("the selection has change");
		let confirmed_unlocked_sats = wallet.get_confirmed_unlocked_amount_sats();
		assert_eq!(confirmed_unlocked_sats, 180_000 - inputs_sats);
		let spendable_sats = wallet.get_spendable_amount_sats(0).unwrap();

		// Once wallet sync sees the splice transaction, its inputs are spent rather than locked
		// and its change counts as spendable, but our confirmed, unlocked funds stay the same.
		let splice_tx = Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: LockTime::ZERO,
			input: selection
				.confirmed_utxos
				.iter()
				.map(|utxo| bitcoin::TxIn {
					previous_output: utxo.outpoint(),
					..Default::default()
				})
				.collect(),
			output: vec![payment, change_output.clone()],
		};
		insert_unconfirmed_tx(&wallet, splice_tx);
		assert_eq!(
			wallet.get_spendable_amount_sats(0).unwrap(),
			spendable_sats + change_output.value.to_sat()
		);
		assert_eq!(wallet.get_confirmed_unlocked_amount_sats(), confirmed_unlocked_sats);
	}

	#[tokio::test]
	async fn outpoints_locked_by_hand_are_kept_out_of_coin_selection() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);
		let inputs: Vec<OutPoint> = wallet
			.list_confirmed_funding_inputs()
			.unwrap()
			.iter()
			.map(|input| input.outpoint())
			.collect();
		assert_eq!(inputs.len(), 1);

		wallet.lock_outpoints(inputs.clone()).await.unwrap();

		drop(wallet);
		let wallet = new_test_wallet(store, true).await;
		assert!(all_locked(&wallet, &inputs));
		assert!(wallet.list_confirmed_funding_inputs().unwrap().is_empty());
		assert!(test_funding_tx(&wallet, 50_000).await.is_err());
	}

	/// A funding transaction that could not be persisted is not handed out, so nobody would ever
	/// return the locks on its inputs.
	#[tokio::test]
	async fn a_funding_transaction_that_fails_to_persist_holds_no_locks() {
		let fail_store =
			FailSwitchStore::failing_only(crate::io::BDK_WALLET_LOCKED_OUTPOINTS_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);

		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(matches!(test_funding_tx(&wallet, 50_000).await, Err(Error::PersistenceFailed)));
		assert_eq!(locked_outpoint_count(&wallet), 0);

		// The persister retries what it failed to write along with the next change, which must
		// not make the locks durable after all.
		fail_store.fail_writes.store(false, Ordering::Release);
		wallet.release_outputs(Vec::new()).await.unwrap();
		drop(wallet);
		let wallet = new_test_wallet(store, true).await;
		assert_eq!(locked_outpoint_count(&wallet), 0);
		assert!(test_funding_tx(&wallet, 50_000).await.is_ok());
	}

	/// A funding transaction LDK lets go without saying what it spent is looked up in what the
	/// wallet recorded when it built the transaction.
	#[tokio::test]
	async fn locked_funding_inputs_are_read_back_from_the_recorded_facts() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);
		let funding_tx = test_funding_tx(&wallet, 50_000).await.unwrap();
		let txid = funding_tx.compute_txid();
		let inputs = spent_outpoints(&funding_tx);
		assert!(wallet.locked_funding_inputs(&txid).await.is_empty());

		let facts = ChannelTxFacts::new(txid).with_locked_inputs(inputs.clone());
		assert_eq!(
			wallet.record_own_funding_tx_facts(facts).await.unwrap(),
			FactsRecordOutcome::Recorded
		);

		assert_eq!(wallet.locked_funding_inputs(&txid).await, inputs);
	}

	/// LDK checks a contribution's inputs only after coin selection locked them, and nothing
	/// would return the locks of a selection it then refuses.
	#[tokio::test]
	async fn splice_coin_selection_skips_inputs_too_large_to_announce() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let mut oversized = wallet_paying_tx(&wallet, 1);
		oversized.output.push(TxOut {
			value: Amount::ZERO,
			script_pubkey: ScriptBuf::from_bytes(vec![0x6a; 70_000]),
		});
		assert!(!fits_tx_add_input(&oversized));
		let oversized_outpoint = OutPoint::new(oversized.compute_txid(), 0);
		insert_confirmed_tx(&wallet, oversized, 1);

		let payment = TxOut {
			value: Amount::from_sat(50_000),
			script_pubkey: ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([1; 20])),
		};
		let fee_rate = FeeRate::from_sat_per_kwu(250);
		assert!(Wallet::select_confirmed_utxos(&wallet, Vec::new(), &[payment.clone()], fee_rate)
			.await
			.is_err());
		assert_eq!(locked_outpoint_count(&wallet), 0);

		let coin = wallet_paying_tx(&wallet, 2);
		assert!(fits_tx_add_input(&coin));
		let coin_outpoint = OutPoint::new(coin.compute_txid(), 0);
		insert_confirmed_tx(&wallet, coin, 2);
		let selection = Wallet::select_confirmed_utxos(&wallet, Vec::new(), &[payment], fee_rate)
			.await
			.unwrap();
		let selected: Vec<OutPoint> =
			selection.confirmed_utxos.iter().map(|utxo| utxo.outpoint()).collect();
		assert_eq!(selected, vec![coin_outpoint]);
		assert!(none_locked(&wallet, &[oversized_outpoint]));
	}

	/// See `a_funding_transaction_that_fails_to_persist_holds_no_locks`.
	#[tokio::test]
	async fn a_splice_coin_selection_that_fails_to_persist_holds_no_locks() {
		let fail_store =
			FailSwitchStore::failing_only(crate::io::BDK_WALLET_LOCKED_OUTPOINTS_PRIMARY_NAMESPACE);
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(fail_store.clone()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		insert_confirmed_tx(&wallet, wallet_paying_tx(&wallet, 1), 1);
		let payment = TxOut {
			value: Amount::from_sat(50_000),
			script_pubkey: ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([1; 20])),
		};
		let fee_rate = FeeRate::from_sat_per_kwu(250);

		fail_store.fail_writes.store(true, Ordering::Release);
		assert!(Wallet::select_confirmed_utxos(&wallet, Vec::new(), &[payment.clone()], fee_rate)
			.await
			.is_err());
		assert_eq!(locked_outpoint_count(&wallet), 0);

		fail_store.fail_writes.store(false, Ordering::Release);
		wallet.release_outputs(Vec::new()).await.unwrap();
		drop(wallet);
		let wallet = new_test_wallet(store, true).await;
		assert_eq!(locked_outpoint_count(&wallet), 0);
		assert!(Wallet::select_confirmed_utxos(&wallet, Vec::new(), &[payment], fee_rate)
			.await
			.is_ok());
	}

	/// Two inputs of a payjoin sender, unknown to the wallet.
	fn payjoin_sender_outpoints() -> [OutPoint; 2] {
		[
			OutPoint { txid: Txid::from_byte_array([50u8; 32]), vout: 0 },
			OutPoint { txid: Txid::from_byte_array([51u8; 32]), vout: 1 },
		]
	}

	pub(crate) fn tx_type_of(payment: &PaymentDetails) -> Option<TransactionType> {
		match &payment.kind {
			PaymentKind::Onchain { tx_type, .. } => tx_type.clone(),
			_ => panic!("not an on-chain payment: {:?}", payment.kind),
		}
	}

	#[tokio::test]
	async fn spends_of_outpoints_lists_most_confirmed_first() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let [first, second] = payjoin_sender_outpoints();
		assert!(wallet.spends_of_outpoints([first, second]).is_empty());

		let unconfirmed = tx_spending(&wallet, first);
		insert_unconfirmed_tx(&wallet, unconfirmed.clone());
		assert_eq!(wallet.spends_of_outpoints([first, second]), vec![(unconfirmed.clone(), 0)]);

		let confirmed = tx_spending(&wallet, second);
		insert_confirmed_tx(&wallet, confirmed.clone(), 10);
		set_chain_tip(&wallet, 12);
		assert_eq!(
			wallet.spends_of_outpoints([first, second]),
			vec![(confirmed, 3), (unconfirmed.clone(), 0)]
		);

		// Only spends of the given outpoints count.
		assert_eq!(wallet.spends_of_outpoints([first]), vec![(unconfirmed, 0)]);
	}

	#[tokio::test]
	async fn spends_of_outpoints_lists_a_spend_once_and_skips_non_canonical() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let [first, second] = payjoin_sender_outpoints();

		let mut spend = tx_spending(&wallet, first);
		spend.input.push(bitcoin::TxIn { previous_output: second, ..Default::default() });
		insert_unconfirmed_tx(&wallet, spend.clone());
		assert_eq!(wallet.spends_of_outpoints([first, second]), vec![(spend.clone(), 0)]);

		evict_tx(&wallet, spend.compute_txid());
		assert!(wallet.spends_of_outpoints([first, second]).is_empty());
	}

	/// A reorg lets the sender's fallback confirm in place of the payjoin. Wallet sync moves the
	/// payjoin's record to the fallback rather than leaving it pending beside a new one, and
	/// settling the session then drops the payjoin classification from it.
	#[tokio::test]
	async fn fallback_replacing_a_payjoin_takes_over_its_record_unclassified() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let [sender_outpoint, _] = payjoin_sender_outpoints();

		let payjoin = tx_spending(&wallet, sender_outpoint);
		let payjoin_txid = payjoin.compute_txid();
		observe_unconfirmed(&wallet, &payjoin).await;
		wallet.classify_payjoin(payjoin_txid, Some(&payjoin)).await.unwrap();

		let fallback = tx_spending(&wallet, sender_outpoint);
		let fallback_txid = fallback.compute_txid();
		insert_confirmed_tx(&wallet, fallback.clone(), 10);
		let events = vec![
			WalletEvent::TxReplaced {
				txid: payjoin_txid,
				tx: Arc::new(payjoin),
				conflicts: vec![(0, fallback_txid)],
			},
			WalletEvent::TxConfirmed {
				txid: fallback_txid,
				tx: Arc::new(fallback),
				block_time: confirmed_block_time(10),
				old_block_time: None,
			},
		];
		wallet.update_payment_store(events).await.unwrap();

		let payjoin_id = PaymentId(payjoin_txid.to_byte_array());
		let payment = record_of(&wallet, &payjoin_id).await.expect("record");
		assert_eq!(onchain_txid(&payment), fallback_txid);
		assert_eq!(tx_type_of(&payment), Some(TransactionType::Payjoin));
		assert!(record_of(&wallet, &PaymentId(fallback_txid.to_byte_array())).await.is_none());

		wallet.unclassify_payjoin(fallback_txid).await.unwrap();
		let payment = record_of(&wallet, &payjoin_id).await.expect("record");
		assert_eq!(onchain_txid(&payment), fallback_txid);
		assert_eq!(tx_type_of(&payment), None);

		// The payjoin it replaced no longer owns the record, so it isn't classified again.
		wallet.classify_payjoin(payjoin_txid, None).await.unwrap();
		let payment = record_of(&wallet, &payjoin_id).await.expect("record");
		assert_eq!(tx_type_of(&payment), None);
	}

	/// The sender broadcast its fallback and then the payjoin, which replaced it. The payjoin is
	/// classified on the record wallet sync moved to it, rather than on a second record of its own.
	#[tokio::test]
	async fn payjoin_replacing_a_fallback_is_classified_on_its_record() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let [sender_outpoint, _] = payjoin_sender_outpoints();

		let fallback = tx_spending(&wallet, sender_outpoint);
		let fallback_txid = fallback.compute_txid();
		observe_unconfirmed(&wallet, &fallback).await;

		let payjoin = tx_spending(&wallet, sender_outpoint);
		let payjoin_txid = payjoin.compute_txid();
		apply_unconfirmed_txs(&wallet, [(payjoin.clone(), 200)]);
		let events = vec![
			WalletEvent::TxReplaced {
				txid: fallback_txid,
				tx: Arc::new(fallback),
				conflicts: vec![(0, payjoin_txid)],
			},
			WalletEvent::TxUnconfirmed {
				txid: payjoin_txid,
				tx: Arc::new(payjoin.clone()),
				old_block_time: None,
			},
		];
		wallet.update_payment_store(events).await.unwrap();
		wallet.classify_payjoin(payjoin_txid, Some(&payjoin)).await.unwrap();

		let fallback_id = PaymentId(fallback_txid.to_byte_array());
		let payment = record_of(&wallet, &fallback_id).await.expect("record");
		assert_eq!(onchain_txid(&payment), payjoin_txid);
		assert_eq!(tx_type_of(&payment), Some(TransactionType::Payjoin));
		assert!(record_of(&wallet, &PaymentId(payjoin_txid.to_byte_array())).await.is_none());
	}

	#[tokio::test]
	async fn payjoin_fallback_stays_unresolved_until_buried() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let fallback = tx_spending(&wallet, payjoin_sender_outpoints()[0]);

		// Not yet seen by wallet sync.
		assert_eq!(wallet.payjoin_fallback_status(&fallback), PayjoinFallbackStatus::Unresolved);

		insert_unconfirmed_tx(&wallet, fallback.clone());
		assert_eq!(wallet.payjoin_fallback_status(&fallback), PayjoinFallbackStatus::Unresolved);

		insert_confirmed_tx(&wallet, fallback.clone(), 10);
		set_chain_tip(&wallet, 10 + ANTI_REORG_DELAY - 2);
		assert_eq!(wallet.payjoin_fallback_status(&fallback), PayjoinFallbackStatus::Unresolved);

		set_chain_tip(&wallet, 10 + ANTI_REORG_DELAY - 1);
		assert_eq!(wallet.payjoin_fallback_status(&fallback), PayjoinFallbackStatus::Confirmed);
	}

	#[tokio::test]
	async fn payjoin_fallback_is_conflicted_by_a_buried_double_spend() {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(store, false).await;
		let fallback = tx_spending(&wallet, payjoin_sender_outpoints()[0]);
		// A different transaction spending the same sender input, such as the payjoin.
		let payjoin = tx_spending(&wallet, payjoin_sender_outpoints()[0]);
		assert_ne!(payjoin.compute_txid(), fallback.compute_txid());

		insert_confirmed_tx(&wallet, payjoin.clone(), 10);
		set_chain_tip(&wallet, 10 + ANTI_REORG_DELAY - 2);
		assert_eq!(wallet.payjoin_fallback_status(&fallback), PayjoinFallbackStatus::Unresolved);

		set_chain_tip(&wallet, 10 + ANTI_REORG_DELAY - 1);
		assert_eq!(
			wallet.payjoin_fallback_status(&fallback),
			PayjoinFallbackStatus::Conflicted(payjoin)
		);
	}
}
