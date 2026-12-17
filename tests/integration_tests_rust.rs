// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

mod common;

use std::collections::HashSet;
use std::future::Future;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use bitcoin::address::NetworkUnchecked;
use bitcoin::hashes::hex::FromHex;
use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use bitcoin::hex::DisplayHex;
use bitcoin::{Address, Amount, FeeRate, ScriptBuf, Transaction, Txid};
use common::logging::{
	init_log_logger, validate_log_entry, CollectingLogWriter, MarkerLogWriter, MultiNodeLogger,
	TestLogWriter,
};
use common::{
	bump_fee_and_broadcast, configure_chain_source, distribute_funds_unconfirmed,
	do_channel_full_cycle, expect_channel_pending_event, expect_channel_ready_event,
	expect_channel_ready_events, expect_event, expect_payment_claimable_event,
	expect_payment_received_event, expect_payment_successful_event, expect_splice_negotiated_event,
	generate_blocks_and_wait, generate_listening_addresses, invalidate_blocks, open_channel,
	open_channel_no_wait, open_channel_push_amt, open_channel_with_all,
	premine_and_distribute_funds, premine_blocks, prepare_rbf, random_chain_source, random_config,
	setup_bitcoind_and_electrsd, setup_bitcoind_and_electrsd_for_splice_rbf, setup_builder,
	setup_node, setup_node_with_store, setup_two_nodes, splice_in_with_all, wait_for_block,
	wait_for_channel_ready_to_send, wait_for_outpoint_spend, wait_for_tx, InMemoryStore,
	NodePaymentExt, TestChainSource, TestConfig, TestNode, TestStoreType, TestSyncStore,
};
use electrsd::corepc_node::Node as BitcoinD;
use electrsd::electrum_client::ElectrumApi;
use electrsd::ElectrsD;
use ldk_node::config::{
	AnchorChannelsConfig, AsyncPaymentsRole, EsploraSyncConfig, ForwardedPaymentTrackingMode,
	ADDRESS_POOL_SIZE, DEFAULT_FULL_SCAN_STOP_GAP, LSPS5_INTERCEPT_HOLD_TIMEOUT,
};
use ldk_node::entropy::NodeEntropy;
use ldk_node::liquidity::LSPS2ServiceConfig;
use ldk_node::payment::{
	ConfirmationStatus, ForwardedPaymentId, PayerProofOptions, PaymentDetails, PaymentDirection,
	PaymentKind, PaymentStatus, TransactionType, UnifiedPaymentResult,
};
use ldk_node::{
	BuildError, Builder, Event, Node, NodeError, ReserveType, SpliceFailureReason, SpliceOutput,
	SpliceParameters, UserChannelId,
};
use lightning::chain::channelmonitor::ANTI_REORG_DELAY;
use lightning::ln::channelmanager::{PaymentId, BREAKDOWN_TIMEOUT};
use lightning::ln::msgs::SocketAddress;
use lightning::routing::gossip::{NodeAlias, NodeId};
use lightning::routing::router::RouteParametersConfig;
use lightning::util::persist::{KVStore, PageToken, PaginatedKVStore, PaginatedListResponse};
use lightning_invoice::{Bolt11InvoiceDescription, Description};
use lightning_liquidity::lsps5::service::LSPS5ServiceConfig;
use lightning_types::payment::{PaymentHash, PaymentPreimage};
use log::LevelFilter;
use serde_json::json;

use crate::common::exponential_backoff_poll;

/// Pops the next event, panicking unless it is a `SpliceNegotiationFailed` from the given
/// counterparty, and returns its reason and parameters.
macro_rules! expect_splice_negotiation_failed_event {
	($node:expr, $counterparty_node_id:expr) => {{
		let event = tokio::time::timeout(
			std::time::Duration::from_secs(crate::common::INTEROP_TIMEOUT_SECS),
			$node.next_event_async(),
		)
		.await
		.unwrap_or_else(|_| {
			panic!("{} timed out waiting for SpliceNegotiationFailed event", $node.node_id())
		});
		match event {
			ref e @ Event::SpliceNegotiationFailed {
				counterparty_node_id,
				ref reason,
				ref parameters,
				..
			} => {
				println!("{} got event {:?}", $node.node_id(), e);
				assert_eq!(counterparty_node_id, $counterparty_node_id);
				let reason = reason.clone();
				let parameters = parameters.clone();
				$node.event_handled().unwrap();
				(reason, parameters)
			},
			ref e => {
				panic!("{} got unexpected event!: {:?}", std::stringify!($node), e);
			},
		}
	}};
}

/// Asserts that `parameters` describe a splice-in of `requested_sats`. The event reports what the
/// contribution adds to the channel, which is the requested amount plus whatever the wallet
/// reserved for fees beyond the fee the splice pays: a sat or so per input, from the two fee
/// estimates rounding differently.
fn assert_splice_in_parameters(parameters: Option<SpliceParameters>, requested_sats: u64) {
	match parameters {
		Some(SpliceParameters::In { amount_sats }) => assert!(
			(requested_sats..requested_sats + 100).contains(&amount_sats),
			"expected a splice-in of {} sats, got {}",
			requested_sats,
			amount_sats,
		),
		other => panic!("expected a splice-in of {} sats, got {:?}", requested_sats, other),
	}
}

/// Waits until `node` has recorded the funding transaction `funding_txid` (a channel open or splice
/// round) as a payment carrying a `tx_type`, syncing its wallet until it has. The payment is
/// recorded when wallet sync first observes the transaction, which a sync can run too early for:
/// the chain source may lag the broadcast.
async fn wait_for_classified_funding_payment(node: &Node, funding_txid: Txid) {
	let poll = async {
		loop {
			// A sync that cannot reach the transaction yet is retried rather than reported: the
			// timeout below is what turns a transaction that never arrives into a failure.
			let _ = node.sync_wallets();
			let classified = node.list_all_payments().into_iter().any(|p| {
				matches!(
					p.kind,
					PaymentKind::Onchain { txid, tx_type: Some(_), .. } if txid == funding_txid
				)
			});
			if classified {
				return;
			}
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	};
	tokio::time::timeout(std::time::Duration::from_secs(common::INTEROP_TIMEOUT_SECS), poll)
		.await
		.unwrap_or_else(|_| {
			panic!("timed out waiting for funding broadcast {} to be classified", funding_txid)
		});
}

#[derive(Clone)]
struct ContendedStore {
	inner: Arc<InMemoryStore>,
	serializer: Arc<tokio::sync::RwLock<()>>,
	block_writes: Arc<AtomicBool>,
	wallet_write_started: Arc<tokio::sync::Notify>,
	/// When set, only writes to this primary namespace — and, when one is given, to this key — go
	/// through `serializer`; the rest bypass it.
	serialized: Option<(String, Option<String>)>,
	/// The writes going through `serializer` that have not returned yet, those held back included.
	serialized_in_flight: Arc<AtomicUsize>,
}

impl ContendedStore {
	/// Waits for a write going through `serializer` to start — one a test holds back by holding
	/// the write lock, or one on its way through.
	async fn wait_for_serialized_write(&self) {
		let poll = async {
			while self.serialized_in_flight.load(Ordering::Acquire) == 0 {
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
		};
		tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), poll)
			.await
			.expect("timed out waiting for a serialized write to start");
	}
}

impl KVStore for ContendedStore {
	fn read(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> impl Future<Output = Result<Vec<u8>, lightning::io::Error>> + 'static + Send {
		KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
	}

	fn write(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
	) -> impl Future<Output = Result<(), lightning::io::Error>> + 'static + Send {
		let inner = Arc::clone(&self.inner);
		let serializer = Arc::clone(&self.serializer);
		let block_writes = Arc::clone(&self.block_writes);
		let wallet_write_started = Arc::clone(&self.wallet_write_started);
		let serialized_in_flight = Arc::clone(&self.serialized_in_flight);
		let serialized = self.serialized.as_ref().map_or(true, |(namespace, only_key)| {
			namespace == primary_namespace && only_key.as_deref().map_or(true, |k| k == key)
		});
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let key = key.to_string();
		async move {
			if block_writes.load(Ordering::Acquire) {
				wallet_write_started.notify_one();
			}
			let _guard = if serialized {
				serialized_in_flight.fetch_add(1, Ordering::AcqRel);
				Some(serializer.read().await)
			} else {
				None
			};
			let result =
				KVStore::write(&*inner, &primary_namespace, &secondary_namespace, &key, buf).await;
			if serialized {
				serialized_in_flight.fetch_sub(1, Ordering::AcqRel);
			}
			result
		}
	}

	fn remove(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
	) -> impl Future<Output = Result<(), lightning::io::Error>> + 'static + Send {
		KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
	}

	fn list(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> impl Future<Output = Result<Vec<String>, lightning::io::Error>> + 'static + Send {
		KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
	}
}

impl PaginatedKVStore for ContendedStore {
	fn list_paginated(
		&self, primary_namespace: &str, secondary_namespace: &str, page_token: Option<PageToken>,
	) -> impl Future<Output = Result<PaginatedListResponse, lightning::io::Error>> + 'static + Send
	{
		PaginatedKVStore::list_paginated(
			&*self.inner,
			primary_namespace,
			secondary_namespace,
			page_token,
		)
	}
}

#[test]
fn wallet_store_contention_does_not_stall_runtime() {
	let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
	let (result_sender, result_receiver) = mpsc::sync_channel(1);
	std::thread::spawn(move || {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.enable_all()
			.build()
			.expect("test runtime");
		let result = runtime.block_on(async move {
			let test_config = random_config();
			let builder = Builder::from_config(test_config.node_config.clone());
			let store = ContendedStore {
				inner: Arc::new(InMemoryStore::new()),
				serializer: Arc::new(tokio::sync::RwLock::new(())),
				block_writes: Arc::new(AtomicBool::new(false)),
				wallet_write_started: Arc::new(tokio::sync::Notify::new()),
				serialized: None,
				serialized_in_flight: Arc::new(AtomicUsize::new(0)),
			};
			let node = builder
				.build_with_store(test_config.node_entropy.into(), store.clone())
				.map_err(|e| format!("failed to build node: {e:?}"))?;
			#[cfg(not(feature = "uniffi"))]
			let node = Arc::new(node);

			let serializer = Arc::clone(&store.serializer);
			let release_store = Arc::new(tokio::sync::Notify::new());
			let release_store_task = Arc::clone(&release_store);
			let (store_locked_sender, store_locked_receiver) = tokio::sync::oneshot::channel();
			tokio::spawn(async move {
				let _guard = serializer.write().await;
				let _ = store_locked_sender.send(());
				release_store_task.notified().await;
			});
			store_locked_receiver.await.map_err(|e| format!("store lock task failed: {e}"))?;
			store.block_writes.store(true, Ordering::Release);
			let _ = ready_sender.send(());

			let address_node = Arc::clone(&node);
			let (address_sender, address_receiver) = tokio::sync::oneshot::channel();
			std::thread::spawn(move || {
				let result = address_node.onchain_payment().new_address().map(|_| ());
				let _ = address_sender.send(result);
			});
			store.wallet_write_started.notified().await;

			let balances_node = Arc::clone(&node);
			let (balances_started_sender, balances_started_receiver) =
				tokio::sync::oneshot::channel();
			let balances_task = tokio::spawn(async move {
				let _ = balances_started_sender.send(());
				balances_node.list_balances()
			});
			balances_started_receiver
				.await
				.map_err(|e| format!("balance task failed to start: {e}"))?;
			std::thread::spawn(move || {
				std::thread::sleep(Duration::from_millis(100));
				release_store.notify_one();
			});
			balances_task.await.map_err(|e| format!("balance task failed: {e}"))?;
			address_receiver
				.await
				.map_err(|e| format!("address task failed: {e}"))?
				.map_err(|e| format!("address generation failed: {e}"))
		});
		let _ = result_sender.send(result);
	});

	ready_receiver
		.recv_timeout(Duration::from_secs(30))
		.expect("failed to set up wallet contention test");
	let result = result_receiver
		.recv_timeout(Duration::from_secs(3))
		.expect("wallet contention stalled the single-thread runtime");
	result.unwrap_or_else(|e| panic!("wallet contention test failed: {e}"));
}

#[derive(Clone)]
struct WalletPersistGatedStore {
	inner: Arc<InMemoryStore>,
	wallet_write_gate: Arc<tokio::sync::RwLock<()>>,
	gate_engaged: Arc<AtomicBool>,
	wallet_writes_completed: Arc<AtomicUsize>,
}

impl WalletPersistGatedStore {
	fn new() -> Self {
		Self {
			inner: Arc::new(InMemoryStore::new()),
			wallet_write_gate: Arc::new(tokio::sync::RwLock::new(())),
			gate_engaged: Arc::new(AtomicBool::new(false)),
			wallet_writes_completed: Arc::new(AtomicUsize::new(0)),
		}
	}
}

impl KVStore for WalletPersistGatedStore {
	fn read(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> impl Future<Output = Result<Vec<u8>, lightning::io::Error>> + 'static + Send {
		KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
	}

	fn write(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
	) -> impl Future<Output = Result<(), lightning::io::Error>> + 'static + Send {
		let inner = Arc::clone(&self.inner);
		let wallet_write_gate = Arc::clone(&self.wallet_write_gate);
		let gate_engaged = Arc::clone(&self.gate_engaged);
		let wallet_writes_completed = Arc::clone(&self.wallet_writes_completed);
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let key = key.to_string();
		async move {
			let is_wallet_write = primary_namespace == "bdk_wallet";
			if is_wallet_write && gate_engaged.load(Ordering::Acquire) {
				let _guard = wallet_write_gate.read().await;
			}
			let res =
				KVStore::write(&*inner, &primary_namespace, &secondary_namespace, &key, buf).await;
			if is_wallet_write && res.is_ok() {
				wallet_writes_completed.fetch_add(1, Ordering::AcqRel);
			}
			res
		}
	}

	fn remove(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
	) -> impl Future<Output = Result<(), lightning::io::Error>> + 'static + Send {
		KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
	}

	fn list(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> impl Future<Output = Result<Vec<String>, lightning::io::Error>> + 'static + Send {
		KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
	}
}

impl PaginatedKVStore for WalletPersistGatedStore {
	fn list_paginated(
		&self, primary_namespace: &str, secondary_namespace: &str, page_token: Option<PageToken>,
	) -> impl Future<Output = Result<PaginatedListResponse, lightning::io::Error>> + 'static + Send
	{
		PaginatedKVStore::list_paginated(
			&*self.inner,
			primary_namespace,
			secondary_namespace,
			page_token,
		)
	}
}

/// A store whose writes to one primary namespace, or only to one key in it, fail while the test
/// says so, for exercising how the node answers a failed write of one kind of record.
#[derive(Clone)]
struct NamespaceWriteFailingStore {
	inner: Arc<InMemoryStore>,
	primary_namespace: &'static str,
	/// When set, only writes to this key in `primary_namespace` fail.
	key: Option<&'static str>,
	failing: Arc<AtomicBool>,
	/// The number of writes the store targets that were attempted, failing or not.
	write_attempts: Arc<AtomicUsize>,
}

impl NamespaceWriteFailingStore {
	fn new(primary_namespace: &'static str) -> Self {
		Self {
			inner: Arc::new(InMemoryStore::new()),
			primary_namespace,
			key: None,
			failing: Arc::new(AtomicBool::new(false)),
			write_attempts: Arc::new(AtomicUsize::new(0)),
		}
	}

	/// Like [`Self::new`], but only writes to `key` in the namespace fail.
	fn new_for_key(primary_namespace: &'static str, key: &'static str) -> Self {
		Self { key: Some(key), ..Self::new(primary_namespace) }
	}

	/// Makes every write the store targets fail from now on, or lets them through again.
	fn fail_writes(&self, fail: bool) {
		self.failing.store(fail, Ordering::Release);
	}
}

impl KVStore for NamespaceWriteFailingStore {
	fn read(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> impl Future<Output = Result<Vec<u8>, lightning::io::Error>> + 'static + Send {
		KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
	}

	fn write(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
	) -> impl Future<Output = Result<(), lightning::io::Error>> + 'static + Send {
		// The inner store writes as soon as it is asked, not when its future is polled, so a
		// failing write is never asked for.
		let is_targeted =
			primary_namespace == self.primary_namespace && self.key.map_or(true, |k| k == key);
		if is_targeted {
			self.write_attempts.fetch_add(1, Ordering::AcqRel);
		}
		let fail = is_targeted && self.failing.load(Ordering::Acquire);
		let write = (!fail).then(|| {
			KVStore::write(&*self.inner, primary_namespace, secondary_namespace, key, buf)
		});
		async move {
			match write {
				Some(write) => write.await,
				None => Err(lightning::io::Error::new(
					lightning::io::ErrorKind::Other,
					"write failed at the test's request",
				)),
			}
		}
	}

	fn remove(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
	) -> impl Future<Output = Result<(), lightning::io::Error>> + 'static + Send {
		KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
	}

	fn list(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> impl Future<Output = Result<Vec<String>, lightning::io::Error>> + 'static + Send {
		KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
	}
}

impl PaginatedKVStore for NamespaceWriteFailingStore {
	fn list_paginated(
		&self, primary_namespace: &str, secondary_namespace: &str, page_token: Option<PageToken>,
	) -> impl Future<Output = Result<PaginatedListResponse, lightning::io::Error>> + 'static + Send
	{
		PaginatedKVStore::list_paginated(
			&*self.inner,
			primary_namespace,
			secondary_namespace,
			page_token,
		)
	}
}

// LDK invokes the sync `SignerProvider::get_shutdown_scriptpubkey` callback on a runtime worker
// thread while holding channel locks when a node accepts (or opens) a channel. If deriving the
// shutdown script waits on wallet persistence, a contended wallet store wedges the event handler
// while it holds those locks, and other runtime tasks blocking on the same locks can capture the
// remaining workers, deadlocking the runtime. Gate node B's BDK wallet writes and assert the
// channel open still completes (served from the pre-persisted address pool), with the pool
// refill's persistence landing once the store recovers.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_open_completes_while_wallet_persistence_is_stalled() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());
	let chain_source = TestChainSource::Esplora(&electrsd);

	let config_a = random_config();
	let node_a = setup_node(&chain_source, config_a);

	let config_b = random_config();
	setup_builder!(builder_b, config_b.node_config);
	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;
	builder_b.set_chain_source_esplora(esplora_url, Some(sync_config));
	let store = WalletPersistGatedStore::new();
	let node_b = builder_b.build_with_store(config_b.node_entropy.into(), store.clone()).unwrap();
	node_b.start().unwrap();

	// Fund both nodes so node B passes the anchor reserve check on the accept path.
	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Stall writes of node B's BDK wallet data before the channel open reaches the accept path.
	// The gate guard lives on a plain thread with a deadline: if the gated write wedges the
	// runtime (the bug under test captures all workers, so even timers stop firing), the gate
	// force-reopens after the event timeouts below have expired, letting them fail the test
	// cleanly instead of hanging it.
	let (release_gate_sender, release_gate_receiver) = mpsc::sync_channel::<()>(1);
	let (gate_held_sender, gate_held_receiver) = mpsc::sync_channel::<()>(1);
	let gate = Arc::clone(&store.wallet_write_gate);
	std::thread::spawn(move || {
		let _guard = gate.blocking_write();
		let _ = gate_held_sender.send(());
		let _ = release_gate_receiver.recv_timeout(Duration::from_secs(90));
	});
	gate_held_receiver.recv().unwrap();
	store.gate_engaged.store(true, Ordering::Release);
	let wallet_writes_before = store.wallet_writes_completed.load(Ordering::Acquire);

	// Accepting the channel must not wait on wallet persistence: `open_channel_no_wait` times out
	// waiting for the `ChannelPending` events otherwise.
	let funding_txo = open_channel_no_wait(&node_a, &node_b, 500_000, None, false).await;

	// Reopen the gate and verify the pool refill triggered by the handouts eventually persists
	// its newly revealed addresses.
	store.gate_engaged.store(false, Ordering::Release);
	// The watchdog thread may have force-released the gate already on a slow run.
	let _ = release_gate_sender.send(());
	let persisted = async {
		while store.wallet_writes_completed.load(Ordering::Acquire) <= wallet_writes_before {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	};
	tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), persisted)
		.await
		.expect("timed out waiting for the address-pool refill to persist");

	// The channel and both nodes remain fully functional.
	wait_for_tx(&electrsd.client, funding_txo.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
}

// The address pool's derivation indices are persisted alongside the wallet: a restart reloads
// the pooled addresses instead of revealing fresh ones, so restarts don't burn derivation
// indices (each of which incremental chain syncs would have to watch forever). Rebuild node B
// from the same store, assert the rebuild performs no wallet writes, and verify a channel open
// is served from the reloaded pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn address_pool_is_reloaded_on_restart() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());
	let chain_source = TestChainSource::Esplora(&electrsd);

	let config_a = random_config();
	let node_a = setup_node(&chain_source, config_a);

	// Trust node A with no reserve so unfunded node B accepts the channel; its wallet then sees
	// no activity besides the address pool itself.
	let mut config_b = random_config();
	config_b.node_config.anchor_channels_config.trusted_peers_no_reserve.push(node_a.node_id());
	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;
	let store = WalletPersistGatedStore::new();

	setup_builder!(builder_b, config_b.node_config);
	builder_b.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let node_b = builder_b.build_with_store(config_b.node_entropy.into(), store.clone()).unwrap();
	node_b.start().unwrap();
	node_b.stop().unwrap();
	drop(node_b);

	// Rebuilding from the same store must reload the persisted pool rather than revealing (and
	// persisting) fresh addresses.
	let wallet_writes_before = store.wallet_writes_completed.load(Ordering::Acquire);
	setup_builder!(builder_b, config_b.node_config);
	builder_b.set_chain_source_esplora(esplora_url, Some(sync_config));
	let node_b = builder_b.build_with_store(config_b.node_entropy.into(), store.clone()).unwrap();
	assert_eq!(store.wallet_writes_completed.load(Ordering::Acquire), wallet_writes_before);
	node_b.start().unwrap();

	// The shutdown and destination scripts for the channel open are handed out of the reloaded
	// pool; an empty pool would fail the open.
	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	let funding_txo = open_channel_no_wait(&node_a, &node_b, 500_000, None, false).await;

	wait_for_tx(&electrsd.client, funding_txo.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_full_cycle() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);
	do_channel_full_cycle(
		node_a,
		node_b,
		&bitcoind.client,
		&electrsd.client,
		false,
		false,
		true,
		false,
	)
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_details_pending_htlcs() {
	use ldk_node::{InboundHTLCStateDetails, OutboundHTLCStateDetails};

	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![
			node_a.onchain_payment().new_address().unwrap(),
			node_b.onchain_payment().new_address().unwrap(),
		],
		Amount::from_sat(1_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	open_channel(&node_a, &node_b, 500_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	for node in [&node_a, &node_b] {
		let channel = node.list_channels().remove(0);
		assert!(channel.pending_inbound_htlcs.is_empty());
		assert!(channel.pending_outbound_htlcs.is_empty());
		assert_eq!(channel.current_dust_exposure_msat, Some(0));
	}
	let initial_splice_out_maximum_sat = node_a.list_channels()[0].next_splice_out_maximum_sat;
	assert!(initial_splice_out_maximum_sat > 0);
	assert!(initial_splice_out_maximum_sat < 500_000);

	// Keep both a dust and a non-dust HTLC pending until we explicitly resolve them.
	let amounts_msat = [1_000, 10_000_000];
	let description =
		Bolt11InvoiceDescription::Direct(Description::new("pending HTLCs".to_owned()).unwrap());
	let mut payments = Vec::new();
	for (index, amount_msat) in amounts_msat.into_iter().enumerate() {
		let preimage = PaymentPreimage([index as u8 + 1; 32]);
		let payment_hash = PaymentHash::from(preimage);
		let invoice = node_b
			.bolt11_payment()
			.receive_for_hash(amount_msat, &description.clone().into(), 3600, payment_hash)
			.unwrap();
		let outbound_id = node_a.bolt11_payment().send(&invoice, None).unwrap();
		let (inbound_id, _) = expect_payment_claimable_event!(node_b, payment_hash, amount_msat);
		payments.push((outbound_id, inbound_id, payment_hash, preimage));
	}

	let outbound_channel = node_a.list_channels().remove(0);
	let inbound_channel = node_b.list_channels().remove(0);
	assert_eq!(outbound_channel.pending_outbound_htlcs.len(), 2);
	assert!(outbound_channel.pending_inbound_htlcs.is_empty());
	assert_eq!(inbound_channel.pending_inbound_htlcs.len(), 2);
	assert!(inbound_channel.pending_outbound_htlcs.is_empty());
	assert_eq!(outbound_channel.current_dust_exposure_msat, Some(amounts_msat[0]));
	assert_eq!(inbound_channel.current_dust_exposure_msat, Some(amounts_msat[0]));
	assert!(outbound_channel.next_splice_out_maximum_sat < initial_splice_out_maximum_sat);
	for (index, (_, _, payment_hash, _)) in payments.iter().enumerate() {
		let outbound = outbound_channel
			.pending_outbound_htlcs
			.iter()
			.find(|htlc| htlc.payment_hash == *payment_hash)
			.unwrap();
		let inbound = inbound_channel
			.pending_inbound_htlcs
			.iter()
			.find(|htlc| htlc.payment_hash == *payment_hash)
			.unwrap();
		assert_eq!(outbound.htlc_id, Some(inbound.htlc_id));
		assert_eq!(outbound.amount_msat, amounts_msat[index]);
		assert_eq!(inbound.amount_msat, amounts_msat[index]);
		assert_eq!(outbound.cltv_expiry, inbound.cltv_expiry);
		assert!(inbound.cltv_expiry > node_b.status().current_best_block.height);
		assert_eq!(outbound.state, Some(OutboundHTLCStateDetails::Committed));
		assert_eq!(inbound.state, Some(InboundHTLCStateDetails::Committed));
		assert_eq!(outbound.is_dust, index == 0);
		assert_eq!(inbound.is_dust, index == 0);
		assert_eq!(outbound.skimmed_fee_msat, None);
	}

	let (outbound_id, inbound_id, _, preimage) = payments[0];
	node_b.bolt11_payment().claim_for_id(inbound_id, preimage).unwrap();
	expect_payment_received_event!(node_b, amounts_msat[0]);
	expect_payment_successful_event!(node_a, outbound_id, None);
	let (outbound_channel, inbound_channel) =
		tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
			loop {
				let outbound_channel = node_a.list_channels().remove(0);
				let inbound_channel = node_b.list_channels().remove(0);
				if outbound_channel.pending_outbound_htlcs.len() == 1
					&& inbound_channel.pending_inbound_htlcs.len() == 1
				{
					break (outbound_channel, inbound_channel);
				}
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("claimed dust HTLC should disappear from channel details");
	assert!(outbound_channel.pending_inbound_htlcs.is_empty());
	assert!(inbound_channel.pending_outbound_htlcs.is_empty());
	let outbound = &outbound_channel.pending_outbound_htlcs[0];
	let inbound = &inbound_channel.pending_inbound_htlcs[0];
	assert_eq!(outbound.payment_hash, payments[1].2);
	assert_eq!(inbound.payment_hash, payments[1].2);
	assert_eq!(outbound.state, Some(OutboundHTLCStateDetails::Committed));
	assert_eq!(inbound.state, Some(InboundHTLCStateDetails::Committed));
	assert!(!outbound.is_dust);
	assert!(!inbound.is_dust);
	assert_eq!(outbound_channel.current_dust_exposure_msat, Some(0));
	assert_eq!(inbound_channel.current_dust_exposure_msat, Some(0));

	node_b.bolt11_payment().fail_for_id(payments[1].1).unwrap();
	let event = tokio::time::timeout(
		Duration::from_secs(common::INTEROP_TIMEOUT_SECS),
		node_a.next_event_async(),
	)
	.await
	.expect("timed out waiting for PaymentFailed event");
	match event {
		Event::PaymentFailed { payment_id, .. } => assert_eq!(payment_id, payments[1].0),
		event => panic!("unexpected event: {event:?}"),
	}
	node_a.event_handled().unwrap();

	tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
		loop {
			let channels = [node_a.list_channels().remove(0), node_b.list_channels().remove(0)];
			if channels.iter().all(|channel| {
				channel.pending_inbound_htlcs.is_empty()
					&& channel.pending_outbound_htlcs.is_empty()
			}) {
				for channel in channels {
					assert_eq!(channel.current_dust_exposure_msat, Some(0));
				}
				break;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("resolved HTLCs should disappear from channel details");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_full_cycle_force_close() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);
	do_channel_full_cycle(
		node_a,
		node_b,
		&bitcoind.client,
		&electrsd.client,
		false,
		false,
		true,
		true,
	)
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_full_cycle_force_close_trusted_no_reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, true);
	do_channel_full_cycle(
		node_a,
		node_b,
		&bitcoind.client,
		&electrsd.client,
		false,
		false,
		true,
		true,
	)
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn peer_removed_when_counterparty_force_closes_last_channel() {
	// When we open a channel outbound, we persist the counterparty so the background
	// reconnection task can reach them. If the counterparty then force-closes what turns out
	// to be their last channel with us, the channel is terminal and there is nothing left for
	// `channel_reestablish` to recover, so the peer should be dropped from the store rather
	// than reconnected to forever.
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	node_a.sync_wallets().unwrap();

	// node_a opens the channel, so node_a persists node_b in its peer store.
	open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let _user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	assert!(
		node_a.list_peers().iter().any(|p| p.node_id == node_b.node_id() && p.is_persisted),
		"node_a should persist node_b after opening a channel to it"
	);

	// The counterparty force-closes their last channel with us.
	node_b.force_close_channel(&user_channel_id_b, node_a.node_id(), None).unwrap();

	expect_event!(node_a, ChannelClosed);
	expect_event!(node_b, ChannelClosed);

	// node_a should have dropped node_b from its peer store. We assert on `is_persisted` rather
	// than peer presence so a lingering transient TCP connection doesn't mask the removal.
	assert!(
		!node_a.list_peers().iter().any(|p| p.node_id == node_b.node_id() && p.is_persisted),
		"node_a should drop node_b from its peer store after node_b force-closed the last channel"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_close_is_classified_for_a_channel_whose_facts_were_never_recorded() {
	// A node upgraded from a version that did not record channel facts, or one whose report of a
	// funding failed, has a live channel without facts on record. On start the node records the
	// outputs of its live channels, so the close of that channel is classified like any other.
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let config_a = random_config();
	let store_a = TestSyncStore::new(config_a.node_config.storage_dir_path.clone().into());
	let node_a = setup_node_with_store(&chain_source, config_a.clone(), store_a.clone());
	let node_b = setup_node(&chain_source, random_config());

	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	let funding_txo = open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Take node A back to the state of a node that never recorded the channel's facts.
	node_a.stop().unwrap();
	drop(node_a);
	let facts_keys = KVStore::list(&store_a, "channel_tx_facts", "").await.unwrap();
	assert!(!facts_keys.is_empty(), "opening the channel recorded its funding");
	for key in facts_keys {
		KVStore::remove(&store_a, "channel_tx_facts", "", &key, false).await.unwrap();
	}

	let node_a = setup_node_with_store(&chain_source, config_a, store_a.clone());
	assert!(
		!KVStore::list(&store_a, "channel_tx_facts", "").await.unwrap().is_empty(),
		"starting recorded the channel's funding from the node's channel state"
	);

	let node_addr_b = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.connect(node_b.node_id(), node_addr_b, false).unwrap();
	// Closing before channel reestablish completes fails with `ChannelClosingFailed`.
	wait_for_channel_ready_to_send(&node_a, &node_b, 0).await;
	let user_channel_id_a = node_a.list_channels().first().unwrap().user_channel_id;
	node_a.close_channel(&user_channel_id_a, node_b.node_id()).unwrap();
	expect_event!(node_a, ChannelClosed);
	expect_event!(node_b, ChannelClosed);
	wait_for_outpoint_spend(&electrsd.client, funding_txo).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let closes = node_a.list_payments_matching(|payment| {
		matches!(
			payment.kind,
			PaymentKind::Onchain { tx_type: Some(TransactionType::CooperativeClose { .. }), .. }
		)
	});
	assert_eq!(closes.len(), 1, "node_a classified the close of a channel it had no facts for");

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

// Polling Bitcoin Core connects the blocks a node missed while it was down to its wallet as part
// of starting, before any background task runs. A sweep that confirmed in those blocks is
// classified then, so the node's channel outputs must be on record by then.
#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_sweep_confirmed_while_down_is_classified_for_a_channel_whose_facts_were_never_recorded()
{
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);
	let config_a = random_config();
	let store_a = TestSyncStore::new(config_a.node_config.storage_dir_path.clone().into());
	let node_a = setup_node_with_store(&chain_source, config_a.clone(), store_a.clone());
	let node_b = setup_node(&chain_source, random_config());

	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	let funding_txo = open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Node B force-closes, and node A's balance comes back to it through its sweeper.
	let user_channel_id_b = node_b.list_channels().first().unwrap().user_channel_id;
	node_b.force_close_channel(&user_channel_id_b, node_a.node_id(), None).unwrap();
	expect_event!(node_a, ChannelClosed);
	expect_event!(node_b, ChannelClosed);
	wait_for_outpoint_spend(&electrsd.client, funding_txo).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node_a.sync_wallets().unwrap();
	if let Some(ldk_node::LightningBalance::ClaimableAwaitingConfirmations {
		confirmation_height,
		..
	}) = node_a.list_balances().lightning_balances.first()
	{
		let blocks_to_go = confirmation_height - node_a.status().current_best_block.height;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, blocks_to_go as usize).await;
		node_a.sync_wallets().unwrap();
	}
	for _ in 0..6 {
		if node_a.list_balances().lightning_balances.is_empty() {
			break;
		}
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		node_a.sync_wallets().unwrap();
	}
	let mut sweep_txid = None;
	for _ in 0..20 {
		node_a.sync_wallets().unwrap();
		match node_a.list_balances().pending_balances_from_channel_closures.first() {
			Some(ldk_node::PendingSweepBalance::BroadcastAwaitingConfirmation {
				latest_spending_txid,
				..
			}) => {
				sweep_txid = Some(*latest_spending_txid);
				break;
			},
			Some(ldk_node::PendingSweepBalance::PendingBroadcast { .. }) | None => {
				tokio::time::sleep(Duration::from_millis(500)).await;
			},
			Some(balance) => panic!("Unexpected balance state: {:?}", balance),
		}
	}
	let sweep_txid = sweep_txid.expect("the sweep was broadcast");
	wait_for_tx(&electrsd.client, sweep_txid).await;

	// Stop node A before the sweep confirms, and take it back to the state of a node that never
	// recorded the channel's facts and went down before its wallet saw the sweep. The wallet
	// polls every couple of seconds, so a poll may have caught the sweep in the moment between
	// broadcasting and stopping; such a node has no record of it, so that record goes with the
	// facts.
	node_a.stop().unwrap();
	drop(node_a);
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 8).await;
	let facts_keys = KVStore::list(&store_a, "channel_tx_facts", "").await.unwrap();
	assert!(!facts_keys.is_empty(), "the channel's funding and swept output were recorded");
	for key in facts_keys {
		KVStore::remove(&store_a, "channel_tx_facts", "", &key, false).await.unwrap();
	}
	let sweep_record_key = sweep_txid.to_byte_array().as_hex().to_string();
	for namespace in ["payments", "pending_payments"] {
		if KVStore::list(&store_a, namespace, "").await.unwrap().contains(&sweep_record_key) {
			KVStore::remove(&store_a, namespace, "", &sweep_record_key, false).await.unwrap();
		}
	}

	// Starting connects the blocks node A missed to its wallet, the sweep among them.
	let node_a = setup_node_with_store(&chain_source, config_a, store_a.clone());
	node_a.sync_wallets().unwrap();

	let sweeps = node_a.list_payments_matching(|payment| {
		matches!(
			payment.kind,
			PaymentKind::Onchain { txid, tx_type: Some(TransactionType::Sweep { .. }), .. }
				if txid == sweep_txid
		)
	});
	assert_eq!(sweeps.len(), 1, "node_a classified the sweep that confirmed while it was down");

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_full_cycle_0conf() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, true, false);
	do_channel_full_cycle(
		node_a,
		node_b,
		&bitcoind.client,
		&electrsd.client,
		true,
		false,
		true,
		false,
	)
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_full_cycle_0reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);
	do_channel_full_cycle(
		node_a,
		node_b,
		&bitcoind.client,
		&electrsd.client,
		false,
		true,
		true,
		false,
	)
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_full_cycle_0conf_0reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, true, false);
	do_channel_full_cycle(
		node_a,
		node_b,
		&bitcoind.client,
		&electrsd.client,
		true,
		true,
		true,
		false,
	)
	.await;
}

// The handler answers a failed write of a channel's facts two ways. The funding this node
// generates is withheld from LDK until its facts are on record, since nothing may broadcast a
// transaction this node could not classify: the event is replayed. Every other report accompanies
// a transaction already released, so its failure is logged and the event proceeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_funding_is_withheld_until_its_facts_are_recorded() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let store_a = NamespaceWriteFailingStore::new("channel_tx_facts");
	let node_a = setup_node_with_store(&chain_source, random_config(), store_a.clone());
	let store_b = NamespaceWriteFailingStore::new("channel_tx_facts");
	let node_b = setup_node_with_store(&chain_source, random_config(), store_b.clone());

	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	store_a.fail_writes(true);
	store_b.fail_writes(true);
	let address_b = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.open_channel(node_b.node_id(), address_b, 1_000_000, None, None, None).unwrap();

	// While node A cannot record what the funding transaction is, the transaction stays with
	// node A: the channel becomes pending for neither node.
	let withheld = tokio::time::timeout(Duration::from_secs(3), node_a.next_event_async()).await;
	assert!(
		withheld.is_err(),
		"node_a released a funding transaction before recording its facts: {:?}",
		withheld
	);
	assert!(KVStore::list(&store_a, "channel_tx_facts", "").await.unwrap().is_empty());

	// Once the facts can be recorded, the replayed event records them and hands the funding over.
	store_a.fail_writes(false);
	let funding_txo = expect_channel_pending_event!(node_a, node_b.node_id());
	assert_eq!(KVStore::list(&store_a, "channel_tx_facts", "").await.unwrap().len(), 1);

	// Node B's reports of the funding output fail throughout and are only logged: the channel
	// becomes pending and ready for it all the same.
	expect_channel_pending_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, funding_txo.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	assert!(KVStore::list(&store_b, "channel_tx_facts", "").await.unwrap().is_empty());

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

// LDK reports the output a claim paid this wallet at the very depth the claim's payment record
// graduates at. Polling Bitcoin Core connects each block to the wallet before the channel monitor,
// so the record graduates unclassified, and only the classification the event handler runs after
// recording the report gives the claim its type.
#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_claim_is_classified_after_its_record_graduated() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a, addr_b],
		Amount::from_sat(2_125_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let funding_txo = open_channel(&node_a, &node_b, 1_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	let channel_id = node_b.list_channels()[0].channel_id;

	// Node B holds the payment node A makes it, so the HTLC is still outstanding when node A
	// force-closes. Supplying the preimage then has node B's monitor claim the HTLC output of
	// node A's commitment transaction straight to node B's wallet.
	let preimage = PaymentPreimage([7u8; 32]);
	let payment_hash = PaymentHash(Sha256Hash::hash(&preimage.0).to_byte_array());
	let amount_msat = 50_000_000;
	let description =
		Bolt11InvoiceDescription::Direct(Description::new("held".to_string()).unwrap());
	let invoice = node_b
		.bolt11_payment()
		.receive_for_hash(amount_msat, &description.into(), 9217, payment_hash)
		.unwrap();
	node_a.bolt11_payment().send(&invoice, None).unwrap();
	let (payment_id, claimable_amount_msat) =
		expect_payment_claimable_event!(node_b, payment_hash, amount_msat);

	node_a.force_close_channel(&user_channel_id_a, node_b.node_id(), None).unwrap();
	expect_event!(node_a, ChannelClosed);
	expect_event!(node_b, ChannelClosed);

	node_b.bolt11_payment().claim_for_id(payment_id, preimage).unwrap();
	expect_payment_received_event!(node_b, claimable_amount_msat);

	let onchain_payments = |node: &TestNode| -> Vec<PaymentDetails> {
		node.list_all_payments()
			.into_iter()
			.filter(|payment| matches!(payment.kind, PaymentKind::Onchain { .. }))
			.collect()
	};
	let payment_of = |node: &TestNode, txid: Txid| -> PaymentDetails {
		onchain_payments(node)
			.into_iter()
			.find(
				|payment| matches!(payment.kind, PaymentKind::Onchain { txid: t, .. } if t == txid),
			)
			.unwrap()
	};

	// The claim is node B's first channel transaction on record: nothing of node A's commitment
	// transaction pays node B's wallet. It is recorded once confirmed, unclassified.
	let before: Vec<PaymentId> = onchain_payments(&node_b).iter().map(|p| p.id).collect();
	wait_for_outpoint_spend(&electrsd.client, funding_txo).await;
	let mut claim_txid = None;
	for _ in 0..5 {
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();
		let new: Vec<PaymentDetails> =
			onchain_payments(&node_b).into_iter().filter(|p| !before.contains(&p.id)).collect();
		if let Some(claim) = new.first() {
			assert_eq!(new.len(), 1, "node_b recorded more than its claim: {:?}", new);
			assert_eq!(claim.direction, PaymentDirection::Inbound);
			match claim.kind {
				PaymentKind::Onchain { txid, tx_type: None, .. } => claim_txid = Some(txid),
				ref kind => {
					panic!("node_b's claim was classified before it was reported: {:?}", kind)
				},
			}
			break;
		}
	}
	let claim_txid = claim_txid.expect("node_b never recorded its claim");

	// The block that graduates the record reaches the wallet first, so the record graduates
	// before the report of what the claim paid is recorded and used to classify it.
	for _ in 0..6 {
		if payment_of(&node_b, claim_txid).status == PaymentStatus::Succeeded {
			break;
		}
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();
	}
	assert_eq!(payment_of(&node_b, claim_txid).status, PaymentStatus::Succeeded);

	let classified = async {
		loop {
			if let PaymentKind::Onchain { tx_type: Some(tx_type), .. } =
				payment_of(&node_b, claim_txid).kind
			{
				break tx_type;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	};
	let tx_type = tokio::time::timeout(Duration::from_secs(10), classified)
		.await
		.expect("node_b never classified its claim from the report of what it paid");
	assert_eq!(
		tx_type,
		TransactionType::Claim { counterparty_node_id: node_a.node_id(), channel_id }
	);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn channel_open_fails_when_funds_insufficient() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();

	let premine_amount_sat = 100_000;

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a, addr_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
	assert_eq!(node_b.list_balances().spendable_onchain_balance_sats, premine_amount_sat);

	println!("\nA -- open_channel -> B");
	assert_eq!(
		Err(NodeError::InsufficientFunds),
		node_a.open_channel(
			node_b.node_id(),
			node_b.listening_addresses().unwrap().first().unwrap().clone(),
			120000,
			None,
			None,
			None,
		)
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn multi_hop_sending() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	// Setup and fund 5 nodes
	let mut nodes = Vec::new();
	for _ in 0..5 {
		let config = random_config();
		let mut sync_config = EsploraSyncConfig::default();
		sync_config.background_sync_config = None;
		setup_builder!(builder, config.node_config);
		builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
		let node = builder.build(config.node_entropy.into()).unwrap();
		node.start().unwrap();
		nodes.push(node);
	}

	let addresses = nodes.iter().map(|n| n.onchain_payment().new_address().unwrap()).collect();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		addresses,
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	for n in &nodes {
		n.sync_wallets().unwrap();
		assert_eq!(n.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
		assert_eq!(n.next_event(), None);
	}

	// Setup channel topology:
	//                    (1M:0)- N2 -(1M:0)
	//                   /                  \
	//  N0 -(100k:0)-> N1                    N4
	//                   \                  /
	//                    (1M:0)- N3 -(1M:0)

	open_channel(&nodes[0], &nodes[1], 100_000, true, &electrsd).await;
	open_channel(&nodes[1], &nodes[2], 1_000_000, true, &electrsd).await;
	// The wallet learns of a funding transaction's change only from a sync, and the second
	// channel is funded from the change of the first.
	nodes[1].sync_wallets().unwrap();
	open_channel(&nodes[1], &nodes[3], 1_000_000, true, &electrsd).await;
	open_channel(&nodes[2], &nodes[4], 1_000_000, true, &electrsd).await;
	open_channel(&nodes[3], &nodes[4], 1_000_000, true, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	for n in &nodes {
		n.sync_wallets().unwrap();
	}

	expect_event!(nodes[0], ChannelReady);
	expect_event!(nodes[1], ChannelReady);
	expect_event!(nodes[1], ChannelReady);
	expect_event!(nodes[1], ChannelReady);
	expect_event!(nodes[2], ChannelReady);
	expect_event!(nodes[2], ChannelReady);
	expect_event!(nodes[3], ChannelReady);
	expect_event!(nodes[3], ChannelReady);
	expect_event!(nodes[4], ChannelReady);
	expect_event!(nodes[4], ChannelReady);

	// Sleep a bit for gossip to propagate.
	tokio::time::sleep(std::time::Duration::from_secs(1)).await;

	let route_params = RouteParametersConfig {
		max_total_routing_fee_msat: Some(75_000),
		max_total_cltv_expiry_delta: 1000,
		max_path_count: 10,
		max_channel_saturation_power_of_half: 2,
	};

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let invoice = nodes[4]
		.bolt11_payment()
		.receive(2_500_000, &invoice_description.clone().into(), 9217)
		.unwrap();
	let outbound_payment_id = nodes[0].bolt11_payment().send(&invoice, Some(route_params)).unwrap();

	expect_event!(nodes[1], PaymentForwarded);

	// We expect that the payment goes through N2 or N3, so we check both for the PaymentForwarded event.
	let node_2_fwd_event = matches!(nodes[2].next_event(), Some(Event::PaymentForwarded { .. }));
	let node_3_fwd_event = matches!(nodes[3].next_event(), Some(Event::PaymentForwarded { .. }));
	assert!(node_2_fwd_event || node_3_fwd_event);

	expect_payment_received_event!(&nodes[4], 2_500_000);
	let fee_paid_msat = Some(2000);
	expect_payment_successful_event!(nodes[0], outbound_payment_id, Some(fee_paid_msat));

	// N1 forwarded the payment, so it records the forward against both of its channels: the one it
	// received on and the one it sent on. N0 only sent, so it records nothing.
	let forwarding = nodes[1].forwarding_analytics();
	assert_eq!(forwarding.tracking_mode(), ForwardedPaymentTrackingMode::Stats);

	let inbound_channel_id = nodes[1]
		.list_channels()
		.iter()
		.find(|c| c.counterparty.node_id == nodes[0].node_id())
		.unwrap()
		.channel_id;
	let inbound_stats = forwarding.channel_stats(&inbound_channel_id).unwrap().unwrap();
	assert_eq!(inbound_stats.inbound_payments_forwarded, 1);
	assert_eq!(inbound_stats.outbound_payments_forwarded, 0);
	assert_eq!(inbound_stats.counterparty_node_id, Some(nodes[0].node_id()));
	// Fees are attributed to the incoming channel, so all of N1's fee lands here.
	let fee_earned_msat = inbound_stats.total_fee_earned_msat.unwrap();
	assert!(fee_earned_msat > 0);
	assert_eq!(inbound_stats.total_outbound_amount_msat, 0);

	// Exactly one of N1's two outgoing channels carried the forward, since the payment took either
	// the N2 or the N3 route.
	let outbound_stats = forwarding
		.list_channel_stats(None)
		.unwrap()
		.stats
		.into_iter()
		.filter(|s| s.outbound_payments_forwarded > 0)
		.collect::<Vec<_>>();
	assert_eq!(outbound_stats.len(), 1);
	assert_eq!(outbound_stats[0].outbound_payments_forwarded, 1);
	assert_eq!(outbound_stats[0].inbound_payments_forwarded, 0);
	assert_ne!(outbound_stats[0].channel_id, inbound_channel_id);

	// N1 sends on more than the recipient gets, because the next hop takes a fee of its own too.
	// What N1 received is what it sent on plus the fee it kept.
	assert!(outbound_stats[0].total_outbound_amount_msat > 2_500_000);
	assert_eq!(
		inbound_stats.total_inbound_amount_msat,
		outbound_stats[0].total_outbound_amount_msat + fee_earned_msat
	);

	// `Stats` is the default mode, so no per-payment detail is kept.
	assert!(forwarding.list_payments(None).unwrap().payments.is_empty());

	assert!(nodes[0].forwarding_analytics().list_channel_stats(None).unwrap().stats.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn forwarding_to_unannounced_channels() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	for allow_forwarding in [false, true] {
		let node_a = setup_node(&chain_source, random_config());
		let mut router_config = random_config();
		if !allow_forwarding {
			router_config.node_config.node_alias = None;
		}
		let node_b = setup_node(&chain_source, router_config);
		let node_c = setup_node(&chain_source, random_config());

		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![
				node_a.onchain_payment().new_address().unwrap(),
				node_b.onchain_payment().new_address().unwrap(),
				node_c.onchain_payment().new_address().unwrap(),
			],
			Amount::from_sat(5_000_000),
		)
		.await;
		for node in [&node_a, &node_b, &node_c] {
			node.sync_wallets().unwrap();
		}

		// A -> B -> C uses only unannounced channels. B has no liquidity-provider or async role;
		// its alias and listening addresses determine whether it accepts the forward.
		open_channel(&node_a, &node_b, 1_000_000, false, &electrsd).await;
		open_channel(&node_b, &node_c, 1_000_000, false, &electrsd).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		for node in [&node_a, &node_b, &node_c] {
			node.sync_wallets().unwrap();
		}
		expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_events!(node_b, node_a.node_id(), node_c.node_id());
		expect_channel_ready_event!(node_c, node_b.node_id());

		let amount_msat = 2_500_000;
		let description = Bolt11InvoiceDescription::Direct(
			Description::new("Unannounced channel forwarding".to_string()).unwrap(),
		);
		let invoice =
			node_c.bolt11_payment().receive(amount_msat, &description.into(), 3600).unwrap();
		assert!(!invoice.route_hints().is_empty());
		let payment_id = node_a.bolt11_payment().send(&invoice, None).unwrap();

		if allow_forwarding {
			expect_event!(node_b, PaymentForwarded);
			expect_payment_received_event!(node_c, amount_msat);
			expect_payment_successful_event!(node_a, payment_id, Some(Some(1000)));
		} else {
			expect_event!(node_a, PaymentFailed);
			assert_eq!(node_a.payment(&payment_id).unwrap().unwrap().status, PaymentStatus::Failed);
			assert_eq!(node_b.next_event(), None);
			assert_eq!(node_c.next_event(), None);
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn detailed_forwarded_payment_tracking() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let node_a = setup_node(&chain_source, random_config());
	let mut router_config = random_config();
	router_config.node_config.forwarded_payment_tracking_mode =
		ForwardedPaymentTrackingMode::Detailed;
	let node_b = setup_node(&chain_source, router_config);
	let node_c = setup_node(&chain_source, random_config());

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();
	let addr_c = node_c.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a, addr_b, addr_c],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	for node in [&node_a, &node_b, &node_c] {
		node.sync_wallets().unwrap();
	}

	// A -> B -> C, announced so that A can find the route through B.
	open_channel(&node_a, &node_b, 1_000_000, true, &electrsd).await;
	open_channel(&node_b, &node_c, 1_000_000, true, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	for node in [&node_a, &node_b, &node_c] {
		node.sync_wallets().unwrap();
	}

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_events!(node_b, node_a.node_id(), node_c.node_id());
	expect_channel_ready_event!(node_c, node_b.node_id());

	// Sleep a bit for gossip to propagate.
	tokio::time::sleep(Duration::from_secs(1)).await;

	let forwarding = node_b.forwarding_analytics();
	assert_eq!(forwarding.tracking_mode(), ForwardedPaymentTrackingMode::Detailed);

	let amount_msat = 2_500_000;
	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("detailed")).unwrap());
	let invoice =
		node_c.bolt11_payment().receive(amount_msat, &invoice_description.into(), 3600).unwrap();
	let payment_id = node_a.bolt11_payment().send(&invoice, None).unwrap();

	expect_event!(node_b, PaymentForwarded);
	expect_payment_received_event!(node_c, amount_msat);
	expect_payment_successful_event!(node_a, payment_id, None);

	// In `Detailed` mode the forward is kept as an individual record until its bucket closes.
	let page = forwarding.list_payments(None).unwrap();
	assert_eq!(page.payments.len(), 1);
	assert!(page.next_page_token.is_none());
	let details = &page.payments[0];

	let inbound_channel_id = node_b
		.list_channels()
		.iter()
		.find(|c| c.counterparty.node_id == node_a.node_id())
		.unwrap()
		.channel_id;
	let outbound_channel_id = node_b
		.list_channels()
		.iter()
		.find(|c| c.counterparty.node_id == node_c.node_id())
		.unwrap()
		.channel_id;
	assert_eq!(details.prev_channel_id, inbound_channel_id);
	assert_eq!(details.next_channel_id, outbound_channel_id);
	assert_eq!(details.prev_node_id, Some(node_a.node_id()));
	assert_eq!(details.next_node_id, Some(node_c.node_id()));
	assert_eq!(details.outbound_amount_forwarded_msat, Some(amount_msat));
	assert!(!details.claim_from_onchain_tx);

	let fee_earned_msat = details.total_fee_earned_msat.unwrap();
	assert_eq!(details.inbound_amount_forwarded_msat, Some(amount_msat + fee_earned_msat));

	// The opaque id round-trips through the single-payment lookup.
	assert_eq!(forwarding.payment(&details.id).unwrap().as_ref(), Some(details));
	assert!(forwarding.payment(&ForwardedPaymentId([0; 32])).unwrap().is_none());

	// Channel statistics are recorded in both modes, so they agree with the detail record.
	let inbound_stats = forwarding.channel_stats(&inbound_channel_id).unwrap().unwrap();
	assert_eq!(inbound_stats.inbound_payments_forwarded, 1);
	assert_eq!(inbound_stats.total_fee_earned_msat, Some(fee_earned_msat));
	let outbound_stats = forwarding.channel_stats(&outbound_channel_id).unwrap().unwrap();
	assert_eq!(outbound_stats.outbound_payments_forwarded, 1);
	assert_eq!(outbound_stats.total_outbound_amount_msat, amount_msat);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn back_to_back_onchain_sends_before_sync() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	// Without background sync, so that the wallet does not learn of the first send in between.
	let node = setup_node(&TestChainSource::Esplora(&electrsd), random_config());

	let funding_address = node.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![funding_address],
		Amount::from_sat(500_000),
	)
	.await;
	node.sync_wallets().unwrap();

	let first_address = bitcoind.client.new_address().unwrap();
	let second_address = bitcoind.client.new_address().unwrap();
	let first_txid = node.onchain_payment().send_to_address(&first_address, 100_000, None).unwrap();
	let second_txid =
		node.onchain_payment().send_to_address(&second_address, 100_000, None).unwrap();

	wait_for_tx(&electrsd.client, first_txid).await;
	wait_for_tx(&electrsd.client, second_txid).await;

	let mempool = bitcoind.client.get_raw_mempool().unwrap().into_model().unwrap();
	assert!(
		mempool.0.contains(&first_txid) && mempool.0.contains(&second_txid),
		"both back-to-back transactions must coexist in the mempool"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn back_to_back_channel_opens_before_sync() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	// Without background sync, so that the wallet does not learn of the first funding in between.
	let chain_source = TestChainSource::Esplora(&electrsd);
	let node_a = setup_node(&chain_source, random_config());
	let node_b = setup_node(&chain_source, random_config());

	let funding_address = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![funding_address],
		Amount::from_sat(500_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	let first_funding_txo = open_channel_no_wait(&node_a, &node_b, 100_000, None, false).await;

	// The wallet's only coin is spent by the first channel's funding transaction, and its change
	// is unknown to the wallet until the next sync.
	let node_b_address = node_b.listening_addresses().unwrap().first().unwrap().clone();
	assert_eq!(
		node_a.open_channel(node_b.node_id(), node_b_address, 100_000, None, None, None),
		Err(NodeError::InsufficientFunds)
	);

	wait_for_tx(&electrsd.client, first_funding_txo.txid).await;
	node_a.sync_wallets().unwrap();
	let second_funding_txo = open_channel_no_wait(&node_a, &node_b, 100_000, None, false).await;
	wait_for_tx(&electrsd.client, second_funding_txo.txid).await;

	let mempool = bitcoind.client.get_raw_mempool().unwrap().into_model().unwrap();
	assert!(
		mempool.0.contains(&first_funding_txo.txid) && mempool.0.contains(&second_funding_txo.txid),
		"both funding transactions must coexist in the mempool"
	);
}

/// Logged by a node as it starts, for every wallet output it unlocks as no channel refers to it.
const UNLOCKED_UNREFERENCED_OUTPUT: &str = "no channel refers to";

/// Funds `node_a` with two coins and opens a channel from it to `node_b`, returning `node_a`'s id
/// for the channel once it is ready.
async fn open_channel_keeping_a_coin(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, node_a: &TestNode, node_b: &TestNode,
) -> UserChannelId {
	let addresses_a = (0..2).map(|_| node_a.onchain_payment().new_address().unwrap()).collect();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		addresses_a,
		Amount::from_sat(1_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	open_channel(node_a, node_b, 500_000, false, electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	user_channel_id_a
}

/// The inputs of a splice LDK still tracks when the node starts stay locked. Pinned to Esplora so
/// that node A's wallet syncs only on demand: it has not seen the splice transaction, and the
/// locks are all that keeps its inputs from being spent again.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn inputs_of_a_pending_splice_stay_locked_across_restart() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let logs_a = Arc::new(CollectingLogWriter::new());
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	config_a.log_writer = TestLogWriter::Custom(logs_a.clone());
	let node_a = setup_node(&chain_source, config_a.clone());
	let node_b = setup_node(&chain_source, random_config());
	let user_channel_id_a =
		open_channel_keeping_a_coin(&bitcoind, &electrsd, &node_a, &node_b).await;

	let spendable_before_sats = node_a.list_balances().spendable_onchain_balance_sats;
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 300_000, None).unwrap();
	let splice_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_tx(&electrsd.client, splice_txo.txid).await;
	let spendable_locked_sats = node_a.list_balances().spendable_onchain_balance_sats;
	assert!(spendable_locked_sats <= spendable_before_sats - 300_000);

	node_a.stop().unwrap();
	drop(node_a);
	let node_a = setup_node(&chain_source, config_a);

	assert_eq!(logs_a.count(UNLOCKED_UNREFERENCED_OUTPUT), 0);
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, spendable_locked_sats);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// The inputs of a splice LDK no longer tracks when the node starts are unlocked. The splice is
/// initiated while disconnected, so LDK holds its contribution without negotiating or persisting
/// it, and drops it across the restart.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn inputs_of_a_splice_lost_across_restart_are_unlocked() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let logs_a = Arc::new(CollectingLogWriter::new());
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	config_a.log_writer = TestLogWriter::Custom(logs_a.clone());
	let node_a = setup_node(&chain_source, config_a.clone());
	let node_b = setup_node(&chain_source, random_config());
	let user_channel_id_a =
		open_channel_keeping_a_coin(&bitcoind, &electrsd, &node_a, &node_b).await;

	let spendable_before_sats = node_a.list_balances().spendable_onchain_balance_sats;
	node_a.disconnect(node_b.node_id()).unwrap();
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 300_000, None).unwrap();
	let spendable_locked_sats = node_a.list_balances().spendable_onchain_balance_sats;
	assert!(spendable_locked_sats <= spendable_before_sats - 300_000);

	node_a.stop().unwrap();
	drop(node_a);
	let node_a = setup_node(&chain_source, config_a);

	// LDK also reports the contribution it dropped, which returns its inputs as well. The log
	// line tells that they were returned before that report was handled.
	assert!(logs_a.count(UNLOCKED_UNREFERENCED_OUTPUT) > 0);
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, spendable_before_sats);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A node that has an outbound channel awaiting confirmation without a record of the inputs its
/// funding transaction spends cannot tell that channel's locks from leftovers, and keeps every
/// lock when it starts. Pinned to Esplora so that node A's wallet syncs only on demand.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn locks_are_kept_across_restart_while_a_pending_funding_has_no_recorded_inputs() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let logs_a = Arc::new(CollectingLogWriter::new());
	let mut config_a = random_config();
	config_a.log_writer = TestLogWriter::Custom(logs_a.clone());
	let store_a = TestSyncStore::new(config_a.node_config.storage_dir_path.clone().into());
	let node_a = setup_node_with_store(&chain_source, config_a.clone(), store_a.clone());
	let node_b = setup_node(&chain_source, random_config());

	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(1_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	let funding_txo = open_channel_no_wait(&node_a, &node_b, 500_000, None, false).await;
	wait_for_tx(&electrsd.client, funding_txo.txid).await;
	// The wallet's only coin is locked, and the funding transaction's change unknown to it.
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, 0);

	node_a.stop().unwrap();
	drop(node_a);
	let facts_keys = KVStore::list(&store_a, "channel_tx_facts", "").await.unwrap();
	assert!(!facts_keys.is_empty(), "opening the channel recorded its funding");
	for key in facts_keys {
		KVStore::remove(&store_a, "channel_tx_facts", "", &key, false).await.unwrap();
	}
	let node_a = setup_node_with_store(&chain_source, config_a, store_a);

	assert_eq!(logs_a.count(UNLOCKED_UNREFERENCED_OUTPUT), 0);
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, 0);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn split_underpaid_bolt11_payment() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);
	let node_c = setup_node(&chain_source, random_config());

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();
	let addr_c = node_c.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a, addr_b, addr_c],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	for node in [&node_a, &node_b, &node_c] {
		node.sync_wallets().unwrap();
		assert_eq!(node.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
	}

	// The receiver opens both channels and pushes liquidity to both payers so each payer can send
	// half of the invoice back.
	let channel_amount_sat = 1_000_000;
	let push_amount_msat = Some(500_000_000);
	for payer in [&node_a, &node_b] {
		node_c
			.open_channel(
				payer.node_id(),
				payer.listening_addresses().unwrap().first().unwrap().clone(),
				channel_amount_sat,
				push_amount_msat,
				None,
				None,
			)
			.unwrap();

		let funding_txo_c = expect_channel_pending_event!(node_c, payer.node_id());
		let funding_txo_payer = expect_channel_pending_event!(payer, node_c.node_id());
		assert_eq!(funding_txo_c, funding_txo_payer);
		wait_for_tx(&electrsd.client, funding_txo_c.txid).await;

		node_c.sync_wallets().unwrap();
	}

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	for node in [&node_a, &node_b, &node_c] {
		node.sync_wallets().unwrap();
	}

	expect_channel_ready_events!(node_c, node_a.node_id(), node_b.node_id());
	expect_channel_ready_event!(node_a, node_c.node_id());
	expect_channel_ready_event!(node_b, node_c.node_id());

	let amount_msat = 100_000_000;
	let half_amount_msat = amount_msat / 2;
	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("split")).unwrap());
	let invoice =
		node_c.bolt11_payment().receive(amount_msat, &invoice_description.into(), 3600).unwrap();

	// Each payer sends only half the invoice amount, while declaring the full invoice amount as
	// the total MPP value. The receiver should claim only once both HTLCs arrive.
	let payment_id_a = node_a
		.bolt11_payment()
		.send_using_amount_underpaying(&invoice, half_amount_msat, None)
		.unwrap();
	let payment_id_b = node_b
		.bolt11_payment()
		.send_using_amount_underpaying(&invoice, half_amount_msat, None)
		.unwrap();

	let receiver_payment_id = expect_payment_received_event!(node_c, amount_msat);
	expect_payment_successful_event!(node_a, payment_id_a, None);
	expect_payment_successful_event!(node_b, payment_id_b, None);

	// The receiver records the full invoice amount; each payer records only its own half.
	let receiver_payments = node_c.list_payments_matching(|p| p.id == receiver_payment_id);
	assert_eq!(receiver_payments.len(), 1);
	assert_eq!(receiver_payments.first().unwrap().amount_msat, Some(amount_msat));

	let node_a_payments = node_a.list_payments_matching(|p| p.id == payment_id_a);
	assert_eq!(node_a_payments.len(), 1);
	assert_eq!(node_a_payments.first().unwrap().amount_msat, Some(half_amount_msat));

	let node_b_payments = node_b.list_payments_matching(|p| p.id == payment_id_b);
	assert_eq!(node_b_payments.len(), 1);
	assert_eq!(node_b_payments.first().unwrap().amount_msat, Some(half_amount_msat));
}

#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn startup_syncs_lightning_wallet_esplora() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	do_test_startup_syncs_lightning_wallet(
		TestChainSource::Esplora(&electrsd),
		&bitcoind,
		&electrsd,
	)
	.await;
}

#[cfg(feature = "chain-esplora")]
async fn do_test_startup_syncs_lightning_wallet(
	chain_source: TestChainSource<'_>, bitcoind: &BitcoinD, electrsd: &ElectrsD,
) {
	let config = random_config();
	setup_builder!(builder, config.node_config);
	// Disable background synchronization so only startup can advance the Lightning tip.
	configure_chain_source(&chain_source, &mut builder, &config);
	let node = builder.build(config.node_entropy.into()).unwrap();
	assert!(node.status().latest_lightning_wallet_sync_timestamp.is_none());
	assert!(node.status().latest_onchain_wallet_sync_timestamp.is_none());

	// Check both the first start and restarting the same node after the chain advances.
	for _ in 0..2 {
		let previous_tip = node.status().current_best_block;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		let chain_info = bitcoind.client.get_blockchain_info().unwrap();
		let expected_hash =
			bitcoind.client.get_block_hash(chain_info.blocks as u64).unwrap().block_hash().unwrap();
		assert_ne!(previous_tip.block_hash, expected_hash);

		node.start().unwrap();
		let status = node.status();
		assert_eq!(
			status.current_best_block.block_hash, expected_hash,
			"startup must synchronize the Lightning wallet before returning",
		);
		assert_eq!(status.current_best_block.height as i64, chain_info.blocks);
		assert!(status.latest_lightning_wallet_sync_timestamp.is_some());
		assert!(status.latest_fee_rate_cache_update_timestamp.is_some());
		assert!(
			status.latest_onchain_wallet_sync_timestamp.is_none(),
			"startup must leave the BDK wallet for background or manual synchronization",
		);
		node.stop().unwrap();
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn start_stop_reinit() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let config = random_config();

	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let test_sync_store = TestSyncStore::new(config.node_config.storage_dir_path.clone().into());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;
	setup_builder!(builder, config.node_config);
	builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));

	let node =
		builder.build_with_store(config.node_entropy.into(), test_sync_store.clone()).unwrap();
	node.start().unwrap();

	let expected_node_id = node.node_id();
	assert_eq!(node.start(), Err(NodeError::AlreadyRunning));

	let funding_address = node.onchain_payment().new_address().unwrap();

	assert_eq!(node.list_balances().total_onchain_balance_sats, 0);

	let expected_amount = Amount::from_sat(100000);
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![funding_address],
		expected_amount,
	)
	.await;

	node.sync_wallets().unwrap();
	assert_eq!(node.list_balances().spendable_onchain_balance_sats, expected_amount.to_sat());

	let log_file = format!("{}/ldk_node.log", config.node_config.clone().storage_dir_path);
	assert!(std::path::Path::new(&log_file).exists());

	node.stop().unwrap();
	assert_eq!(node.stop(), Err(NodeError::NotRunning));

	node.start().unwrap();
	assert_eq!(node.start(), Err(NodeError::AlreadyRunning));

	node.stop().unwrap();
	assert_eq!(node.stop(), Err(NodeError::NotRunning));
	drop(node);

	setup_builder!(builder, config.node_config);
	builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));

	let reinitialized_node =
		builder.build_with_store(config.node_entropy.into(), test_sync_store).unwrap();
	reinitialized_node.start().unwrap();
	assert_eq!(reinitialized_node.node_id(), expected_node_id);

	assert_eq!(
		reinitialized_node.list_balances().spendable_onchain_balance_sats,
		expected_amount.to_sat()
	);

	reinitialized_node.sync_wallets().unwrap();
	assert_eq!(
		reinitialized_node.list_balances().spendable_onchain_balance_sats,
		expected_amount.to_sat()
	);

	reinitialized_node.stop().unwrap();
}

// The scores-sync task runs alongside LDK's background processor, which claims the runtime's
// single background-processor slot; startup must not panic with both configured.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn start_stop_with_pathfinding_scores_sync() {
	let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let config = random_config();

	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;
	setup_builder!(builder, config.node_config);
	builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	builder.set_pathfinding_scores_source(esplora_url);

	let node = builder.build(config.node_entropy.into()).unwrap();
	node.start().unwrap();
	node.stop().unwrap();
}

// A `start` that fails part-way through has to wind down whatever it already spawned. Here we take
// one of the node's listening addresses before starting, so binding it fails only after the
// wallet-sync, RGS and pathfinding-scores tasks have been spawned.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn failed_start_winds_down_background_tasks() {
	let (_bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let config = random_config();

	let listening_address =
		config.node_config.listening_addresses.as_ref().unwrap().first().unwrap().to_string();
	let squatter = std::net::TcpListener::bind(&listening_address).unwrap();

	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let log_writer = Arc::new(CollectingLogWriter::new());
	setup_builder!(builder, config.node_config);
	// Background syncing stays enabled, so the wallet-sync task is still running when binding
	// fails.
	builder.set_chain_source_esplora(esplora_url.clone(), None);
	builder.set_pathfinding_scores_source(esplora_url);
	// Nothing listens on port 1: the RGS task only needs to be spawned, not to succeed.
	builder.set_gossip_source_rgs("http://127.0.0.1:1".to_string());
	builder.set_custom_logger(log_writer.clone());

	let node = builder.build(config.node_entropy.into()).unwrap();

	assert_eq!(node.start(), Err(NodeError::InvalidSocketAddress));
	assert!(!node.status().is_running);
	assert_eq!(node.stop(), Err(NodeError::NotRunning));

	// The failed startup ran the full shutdown sequence, rather than leaving the tasks it had
	// already spawned running behind a node that never came up.
	assert!(log_writer.contains("Stopped all background tasks"));
	assert!(log_writer.contains("Disconnected all network peers."));
	// The wallet-sync task only exits on the shutdown signal, so this shows a task that was
	// still running got stopped.
	assert!(log_writer.contains("Stopping background syncing on-chain wallet."));

	// Having wound everything down, the node comes up cleanly once the address is free again.
	drop(squatter);
	node.start().unwrap();
	node.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_send_receive() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();
	// This is a Bitcoin Testnet address. Sending funds to this address from the Regtest network will fail
	let static_address = "tb1q0d40e5rta4fty63z64gztf8c3v20cvet6v2jdh";
	let unchecked_address = Address::<NetworkUnchecked>::from_str(static_address).unwrap();
	let addr_c = unchecked_address.assume_checked();

	let premine_amount_sat = 1_100_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a.clone(), addr_b.clone()],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
	assert_eq!(node_b.list_balances().spendable_onchain_balance_sats, premine_amount_sat);

	let node_a_payments = node_a.list_all_payments();
	let node_b_payments = node_b.list_all_payments();
	for payments in [&node_a_payments, &node_b_payments] {
		assert_eq!(payments.len(), 1)
	}
	for p in [node_a_payments.first().unwrap(), node_b_payments.first().unwrap()] {
		assert_eq!(p.amount_msat, Some(premine_amount_sat * 1000));
		assert_eq!(p.direction, PaymentDirection::Inbound);
		// We got only 1-conf here, so we're only pending for now.
		assert_eq!(p.status, PaymentStatus::Pending);
		match p.kind {
			PaymentKind::Onchain { status, .. } => {
				assert!(matches!(status, ConfirmationStatus::Confirmed { .. }));
			},
			_ => panic!("Unexpected payment kind"),
		}
	}

	let channel_amount_sat = 1_000_000;
	let reserve_amount_sat = 25_000;
	open_channel(&node_b, &node_a, channel_amount_sat, true, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let node_a_payments =
		node_a.list_payments_matching(|p| matches!(p.kind, PaymentKind::Onchain { .. }));
	assert_eq!(node_a_payments.len(), 1);
	let node_b_payments =
		node_b.list_payments_matching(|p| matches!(p.kind, PaymentKind::Onchain { .. }));
	assert_eq!(node_b_payments.len(), 2);

	let onchain_fee_buffer_sat = 1000;
	let expected_node_a_balance = premine_amount_sat - reserve_amount_sat;
	let expected_node_b_balance_lower =
		premine_amount_sat - channel_amount_sat - reserve_amount_sat - onchain_fee_buffer_sat;
	let expected_node_b_balance_upper =
		premine_amount_sat - channel_amount_sat - reserve_amount_sat;
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, expected_node_a_balance);
	assert!(node_b.list_balances().spendable_onchain_balance_sats > expected_node_b_balance_lower);
	assert!(node_b.list_balances().spendable_onchain_balance_sats < expected_node_b_balance_upper);

	assert_eq!(
		Err(NodeError::InsufficientFunds),
		node_a.onchain_payment().send_to_address(&addr_b, expected_node_a_balance + 1, None)
	);

	assert_eq!(
		Err(NodeError::InvalidAddress),
		node_a.onchain_payment().send_to_address(&addr_c, expected_node_a_balance + 1, None)
	);

	assert_eq!(
		Err(NodeError::InvalidAddress),
		node_a.onchain_payment().send_all_to_address(&addr_c, true, None)
	);

	let amount_to_send_sats = 54321;
	let txid =
		node_b.onchain_payment().send_to_address(&addr_a, amount_to_send_sats, None).unwrap();
	wait_for_tx(&electrsd.client, txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let payment_id = PaymentId(txid.to_byte_array());
	let payment_a = node_a.payment(&payment_id).unwrap().unwrap();
	assert_eq!(payment_a.status, PaymentStatus::Pending);
	match payment_a.kind {
		PaymentKind::Onchain { status, tx_type, .. } => {
			assert!(matches!(status, ConfirmationStatus::Unconfirmed));
			assert_eq!(tx_type, None);
		},
		_ => panic!("Unexpected payment kind"),
	}
	assert!(payment_a.fee_paid_msat > Some(0));
	let payment_b = node_b.payment(&payment_id).unwrap().unwrap();
	assert_eq!(payment_b.status, PaymentStatus::Pending);
	match payment_b.kind {
		PaymentKind::Onchain { status, tx_type, .. } => {
			assert!(matches!(status, ConfirmationStatus::Unconfirmed));
			assert_eq!(tx_type, None);
		},
		_ => panic!("Unexpected payment kind"),
	}
	assert!(payment_b.fee_paid_msat > Some(0));
	assert_eq!(payment_a.amount_msat, Some(amount_to_send_sats * 1000));
	assert_eq!(payment_a.amount_msat, payment_b.amount_msat);
	assert_eq!(payment_a.fee_paid_msat, payment_b.fee_paid_msat);

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let expected_node_a_balance = expected_node_a_balance + amount_to_send_sats;
	let expected_node_b_balance_lower = expected_node_b_balance_lower - amount_to_send_sats;
	let expected_node_b_balance_upper = expected_node_b_balance_upper - amount_to_send_sats;
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, expected_node_a_balance);
	assert!(node_b.list_balances().spendable_onchain_balance_sats > expected_node_b_balance_lower);
	assert!(node_b.list_balances().spendable_onchain_balance_sats < expected_node_b_balance_upper);

	let node_a_payments =
		node_a.list_payments_matching(|p| matches!(p.kind, PaymentKind::Onchain { .. }));
	assert_eq!(node_a_payments.len(), 2);
	let node_b_payments =
		node_b.list_payments_matching(|p| matches!(p.kind, PaymentKind::Onchain { .. }));
	assert_eq!(node_b_payments.len(), 3);

	let payment_a = node_a.payment(&payment_id).unwrap().unwrap();
	match payment_a.kind {
		PaymentKind::Onchain { txid: _txid, status, tx_type } => {
			assert_eq!(_txid, txid);
			assert!(matches!(status, ConfirmationStatus::Confirmed { .. }));
			assert_eq!(tx_type, None);
		},
		_ => panic!("Unexpected payment kind"),
	}

	let payment_b = node_b.payment(&payment_id).unwrap().unwrap();
	match payment_b.kind {
		PaymentKind::Onchain { txid: _txid, status, tx_type } => {
			assert_eq!(_txid, txid);
			assert!(matches!(status, ConfirmationStatus::Confirmed { .. }));
			assert_eq!(tx_type, None);
		},
		_ => panic!("Unexpected payment kind"),
	}

	let addr_b = node_b.onchain_payment().new_address().unwrap();
	let txid = node_a.onchain_payment().send_all_to_address(&addr_b, true, None).unwrap();
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	wait_for_tx(&electrsd.client, txid).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let expected_node_b_balance_lower = expected_node_b_balance_lower + expected_node_a_balance;
	let expected_node_b_balance_upper = expected_node_b_balance_upper + expected_node_a_balance;
	let expected_node_a_balance = 0;
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, expected_node_a_balance);
	assert_eq!(node_a.list_balances().total_onchain_balance_sats, reserve_amount_sat);
	assert!(node_b.list_balances().spendable_onchain_balance_sats > expected_node_b_balance_lower);
	assert!(node_b.list_balances().spendable_onchain_balance_sats < expected_node_b_balance_upper);

	let node_a_payments =
		node_a.list_payments_matching(|p| matches!(p.kind, PaymentKind::Onchain { .. }));
	assert_eq!(node_a_payments.len(), 3);
	let node_b_payments =
		node_b.list_payments_matching(|p| matches!(p.kind, PaymentKind::Onchain { .. }));
	assert_eq!(node_b_payments.len(), 4);

	let addr_b = node_b.onchain_payment().new_address().unwrap();
	let txid = node_a.onchain_payment().send_all_to_address(&addr_b, false, None).unwrap();
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	wait_for_tx(&electrsd.client, txid).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let expected_node_b_balance_lower = expected_node_b_balance_lower + reserve_amount_sat;
	let expected_node_b_balance_upper = expected_node_b_balance_upper + reserve_amount_sat;
	let expected_node_a_balance = 0;

	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, expected_node_a_balance);
	assert_eq!(node_a.list_balances().total_onchain_balance_sats, expected_node_a_balance);
	assert!(node_b.list_balances().spendable_onchain_balance_sats > expected_node_b_balance_lower);
	assert!(node_b.list_balances().spendable_onchain_balance_sats < expected_node_b_balance_upper);

	let node_a_payments =
		node_a.list_payments_matching(|p| matches!(p.kind, PaymentKind::Onchain { .. }));
	assert_eq!(node_a_payments.len(), 4);
	let node_b_payments =
		node_b.list_payments_matching(|p| matches!(p.kind, PaymentKind::Onchain { .. }));
	assert_eq!(node_b_payments.len(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn reorged_onchain_payment_returns_to_unconfirmed() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 500_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let amount_to_send_sats = 100_000;
	let txid =
		node_b.onchain_payment().send_to_address(&addr_a, amount_to_send_sats, None).unwrap();
	wait_for_tx(&electrsd.client, txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let payment_id = PaymentId(txid.to_byte_array());
	for node in [&node_a, &node_b] {
		let payment = node.payment(&payment_id).unwrap().unwrap();
		assert_eq!(payment.status, PaymentStatus::Pending);
		match payment.kind {
			PaymentKind::Onchain { status, .. } => {
				assert!(matches!(status, ConfirmationStatus::Confirmed { .. }));
			},
			_ => panic!("Unexpected payment kind"),
		}
	}

	let original_height =
		bitcoind.client.get_blockchain_info().expect("failed to get blockchain info").blocks;
	invalidate_blocks(&bitcoind.client, 1);
	let replacement_address = bitcoind.client.new_address().expect("failed to get new address");
	for _ in 0..2 {
		let _res: serde_json::Value = bitcoind
			.client
			.call("generateblock", &[json!(replacement_address.to_string()), json!([])])
			.expect("failed to generate empty block");
	}
	wait_for_block(&bitcoind.client, &electrsd.client, original_height as usize + 1).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	for node in [&node_a, &node_b] {
		let payment = node.payment(&payment_id).unwrap().unwrap();
		assert_eq!(payment.status, PaymentStatus::Pending);
		match payment.kind {
			PaymentKind::Onchain { status, .. } => {
				assert!(matches!(status, ConfirmationStatus::Unconfirmed));
			},
			_ => panic!("Unexpected payment kind"),
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_send_all_retains_reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	// Setup nodes
	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();

	let premine_amount_sat = 1_000_000;
	let reserve_amount_sat = 25_000;
	let onchain_fee_buffer_sat = 1000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a.clone(), addr_b.clone()],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
	assert_eq!(node_b.list_balances().spendable_onchain_balance_sats, premine_amount_sat);

	// Send all over, with 0 reserve as we don't have any channels open.
	let txid = node_a.onchain_payment().send_all_to_address(&addr_b, true, None).unwrap();

	wait_for_tx(&electrsd.client, txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	// Check node a sent all and node b received it
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, 0);
	assert!(((premine_amount_sat * 2 - onchain_fee_buffer_sat)..=(premine_amount_sat * 2))
		.contains(&node_b.list_balances().spendable_onchain_balance_sats));

	// Refill to make sure we have enough reserve for the channel open.
	let txid = bitcoind
		.client
		.send_to_address(&addr_a, Amount::from_sat(reserve_amount_sat))
		.unwrap()
		.0
		.parse()
		.unwrap();
	wait_for_tx(&electrsd.client, txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, reserve_amount_sat);

	// Open a channel.
	open_channel(&node_b, &node_a, premine_amount_sat, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Check node a sent all and node b received it
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, 0);
	assert!(((premine_amount_sat - reserve_amount_sat - onchain_fee_buffer_sat)
		..=premine_amount_sat)
		.contains(&node_b.list_balances().spendable_onchain_balance_sats));

	// Send all over again, this time ensuring the reserve is accounted for
	let txid = node_b.onchain_payment().send_all_to_address(&addr_a, true, None).unwrap();

	wait_for_tx(&electrsd.client, txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Check node b sent all and node a received it
	assert_eq!(node_b.list_balances().total_onchain_balance_sats, reserve_amount_sat);
	assert_eq!(node_b.list_balances().spendable_onchain_balance_sats, 0);
	assert!(((premine_amount_sat - reserve_amount_sat - onchain_fee_buffer_sat)
		..=premine_amount_sat)
		.contains(&node_a.list_balances().spendable_onchain_balance_sats));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_wallet_recovery() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();

	let chain_source = random_chain_source(&bitcoind, &electrsd);

	let original_config = random_config();
	let original_node_entropy = original_config.node_entropy;
	let original_node = setup_node(&chain_source, original_config);

	let premine_amount_sat = 100_000;

	let addr_1 = original_node.onchain_payment().new_address().unwrap();

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_1],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	original_node.sync_wallets().unwrap();
	assert_eq!(original_node.list_balances().spendable_onchain_balance_sats, premine_amount_sat);

	let addr_2 = original_node.onchain_payment().new_address().unwrap();

	let txid = bitcoind
		.client
		.send_to_address(&addr_2, Amount::from_sat(premine_amount_sat))
		.unwrap()
		.0
		.parse()
		.unwrap();
	wait_for_tx(&electrsd.client, txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

	original_node.sync_wallets().unwrap();
	assert_eq!(
		original_node.list_balances().spendable_onchain_balance_sats,
		premine_amount_sat * 2
	);

	original_node.stop().unwrap();
	drop(original_node);

	// Now we start from scratch, only the seed remains the same.
	let mut recovered_config = random_config();
	recovered_config.node_entropy = original_node_entropy;
	recovered_config.wallet_rescan_from_height = Some(0);
	let recovered_node = setup_node(&chain_source, recovered_config);

	recovered_node.sync_wallets().unwrap();
	assert_eq!(
		recovered_node.list_balances().spendable_onchain_balance_sats,
		premine_amount_sat * 2
	);

	// Check we sync even when skipping some addresses.
	let _addr_3 = recovered_node.onchain_payment().new_address().unwrap();
	let _addr_4 = recovered_node.onchain_payment().new_address().unwrap();
	let _addr_5 = recovered_node.onchain_payment().new_address().unwrap();
	let addr_6 = recovered_node.onchain_payment().new_address().unwrap();

	let txid = bitcoind
		.client
		.send_to_address(&addr_6, Amount::from_sat(premine_amount_sat))
		.unwrap()
		.0
		.parse()
		.unwrap();
	wait_for_tx(&electrsd.client, txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

	recovered_node.sync_wallets().unwrap();
	assert_eq!(
		recovered_node.list_balances().spendable_onchain_balance_sats,
		premine_amount_sat * 3
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_wallet_force_full_scan_rediscovers_esplora_funds() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);

	premine_blocks(&bitcoind.client, &electrsd.client).await;

	let address_source_config = random_config();
	let node_entropy = address_source_config.node_entropy;
	let address_source_node = setup_node(&chain_source, address_source_config);
	// Skip past the address pool every node with this seed reveals (and thus watches) on its
	// first start: the funded addresses must lie beyond it to be genuinely unknown to the stale
	// node's incremental sync.
	for _ in 0..ADDRESS_POOL_SIZE {
		address_source_node.onchain_payment().new_address().unwrap();
	}
	let addr_1 = address_source_node.onchain_payment().new_address().unwrap();
	let addr_2 = address_source_node.onchain_payment().new_address().unwrap();
	address_source_node.stop().unwrap();
	drop(address_source_node);

	let premine_amount_sat = 100_000;
	let mut stale_config = random_config();
	stale_config.node_entropy = node_entropy;
	stale_config.store_type = TestStoreType::Sqlite;
	let stale_node = setup_node(&chain_source, stale_config.clone());
	stale_node.sync_wallets().unwrap();
	assert_eq!(stale_node.list_balances().spendable_onchain_balance_sats, 0);
	stale_node.stop().unwrap();
	drop(stale_node);

	let txid_1 = bitcoind
		.client
		.send_to_address(&addr_1, Amount::from_sat(premine_amount_sat))
		.unwrap()
		.0
		.parse()
		.unwrap();
	wait_for_tx(&electrsd.client, txid_1).await;
	let txid_2 = bitcoind
		.client
		.send_to_address(&addr_2, Amount::from_sat(premine_amount_sat))
		.unwrap()
		.0
		.parse()
		.unwrap();
	wait_for_tx(&electrsd.client, txid_2).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

	let normal_node = setup_node(&chain_source, stale_config.clone());
	normal_node.sync_wallets().unwrap();
	assert_eq!(
		normal_node.list_balances().spendable_onchain_balance_sats,
		0,
		"normal incremental sync should not rediscover previously-unknown addresses"
	);
	normal_node.stop().unwrap();
	drop(normal_node);

	stale_config.force_wallet_full_scan = true;
	let recovered_node = setup_node(&chain_source, stale_config);
	recovered_node.sync_wallets().unwrap();
	assert_eq!(
		recovered_node.list_balances().spendable_onchain_balance_sats,
		premine_amount_sat * 2,
		"forced full scan should rediscover funds sent to previously-unknown addresses"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_wallet_full_scan_stop_gap_recovers_far_esplora_funds() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	premine_blocks(&bitcoind.client, &electrsd.client).await;

	do_onchain_wallet_full_scan_stop_gap_recovers_far_funds(
		TestChainSource::Esplora(&electrsd),
		&bitcoind,
		&electrsd,
	)
	.await;
}

async fn do_onchain_wallet_full_scan_stop_gap_recovers_far_funds(
	chain_source: TestChainSource<'_>, bitcoind: &BitcoinD, electrsd: &ElectrsD,
) {
	// Fresh nodes reveal ADDRESS_POOL_SIZE scripts before syncing. BDK applies the stop gap
	// beyond that revealed range, so fund an address past both the pool and the default gap.
	// Leave room for Esplora's final batch of concurrent requests to overshoot the gap.
	let handout_count = ADDRESS_POOL_SIZE + DEFAULT_FULL_SCAN_STOP_GAP + 5;
	// Also cover older BDK clients, which count revealed-but-unused scripts toward the gap.
	let configured_stop_gap = handout_count;

	let address_source_config = random_config();
	let node_entropy = address_source_config.node_entropy;
	let address_source_node = setup_node(&chain_source, address_source_config);
	let mut far_address = None;
	for _ in 0..handout_count {
		far_address = Some(address_source_node.onchain_payment().new_address().unwrap());
	}
	address_source_node.stop().unwrap();
	drop(address_source_node);
	let far_address = far_address.unwrap();

	let premine_amount_sat = 100_000;
	let txid = bitcoind
		.client
		.send_to_address(&far_address, Amount::from_sat(premine_amount_sat))
		.unwrap()
		.0
		.parse()
		.unwrap();
	wait_for_tx(&electrsd.client, txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

	let mut default_gap_config = random_config();
	default_gap_config.node_entropy = node_entropy.clone();
	let default_gap_node = setup_node(&chain_source, default_gap_config);
	default_gap_node.sync_wallets().unwrap();
	assert_eq!(
		default_gap_node.list_balances().spendable_onchain_balance_sats,
		0,
		"default full-scan stop gap should not recover funds past its address gap"
	);
	default_gap_node.stop().unwrap();
	drop(default_gap_node);

	let mut configured_gap_config = random_config();
	configured_gap_config.node_entropy = node_entropy;
	configured_gap_config.full_scan_stop_gap = Some(configured_stop_gap);
	let configured_gap_node = setup_node(&chain_source, configured_gap_config);
	configured_gap_node.sync_wallets().unwrap();
	assert_eq!(
		configured_gap_node.list_balances().spendable_onchain_balance_sats,
		premine_amount_sat,
		"configured full-scan stop gap should recover funds past the default address gap"
	);
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_wallet_recovery_includes_rescan_height() {
	let birthday_margin = (ANTI_REORG_DELAY * 2) as usize;
	// End-to-end test for `wallet_rescan_from_height` against a bitcoind chain source. The
	// scenario:
	//
	// 1. Create a node at some "birthday" height and generate two receive addresses.
	// 2. Shut the node down and drop all persisted state except the seed.
	// 3. Advance the chain past the birthday.
	// 4. Send funds to both addresses and confirm both transactions in the same block.
	// 5. Restart a fresh node with just the seed and no rescan height. Its default scan window
	//    includes the funding block, so the node must see the funds.
	// 6. Move the funds outside the default window, restart with the original birthday as
	//    `wallet_rescan_from_height`, and confirm both transactions are found.
	// 7. Restart again with the funding block itself as `wallet_rescan_from_height` and confirm
	//    both transactions are found, proving that the configured height is inclusive.
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	// We specifically exercise the bitcoind RPC backend because that's where
	// `rescan_from_height` selects a checkpoint via `get_block_hash_by_height`.
	let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);

	// Mine the initial 101 blocks so bitcoind's wallet can fund our later sends.
	premine_blocks(&bitcoind.client, &electrsd.client).await;

	// Step 1: bring up an "original" node at the birthday height and generate addresses.
	let original_config = random_config();
	let original_node_entropy = original_config.node_entropy;
	let original_node = setup_node(&chain_source, original_config);

	let premine_amount_sat = 100_000;

	let addr_1 = original_node.onchain_payment().new_address().unwrap();
	let addr_2 = original_node.onchain_payment().new_address().unwrap();
	let birthday_height: u32 = bitcoind
		.client
		.get_blockchain_info()
		.expect("failed to get blockchain info")
		.blocks
		.try_into()
		.unwrap();

	// Step 2: shut the node down and drop its state.
	original_node.stop().unwrap();
	drop(original_node);

	// Step 3: advance the chain past the original wallet birthday.
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 10).await;

	// Step 4: queue both transactions before mining so they are confirmed in the same block.
	let txid_1 = bitcoind
		.client
		.send_to_address(&addr_1, Amount::from_sat(premine_amount_sat))
		.unwrap()
		.0
		.parse()
		.unwrap();
	wait_for_tx(&electrsd.client, txid_1).await;
	let txid_2 = bitcoind
		.client
		.send_to_address(&addr_2, Amount::from_sat(premine_amount_sat))
		.unwrap()
		.0
		.parse()
		.unwrap();
	wait_for_tx(&electrsd.client, txid_2).await;
	let funding_height: u32 =
		(bitcoind.client.get_blockchain_info().expect("failed to get blockchain info").blocks + 1)
			.try_into()
			.unwrap();
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

	// Step 5: a fresh node without a rescan height scans the birthday margin, including
	// the block containing both funding transactions.
	let mut default_config = random_config();
	default_config.node_entropy = original_node_entropy;
	let default_node = setup_node(&chain_source, default_config);
	default_node.sync_wallets().unwrap();
	assert_eq!(
		default_node.list_balances().spendable_onchain_balance_sats,
		premine_amount_sat * 2,
		"the default scan window should include both recent funding transactions"
	);
	default_node.stop().unwrap();
	drop(default_node);

	// Put the funding block at the default checkpoint, outside the default scan window.
	// Finding these payments must now depend on the explicit, inclusive rescan height.
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, birthday_margin).await;

	let mut outside_window_config = random_config();
	outside_window_config.node_entropy = original_node_entropy;
	let outside_window_node = setup_node(&chain_source, outside_window_config);
	outside_window_node.sync_wallets().unwrap();
	assert_eq!(outside_window_node.list_balances().total_onchain_balance_sats, 0);
	outside_window_node.stop().unwrap();
	drop(outside_window_node);

	// Step 6: recover from the original birthday and verify that both funding transactions are found.
	let mut birthday_recovery_config = random_config();
	birthday_recovery_config.node_entropy = original_node_entropy;
	birthday_recovery_config.wallet_rescan_from_height = Some(birthday_height);
	let birthday_recovered_node = setup_node(&chain_source, birthday_recovery_config);
	birthday_recovered_node.sync_wallets().unwrap();
	assert_eq!(
		birthday_recovered_node.list_balances().spendable_onchain_balance_sats,
		premine_amount_sat * 2,
		"node recovered from the wallet birthday should find both same-block transactions"
	);
	birthday_recovered_node.stop().unwrap();
	drop(birthday_recovered_node);

	// Step 7: recover from the funding block itself. Both transactions must still be found, proving
	// that `wallet_rescan_from_height` is inclusive.
	let mut funding_block_recovery_config = random_config();
	funding_block_recovery_config.node_entropy = original_node_entropy;
	funding_block_recovery_config.wallet_rescan_from_height = Some(funding_height);
	let funding_block_recovered_node = setup_node(&chain_source, funding_block_recovery_config);
	funding_block_recovered_node.sync_wallets().unwrap();
	assert_eq!(
		funding_block_recovered_node.list_balances().spendable_onchain_balance_sats,
		premine_amount_sat * 2,
		"node recovered from the funding block should find both transactions in that block"
	);
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn build_reports_birthday_lookup_failure_as_chain_fetch_failure() {
	let mut core_config = corepc_node::Conf::default();
	// Allow fetching the current tip hash, but reject getblockhash for the wallet birthday hash.
	core_config.args.push(
		"-rpcwhitelist=__cookie__:getblockchaininfo,getblockheader,createwallet,loadwallet,stop",
	);
	let bitcoind =
		BitcoinD::with_conf(std::env::var("BITCOIND_EXE").unwrap(), &core_config).unwrap();
	let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);
	for rescan_height in [None, Some(0)] {
		let mut config = random_config();
		config.wallet_rescan_from_height = rescan_height;
		setup_builder!(builder, config.node_config);
		configure_chain_source(&chain_source, &mut builder, &config);
		let logs = Arc::new(CollectingLogWriter::new());
		builder.set_custom_logger(logs.clone());
		let store = NamespaceWriteFailingStore::new("bdk_wallet");
		let result = builder.build_with_store(config.node_entropy.into(), store.clone());
		assert!(logs.contains("Failed to resolve the wallet birthday hash at height 0"));
		assert_eq!(result.map(|_| ()), Err(BuildError::ChainTipFetchFailed));
		assert_eq!(store.write_attempts.load(Ordering::Acquire), 0);
	}
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn build_fails_when_wallet_rescan_height_is_above_tip() {
	let (bitcoind, _electrsd) = setup_bitcoind_and_electrsd();
	let current_tip_height: u32 = bitcoind
		.client
		.get_blockchain_info()
		.expect("failed to get blockchain info")
		.blocks
		.try_into()
		.unwrap();

	let config = random_config();
	let entropy = config.node_entropy;

	setup_builder!(builder, config.node_config);
	let values = bitcoind.params.get_cookie_values().unwrap().unwrap();
	builder.set_chain_source_bitcoind_rpc(
		bitcoind.params.rpc_socket.ip().to_string(),
		bitcoind.params.rpc_socket.port(),
		values.user,
		values.password,
		Some(current_tip_height + 1),
	);

	let store = NamespaceWriteFailingStore::new("bdk_wallet");
	match builder.build_with_store(entropy.into(), store.clone()) {
		Err(err) => {
			assert_eq!(err, BuildError::WalletRescanHeightTooHigh);
			assert_eq!(err.to_string(), "Wallet rescan height is above the current chain tip.");
		},
		Ok(_) => panic!("expected build to fail for future wallet rescan height"),
	}

	// The rejected build must not leave a wallet behind that a later build would load.
	assert_eq!(store.write_attempts.load(Ordering::Acquire), 0);
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn build_requires_bitcoind_tip_for_existing_wallets() {
	let mut core_config = corepc_node::Conf::default();
	core_config.args.push("-rest");
	let bitcoind =
		BitcoinD::with_conf(std::env::var("BITCOIND_EXE").unwrap(), &core_config).unwrap();
	let mining_address = bitcoind.client.new_address().unwrap();
	bitcoind.client.generate_to_address(40, &mining_address).unwrap();

	for chain_source in
		[TestChainSource::BitcoindRpcSync(&bitcoind), TestChainSource::BitcoindRestSync(&bitcoind)]
	{
		let config = random_config();
		let store = NamespaceWriteFailingStore::new("bdk_wallet");
		setup_builder!(builder, config.node_config);
		configure_chain_source(&chain_source, &mut builder, &config);

		// Build persists the wallet, but dropping the node before start leaves no ChannelManager.
		let node = builder.build_with_store(config.node_entropy.into(), store.clone()).unwrap();
		assert_eq!(node.status().current_best_block.height, 40);
		drop(node);
		assert_eq!(
			KVStore::read(&store, "", "", "manager").await.unwrap_err().kind(),
			lightning::io::ErrorKind::NotFound
		);
		let chain_state = KVStore::read(&store, "bdk_wallet", "", "local_chain").await.unwrap();
		let writes = store.write_attempts.load(Ordering::Acquire);

		setup_builder!(offline_builder, config.node_config);
		// Port zero cannot have a listening server, so the tip fetch fails immediately.
		if matches!(&chain_source, TestChainSource::BitcoindRestSync(_)) {
			offline_builder.set_chain_source_bitcoind_rest(
				"127.0.0.1".into(),
				0,
				"127.0.0.1".into(),
				0,
				"user".into(),
				"password".into(),
				None,
			);
		} else {
			offline_builder.set_chain_source_bitcoind_rpc(
				"127.0.0.1".into(),
				0,
				"user".into(),
				"password".into(),
				None,
			);
		}
		assert!(matches!(
			offline_builder.build_with_store(config.node_entropy.into(), store.clone()),
			Err(BuildError::ChainTipFetchFailed)
		));
		assert_eq!(store.write_attempts.load(Ordering::Acquire), writes);
		assert_eq!(
			KVStore::read(&store, "bdk_wallet", "", "local_chain").await.unwrap(),
			chain_state
		);

		// Once the backend is reachable, retry with the same store and initialize at the tip.
		let node = builder.build_with_store(config.node_entropy.into(), store.clone()).unwrap();
		assert_eq!(node.status().current_best_block.height, 40);
		node.start().unwrap();
		node.stop().unwrap();
		drop(node);
		assert!(!KVStore::read(&store, "", "", "manager").await.unwrap().is_empty());

		// A saved ChannelManager does not exempt the node from the build-time tip requirement.
		assert!(matches!(
			offline_builder.build_with_store(config.node_entropy.into(), store.clone()),
			Err(BuildError::ChainTipFetchFailed)
		));
		let node = builder.build_with_store(config.node_entropy.into(), store.clone()).unwrap();
		assert_eq!(node.status().current_best_block.height, 40);
	}
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn build_aborts_on_first_startup_bitcoind_tip_fetch_failure() {
	let config = random_config();
	for use_rest in [false, true] {
		for rescan_height in [None, Some(0), Some(100)] {
			setup_builder!(builder, config.node_config);
			// Port zero cannot have a listening server, so the tip fetch fails immediately.
			if use_rest {
				builder.set_chain_source_bitcoind_rest(
					"127.0.0.1".into(),
					0,
					"127.0.0.1".into(),
					0,
					"user".into(),
					"password".into(),
					rescan_height,
				);
			} else {
				builder.set_chain_source_bitcoind_rpc(
					"127.0.0.1".into(),
					0,
					"user".into(),
					"password".into(),
					rescan_height,
				);
			}
			let store = NamespaceWriteFailingStore::new("bdk_wallet");
			assert!(matches!(
				builder.build_with_store(config.node_entropy.into(), store.clone()),
				Err(BuildError::ChainTipFetchFailed)
			));
			assert_eq!(store.write_attempts.load(Ordering::Acquire), 0);
		}
	}
}

#[cfg(all(feature = "chain-esplora", feature = "chain-bitcoind"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_rbf_via_mempool() {
	run_rbf_test(false).await;
}

#[cfg(all(feature = "chain-esplora", feature = "chain-bitcoind"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_rbf_via_direct_block_insertion() {
	run_rbf_test(true).await;
}

// `is_insert_block`:
// - `true`: transaction is mined immediately (no mempool), testing confirmed-Tx handling.
// - `false`: transaction stays in mempool until confirmation, testing unconfirmed-Tx handling.
#[cfg(all(feature = "chain-esplora", feature = "chain-bitcoind"))]
async fn run_rbf_test(is_insert_block: bool) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source_bitcoind = TestChainSource::BitcoindRpcSync(&bitcoind);
	let chain_source_esplora = TestChainSource::Esplora(&electrsd);

	macro_rules! config_node {
		($chain_source:expr) => {{
			let config_a = random_config();
			let node = setup_node(&$chain_source, config_a);
			node
		}};
	}
	let nodes = vec![config_node!(chain_source_bitcoind), config_node!(chain_source_esplora)];

	let (bitcoind, electrs) = (&bitcoind.client, &electrsd.client);
	premine_blocks(bitcoind, electrs).await;

	// Helpers declaration before starting the test
	let all_addrs =
		nodes.iter().map(|node| node.onchain_payment().new_address().unwrap()).collect::<Vec<_>>();
	let amount_sat = 2_100_000;
	let mut txid;
	macro_rules! distribute_funds_all_nodes {
		() => {
			txid = distribute_funds_unconfirmed(
				bitcoind,
				electrs,
				all_addrs.clone(),
				Amount::from_sat(amount_sat),
			)
			.await;
		};
	}
	macro_rules! validate_balances {
		($expected_balance_sat:expr, $is_spendable:expr) => {
			let spend_balance = if $is_spendable { $expected_balance_sat } else { 0 };
			for node in &nodes {
				node.sync_wallets().unwrap();
				let balances = node.list_balances();
				assert_eq!(balances.spendable_onchain_balance_sats, spend_balance);
				assert_eq!(balances.total_onchain_balance_sats, $expected_balance_sat);
			}
		};
	}

	let scripts_buf: HashSet<ScriptBuf> =
		all_addrs.iter().map(|addr| addr.script_pubkey()).collect();
	let mut tx;
	let mut fee_output_index;

	// Modify the output to the nodes
	distribute_funds_all_nodes!();
	validate_balances!(amount_sat, false);
	(tx, fee_output_index) = prepare_rbf(electrs, txid, &scripts_buf);
	tx.output.iter_mut().for_each(|output| {
		if scripts_buf.contains(&output.script_pubkey) {
			let new_addr = bitcoind.new_address().unwrap();
			output.script_pubkey = new_addr.script_pubkey();
		}
	});
	bump_fee_and_broadcast(bitcoind, electrs, tx, fee_output_index, is_insert_block).await;
	validate_balances!(0, is_insert_block);

	// Not modifying the output scripts, but still bumping the fee.
	distribute_funds_all_nodes!();
	validate_balances!(amount_sat, false);
	(tx, fee_output_index) = prepare_rbf(electrs, txid, &scripts_buf);
	bump_fee_and_broadcast(bitcoind, electrs, tx, fee_output_index, is_insert_block).await;
	validate_balances!(amount_sat, is_insert_block);

	let mut final_amount_sat = amount_sat * 2;
	let value_sat = 21_000;

	// Increase the value of the nodes' outputs
	distribute_funds_all_nodes!();
	(tx, fee_output_index) = prepare_rbf(electrs, txid, &scripts_buf);
	tx.output.iter_mut().for_each(|output| {
		if scripts_buf.contains(&output.script_pubkey) {
			output.value = Amount::from_sat(output.value.to_sat() + value_sat);
		}
	});
	bump_fee_and_broadcast(bitcoind, electrs, tx, fee_output_index, is_insert_block).await;
	final_amount_sat += value_sat;
	validate_balances!(final_amount_sat, is_insert_block);

	// Decreases the value of the nodes' outputs
	distribute_funds_all_nodes!();
	final_amount_sat += amount_sat;
	(tx, fee_output_index) = prepare_rbf(electrs, txid, &scripts_buf);
	tx.output.iter_mut().for_each(|output| {
		if scripts_buf.contains(&output.script_pubkey) {
			output.value = Amount::from_sat(output.value.to_sat() - value_sat);
		}
	});
	bump_fee_and_broadcast(bitcoind, electrs, tx, fee_output_index, is_insert_block).await;
	final_amount_sat -= value_sat;
	validate_balances!(final_amount_sat, is_insert_block);

	if !is_insert_block {
		generate_blocks_and_wait(bitcoind, electrs, 1).await;
		validate_balances!(final_amount_sat, true);
	}

	// Check if it is possible to send all funds from the node
	let mut txids = Vec::new();
	let addr = bitcoind.new_address().unwrap();
	nodes.iter().for_each(|node| {
		let txid = node.onchain_payment().send_all_to_address(&addr, true, None).unwrap();
		txids.push(txid);
	});
	for txid in txids {
		wait_for_tx(electrs, txid).await;
	}
	generate_blocks_and_wait(bitcoind, electrs, 6).await;
	validate_balances!(0, true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn sign_verify_msg() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let config = random_config();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let node = setup_node(&chain_source, config);

	// Tests arbitrary message signing and later verification
	let msg = "OK computer".as_bytes();
	let sig = node.sign_message(msg).unwrap();
	let pkey = node.node_id();
	assert!(node.verify_signature(msg, sig.as_str(), &pkey));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn connection_multi_listen() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let node_id_b = node_b.node_id();

	let node_addrs_b = node_b.listening_addresses().unwrap();
	for node_addr_b in &node_addrs_b {
		node_a.connect(node_id_b, node_addr_b.clone(), false).unwrap();
		node_a.disconnect(node_id_b).unwrap();
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn connection_restart_behavior() {
	do_connection_restart_behavior(true).await;
	do_connection_restart_behavior(false).await;
}

async fn do_connection_restart_behavior(persist: bool) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let node_id_a = node_a.node_id();
	let node_id_b = node_b.node_id();

	let node_addr_b = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.connect(node_id_b, node_addr_b, persist).unwrap();

	let peer_details_a = node_a.list_peers().first().unwrap().clone();
	assert_eq!(peer_details_a.node_id, node_id_b);
	assert_eq!(peer_details_a.is_persisted, persist);
	assert!(peer_details_a.is_connected);

	// Wait for node B to register the inbound connection.
	common::exponential_backoff_poll(|| {
		node_b.list_peers().iter().any(|p| p.is_connected).then_some(())
	})
	.await;

	let peer_details_b = node_b.list_peers().first().unwrap().clone();
	assert_eq!(peer_details_b.node_id, node_id_a);
	assert_eq!(peer_details_b.is_persisted, false);
	assert!(peer_details_b.is_connected);

	// Restart nodes.
	node_a.stop().unwrap();
	node_b.stop().unwrap();
	node_b.start().unwrap();
	node_a.start().unwrap();

	if persist {
		// Wait for the reconnect to happen.
		common::exponential_backoff_poll(|| {
			let is_connected = |node: &TestNode| node.list_peers().iter().any(|p| p.is_connected);
			(is_connected(&node_a) && is_connected(&node_b)).then_some(())
		})
		.await;

		let peer_details_a = node_a.list_peers().first().unwrap().clone();
		assert_eq!(peer_details_a.node_id, node_id_b);
		assert_eq!(peer_details_a.is_persisted, persist);
		assert!(peer_details_a.is_connected);

		let peer_details_b = node_b.list_peers().first().unwrap().clone();
		assert_eq!(peer_details_b.node_id, node_id_a);
		assert_eq!(peer_details_b.is_persisted, false);
		assert!(peer_details_b.is_connected);
	} else {
		// Sleep a bit so that an unexpected reconnect would have had time to happen.
		tokio::time::sleep(std::time::Duration::from_secs(5)).await;

		assert!(node_a.list_peers().is_empty());
		assert!(node_b.list_peers().is_empty());
	}
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn connection_restart_with_lightning_connections_disabled() {
	for (listening_addresses, use_builder_setter) in [(None, true), (Some(Vec::new()), false)] {
		do_connection_restart_with_lightning_connections_disabled(
			listening_addresses,
			use_builder_setter,
		)
		.await;
	}
}

#[cfg(feature = "storage-sqlite")]
async fn do_connection_restart_with_lightning_connections_disabled(
	listening_addresses: Option<Vec<SocketAddress>>, use_builder_setter: bool,
) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	let node_a = setup_node(&chain_source, config_a.clone());
	let node_b = setup_node(&chain_source, random_config());
	let node_id_a = node_a.node_id();
	let node_id_b = node_b.node_id();
	let node_addrs_a = node_a.listening_addresses().unwrap();
	let node_addr_b = node_b.listening_addresses().unwrap().first().unwrap().clone();

	// Persist the outbound peer while connections are still enabled.
	assert!(!node_a.config().disable_lightning_connections);
	node_a.connect(node_id_b, node_addr_b.clone(), true).unwrap();
	let peers = node_a.list_peers();
	assert_eq!(peers.len(), 1);
	assert_eq!(peers[0].node_id, node_id_b);
	assert!(peers[0].is_persisted);
	assert!(peers[0].is_connected);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
	drop(node_a);

	// Rebuild from the same storage and entropy with Lightning connections disabled. Node B
	// did not persist its inbound peer, so it cannot initiate a reconnect of its own.
	node_b.start().unwrap();
	assert!(node_b.list_peers().is_empty());
	config_a.node_config.listening_addresses = listening_addresses;
	config_a.node_config.node_alias = None;
	config_a.node_config.disable_lightning_connections = !use_builder_setter;
	setup_builder!(builder, config_a.node_config);
	configure_chain_source(&chain_source, &mut builder, &config_a);
	if use_builder_setter {
		builder.set_disable_lightning_connections(true);
	}
	let node_a = builder.build(config_a.node_entropy.into()).unwrap();
	assert!(node_a.config().disable_lightning_connections);
	node_a.start().unwrap();
	assert_eq!(node_a.node_id(), node_id_a);

	// Chain access remains available while Lightning peer networking is disabled.
	node_a.sync_wallets().unwrap();

	let peers = node_a.list_peers();
	assert_eq!(peers.len(), 1);
	assert_eq!(peers[0].node_id, node_id_b);
	assert_eq!(peers[0].address, node_addr_b);
	assert!(peers[0].is_persisted);
	assert!(!peers[0].is_connected);
	assert!(node_b.list_peers().is_empty());

	assert_eq!(node_a.connect(node_id_b, node_addr_b, true), Err(NodeError::ConnectionFailed));

	// The peer cannot reconnect inbound on any of the node's previous listening addresses.
	for node_addr_a in node_addrs_a {
		assert_eq!(node_b.connect(node_id_a, node_addr_a, false), Err(NodeError::ConnectionFailed));
	}
	assert!(!node_a.list_peers()[0].is_connected);
	assert!(node_b.list_peers().is_empty());

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn connection_build_rejects_inbound_when_lightning_connections_disabled() {
	for use_builder_setter in [false, true] {
		let mut config = random_config();
		assert!(!config.node_config.listening_addresses.as_ref().unwrap().is_empty());
		config.node_config.disable_lightning_connections = !use_builder_setter;
		let builder = Builder::from_config(config.node_config);
		#[cfg(not(feature = "uniffi"))]
		let mut builder = builder;
		// Configuration rejection must not depend on reaching a chain source.
		builder.set_chain_source_esplora("http://127.0.0.1:0".to_string(), None);
		if use_builder_setter {
			builder.set_disable_lightning_connections(true);
		}
		assert!(matches!(
			builder.build_with_store(config.node_entropy.into(), InMemoryStore::new()),
			Err(BuildError::InvalidListeningAddresses)
		));
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn disconnect_reports_failure_to_remove_peer() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	// The peer list lives at `("", "", "peers")`, see `PEER_INFO_PERSISTENCE_*`.
	let store_a = NamespaceWriteFailingStore::new_for_key("", "peers");
	let node_a = setup_node_with_store(&chain_source, random_config(), store_a.clone());
	let node_b = setup_node(&chain_source, random_config());

	let node_id_b = node_b.node_id();
	let node_addr_b = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.connect(node_id_b, node_addr_b, true).unwrap();

	// Node A would keep reconnecting to a peer it failed to remove, so the caller has to learn
	// about the failure. The current connection is closed regardless.
	store_a.fail_writes(true);
	assert_eq!(Err(NodeError::PersistenceFailed), node_a.disconnect(node_id_b));
	let peer_b = node_a.list_peers().into_iter().find(|p| p.node_id == node_id_b).unwrap();
	assert!(peer_b.is_persisted);
	assert!(!peer_b.is_connected);

	// Once the store recovers, a retry removes the peer.
	store_a.fail_writes(false);
	node_a.disconnect(node_id_b).unwrap();
	assert!(node_a.list_peers().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn concurrent_connections_succeed() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let node_a = Arc::new(node_a);
	let node_b = Arc::new(node_b);

	let node_id_b = node_b.node_id();
	let node_addr_b = node_b.listening_addresses().unwrap().first().unwrap().clone();

	let mut handles = Vec::new();
	for _ in 0..10 {
		let thread_node = Arc::clone(&node_a);
		let thread_addr = node_addr_b.clone();
		let handle = std::thread::spawn(move || {
			thread_node.connect(node_id_b, thread_addr, false).unwrap();
		});
		handles.push(handle);
	}

	for h in handles {
		h.join().unwrap();
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_channel() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	assert_eq!(node_a.list_balances().total_onchain_balance_sats, premine_amount_sat);
	assert_eq!(node_b.list_balances().total_onchain_balance_sats, premine_amount_sat);

	open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;

	// Open a channel with Node A contributing the funding
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	let opening_transaction_fee_sat = 156;
	let channel = node_a.list_channels().into_iter().next().unwrap();
	let zero_fee_commitments =
		channel.channel_type.as_ref().map_or(false, |c| c.requires_anchor_zero_fee_commitments());
	let closing_transaction_fee_sat = if zero_fee_commitments { 0 } else { 614 };
	let anchor_output_sat = if zero_fee_commitments { 0 } else { 330 };

	assert_eq!(
		node_a.list_balances().total_onchain_balance_sats,
		premine_amount_sat - 4_000_000 - opening_transaction_fee_sat
	);
	assert_eq!(
		node_a.list_balances().total_lightning_balance_sats,
		4_000_000 - closing_transaction_fee_sat - anchor_output_sat
	);
	assert_eq!(node_b.list_balances().total_lightning_balance_sats, 0);

	let address = node_a.onchain_payment().new_address().unwrap();
	let excessive_splice_out_sats = node_a.list_channels()[0].next_splice_out_maximum_sat + 1;
	assert_eq!(
		node_a.splice_out(
			&user_channel_id_a,
			node_b.node_id(),
			&address,
			excessive_splice_out_sats,
			None
		),
		Err(NodeError::ChannelSplicingFailed),
	);

	// Test that splicing and payments fail when there are insufficient funds
	let address = node_b.onchain_payment().new_address().unwrap();
	let amount_msat = 400_000_000;

	assert_eq!(
		node_b.splice_in(&user_channel_id_b, node_b.node_id(), 5_000_000, None),
		Err(NodeError::ChannelSplicingFailed),
	);
	assert_eq!(
		node_b.splice_out(&user_channel_id_b, node_b.node_id(), &address, amount_msat / 1000, None),
		Err(NodeError::ChannelSplicingFailed),
	);
	assert_eq!(
		node_b.spontaneous_payment().send(amount_msat, node_a.node_id(), None),
		Err(NodeError::PaymentSendingFailed)
	);

	// Splice-in funds for Node B so that it has outbound liquidity to make a payment
	node_b.splice_in(&user_channel_id_b, node_a.node_id(), 4_000_000, None).unwrap();

	let txo = expect_splice_negotiated_event!(node_b, node_a.node_id());

	wait_for_classified_funding_payment(&node_b, txo.txid).await;
	wait_for_tx(&electrsd.client, txo.txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let expected_splice_in_fee_sat = 251;
	let expected_splice_in_onchain_cost_sat = 253;

	// BDK 3.1.0 avoids the previous per-UTXO fee rounding during coin selection. Keep the
	// remaining 2-sat LDK/BDK fee-accounting drift explicit so a dependency change cannot silently
	// reintroduce the larger surplus. Rather than giving the extra sats to the miner, LDK sends
	// them to the channel balance since there may not be a change output.
	let expected_splice_in_lightning_balance_sat = 4_000_002;

	let payment = funding_payment(&node_b, txo.txid);
	assert_eq!(payment.fee_paid_msat, Some(expected_splice_in_fee_sat * 1_000));

	assert_eq!(
		node_b.list_balances().total_onchain_balance_sats,
		premine_amount_sat - 4_000_000 - expected_splice_in_onchain_cost_sat
	);
	assert_eq!(
		node_b.list_balances().total_lightning_balance_sats,
		expected_splice_in_lightning_balance_sat
	);

	let payment_id =
		node_b.spontaneous_payment().send(amount_msat, node_a.node_id(), None).unwrap();

	expect_payment_successful_event!(node_b, payment_id, None);
	expect_payment_received_event!(node_a, amount_msat);

	// Mine a block to give time for the HTLC to resolve
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

	assert_eq!(
		node_a.list_balances().total_lightning_balance_sats,
		4_000_000 - closing_transaction_fee_sat - anchor_output_sat + amount_msat / 1000
	);
	assert_eq!(
		node_b.list_balances().total_lightning_balance_sats,
		expected_splice_in_lightning_balance_sat - amount_msat / 1000
	);

	// Splice-out funds for Node A from the payment sent by Node B
	let address = node_a.onchain_payment().new_address().unwrap();
	node_a
		.splice_out(&user_channel_id_a, node_b.node_id(), &address, amount_msat / 1000, None)
		.unwrap();

	let txo = expect_splice_negotiated_event!(node_a, node_b.node_id());

	wait_for_classified_funding_payment(&node_a, txo.txid).await;
	wait_for_tx(&electrsd.client, txo.txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let expected_splice_out_fee_sat = 183;

	let payment = funding_payment(&node_a, txo.txid);
	assert_eq!(payment.fee_paid_msat, Some(expected_splice_out_fee_sat * 1_000));
	// The splice-out graduated to a confirmed interactive-funding payment. Its `direction` is left
	// unasserted on purpose: the destination is our own address, so it is a self-transfer (channel
	// balance -> on-chain wallet) whose inbound/outbound sense is ambiguous.
	assert_eq!(payment.status, PaymentStatus::Succeeded);
	assert!(matches!(
		payment.kind,
		PaymentKind::Onchain {
			status: ConfirmationStatus::Confirmed { .. },
			tx_type: Some(TransactionType::InteractiveFunding { .. }),
			..
		}
	));

	assert_eq!(
		node_a.list_balances().total_onchain_balance_sats,
		premine_amount_sat - 4_000_000 - opening_transaction_fee_sat + amount_msat / 1000
	);
	assert_eq!(
		node_a.list_balances().total_lightning_balance_sats,
		4_000_000 - closing_transaction_fee_sat - anchor_output_sat - expected_splice_out_fee_sat
	);
}

/// Two splices of this node in flight on a zero-conf channel — the second submitted right after
/// the first locked — are two payments: the second splice's round is recorded under an id of its
/// own rather than under the first splice's record.
///
/// Pinned to Esplora, as the sibling below is: both wait for a record of a splice round that is
/// still unconfirmed, and wallet sync creates it from what the wallet has seen. A bitcoind chain
/// source learns an unconfirmed transaction from its mempool poll, which offers a mempool entry
/// to the wallet once, so a round that falls outside that one offer reaches the wallet only when
/// it confirms.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn zero_conf_queued_splice_is_recorded_as_its_own_payment() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);

	let node_a = setup_node(&chain_source, random_config());
	let mut config_b = random_config();
	config_b.node_config.trusted_peers_0conf.push(node_a.node_id());
	let node_b = setup_node(&chain_source, config_b);

	// Two coins: the second splice-in below cannot spend the first one's unconfirmed change.
	let address_a = node_a.onchain_payment().new_address().unwrap();
	let second_address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, second_address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	open_channel(&node_a, &node_b, 2_000_000, false, &electrsd).await;
	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 1_000_000, None).unwrap();
	let first = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_classified_funding_payment(&node_a, first.txid).await;
	// The zero-conf splice locks without confirmations, re-signaled as `ChannelReady`.
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	node_a.sync_wallets().unwrap();

	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 1_000_000, None).unwrap();
	let second = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_classified_funding_payment(&node_a, second.txid).await;
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let first_payment = funding_payment(&node_a, first.txid);
	let second_payment = funding_payment(&node_a, second.txid);
	assert_ne!(first_payment.id, second_payment.id, "each splice must have a record of its own");
	for payment in [&first_payment, &second_payment] {
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { tx_type: Some(TransactionType::InteractiveFunding { .. }), .. }
		));
	}

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_out_max() {
	do_splice_out_max(false, None, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_out_max_funder_with_fee_rate() {
	// Also exercise the original channel funder, which must retain commitment fees and anchors.
	do_splice_out_max(true, Some(FeeRate::from_sat_per_kwu(2_500)), false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn rbf_splice_out_max() {
	do_splice_out_max(false, None, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn rbf_splice_out_max_funder_with_fee_rate() {
	do_splice_out_max(true, Some(FeeRate::from_sat_per_kwu(2_500)), true).await;
}

async fn do_splice_out_max(is_funder: bool, fee_rate: Option<FeeRate>, bump_fee: bool) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![
			node_a.onchain_payment().new_address().unwrap(),
			node_b.onchain_payment().new_address().unwrap(),
		],
		Amount::from_sat(1_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	let push_msat = if is_funder { 0 } else { 5_300_000 };
	let original_txo =
		open_channel_push_amt(&node_a, &node_b, 500_000, Some(push_msat), false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	let (node, peer) = if is_funder { (&node_a, &node_b) } else { (&node_b, &node_a) };
	let address = node.onchain_payment().new_address().unwrap();
	let minimum_output_sat = address.script_pubkey().minimal_non_dust().to_sat();
	let initial = node.list_channels().remove(0);
	assert_eq!(
		node.splice_out_max(
			&UserChannelId(initial.user_channel_id.0.wrapping_add(1)),
			peer.node_id(),
			&address,
			None
		),
		Err(NodeError::ChannelSplicingFailed)
	);
	let wrong_network_address =
		Address::from_script(&address.script_pubkey(), bitcoin::Network::Bitcoin).unwrap();
	assert_eq!(
		node.splice_out_max(&initial.user_channel_id, peer.node_id(), &wrong_network_address, None),
		Err(NodeError::InvalidAddress)
	);
	if !is_funder {
		// The balance covers a non-dust output alone, but fees would leave the output below dust.
		assert!(initial.next_splice_out_maximum_sat >= minimum_output_sat);
		assert_eq!(
			node.splice_out_max(&initial.user_channel_id, peer.node_id(), &address, None),
			Err(NodeError::ChannelSplicingFailed)
		);
	}

	// Leave the funder 450,000 sats for a large withdrawal. For the non-funder, 5,472 sats
	// allows a 477-sat withdrawal: the 183-sat fee leaves exactly the 294-sat dust threshold.
	let payment_msat = if is_funder { 50_000_000 } else { 5_472_000 - push_msat };
	let payment_id =
		node_a.spontaneous_payment().send(payment_msat, node_b.node_id(), None).unwrap();
	expect_payment_successful_event!(node_a, payment_id, None);
	expect_payment_received_event!(node_b, payment_msat);
	tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
		loop {
			if node_a.list_channels()[0].pending_outbound_htlcs.is_empty()
				&& node_b.list_channels()[0].pending_inbound_htlcs.is_empty()
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("payment HTLC should settle before splicing");
	let before = node.list_channels().remove(0);
	let balance_before = node.list_balances();

	// A fee that consumes the available balance must fail before submitting a contribution.
	assert_eq!(
		node.splice_out_max(
			&before.user_channel_id,
			peer.node_id(),
			&address,
			Some(FeeRate::from_sat_per_kwu(1_000_000).into())
		),
		Err(NodeError::ChannelSplicingFailed)
	);
	node.splice_out_max(
		&before.user_channel_id,
		peer.node_id(),
		&address,
		fee_rate.map(Into::into),
	)
	.unwrap();
	let txo = expect_splice_negotiated_event!(node, peer.node_id());
	// Repeating the request must not append another withdrawal to a pending contribution.
	assert_eq!(
		node.splice_out_max(
			&before.user_channel_id,
			peer.node_id(),
			&address,
			fee_rate.map(Into::into)
		),
		Err(NodeError::ChannelSplicingFailed)
	);
	wait_for_classified_funding_payment(node, txo.txid).await;
	wait_for_tx(&electrsd.client, txo.txid).await;
	let tx = electrsd.client.transaction_get(&txo.txid).unwrap();
	assert_eq!(tx.input.len(), 1);
	assert_eq!(tx.input[0].previous_output, original_txo);
	assert_eq!(tx.output.len(), 2);
	let output = tx.output.iter().find(|o| o.script_pubkey == address.script_pubkey()).unwrap();
	let output_sat = output.value.to_sat();
	assert!(output.value >= output.script_pubkey.minimal_non_dust());
	let fee_sat =
		before.channel_value_sats - tx.output.iter().map(|o| o.value.to_sat()).sum::<u64>();
	assert!(fee_sat > 0);
	if !is_funder {
		// The observed fee confirms the earlier failure was a dust remainder, not fee underflow.
		assert!(initial.next_splice_out_maximum_sat > fee_sat);
		assert!(initial.next_splice_out_maximum_sat - fee_sat < minimum_output_sat);
		assert_eq!(output_sat, minimum_output_sat);
	} else {
		assert!(output_sat > before.outbound_capacity_msat / 1_000);
	}
	assert_eq!(output_sat + fee_sat, before.next_splice_out_maximum_sat);
	let new_channel_value = tx.output[txo.vout as usize].value.to_sat();
	assert_eq!(new_channel_value, before.channel_value_sats - before.next_splice_out_maximum_sat);

	if let Some(fee_rate) = fee_rate {
		assert_splice_pays_fee_rate(node, &electrsd.client, txo.txid, fee_rate);
	}

	if !bump_fee {
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node.sync_wallets().unwrap();
		peer.sync_wallets().unwrap();
		expect_channel_ready_event!(node, peer.node_id());
		expect_channel_ready_event!(peer, node.node_id());
		let after = node.list_channels().remove(0);
		assert_eq!(after.funding_txo, Some(txo));
		assert_eq!(peer.list_channels()[0].funding_txo, Some(txo));
		assert_eq!(after.channel_value_sats, new_channel_value);
		assert_eq!(after.next_splice_out_maximum_sat, 0);
		assert_eq!(
			node.list_balances().total_onchain_balance_sats,
			balance_before.total_onchain_balance_sats + output_sat
		);
		let payment = funding_payment(node, txo.txid);
		assert_eq!(payment.status, PaymentStatus::Succeeded);
		assert_eq!(payment.direction, PaymentDirection::Inbound);
		assert_eq!(payment.amount_msat, Some(before.next_splice_out_maximum_sat * 1000));
		assert_eq!(payment.fee_paid_msat, Some(fee_sat * 1000));

		// Draining the available balance still leaves the channel able to receive payments.
		let payment_id = peer.spontaneous_payment().send(1_000_000, node.node_id(), None).unwrap();
		expect_payment_successful_event!(peer, payment_id, None);
		expect_payment_received_event!(node, 1_000_000);
		return;
	}

	// Bump by 20%, within the original 1.5x ceiling. With no channel balance left for
	// fees, RBF currently preserves the withdrawal and funds it entirely from the wallet.
	let bump_fee_rate = FeeRate::from_sat_per_kwu(
		fee_rate.unwrap_or(FeeRate::from_sat_per_kwu(250)).to_sat_per_kwu() * 6 / 5,
	);
	node.sync_wallets().unwrap();
	peer.sync_wallets().unwrap();
	node.bump_channel_funding_fee(
		&before.user_channel_id,
		peer.node_id(),
		Some(bump_fee_rate.into()),
	)
	.unwrap();
	let rbf_txo = expect_splice_negotiated_event!(node, peer.node_id());
	assert_ne!(rbf_txo.txid, txo.txid);
	wait_for_classified_funding_payment(node, rbf_txo.txid).await;
	wait_for_tx(&electrsd.client, rbf_txo.txid).await;
	let rbf_tx = electrsd.client.transaction_get(&rbf_txo.txid).unwrap();
	assert!(rbf_tx.input.len() > 1);
	assert!(rbf_tx.input.iter().any(|input| input.previous_output == original_txo));
	let withdrawal_outputs: Vec<_> =
		rbf_tx.output.iter().filter(|o| o.script_pubkey == address.script_pubkey()).collect();
	assert_eq!(withdrawal_outputs, vec![output]);
	let rbf_channel_value = rbf_tx.output[rbf_txo.vout as usize].value.to_sat();
	assert!(rbf_channel_value >= before.channel_value_sats);
	// If BDK reserves more for fees than LDK charges, the surplus goes into the channel
	// instead of wallet change. Account for this credit in both balances.
	let channel_credit_sat = rbf_channel_value - before.channel_value_sats;
	let input_sat = rbf_tx
		.input
		.iter()
		.map(|input| {
			let prevout = input.previous_output;
			electrsd.client.transaction_get(&prevout.txid).unwrap().output[prevout.vout as usize]
				.value
				.to_sat()
		})
		.sum::<u64>();
	let rbf_fee_sat = input_sat - rbf_tx.output.iter().map(|o| o.value.to_sat()).sum::<u64>();
	assert!(rbf_fee_sat > fee_sat);
	let paid_sat_per_kwu = rbf_fee_sat * 1_000 / rbf_tx.weight().to_wu();
	assert!(
		paid_sat_per_kwu.abs_diff(bump_fee_rate.to_sat_per_kwu())
			<= bump_fee_rate.to_sat_per_kwu() / 100
	);

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node.sync_wallets().unwrap();
	peer.sync_wallets().unwrap();
	expect_channel_ready_event!(node, peer.node_id());
	expect_channel_ready_event!(peer, node.node_id());
	let after = node.list_channels().remove(0);
	let balance_after = node.list_balances();
	assert_eq!(after.funding_txo, Some(rbf_txo));
	assert_eq!(peer.list_channels()[0].funding_txo, Some(rbf_txo));
	assert_eq!(after.channel_value_sats, rbf_channel_value);
	assert!(after.next_splice_out_maximum_sat >= before.next_splice_out_maximum_sat);
	assert_eq!(
		balance_after.total_lightning_balance_sats,
		balance_before.total_lightning_balance_sats + channel_credit_sat
	);
	// The withdrawal pays our own wallet, so only the fee and channel credit leave it.
	assert_eq!(
		balance_after.total_onchain_balance_sats,
		balance_before.total_onchain_balance_sats - rbf_fee_sat - channel_credit_sat
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_channel_with_fee_rate() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(5_000_000),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Ten times the feerate our chain source estimates on regtest, so a splice that ignored the
	// requested feerate would be easy to tell apart.
	let fee_rate = FeeRate::from_sat_per_kwu(2_500);

	let address = node_a.onchain_payment().new_address().unwrap();
	node_a
		.splice_out(&user_channel_id_a, node_b.node_id(), &address, 100_000, Some(fee_rate.into()))
		.unwrap();

	let txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_classified_funding_payment(&node_a, txo.txid).await;
	wait_for_tx(&electrsd.client, txo.txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	assert_splice_pays_fee_rate(&node_a, &electrsd.client, txo.txid, fee_rate);

	// A pending splice is fee-bumped to a requested feerate. Replacing it takes a feerate well above
	// our estimate, so the bump only succeeds at the requested one. Staying within 1.5 times the
	// pending splice's feerate lets the replacement reuse its inputs, paying the higher fee from
	// their change.
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 100_000, Some(fee_rate.into())).unwrap();

	let original_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_classified_funding_payment(&node_a, original_txo.txid).await;
	wait_for_tx(&electrsd.client, original_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let bump_fee_rate = FeeRate::from_sat_per_kwu(3_000);
	node_a
		.bump_channel_funding_fee(&user_channel_id_a, node_b.node_id(), Some(bump_fee_rate.into()))
		.unwrap();

	let txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	assert_ne!(original_txo, txo, "RBF should produce a different funding txo");
	wait_for_classified_funding_payment(&node_a, txo.txid).await;
	wait_for_tx(&electrsd.client, txo.txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	assert_splice_pays_fee_rate(&node_a, &electrsd.client, txo.txid, bump_fee_rate);

	// The amount spliced in is determined at the requested feerate, so the splice would fail to
	// fund its fee if it were determined at our estimate instead.
	node_a.splice_in_with_all(&user_channel_id_a, node_b.node_id(), Some(fee_rate.into())).unwrap();

	let txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_classified_funding_payment(&node_a, txo.txid).await;
	wait_for_tx(&electrsd.client, txo.txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	assert_splice_pays_fee_rate(&node_a, &electrsd.client, txo.txid, fee_rate);
}

/// Asserts that the splice transaction `txid` we funded pays `fee_rate`. Our fee is determined from
/// an estimate of the transaction's weight, which may differ slightly from its actual weight.
///
/// The payment is looked up by transaction rather than by id, as a fee-bumped splice keeps the id
/// of its first candidate.
fn assert_splice_pays_fee_rate<E: ElectrumApi>(
	node: &Node, electrs: &E, txid: Txid, fee_rate: FeeRate,
) {
	let payment = node
		.list_all_payments()
		.into_iter()
		.find(|p| matches!(p.kind, PaymentKind::Onchain { txid: t, .. } if t == txid))
		.unwrap();
	let fee_paid_sat = payment.fee_paid_msat.unwrap() / 1_000;
	let weight_wu = electrs.transaction_get(&txid).unwrap().weight().to_wu();

	let paid_sat_per_kwu = fee_paid_sat * 1_000 / weight_wu;
	let requested_sat_per_kwu = fee_rate.to_sat_per_kwu();
	assert!(
		paid_sat_per_kwu.abs_diff(requested_sat_per_kwu) <= requested_sat_per_kwu / 100,
		"paid {} sat/kwu, requested {} sat/kwu",
		paid_sat_per_kwu,
		requested_sat_per_kwu
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn rbf_splice_channel() {
	run_rbf_splice_channel_test(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn rbf_splice_channel_original_candidate_confirms() {
	run_rbf_splice_channel_test(true).await;
}

async fn run_rbf_splice_channel_test(confirm_original: bool) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd_for_splice_rbf();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let _user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	// bump_channel_funding_fee should fail when there's no pending splice
	assert_eq!(
		node_b.bump_channel_funding_fee(&user_channel_id_b, node_a.node_id(), None),
		Err(NodeError::ChannelSplicingFailed),
	);

	// Initiate a splice-in to create a pending splice
	node_b.splice_in(&user_channel_id_b, node_a.node_id(), 1_000_000, None).unwrap();

	let original_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());

	// Sync so the original splice candidate is recorded as a canonical wallet transaction before
	// the RBF below replaces it. The post-RBF sync then observes the original candidate being
	// replaced (a `WalletEvent::TxReplaced`), which must not drop the payment's durable funding
	// classification — the `tx_type` assertion below catches a regression deterministically.
	wait_for_tx(&electrsd.client, original_txo.txid).await;
	wait_for_classified_funding_payment(&node_b, original_txo.txid).await;
	// The record's random id is fixed at creation; capture it while the original candidate is
	// current so its stability can be asserted across the RBF rounds below.
	let splice_payment_id = funding_payment(&node_b, original_txo.txid).id;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// For `confirm_original`, capture the original candidate's fee and raw transaction now, before
	// the RBF replaces it, so it can be force-confirmed (instead of the RBF) further below.
	let original_candidate: Option<(Option<u64>, String)> = if confirm_original {
		let fee = node_b
			.payment(&splice_payment_id)
			.unwrap()
			.expect("splice payment exists")
			.fee_paid_msat;
		let raw_tx: String = bitcoind
			.client
			.call("getrawtransaction", &[json!(original_txo.txid.to_string())])
			.expect("failed to fetch the original splice transaction");
		Some((fee, raw_tx))
	} else {
		None
	};

	// Re-splicing the pending splice we already contributed to is rejected; the RBF guard points at
	// bump_channel_funding_fee instead.
	assert_eq!(
		node_b.splice_in(&user_channel_id_b, node_a.node_id(), 1_000_000, None),
		Err(NodeError::ChannelSplicingFailed),
	);

	// bump_channel_funding_fee should succeed when there's a pending splice
	node_b.bump_channel_funding_fee(&user_channel_id_b, node_a.node_id(), None).unwrap();

	let rbf_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());

	assert_ne!(original_txo, rbf_txo, "RBF should produce a different funding txo");

	// Wait for the RBF transaction to replace the original in the mempool.
	wait_for_tx(&electrsd.client, rbf_txo.txid).await;
	wait_for_classified_funding_payment(&node_b, rbf_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// After RBF but before confirmation, node_b (the initiator) should have a single on-chain
	// payment covering both candidates: still under the id it was created with, `kind.txid`
	// pointing at the latest (RBF) candidate, and the durable interactive-funding `tx_type`
	// preserved across the replacement.
	let rbf_candidate_fee = {
		let payment = node_b.payment(&splice_payment_id).unwrap().expect("splice payment exists");
		match payment.kind {
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: Some(TransactionType::InteractiveFunding { .. }),
			} => {
				assert_eq!(txid, rbf_txo.txid);
			},
			ref other => {
				panic!("expected Onchain Unconfirmed interactive-funding, got {:?}", other)
			},
		}
		assert_eq!(payment.status, PaymentStatus::Pending);
		// Only one Onchain Pending payment for this splice attempt (not one per candidate).
		let splice_payments = node_b.list_payments_matching(|p| {
			p.direction == PaymentDirection::Outbound
				&& matches!(p.kind, PaymentKind::Onchain { .. })
				&& p.status == PaymentStatus::Pending
		});
		assert_eq!(
			splice_payments.len(),
			1,
			"expected exactly one pending Onchain payment for the splice, got {}: {:#?}",
			splice_payments.len(),
			splice_payments,
		);

		// The fee recorded for the latest (RBF) candidate, which is the one that confirms below.
		assert!(payment.fee_paid_msat.is_some());
		payment.fee_paid_msat
	};

	// Confirm the splice. Normally the latest (RBF) candidate wins through the mempool; for
	// `confirm_original` we instead mine the original candidate directly into a block so an
	// earlier, lower-fee candidate is the one that confirms.
	let winning_txo = if confirm_original { original_txo } else { rbf_txo };
	if let Some((_, ref original_tx_hex)) = original_candidate {
		let address = bitcoind.client.new_address().expect("failed to get new address");
		let _: serde_json::Value = bitcoind
			.client
			.call("generateblock", &[json!(address.to_string()), json!([original_tx_hex])])
			.expect("failed to mine the original splice candidate");
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 5).await;
	} else {
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	}

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Verify the candidate that locked is the one that confirmed, not necessarily the last broadcast.
	match node_a.next_event_async().await {
		Event::ChannelReady { funding_txo, counterparty_node_id, .. } => {
			assert_eq!(counterparty_node_id, Some(node_b.node_id()));
			assert_eq!(funding_txo, Some(winning_txo));
			node_a.event_handled().unwrap();
		},
		ref e => panic!("node_a got unexpected event: {:?}", e),
	}
	match node_b.next_event_async().await {
		Event::ChannelReady { funding_txo, counterparty_node_id, .. } => {
			assert_eq!(counterparty_node_id, Some(node_a.node_id()));
			assert_eq!(funding_txo, Some(winning_txo));
			node_b.event_handled().unwrap();
		},
		ref e => panic!("node_b got unexpected event: {:?}", e),
	}

	// The splice payment graduates to `Succeeded` purely from wallet sync reaching
	// `ANTI_REORG_DELAY` confirmations — the `ChannelReady` events above are a separate
	// channel-lifecycle signal, not what drives payment status. Its `kind.txid` reflects the
	// winning RBF candidate, and `fee_paid_msat` carries this node's `FundingContribution` fee.
	{
		let payment =
			node_b.payment(&splice_payment_id).unwrap().expect("splice payment graduated");
		assert_eq!(payment.status, PaymentStatus::Succeeded);
		match payment.kind {
			PaymentKind::Onchain { txid, status: ConfirmationStatus::Confirmed { .. }, .. } => {
				assert_eq!(txid, winning_txo.txid);
			},
			ref other => panic!("expected Onchain Confirmed, got {:?}", other),
		}
		// Graduation stamps the economics of the candidate that actually confirmed. For
		// `confirm_original` that is the earlier, lower-fee candidate, whose fee differs from the
		// last-broadcast (RBF) candidate's — so this would fail if the payment kept the
		// last-broadcast figures instead of the confirmed candidate's.
		let expected_fee = match original_candidate {
			Some((original_fee, _)) => {
				assert_ne!(original_fee, rbf_candidate_fee);
				original_fee
			},
			None => rbf_candidate_fee,
		};
		assert!(expected_fee.is_some());
		assert_eq!(payment.fee_paid_msat, expected_fee);
	}

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_fee_does_not_spend_anchor_reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let premine_amount_sat = 1_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![
			node_a.onchain_payment().new_address().unwrap(),
			node_b.onchain_payment().new_address().unwrap(),
		],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// node_a funds the channel, so node_b's premine stays untouched for the splice-in.
	open_channel(&node_a, &node_b, 500_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	let anchor_reserve_sat = 25_000;
	let balances = node_b.list_balances();
	assert_eq!(balances.total_anchor_channels_reserve_sats, anchor_reserve_sat);
	assert_eq!(balances.total_onchain_balance_sats, premine_amount_sat);

	// The amount fits in what we can spend next to the anchor reserve, but at 50 sat/vB the splice
	// transaction's fee of about 12,500 sats would have to come out of the reserve.
	let splice_amount_sat = balances.spendable_onchain_balance_sats - 5_000;
	let fee_rate = FeeRate::from_sat_per_vb(50).unwrap();
	assert_eq!(
		Err(NodeError::ChannelSplicingFailed),
		node_b.splice_in(
			&user_channel_id_b,
			node_a.node_id(),
			splice_amount_sat,
			Some(fee_rate.into())
		)
	);

	// Coin selection locked the inputs of the rejected contribution, which must be released again.
	assert_eq!(
		node_b.list_balances().spendable_onchain_balance_sats,
		balances.spendable_onchain_balance_sats
	);

	// Leaving about 3,000 sats next to the fee isn't enough either: we may pay up to 1.5 times the
	// feerate, about 6,250 sats more, from our change.
	assert_eq!(
		Err(NodeError::ChannelSplicingFailed),
		node_b.splice_in(
			&user_channel_id_b,
			node_a.node_id(),
			balances.spendable_onchain_balance_sats - 15_500,
			Some(fee_rate.into())
		)
	);
	assert_eq!(
		node_b.list_balances().spendable_onchain_balance_sats,
		balances.spendable_onchain_balance_sats
	);

	// At the ~1 sat/vB the estimator yields on regtest, the fee fits next to the reserve.
	node_b.splice_in(&user_channel_id_b, node_a.node_id(), splice_amount_sat, None).unwrap();
	let txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_classified_funding_payment(&node_b, txo.txid).await;
	wait_for_tx(&electrsd.client, txo.txid).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let balances = node_b.list_balances();
	assert!(
		balances.total_onchain_balance_sats >= anchor_reserve_sat,
		"the splice transaction left {}sats on-chain, less than the {}sats anchor reserve",
		balances.total_onchain_balance_sats,
		anchor_reserve_sat,
	);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_bump_fee_does_not_spend_anchor_reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd_for_splice_rbf();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![
			node_a.onchain_payment().new_address().unwrap(),
			node_b.onchain_payment().new_address().unwrap(),
		],
		Amount::from_sat(1_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// node_a funds the channel, so node_b's premine stays untouched for the splice-in.
	open_channel(&node_a, &node_b, 500_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	let anchor_reserve_sat = 25_000;
	let balances = node_b.list_balances();
	assert_eq!(balances.total_anchor_channels_reserve_sats, anchor_reserve_sat);

	// At 50 sat/vB the splice transaction's fee is about 12,500 sats, so splicing in all but 22,000
	// sats of what we can spend next to the anchor reserve leaves about 9,500 sats of change beyond
	// the reserve. That covers paying up to 1.5 times the feerate, about 6,250 sats more.
	let fee_rate = FeeRate::from_sat_per_vb(50).unwrap();
	let splice_amount_sat = balances.spendable_onchain_balance_sats - 22_000;
	node_b
		.splice_in(&user_channel_id_b, node_a.node_id(), splice_amount_sat, Some(fee_rate.into()))
		.unwrap();
	let original_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, original_txo.txid).await;

	// node_b pays the whole fee of the splice transaction and gets its one other output as change.
	let original_tx = electrsd.client.transaction_get(&original_txo.txid).unwrap();
	assert_eq!(original_tx.output.len(), 2);
	let input_sat: u64 = original_tx
		.input
		.iter()
		.map(|input| {
			let prevout = input.previous_output;
			electrsd.client.transaction_get(&prevout.txid).unwrap().output[prevout.vout as usize]
				.value
				.to_sat()
		})
		.sum();
	let output_sat: u64 = original_tx.output.iter().map(|output| output.value.to_sat()).sum();
	let fee_sat = input_sat - output_sat;
	let change_sat = original_tx.output[1 - original_txo.vout as usize].value.to_sat();

	// A bump to 1.5 times the feerate pays half the fee more from the change, and may in turn pay
	// up to 1.5 times its own feerate, which the change can't cover beyond the reserve.
	assert!(
		change_sat.saturating_sub(fee_sat * 5 / 4) < anchor_reserve_sat,
		"{change_sat} sats of change after a splice fee of {fee_sat} sats"
	);

	// We don't sync node_b's wallet before bumping, so depending on the chain source it may not
	// have seen the splice transaction yet. The check doesn't depend on that, see
	// `confirmed_unlocked_amount_does_not_depend_on_seeing_a_splice`.
	let max_fee_rate = FeeRate::from_sat_per_kwu(fee_rate.to_sat_per_kwu() * 3 / 2);
	assert_eq!(
		node_b.bump_channel_funding_fee(
			&user_channel_id_b,
			node_a.node_id(),
			Some(max_fee_rate.into())
		),
		Err(NodeError::ChannelSplicingFailed)
	);

	// At the original feerate, the bump is raised to the RBF minimum, which the room held back for
	// paying up to 1.5 times the original feerate covers.
	node_b
		.bump_channel_funding_fee(&user_channel_id_b, node_a.node_id(), Some(fee_rate.into()))
		.unwrap();
	let rbf_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	assert_ne!(rbf_txo, original_txo, "RBF should produce a different funding txo");
	wait_for_tx(&electrsd.client, rbf_txo.txid).await;

	// The bump was paid from the splice's change, spending the same inputs.
	let rbf_tx = electrsd.client.transaction_get(&rbf_txo.txid).unwrap();
	let sorted_inputs = |tx: &Transaction| {
		let mut inputs: Vec<_> = tx.input.iter().map(|input| input.previous_output).collect();
		inputs.sort();
		inputs
	};
	assert_eq!(sorted_inputs(&rbf_tx), sorted_inputs(&original_tx));

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	assert_eq!(node_b.list_channels()[0].funding_txo, Some(rbf_txo));

	let balances = node_b.list_balances();
	assert!(
		balances.total_onchain_balance_sats >= anchor_reserve_sat,
		"the splice transaction left {}sats on-chain, less than the {}sats anchor reserve",
		balances.total_onchain_balance_sats,
		anchor_reserve_sat,
	);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_out_bump_fee_does_not_spend_anchor_reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd_for_splice_rbf();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	// node_b needs on-chain funds of its own to accept an anchor channel.
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![
			node_a.onchain_payment().new_address().unwrap(),
			node_b.onchain_payment().new_address().unwrap(),
		],
		Amount::from_sat(1_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Funding the channel with all of its funds leaves node_a with only the anchor reserve
	// on-chain, less 1 sat of fee rounding, which is all of the reserve `list_balances` reports.
	open_channel_with_all(&node_a, &node_b, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let anchor_reserve_sat = 25_000;
	let balances = node_a.list_balances();
	assert_eq!(balances.total_onchain_balance_sats, anchor_reserve_sat - 1);
	assert_eq!(balances.total_anchor_channels_reserve_sats, anchor_reserve_sat - 1);

	// Give node_a a coin half the anchor reserve short of all the channel lets us withdraw, fee
	// included. Together with the reserve, it can fund the withdrawal from the wallet, but only by
	// spending half of the reserve.
	let withdrawal_budget_sat = node_a.list_channels()[0].next_splice_out_maximum_sat;
	distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![node_a.onchain_payment().new_address().unwrap()],
		Amount::from_sat(withdrawal_budget_sat - anchor_reserve_sat / 2),
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Withdrawing the maximum leaves no channel balance for a higher fee, so a bump funds the
	// withdrawal and fees from node_a's wallet instead.
	let fee_rate = FeeRate::from_sat_per_kwu(1_000);
	let address = bitcoind.client.new_address().expect("failed to get new address");
	node_a
		.splice_out_max(&user_channel_id_a, node_b.node_id(), &address, Some(fee_rate.into()))
		.unwrap();
	let original_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_tx(&electrsd.client, original_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let original_tx = electrsd.client.transaction_get(&original_txo.txid).unwrap();
	assert_eq!(original_tx.input.len(), 1, "the splice-out spent wallet inputs");
	let withdrawal = original_tx
		.output
		.iter()
		.find(|output| output.script_pubkey == address.script_pubkey())
		.expect("the splice-out pays the address")
		.clone();
	let spendable_sat = node_a.list_balances().spendable_onchain_balance_sats;
	assert!(
		spendable_sat < withdrawal.value.to_sat(),
		"{spendable_sat} sats spendable fund a withdrawal of {} sats",
		withdrawal.value.to_sat()
	);

	let bump_fee_rate = FeeRate::from_sat_per_kwu(1_200);
	assert_eq!(
		node_a.bump_channel_funding_fee(
			&user_channel_id_a,
			node_b.node_id(),
			Some(bump_fee_rate.into())
		),
		Err(NodeError::ChannelSplicingFailed)
	);

	// Coin selection locked the inputs of the rejected replacement, which must be released again.
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, spendable_sat);

	// Once another coin confirms, while the splice transaction stays in the mempool, the same bump
	// fits next to the reserve.
	let coin_txid = distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![node_a.onchain_payment().new_address().unwrap()],
		Amount::from_sat(anchor_reserve_sat),
	)
	.await;
	let coin_tx_hex: String = bitcoind
		.client
		.call::<serde_json::Value>("getrawtransaction", &[json!(coin_txid.to_string())])
		.unwrap()
		.as_str()
		.unwrap()
		.to_string();
	mine_block_with(&bitcoind, &electrsd, &[coin_tx_hex]).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	node_a
		.bump_channel_funding_fee(&user_channel_id_a, node_b.node_id(), Some(bump_fee_rate.into()))
		.unwrap();
	let rbf_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	assert_ne!(rbf_txo, original_txo, "RBF should produce a different funding txo");
	wait_for_tx(&electrsd.client, rbf_txo.txid).await;

	// The replacement pays the same withdrawal, now from node_a's wallet.
	let rbf_tx = electrsd.client.transaction_get(&rbf_txo.txid).unwrap();
	assert!(rbf_tx.input.len() > 1, "the replacement spent no wallet inputs");
	assert!(rbf_tx.output.contains(&withdrawal));

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	assert_eq!(node_a.list_channels()[0].funding_txo, Some(rbf_txo));

	let balances = node_a.list_balances();
	assert!(
		balances.total_onchain_balance_sats >= anchor_reserve_sat,
		"the splice transaction left {}sats on-chain, less than the {}sats anchor reserve",
		balances.total_onchain_balance_sats,
		anchor_reserve_sat,
	);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_with_all_bump_fee_retains_anchor_reserve() {
	let default_reserve_sats = AnchorChannelsConfig::default().per_channel_reserve_sats;
	run_splice_in_with_all_bump_fee_test(Some(default_reserve_sats)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_with_all_bump_fee_retains_dust_limit_anchor_reserve() {
	run_splice_in_with_all_bump_fee_test(Some(546)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_with_all_bump_fee_without_anchor_reserve() {
	run_splice_in_with_all_bump_fee_test(None).await;
}

/// Splices all of node_b's on-chain funds into a channel and then fee-bumps the splice. The
/// contribution spends every confirmed UTXO in full, so the bump is paid by adding less to the
/// channel: with an anchor reserve of `per_channel_reserve_sats`, the reserve stays on-chain
/// untouched; without one, the bump still succeeds even though there is no change output to pay
/// it from.
async fn run_splice_in_with_all_bump_fee_test(per_channel_reserve_sats: Option<u64>) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd_for_splice_rbf();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = match per_channel_reserve_sats {
		Some(reserve_sats) => {
			let node_a = setup_node(&chain_source, random_config());
			let mut config_b = random_config();
			config_b.node_config.anchor_channels_config.per_channel_reserve_sats = reserve_sats;
			let node_b = setup_node(&chain_source, config_b);
			(node_a, node_b)
		},
		None => setup_two_nodes(&chain_source, false, true),
	};

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// node_a funds the channel, so node_b's premine stays untouched for the splice-in.
	let channel_amount_sat = 1_000_000;
	open_channel(&node_a, &node_b, channel_amount_sat, false, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let _user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	let balances_before = node_b.list_balances();
	let anchor_reserve_sats = balances_before.total_anchor_channels_reserve_sats;
	assert_eq!(anchor_reserve_sats, per_channel_reserve_sats.unwrap_or(0));
	assert_eq!(balances_before.total_onchain_balance_sats, premine_amount_sat);

	node_b.splice_in_with_all(&user_channel_id_b, node_a.node_id(), None).unwrap();

	let original_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, original_txo.txid).await;
	wait_for_classified_funding_payment(&node_b, original_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Everything but the anchor reserve and the fee was added to the channel.
	let payment_id = funding_payment(&node_b, original_txo.txid).id;
	let original = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	assert_eq!(original.direction, PaymentDirection::Outbound);
	let original_amount_msat = original.amount_msat.expect("splice payment has an amount");
	let original_fee_msat = original.fee_paid_msat.expect("splice payment has a fee");
	assert_eq!(
		original_amount_msat + original_fee_msat,
		(premine_amount_sat - anchor_reserve_sats) * 1000,
	);

	node_b.bump_channel_funding_fee(&user_channel_id_b, node_a.node_id(), None).unwrap();

	let rbf_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	assert_ne!(original_txo, rbf_txo, "RBF should produce a different funding txo");
	wait_for_tx(&electrsd.client, rbf_txo.txid).await;
	wait_for_classified_funding_payment(&node_b, rbf_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// The higher fee is paid by adding less to the channel, not out of the anchor reserve.
	let bumped = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	let bumped_amount_msat = bumped.amount_msat.expect("splice payment has an amount");
	let bumped_fee_msat = bumped.fee_paid_msat.expect("splice payment has a fee");
	assert!(bumped_fee_msat > original_fee_msat, "RBF should pay a higher fee");
	assert_eq!(original_amount_msat - bumped_amount_msat, bumped_fee_msat - original_fee_msat);

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let channels = node_b.list_channels();
	assert_eq!(channels.len(), 1);
	assert_eq!(channels[0].funding_txo, Some(rbf_txo));
	assert_eq!(channels[0].channel_value_sats, channel_amount_sat + bumped_amount_msat / 1000);

	let payment = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	assert_eq!(payment.status, PaymentStatus::Succeeded);
	assert_eq!(payment.amount_msat, Some(bumped_amount_msat));
	assert_eq!(payment.fee_paid_msat, Some(bumped_fee_msat));

	// The anchor reserve is all that remains on-chain, in full.
	let balances = node_b.list_balances();
	assert_eq!(balances.total_onchain_balance_sats, anchor_reserve_sats);
	assert_eq!(balances.spendable_onchain_balance_sats, 0);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// Splices all of node_b's on-chain funds into a channel from a coin that covers the fee with
/// little more than dust to spare, then fee-bumps the splice after a new coin confirmed in the
/// meantime. Paid from the same inputs, the bump would leave less than dust to add to the channel,
/// so it has to be rebuilt from all confirmed funds: the first round's inputs and the new coin.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_with_all_bump_fee_leaving_dust_adds_new_coins() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd_for_splice_rbf();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	// Sized as in `splice_in_with_all_bump_fee_leaving_dust_fails`: beyond the anchor reserve,
	// node_b's first coin leaves about 1_000 sats to splice in at `fee_rate`, while a bump to 1.5
	// times `fee_rate` paid from it would leave only a few.
	let anchor_reserve_sats = node_b.config().anchor_channels_config.per_channel_reserve_sats;
	let fee_rate = FeeRate::from_sat_per_kwu(2_000);
	let first_coin_amount_sat = anchor_reserve_sats + 3_050;

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![address_b],
		Amount::from_sat(first_coin_amount_sat),
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// node_a funds the channel, so node_b's coin stays untouched for the splice-in, and pushes
	// node_b a balance above the channel reserve, which the little the splice adds would not reach.
	let channel_amount_sat = 1_000_000;
	open_channel_push_amt(
		&node_a,
		&node_b,
		channel_amount_sat,
		Some(100_000_000),
		false,
		&electrsd,
	)
	.await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	let balances = node_b.list_balances();
	assert_eq!(balances.total_onchain_balance_sats, first_coin_amount_sat);
	assert_eq!(balances.total_anchor_channels_reserve_sats, anchor_reserve_sats);

	node_b.splice_in_with_all(&user_channel_id_b, node_a.node_id(), Some(fee_rate.into())).unwrap();

	let original_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, original_txo.txid).await;
	wait_for_classified_funding_payment(&node_b, original_txo.txid).await;

	// A new coin confirms while the splice transaction stays in the mempool.
	let coin_amount_sat = 200_000;
	let coin_address = node_b.onchain_payment().new_address().unwrap();
	let coin_txid = distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![coin_address],
		Amount::from_sat(coin_amount_sat),
	)
	.await;
	let coin_tx_hex: String = bitcoind
		.client
		.call::<serde_json::Value>("getrawtransaction", &[json!(coin_txid.to_string())])
		.unwrap()
		.as_str()
		.unwrap()
		.to_string();
	mine_block_with(&bitcoind, &electrsd, &[coin_tx_hex]).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let payment_id = funding_payment(&node_b, original_txo.txid).id;
	let original = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	let original_amount_msat = original.amount_msat.expect("splice payment has an amount");
	let original_fee_msat = original.fee_paid_msat.expect("splice payment has a fee");
	assert_eq!(
		original_amount_msat + original_fee_msat,
		(first_coin_amount_sat - anchor_reserve_sats) * 1000,
	);

	// At the pending splice's maximum feerate, paying the bump from the same inputs would leave
	// less than dust to add to the channel.
	let bump_fee_rate = FeeRate::from_sat_per_kwu(3_000);
	node_b
		.bump_channel_funding_fee(&user_channel_id_b, node_a.node_id(), Some(bump_fee_rate.into()))
		.unwrap();

	let rbf_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	assert_ne!(original_txo, rbf_txo, "RBF should produce a different funding txo");
	wait_for_tx(&electrsd.client, rbf_txo.txid).await;
	wait_for_classified_funding_payment(&node_b, rbf_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// The bump spends the new coin on top of the first round's inputs, so it adds more to the
	// channel despite the higher fee.
	let rbf_tx = electrsd.client.transaction_get(&rbf_txo.txid).unwrap();
	assert!(
		rbf_tx.input.iter().any(|input| input.previous_output.txid == coin_txid),
		"the bump did not spend the new coin"
	);
	let bumped = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	let bumped_amount_msat = bumped.amount_msat.expect("splice payment has an amount");
	let bumped_fee_msat = bumped.fee_paid_msat.expect("splice payment has a fee");
	assert!(bumped_fee_msat > original_fee_msat, "RBF should pay a higher fee");
	assert!(bumped_amount_msat > original_amount_msat, "the new coin was not added");
	assert_eq!(
		bumped_amount_msat + bumped_fee_msat,
		(first_coin_amount_sat + coin_amount_sat - anchor_reserve_sats) * 1000,
	);

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let channels = node_b.list_channels();
	assert_eq!(channels.len(), 1);
	assert_eq!(channels[0].funding_txo, Some(rbf_txo));
	assert_eq!(channels[0].channel_value_sats, channel_amount_sat + bumped_amount_msat / 1000);
	assert_splice_pays_fee_rate(&node_b, &electrsd.client, rbf_txo.txid, bump_fee_rate);

	let payment = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	assert_eq!(payment.status, PaymentStatus::Succeeded);
	assert_eq!(payment.amount_msat, Some(bumped_amount_msat));
	assert_eq!(payment.fee_paid_msat, Some(bumped_fee_msat));

	// The anchor reserve is all that remains on-chain, in full.
	let balances = node_b.list_balances();
	assert_eq!(balances.total_onchain_balance_sats, anchor_reserve_sats);
	assert_eq!(balances.spendable_onchain_balance_sats, 0);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// Splices all of node_b's on-chain funds into a channel from a coin that covers the fee with
/// little more than dust to spare, then fee-bumps the splice to its maximum feerate. Paid from the
/// same inputs, the bump would leave less than dust to add to the channel, which LDK does not
/// check for: the bump fails instead, and the pending splice confirms as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_with_all_bump_fee_leaving_dust_fails() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd_for_splice_rbf();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	// The splice transaction weighs about 1_000 weight units, so at `fee_rate` it pays about
	// 2_000 sats in fees. Beyond the anchor reserve for the one channel, node_b's coin then leaves
	// about 1_000 sats to splice in, above dust, while a bump to 1.5 times `fee_rate`, the most a
	// bump may pay, would leave only a few.
	let anchor_reserve_sats = node_b.config().anchor_channels_config.per_channel_reserve_sats;
	let fee_rate = FeeRate::from_sat_per_kwu(2_000);
	let coin_amount_sat = anchor_reserve_sats + 3_050;

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![address_b],
		Amount::from_sat(coin_amount_sat),
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// node_a funds the channel, so node_b's coin stays untouched for the splice-in, and pushes
	// node_b a balance above the channel reserve, which the little the splice adds would not reach.
	let channel_amount_sat = 1_000_000;
	open_channel_push_amt(
		&node_a,
		&node_b,
		channel_amount_sat,
		Some(100_000_000),
		false,
		&electrsd,
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	let balances = node_b.list_balances();
	assert_eq!(balances.total_onchain_balance_sats, coin_amount_sat);
	assert_eq!(balances.total_anchor_channels_reserve_sats, anchor_reserve_sats);

	node_b.splice_in_with_all(&user_channel_id_b, node_a.node_id(), Some(fee_rate.into())).unwrap();
	let original_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, original_txo.txid).await;
	wait_for_classified_funding_payment(&node_b, original_txo.txid).await;

	let payment_id = funding_payment(&node_b, original_txo.txid).id;
	let original = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	let original_amount_sat = original.amount_msat.expect("splice payment has an amount") / 1000;
	let original_fee_sat = original.fee_paid_msat.expect("splice payment has a fee") / 1000;
	assert_eq!(original_amount_sat + original_fee_sat, coin_amount_sat - anchor_reserve_sats);
	// The same inputs can pay half the fee more only by adding less than dust to the channel.
	assert!(original_amount_sat >= 546, "the splice added dust: {original_amount_sat} sats");
	assert!(
		original_amount_sat < 546 + original_fee_sat / 2,
		"the bump could still add dust: {original_amount_sat} sats after a fee of {original_fee_sat}"
	);

	// At the pending splice's maximum feerate, LDK pays the bump from the same inputs.
	let bump_fee_rate = FeeRate::from_sat_per_kwu(3_000);
	assert_eq!(
		node_b.bump_channel_funding_fee(
			&user_channel_id_b,
			node_a.node_id(),
			Some(bump_fee_rate.into())
		),
		Err(NodeError::InsufficientFunds)
	);
	let payment = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	assert_eq!(payment.status, PaymentStatus::Pending);

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let channels = node_b.list_channels();
	assert_eq!(channels.len(), 1);
	assert_eq!(channels[0].funding_txo, Some(original_txo));
	assert_eq!(channels[0].channel_value_sats, channel_amount_sat + original_amount_sat);

	let payment = node_b.payment(&payment_id).unwrap().expect("splice payment exists");
	assert_eq!(payment.status, PaymentStatus::Succeeded);
	assert_eq!(payment.amount_msat, Some(original_amount_sat * 1000));

	// The anchor reserve is all that remains on-chain, in full.
	let balances = node_b.list_balances();
	assert_eq!(balances.total_onchain_balance_sats, anchor_reserve_sats);
	assert_eq!(balances.spendable_onchain_balance_sats, 0);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn funding_payment_graduates_without_channel_ready() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// node_a funds the channel, so it holds the funding payment. `open_channel` drains only the
	// `ChannelPending` events, leaving any `ChannelReady` queued and undrained.
	let funding_txo = open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;

	// Mine past `ANTI_REORG_DELAY` and sync only node_a. node_b stays behind, so it cannot yet
	// send `channel_ready` and node_a therefore cannot have emitted a `ChannelReady` event — any
	// graduation below must come from wallet sync alone.
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();

	// The funding payment is `Succeeded` purely from wallet sync reaching `ANTI_REORG_DELAY`
	// confirmations, asserted before draining any LDK event — so graduation is not driven by the
	// Lightning `ChannelReady` signal.
	let payment = funding_payment(&node_a, funding_txo.txid);
	assert_eq!(payment.status, PaymentStatus::Succeeded);
	match payment.kind {
		PaymentKind::Onchain {
			txid,
			status: ConfirmationStatus::Confirmed { .. },
			tx_type: Some(TransactionType::Funding { .. }),
		} => assert_eq!(txid, funding_txo.txid),
		ref other => panic!("expected Onchain Confirmed funding payment, got {:?}", other),
	}

	// Let node_b catch up so the channel completes; the `ChannelReady` events follow the
	// already-`Succeeded` payment rather than driving it.
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_payment_reorged_to_unconfirmed() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let _user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	// node_b splices in, recording a funding payment it contributed to.
	node_b.splice_in(&user_channel_id_b, node_a.node_id(), 1_000_000, None).unwrap();
	let splice_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, splice_txo.txid).await;
	// node_b recorded what the splice's transaction is when signing it, so the sync below files it
	// as a funding payment and exercises a funding payment's reorg rather than a generic on-chain
	// payment's.
	wait_for_classified_funding_payment(&node_b, splice_txo.txid).await;

	// Confirm the splice with a single block — confirmed, but short of `ANTI_REORG_DELAY`, so the
	// payment is `Confirmed`/`Pending` rather than graduated.
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node_b.sync_wallets().unwrap();

	let payment = funding_payment(&node_b, splice_txo.txid);
	let payment_id = payment.id;
	assert_eq!(payment.status, PaymentStatus::Pending);
	assert!(matches!(
		payment.kind,
		PaymentKind::Onchain { status: ConfirmationStatus::Confirmed { .. }, .. }
	));

	// Reorg the splice transaction out by replacing its block with a longer, transaction-free chain.
	let original_height =
		bitcoind.client.get_blockchain_info().expect("failed to get blockchain info").blocks;
	invalidate_blocks(&bitcoind.client, 1);
	let replacement_address = bitcoind.client.new_address().expect("failed to get new address");
	for _ in 0..2 {
		let _res: serde_json::Value = bitcoind
			.client
			.call("generateblock", &[json!(replacement_address.to_string()), json!([])])
			.expect("failed to generate empty block");
	}
	wait_for_block(&bitcoind.client, &electrsd.client, original_height as usize + 1).await;
	node_b.sync_wallets().unwrap();

	// The funding payment returns to `Unconfirmed` and stays `Pending`, exercising the
	// `TxUnconfirmed` arm for a funding payment.
	let payment = node_b.payment(&payment_id).unwrap().expect("splice payment still exists");
	assert_eq!(payment.status, PaymentStatus::Pending);
	assert!(matches!(
		payment.kind,
		PaymentKind::Onchain { status: ConfirmationStatus::Unconfirmed, .. }
	));

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_rbf_joins_counterparty_splice() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	// node_b (which didn't fund the channel open, so holds the on-chain balance) initiates a
	// splice-in; node_a does not contribute to this first candidate.
	node_b.splice_in(&user_channel_id_b, node_a.node_id(), 1_000_000, None).unwrap();
	let counterparty_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, counterparty_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// node_a contributes to the pending splice via RBF. Before honoring the funding template's RBF
	// minimum feerate, this was rejected with FeeRateBelowRbfMinimum because node_a's funding
	// feerate estimate sat below the minimum required to replace the in-flight transaction.
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 100_000, None).unwrap();
	let rbf_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	expect_splice_negotiated_event!(node_b, node_a.node_id());
	assert_ne!(counterparty_txo, rbf_txo, "node_a's RBF should produce a different funding txo");

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// Builds and starts a node over a [`ContendedStore`], whose writes — all of them, or only those
/// to the primary namespace in `serialized` and, when it has one, its key — a test holds back
/// by taking the store's `serializer` write lock, logging into a [`CollectingLogWriter`].
fn setup_contended_node(
	chain_source: &TestChainSource, mut config: TestConfig,
	serialized: Option<(&str, Option<&str>)>,
) -> (TestNode, ContendedStore, Arc<CollectingLogWriter>) {
	let logs = Arc::new(CollectingLogWriter::new());
	config.log_writer = TestLogWriter::Custom(logs.clone());
	let store = ContendedStore {
		inner: Arc::new(InMemoryStore::new()),
		serializer: Arc::new(tokio::sync::RwLock::new(())),
		block_writes: Arc::new(AtomicBool::new(false)),
		wallet_write_started: Arc::new(tokio::sync::Notify::new()),
		serialized: serialized
			.map(|(namespace, key)| (namespace.to_string(), key.map(str::to_string))),
		serialized_in_flight: Arc::new(AtomicUsize::new(0)),
	};
	setup_builder!(builder, config.node_config);
	common::configure_chain_source(chain_source, &mut builder, &config);
	if let TestLogWriter::Custom(writer) = &config.log_writer {
		builder.set_custom_logger(Arc::clone(writer));
	}
	let node = builder.build_with_store(config.node_entropy.into(), store.clone()).unwrap();
	node.start().unwrap();
	(node, store, logs)
}

/// Has `node_b` fund a channel to `node_a` and a splice into it, leaving `node_a` to join that
/// pending splice. `node_a` gets one small UTXO and `node_b` one large one; `node_b` opens the
/// channel and splices in from its change. A `splice_in` by `node_a` then joins the pending splice
/// as an RBF round it initiates, whose contributed input value — the shared funding, which the
/// initiator counts as its own, plus `node_a`'s UTXO — is the smaller, so `node_a` sends its
/// `tx_signatures` first. Returns `node_a`'s id for the channel and the txid of `node_b`'s round.
async fn open_and_splice_from_counterparty(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, node_a: &TestNode, node_b: &TestNode,
) -> (UserChannelId, Txid) {
	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(1_000_000),
	)
	.await;
	let address_b = node_b.onchain_payment().new_address().unwrap();
	distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![address_b],
		Amount::from_sat(10_000_000),
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	open_channel(node_b, node_a, 500_000, false, electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	node_b.splice_in(&user_channel_id_b, node_a.node_id(), 1_000_000, None).unwrap();
	let counterparty_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, counterparty_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	(user_channel_id_a, counterparty_txo.txid)
}

/// The transaction of the only splice round `logs` show the node having recorded at signing. A
/// round is recorded before it is signed, so this identifies the round before it is broadcast or
/// seen by any wallet — before there is a payment record to read it from. A round the node did
/// not contribute to is not recorded and so does not appear here.
fn only_signed_round_txid(logs: &CollectingLogWriter) -> Txid {
	let prefix = format!("{} ", RECORDED_SIGNED_ROUND);
	let mut txids = logs.lines().into_iter().filter_map(|line| {
		let rest = line.strip_prefix(&prefix)?;
		Txid::from_str(rest.split(' ').next()?).ok()
	});
	let txid = txids.next().expect("no signed splice round recorded");
	assert_eq!(txids.next(), None, "more than one signed splice round recorded");
	txid
}

/// `node`'s payment for the funding transaction `funding_txid`, which it must have recorded.
/// Funding records are keyed by a random id generated at creation, so they are found through their
/// transaction history rather than by deriving an id from a txid.
fn funding_payment(node: &TestNode, funding_txid: Txid) -> PaymentDetails {
	node.list_all_payments()
		.into_iter()
		.find(|p| matches!(p.kind, PaymentKind::Onchain { txid, .. } if txid == funding_txid))
		.unwrap_or_else(|| panic!("no payment recorded for funding transaction {}", funding_txid))
}

/// The transaction `txid` once bitcoind accepted it and electrs serves it.
async fn wait_for_transaction(bitcoind: &BitcoinD, electrsd: &ElectrsD, txid: Txid) -> Transaction {
	wait_for_tx(&electrsd.client, txid).await;
	decode_transaction(&raw_transaction_hex(bitcoind, txid))
		.expect("bitcoind served bytes that do not encode a transaction")
}

/// The transaction `hex` encodes, if it encodes one.
fn decode_transaction(hex: &str) -> Option<Transaction> {
	Vec::<u8>::from_hex(hex)
		.ok()
		.and_then(|bytes| bitcoin::consensus::encode::deserialize::<Transaction>(&bytes).ok())
}

/// A commitment transaction of the channel funded by `funding_txo`, once it is in bitcoind's
/// mempool. A splice round spending the same funding may sit there, which the commitment replaces
/// only once that round is deprioritised, see [`deprioritise_transaction`].
async fn wait_for_commitment(bitcoind: &BitcoinD, funding_txo: bitcoin::OutPoint) -> Transaction {
	let poll = async {
		loop {
			let mempool: Vec<String> =
				bitcoind.client.call("getrawmempool", &[]).expect("failed to list the mempool");
			for txid in mempool {
				// The transaction may leave the mempool between the two calls.
				let hex: Result<String, _> =
					bitcoind.client.call("getrawtransaction", &[json!(txid)]);
				if let Some(tx) = hex
					.ok()
					.and_then(|hex| decode_transaction(&hex))
					.filter(|tx| is_commitment(tx, funding_txo))
				{
					return tx;
				}
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	};
	tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), poll)
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for the commitment to be broadcast"))
}

/// Has bitcoind count the fee of the mempool transaction `txid` as far below zero, so that a
/// transaction conflicting with it replaces it however little it pays: the replacement checks
/// compare against the modified fee. Lets a test take a transaction from the mempool that bitcoind
/// would otherwise refuse — a commitment transaction while a splice round spending the same funding
/// sits there, or a splice round paying little more than the round it joins.
fn deprioritise_transaction(bitcoind: &BitcoinD, txid: Txid) {
	let _: bool = bitcoind
		.client
		.call("prioritisetransaction", &[json!(txid.to_string()), json!(0), json!(-100_000_000i64)])
		.expect("failed to deprioritise the transaction");
}

/// Whether `tx` spends `outpoint`.
fn spends(tx: &Transaction, outpoint: bitcoin::OutPoint) -> bool {
	tx.input.iter().any(|input| input.previous_output == outpoint)
}

/// Whether `tx` is a commitment transaction of the channel funded by `funding_txo`: it spends the
/// funding, and the upper byte of its locktime is the 0x20 BOLT 3 prescribes, where a splice round
/// spending the same funding carries a block height.
fn is_commitment(tx: &Transaction, funding_txo: bitcoin::OutPoint) -> bool {
	spends(tx, funding_txo) && tx.lock_time.to_consensus_u32() >> 24 == 0x20
}

/// Mines a block containing `tx`, whatever is in the mempool — a transaction conflicting with it
/// may sit there, which the block then evicts.
fn mine_transaction(bitcoind: &BitcoinD, tx: &Transaction) {
	let address = bitcoind.client.new_address().expect("failed to get new address");
	let hex = bitcoin::consensus::encode::serialize_hex(tx);
	let _: serde_json::Value = bitcoind
		.client
		.call("generateblock", &[json!(address.to_string()), json!([hex])])
		.expect("failed to mine the transaction");
}

/// The raw transaction `txid`, as bitcoind has it.
fn raw_transaction_hex(bitcoind: &BitcoinD, txid: Txid) -> String {
	bitcoind
		.client
		.call("getrawtransaction", &[json!(txid.to_string())])
		.expect("failed to fetch the transaction")
}

/// Mines a block containing the transactions `hexes` encode and nothing else — an empty block
/// for none — whatever is in the mempool, and waits for electrs to see it.
async fn mine_block_with(bitcoind: &BitcoinD, electrsd: &ElectrsD, hexes: &[String]) {
	let height =
		bitcoind.client.get_blockchain_info().expect("failed to get blockchain info").blocks
			as usize;
	let address = bitcoind.client.new_address().expect("failed to get new address");
	let _: serde_json::Value = bitcoind
		.client
		.call("generateblock", &[json!(address.to_string()), json!(hexes)])
		.expect("failed to mine the block");
	wait_for_block(&bitcoind.client, &electrsd.client, height + 1).await;
}

/// Waits for `node` to have no peer left, connected or known: a peer's leaving is handled after
/// the connection drops.
async fn wait_for_no_peers(node: &TestNode) {
	let poll = async {
		while !node.list_peers().is_empty() {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	};
	tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), poll)
		.await
		.expect("timed out waiting for the node's peers to leave");
}

/// A channel with two broadcast rounds of one splice, as [`open_and_join_counterparty_splice`]
/// leaves it.
struct TwoRoundSplice {
	user_channel_id_a: UserChannelId,
	/// The round node B initiated, which node A did not contribute to.
	first_txid: Txid,
	first_tx: Transaction,
	/// The round node A initiated to join the splice, replacing the first.
	rbf_txid: Txid,
	rbf_tx: Transaction,
}

/// Funds both nodes, has `node_a` open a channel to `node_b`, `node_b` splice into it, and `node_a`
/// join that splice with a fee-bumping round of its own, as
/// [`splice_in_rbf_joins_counterparty_splice`] does. Both rounds are broadcast, so both are in
/// `node_a`'s record of the splice, and both are returned in full so either can be mined: the first
/// round is deprioritised so that the mempool takes the joining round, which pays little more.
async fn open_and_join_counterparty_splice(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, node_a: &TestNode, node_b: &TestNode,
) -> TwoRoundSplice {
	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	open_channel(node_a, node_b, 4_000_000, false, electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	node_b.splice_in(&user_channel_id_b, node_a.node_id(), 1_000_000, None).unwrap();
	let first_txo = expect_splice_negotiated_event!(node_b, node_a.node_id());
	let first_tx = wait_for_transaction(bitcoind, electrsd, first_txo.txid).await;
	wait_for_classified_funding_payment(node_b, first_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	deprioritise_transaction(bitcoind, first_txo.txid);
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 100_000, None).unwrap();
	let rbf_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	expect_splice_negotiated_event!(node_b, node_a.node_id());
	assert_ne!(first_txo, rbf_txo, "node A's round should replace node B's");
	let rbf_tx = wait_for_transaction(bitcoind, electrsd, rbf_txo.txid).await;
	wait_for_classified_funding_payment(node_a, rbf_txo.txid).await;
	wait_for_classified_funding_payment(node_b, rbf_txo.txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	TwoRoundSplice {
		user_channel_id_a,
		first_txid: first_txo.txid,
		first_tx,
		rbf_txid: rbf_txo.txid,
		rbf_tx,
	}
}

/// Builds and starts a node logging into a [`CollectingLogWriter`].
fn setup_logged_node(
	chain_source: &TestChainSource, mut config: TestConfig,
) -> (TestNode, Arc<CollectingLogWriter>) {
	let logs = Arc::new(CollectingLogWriter::new());
	config.log_writer = TestLogWriter::Custom(logs.clone());
	(setup_node(chain_source, config), logs)
}

/// Logged by a node once it has signed a splice round of its own.
const SIGNED_FUNDING: &str = "Signed funding transaction for channel";
/// Logged by a node as it records a splice round it is about to sign, followed by the round's
/// transaction id.
const RECORDED_SIGNED_ROUND: &str = "Recorded signed splice funding";
/// Logged by a node once LDK reports a splice round it recorded when signing negotiated, and the
/// round's funding payment no longer awaits its broadcast.
const ROUND_MARKED_BROADCAST: &str = "Marked splice round";
/// Logged by LDK's channel manager as it hands a fully signed splice round to the broadcaster.
const BROADCAST_FUNDING: &str = "Broadcasting interactively funded transaction with txid";
/// Logged by LDK's peer handler when the counterparty's `tx_signatures` arrive.
const RECEIVED_TX_SIGNATURES: &str = "Received message TxSignatures";
/// Logged by LDK's peer handler when the counterparty's `commitment_signed` arrives.
const RECEIVED_COMMITMENT_SIGNED: &str = "Received message CommitmentSigned";
/// Logged by a node as it leaves a funding payment on a round of its own that can still confirm
/// while resolving the channel's funding payments, at a promotion or at the close.
const ROUND_CAN_STILL_CONFIRM: &str = "of ours can still confirm";
/// Logged by a node as it fails a funding payment none of whose rounds can confirm anymore.
const NO_ROUND_CAN_CONFIRM: &str = "no round of ours can confirm";
/// Logged by a node as it drops a signed round that was never broadcast.
const DROPPED_ABANDONED_ROUND: &str = "Dropped abandoned splice round(s)";
/// Logged by a node as it resolves a funding payment of a closed channel by the rounds the
/// channel's monitor watches, however it does: at `ChannelClosed`, and for a round LDK discards
/// after the close.
const CLOSED_CHANNEL_PAYMENT_RESOLVED: &str = "of closed channel";
/// Logged by a node as it resolves a funding payment of an open channel by the rounds LDK still
/// tracks once it promoted a splice round to the channel's funding, however it does.
const PROMOTED_ROUND_PAYMENT_RESOLVED: &str = "once splice round";
/// Logged by a node as it returns the addresses of a contribution LDK discarded to the wallet.
const RECLAIMED_ADDRESSES: &str = "Reclaiming unused wallet state from channel";
/// Logged by a node once it has decided the funding payments of a closed channel by the rounds the
/// channel's monitor watches, at `ChannelClosed` and for a round LDK discards after the close.
/// Unlike [`CLOSED_CHANNEL_PAYMENT_RESOLVED`], logged whatever was found, so also when no payment
/// of the channel is left to resolve.
const CLOSED_CHANNEL_ROUNDS_RESOLVED: &str = "round(s) its monitor watches";
/// Logged by a node as it records that LDK promoted a splice round of ours to the channel's
/// funding.
const ROUND_LOCKED: &str = "locked as the funding of channel";

/// A splice round this node signed keeps its place in the channel's recorded splice history when
/// the channel closes before the counterparty's `tx_signatures` arrive, if the channel's monitor
/// watches the round. The monitor does so from the counterparty's `commitment_signed` on, and this
/// node's signatures cannot have left before that message, so the counterparty may have the fully
/// signed transaction and broadcast it. Taking the round back at `ChannelClosed` — as the handler
/// did for every round but the channel's last funding — left such a broadcast to resurface as an
/// untyped payment. The sibling
/// [`signed_splice_round_the_monitor_does_not_watch_is_dropped_at_close`] shows the same close
/// dropping a round the monitor never watched, so this is a decision the close makes, not one it
/// never reaches.
///
/// The state is reached by holding back store writes, which each node's event handler makes
/// before it signs: node A's provenance writes first, so it signs only after node B has
/// signed and sent its `commitment_signed` — its other writes go through, so a pending monitor
/// update cannot freeze the channel's own messages; then all of node B's, so the monitor update
/// its copy of node A's `commitment_signed` needs never completes and node B withholds its
/// `tx_signatures` on receiving node A's. Node A sends its `tx_signatures` first, see
/// [`open_and_splice_from_counterparty`]. Pinned to Esplora so node A's wallet syncs only on
/// demand.
///
/// The round survives the close settling too: node A's commitment transaction confirms and its
/// `to_self_delay` passes, and the monitor stops watching the round and reports it discarded. LDK
/// reports `SpliceNegotiated` for this round after `ChannelClosed`, node A having sent its
/// `tx_signatures`, so the node clears the round's awaiting-broadcast mark and the round is not
/// dropped at maturity as a round that was never broadcast. The test's own tail shows node B does
/// broadcast the round, which is why keeping it is right. No payment record is written for a round
/// that has not been broadcast — wallet sync creates one when it observes the transaction — so what
/// is kept is the round's place in the record, which the mark cleared after the close reports.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn signed_splice_round_the_monitor_watches_is_kept_at_close() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let (node_a, store_a, logs_a) =
		setup_contended_node(&chain_source, random_config(), Some(("channel_tx_facts", None)));
	let (node_b, store_b, logs_b) = setup_contended_node(&chain_source, random_config(), None);
	let (user_channel_id_a, counterparty_round) =
		open_and_splice_from_counterparty(&bitcoind, &electrsd, &node_a, &node_b).await;
	// Node B persisted node A as a peer when it opened the channel, and reconnects to a persisted
	// peer on its own every `PEER_RECONNECTION_INTERVAL`. Node A disconnects node B and closes the
	// channel below; reconnected after that, node B would be made to close its side of the channel
	// before its held writes resume and it broadcasts the round. Reconnect without persisting
	// node A instead, so that node B stays disconnected once node A disconnects it.
	node_b.disconnect(node_a.node_id()).unwrap();
	let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
	while node_a
		.list_peers()
		.iter()
		.any(|peer| peer.node_id == node_b.node_id() && peer.is_connected)
	{
		assert!(tokio::time::Instant::now() < deadline, "node A still lists node B as connected");
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
	let node_addr_a = node_a.listening_addresses().unwrap().first().unwrap().clone();
	node_b.connect(node_a.node_id(), node_addr_a, false).unwrap();
	assert!(
		node_b
			.list_peers()
			.iter()
			.all(|peer| peer.node_id != node_a.node_id() || !peer.is_persisted),
		"node B would reconnect to node A on its own"
	);
	wait_for_channel_ready_to_send(&node_a, &node_b, 0).await;
	wait_for_channel_ready_to_send(&node_b, &node_a, 0).await;

	// Both nodes signed and exchanged signatures for node B's splice already; count from here.
	let signed_a = logs_a.count(SIGNED_FUNDING);
	let signed_b = logs_b.count(SIGNED_FUNDING);
	let received_a = logs_a.count(RECEIVED_TX_SIGNATURES);
	let received_b = logs_b.count(RECEIVED_TX_SIGNATURES);
	let broadcast_b = logs_b.count(BROADCAST_FUNDING);
	let resolved_a = logs_a.count(CLOSED_CHANNEL_ROUNDS_RESOLVED);

	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 200_000, None).unwrap();
	// Recording the round writes what the transaction is before the round is signed, so node A does
	// not sign while those writes are held, and node B's `commitment_signed` is stashed until it
	// has.
	let hold_a = Arc::clone(&store_a.serializer).write_owned().await;
	assert!(logs_b.wait_for_count(SIGNED_FUNDING, signed_b + 1).await, "node B never signed");
	// Node B has sent its `commitment_signed`. Its next write is the monitor update for node A's,
	// which it needs before it releases its own `tx_signatures`.
	let hold_b = Arc::clone(&store_b.serializer).write_owned().await;
	drop(hold_a);
	assert!(logs_a.wait_for_count(SIGNED_FUNDING, signed_a + 1).await, "node A never signed");
	assert!(
		logs_b.wait_for_count(RECEIVED_TX_SIGNATURES, received_b + 1).await,
		"node A's signatures never reached node B"
	);
	assert_eq!(
		logs_a.count(RECEIVED_TX_SIGNATURES),
		received_a,
		"node B did not withhold its signatures"
	);
	let rbf_txid = only_signed_round_txid(&logs_a);
	let funding_txo = node_a
		.list_channels()
		.into_iter()
		.find(|channel| channel.user_channel_id == user_channel_id_a)
		.and_then(|channel| channel.funding_txo)
		.expect("the channel has a funding");

	// Node B's round, which spends the same funding, sits in the mempool: let the commitment
	// replace it rather than be refused.
	deprioritise_transaction(&bitcoind, counterparty_round);
	node_a.disconnect(node_b.node_id()).unwrap();
	node_a.force_close_channel(&user_channel_id_a, node_b.node_id(), None).unwrap();
	expect_event!(node_a, ChannelClosed);
	let new_funding_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	assert_eq!(new_funding_txo.txid, rbf_txid, "LDK reported a different round negotiated");
	// The mark is cleared in the record that lists the round, so clearing it is itself evidence
	// that the closed channel's record still lists the round.
	let round_marked = format!("{} {} of channel", ROUND_MARKED_BROADCAST, rbf_txid);
	assert!(
		logs_a.wait_for(&round_marked).await,
		"the round's awaiting-broadcast mark was not cleared"
	);

	// The close resolves the channel's rounds by the ones its monitor watches, and leaves the
	// signed round where it is: the monitor watches it, so the counterparty can still release it.
	let round_dropped = format!("{} [{}]", DROPPED_ABANDONED_ROUND, rbf_txid);
	assert!(
		logs_a.wait_for_count(CLOSED_CHANNEL_ROUNDS_RESOLVED, resolved_a + 1).await,
		"the close did not resolve the channel's splice rounds"
	);
	assert!(!logs_a.contains(&round_dropped), "the signed round was taken back with the channel");

	// The close settles next: node A's commitment transaction, which replaced node B's first
	// round in the mempool, is mined. The monitor settles a close by node A's own commitment only
	// once the `to_self_delay` on its balance has passed, not after the six blocks that settle a
	// counterparty's; it then reports the rounds it watched as discarded and the channel's rounds
	// are resolved once more — and the round stays, its awaiting-broadcast mark having been
	// cleared, so it is not a round that was never broadcast.
	let commitment = wait_for_commitment(&bitcoind, funding_txo).await;
	mine_transaction(&bitcoind, &commitment);
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, BREAKDOWN_TIMEOUT as usize).await;
	node_a.sync_wallets().unwrap();
	assert!(
		logs_a.wait_for_count(CLOSED_CHANNEL_ROUNDS_RESOLVED, resolved_a + 2).await,
		"the matured close did not resolve the channel's splice rounds again"
	);
	assert!(!logs_a.contains(&round_dropped), "a round node B could broadcast was dropped");

	// With its monitor update through, node B has both signature sets and hands the round to its
	// broadcaster on its own — too late to confirm, the commitment having spent the funding — so
	// the kept record described a round the counterparty could release without this node.
	drop(hold_b);
	assert!(
		logs_b.wait_for_count(BROADCAST_FUNDING, broadcast_b + 1).await,
		"node B never broadcast the round it had both signature sets for"
	);
	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice round this node broadcast dies with the channel when the close confirms instead: once
/// the close settles — for a commitment of the node's own, when its `to_self_delay` has passed —
/// the channel's monitor reports the round discarded, and its funding payment is failed: a
/// transaction that existed and lost, unlike a round that was never broadcast, whose record is
/// dropped. Pinned to Esplora so the wallet syncs only on demand.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn broadcast_splice_round_lost_to_a_close_fails_its_payment() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let (node_a, logs_a) = setup_logged_node(&chain_source, random_config());
	let node_b = setup_node(&chain_source, random_config());

	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	let funding_txo = node_a
		.list_channels()
		.into_iter()
		.find(|channel| channel.user_channel_id == user_channel_id_a)
		.and_then(|channel| channel.funding_txo)
		.expect("the channel has a funding");

	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 500_000, None).unwrap();
	let splice_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_tx(&electrsd.client, splice_txo.txid).await;
	wait_for_classified_funding_payment(&node_a, splice_txo.txid).await;
	node_a.sync_wallets().unwrap();
	assert_eq!(funding_payment(&node_a, splice_txo.txid).status, PaymentStatus::Pending);

	// The splice round spends the funding too and sits in the mempool: let the commitment replace
	// it rather than be refused. The close settles once the `to_self_delay` on node A's balance
	// passes.
	deprioritise_transaction(&bitcoind, splice_txo.txid);
	node_a.force_close_channel(&user_channel_id_a, node_b.node_id(), None).unwrap();
	expect_event!(node_a, ChannelClosed);
	let commitment = wait_for_commitment(&bitcoind, funding_txo).await;
	mine_transaction(&bitcoind, &commitment);
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, BREAKDOWN_TIMEOUT as usize).await;
	node_a.sync_wallets().unwrap();

	assert!(logs_a.wait_for(NO_ROUND_CAN_CONFIRM).await, "the lost round's payment was not failed");
	let payment = funding_payment(&node_a, splice_txo.txid);
	assert_eq!(payment.status, PaymentStatus::Failed);
	assert!(matches!(
		payment.kind,
		PaymentKind::Onchain {
			status: ConfirmationStatus::Unconfirmed,
			tx_type: Some(TransactionType::InteractiveFunding { .. }),
			..
		}
	));

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice round of ours that confirms after the channel closed keeps its payment when the
/// monitor discards the splice's other rounds: the confirmed round became the closed channel's
/// funding, and the payment reports it. Node A joined node B's splice with a fee-bumping round,
/// then force-closed; its round is mined ahead of the commitment transaction. Pinned to Esplora so
/// the wallet syncs only on demand.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_round_confirmed_after_a_close_keeps_its_payment() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let (node_a, logs_a) = setup_logged_node(&chain_source, random_config());
	let node_b = setup_node(&chain_source, random_config());
	let splice = open_and_join_counterparty_splice(&bitcoind, &electrsd, &node_a, &node_b).await;
	assert_eq!(funding_payment(&node_a, splice.rbf_txid).status, PaymentStatus::Pending);

	node_a.force_close_channel(&splice.user_channel_id_a, node_b.node_id(), None).unwrap();
	expect_event!(node_a, ChannelClosed);
	mine_transaction(&bitcoind, &splice.rbf_tx);
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 5).await;
	node_a.sync_wallets().unwrap();

	// The close kept the payment, its round watched; the other round's discard, which the monitor
	// queues as the round of ours settles, is handled while the sync graduates the payment: before
	// the sync records the confirmation, between that and the graduation, or once the graduation
	// has removed the pending entry, when the handler finds no payment to leave a line for. The
	// decision is logged in every case, once at the close and once for the discard.
	assert!(
		logs_a.wait_for_count(CLOSED_CHANNEL_ROUNDS_RESOLVED, 2).await,
		"the other round's discard was not handled"
	);
	assert!(!logs_a.contains(NO_ROUND_CAN_CONFIRM), "the confirmed round's payment was failed");
	let payment = funding_payment(&node_a, splice.rbf_txid);
	assert_eq!(payment.status, PaymentStatus::Succeeded);
	assert!(matches!(
		payment.kind,
		PaymentKind::Onchain { status: ConfirmationStatus::Confirmed { .. }, .. }
	));
	assert!(
		!node_a.list_all_payments().iter().any(
			|p| matches!(p.kind, PaymentKind::Onchain { txid, .. } if txid == splice.first_txid)
		),
		"a round node A did not contribute to got a payment of its own"
	);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice round of ours that loses to a sibling round on a channel that stays open has its
/// payment failed as the sibling's lock is handled: LDK tracks the sibling alone by then, so our
/// round cannot confirm anymore, and the discard LDK queues with the lock returns what our round
/// reserved. Node A joined node B's splice with a fee-bumping round; node B's round is mined
/// instead. Node B, which contributed to both rounds, keeps its payment, which reports the round
/// that confirmed. Pinned to Esplora so the wallets sync only on demand.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_round_superseded_on_an_open_channel_fails_its_payment() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let (node_a, logs_a) = setup_logged_node(&chain_source, random_config());
	let node_b = setup_node(&chain_source, random_config());
	let splice = open_and_join_counterparty_splice(&bitcoind, &electrsd, &node_a, &node_b).await;

	mine_transaction(&bitcoind, &splice.first_tx);
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 5).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	assert!(logs_a.wait_for(NO_ROUND_CAN_CONFIRM).await, "the superseded round was not failed");
	assert!(
		logs_a.lines().iter().any(|line| line.contains(NO_ROUND_CAN_CONFIRM)
			&& line.contains(PROMOTED_ROUND_PAYMENT_RESOLVED)),
		"the promotion did not fail the payment"
	);
	assert!(
		logs_a.wait_for(RECLAIMED_ADDRESSES).await,
		"the discarded round's addresses were not reclaimed"
	);
	let payment = funding_payment(&node_a, splice.rbf_txid);
	assert_eq!(payment.status, PaymentStatus::Failed);
	assert!(matches!(
		payment.kind,
		PaymentKind::Onchain { status: ConfirmationStatus::Unconfirmed, .. }
	));
	let channel = node_a
		.list_channels()
		.into_iter()
		.find(|channel| channel.user_channel_id == splice.user_channel_id_a)
		.expect("the channel stays open");
	assert_eq!(channel.funding_txo.map(|txo| txo.txid), Some(splice.first_txid));

	let payment_b = funding_payment(&node_b, splice.first_txid);
	assert_eq!(payment_b.status, PaymentStatus::Succeeded);
	assert!(matches!(
		payment_b.kind,
		PaymentKind::Onchain { status: ConfirmationStatus::Confirmed { .. }, .. }
	));

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice round this node signed is taken back at `ChannelClosed` when the counterparty's
/// `commitment_signed` never arrived. The round is recorded at signing, which LDK triggers at
/// `tx_complete`, before that message, and the monitor watches no round that message never
/// reached; this node's signatures cannot have left for such a round, so it can never be broadcast.
/// Node B's writes are held from before the join: recording a round precedes signing it, so node B
/// never signs, never sends its `commitment_signed`, and node A's monitor never learns of the
/// round.
///
/// LDK reports the round itself after `ChannelClosed`: a `DiscardFunding` for node A's
/// contribution, whose handling reclaims its addresses, and a `SpliceNegotiationFailed` the node
/// reports with reason `ChannelClosing` and the splice-in's amount.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn signed_splice_round_the_monitor_does_not_watch_is_dropped_at_close() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let (node_a, _store_a, logs_a) = setup_contended_node(&chain_source, random_config(), None);
	let (node_b, store_b, logs_b) = setup_contended_node(&chain_source, random_config(), None);
	let (user_channel_id_a, _) =
		open_and_splice_from_counterparty(&bitcoind, &electrsd, &node_a, &node_b).await;

	let signed_a = logs_a.count(SIGNED_FUNDING);
	let signed_b = logs_b.count(SIGNED_FUNDING);
	let committed_a = logs_a.count(RECEIVED_COMMITMENT_SIGNED);
	let reclaimed_a = logs_a.count(RECLAIMED_ADDRESSES);

	let hold_b = Arc::clone(&store_b.serializer).write_owned().await;
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 200_000, None).unwrap();
	assert!(logs_a.wait_for_count(SIGNED_FUNDING, signed_a + 1).await, "node A never signed");
	let rbf_txid = only_signed_round_txid(&logs_a);
	assert_eq!(logs_b.count(SIGNED_FUNDING), signed_b, "node B signed with its writes held");
	assert_eq!(
		logs_a.count(RECEIVED_COMMITMENT_SIGNED),
		committed_a,
		"node B's commitment_signed reached node A"
	);

	node_a.disconnect(node_b.node_id()).unwrap();
	node_a.force_close_channel(&user_channel_id_a, node_b.node_id(), None).unwrap();
	expect_event!(node_a, ChannelClosed);
	let (reason, parameters) = expect_splice_negotiation_failed_event!(node_a, node_b.node_id());
	assert_eq!(reason, Some(SpliceFailureReason::ChannelClosing));
	assert_splice_in_parameters(parameters, 200_000);
	assert!(
		logs_a.wait_for_count(RECLAIMED_ADDRESSES, reclaimed_a + 1).await,
		"node A's contribution to the discarded round was not reclaimed"
	);

	// The round is taken back from the channel's record: the monitor never watched it, so node
	// B's `commitment_signed` never arrived, this node's signatures never left it, and nothing
	// can broadcast it.
	assert!(
		logs_a.wait_for(&format!("{} [{}]", DROPPED_ABANDONED_ROUND, rbf_txid)).await,
		"the round the monitor never watched was kept"
	);
	assert!(
		node_a
			.list_all_payments()
			.iter()
			.all(|p| !matches!(p.kind, PaymentKind::Onchain { txid, .. } if txid == rbf_txid)),
		"a payment was left behind for a round that can no longer be broadcast"
	);

	drop(hold_b);
	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A zero-conf splice round of ours stays recorded when the channel closes after a later splice
/// built on it. LDK promoted the round to the funding as `splice_locked` was exchanged, before its
/// transaction confirmed, and moved on again as the later splice locked, so at the close neither
/// the channel manager lists the round nor the monitor watches it — although it can still confirm,
/// the later round and the commitment transaction both descending from it. Node A splices into its
/// zero-conf channel with node B, then splices out of it, and force-closes before either round
/// confirms; the first round's payment is kept, and both graduate once the rounds confirm. Pinned
/// to Esplora so the wallet syncs only on demand.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn superseded_zero_conf_splice_round_keeps_its_payment_at_close() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let (node_a, logs_a) = setup_logged_node(&chain_source, random_config());
	let mut config_b = random_config();
	config_b.node_config.trusted_peers_0conf.push(node_a.node_id());
	let node_b = setup_node(&chain_source, config_b);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	open_channel(&node_a, &node_b, 2_000_000, false, &electrsd).await;
	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	// Confirm the original funding so the splices below are the only unconfirmed rounds and node
	// A's change from the open is spendable for the splice-in.
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 1_000_000, None).unwrap();
	let first = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_classified_funding_payment(&node_a, first.txid).await;
	// The zero-conf splice locks without confirmations, re-signaled as `ChannelReady`, and node A
	// records the promotion as it handles it.
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	assert_eq!(logs_a.count(ROUND_LOCKED), 1, "the promotion of the first round was not recorded");

	let address = node_a.onchain_payment().new_address().unwrap();
	node_a.splice_out(&user_channel_id_a, node_b.node_id(), &address, 500_000, None).unwrap();
	let second = expect_splice_negotiated_event!(node_a, node_b.node_id());
	wait_for_classified_funding_payment(&node_a, second.txid).await;
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	assert_eq!(logs_a.count(ROUND_LOCKED), 2, "the promotion of the second round was not recorded");
	assert_eq!(funding_payment(&node_a, first.txid).status, PaymentStatus::Pending);
	assert_eq!(funding_payment(&node_a, second.txid).status, PaymentStatus::Pending);

	node_a.force_close_channel(&user_channel_id_a, node_b.node_id(), None).unwrap();
	expect_event!(node_a, ChannelClosed);
	assert!(
		logs_a.wait_for_count(CLOSED_CHANNEL_PAYMENT_RESOLVED, 2).await,
		"the close did not resolve both funding payments"
	);
	assert!(!logs_a.contains(NO_ROUND_CAN_CONFIRM), "the superseded round's payment was failed");
	assert_eq!(funding_payment(&node_a, first.txid).status, PaymentStatus::Pending);
	assert_eq!(funding_payment(&node_a, second.txid).status, PaymentStatus::Pending);

	// Both rounds confirm, the second spending the first, and the payments graduate. Six blocks are
	// the exact minimum, so wait for the rounds to reach the chain source before mining them.
	wait_for_tx(&electrsd.client, second.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	for txid in [first.txid, second.txid] {
		let payment = funding_payment(&node_a, txid);
		assert_eq!(payment.status, PaymentStatus::Succeeded, "round {} did not graduate", txid);
		assert!(matches!(
			payment.kind,
			PaymentKind::Onchain { status: ConfirmationStatus::Confirmed { .. }, .. }
		));
	}

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice on a zero-conf channel is only zero-conf for a node that trusts the contributing
/// peer: node B accepts node A's channel as zero-conf, but node A does not trust node B, so node
/// B's splice only locks once it reaches LDK's default splice minimum depth of six. Once node A
/// restarts trusting node B, node B's next splice locks without confirmations, although the
/// channel's reported minimum depth is now that of the first splice. Pinned to Esplora so the
/// wallet syncs only on demand.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn zero_conf_splice_from_untrusted_peer_requires_confirmations() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	let node_a = setup_node(&chain_source, config_a.clone());
	let mut config_b = random_config();
	config_b.node_config.trusted_peers_0conf.push(node_a.node_id());
	let node_b = setup_node(&chain_source, config_b);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b],
		Amount::from_sat(5_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// The channel itself is zero-conf, so it is ready before its funding confirms.
	open_channel(&node_a, &node_b, 2_000_000, false, &electrsd).await;
	expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	node_b.splice_in(&user_channel_id_b, node_a.node_id(), 1_000_000, None).unwrap();
	let splice = expect_splice_negotiated_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, splice.txid).await;

	// One confirmation short of the default splice minimum depth, the splice does not lock.
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 5).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	assert_eq!(node_a.next_event(), None);
	assert_eq!(node_b.next_event(), None);

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Node A restarts trusting node B, whose next splice then locks without confirmations.
	node_a.stop().unwrap();
	drop(node_a);
	config_a.node_config.trusted_peers_0conf.push(node_b.node_id());
	let node_a = setup_node(&chain_source, config_a);
	let node_b_addr = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.connect(node_b.node_id(), node_b_addr, false).unwrap();

	node_b.splice_in(&user_channel_id_b, node_a.node_id(), 1_000_000, None).unwrap();
	expect_splice_negotiated_event!(node_b, node_a.node_id());
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// The monitor's `DiscardFunding` events for the rounds of a closed channel's splice reach the
/// handler ahead of the channel's `ChannelClosed` when one sync delivers the close and its
/// maturity: the channel manager polls the monitor's report of the close at the start of each event
/// pass and on peer traffic, and the monitor's own events are handled right after the manager's.
/// Each event then finds the channel listed and, both rounds having been broadcast, only returns
/// the round's contribution, leaving the payment to the `ChannelClosed` that follows, which fails
/// it, no round of ours being watched anymore. Node A splices into its channel with node B,
/// leaving no change, and, once another coin has confirmed, bumps the round's fee, which coin
/// selection draws from that coin, so the two rounds are contributions of their own; node B
/// closes while node A's event handler sits in a blocked event-queue write — for a channel node C
/// opened to it — until the close and its maturity are synced. Pinned to Esplora so the wallet
/// syncs only on demand.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_rounds_discarded_while_the_channel_is_listed_fail_at_close() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);
	let node_b = setup_node(&chain_source, random_config());
	// Keeping no anchor reserve back from node B, node A's splice-in can take nearly its whole
	// balance into the funding, with no output of its own.
	let mut config_a = random_config();
	config_a.node_config.anchor_channels_config.trusted_peers_no_reserve.push(node_b.node_id());
	let (node_a, store_a, logs_a) =
		setup_contended_node(&chain_source, config_a, Some(("", Some("events"))));
	let node_c = setup_node(&chain_source, random_config());

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let address_b = node_b.onchain_payment().new_address().unwrap();
	let address_c = node_c.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a, address_b, address_c],
		Amount::from_sat(1_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	node_c.sync_wallets().unwrap();
	let funding_txo = open_channel(&node_a, &node_b, 600_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	// Node B contributes nothing to either round, so only node A hears of them. The splice-in
	// spends node A's only coin, leaving less than dust over its fee of about 220 sats, which goes
	// to the fee rather than to change.
	let splice_amount_sat = node_a.list_balances().spendable_onchain_balance_sats - 400;
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), splice_amount_sat, None).unwrap();
	let first_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	let first_round = wait_for_transaction(&bitcoind, &electrsd, first_txo.txid).await;
	wait_for_classified_funding_payment(&node_a, first_txo.txid).await;
	assert_eq!(first_round.output.len(), 1, "the splice-in left change");
	// The wallet learns the round from the sync and gets a fresh coin. With no change to pay the
	// bump's higher fee from, coin selection runs again and funds the bump from the coin alone, the
	// round's own input being spent by the round.
	node_a.sync_wallets().unwrap();
	let coin_address = node_a.onchain_payment().new_address().unwrap();
	let coin_txid = distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![coin_address],
		Amount::from_sat(3_000_000),
	)
	.await;
	mine_block_with(&bitcoind, &electrsd, &[raw_transaction_hex(&bitcoind, coin_txid)]).await;
	node_a.sync_wallets().unwrap();

	let bump_fee_rate = FeeRate::from_sat_per_kwu(1_000);
	node_a
		.bump_channel_funding_fee(&user_channel_id_a, node_b.node_id(), Some(bump_fee_rate.into()))
		.unwrap();
	let bump_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	assert_ne!(first_txo, bump_txo, "the bump produced the same funding");
	wait_for_classified_funding_payment(&node_a, bump_txo.txid).await;
	let bump_round = wait_for_transaction(&bitcoind, &electrsd, bump_txo.txid).await;
	let first_inputs: Vec<_> =
		first_round.input.iter().map(|input| input.previous_output).collect();
	let bump_inputs: Vec<_> = bump_round.input.iter().map(|input| input.previous_output).collect();
	// Both rounds spend the channel's funding output; beyond it, the bump swaps the round's input
	// for the coin.
	assert!(bump_inputs.contains(&funding_txo), "the bump did not spend the funding output");
	let dropped_inputs: Vec<_> =
		first_inputs.iter().filter(|outpoint| !bump_inputs.contains(outpoint)).collect();
	assert_eq!(dropped_inputs.len(), 1, "the bump kept the round's own input");
	let added_inputs: Vec<_> =
		bump_inputs.iter().filter(|outpoint| !first_inputs.contains(outpoint)).collect();
	assert_eq!(added_inputs.len(), 1, "the bump added more than the coin");
	assert_eq!(added_inputs[0].txid, coin_txid, "the bump did not spend the coin");
	let payment = funding_payment(&node_a, bump_txo.txid);
	assert_eq!(payment.status, PaymentStatus::Pending);
	let payment_id = payment.id;

	// Neither node reconnects to the other: node B closes on its own and node A learns of the
	// close from the chain alone. The commitment conflicts with the bump in the mempool: let it
	// replace the bump rather than be refused; it is mined in a block of the test's own, below.
	deprioritise_transaction(&bitcoind, bump_txo.txid);
	node_a.disconnect(node_b.node_id()).unwrap();
	node_b.disconnect(node_a.node_id()).unwrap();
	node_b.force_close_channel(&user_channel_id_b, node_a.node_id(), None).unwrap();
	expect_event!(node_b, ChannelClosed);
	let commitment = wait_for_commitment(&bitcoind, funding_txo).await;
	node_b.stop().unwrap();

	// Node A's event handler is blocked in the write queueing node C's channel for the user, so
	// nothing polls the monitor's report of the close until it is released. Node C leaves before
	// the close is mined: a peer's messages, or its leaving, would have node A poll too.
	let hold_a = Arc::clone(&store_a.serializer).write_owned().await;
	let listening_address = node_a.listening_addresses().unwrap().first().unwrap().clone();
	node_c.open_channel(node_a.node_id(), listening_address, 500_000, None, None, None).unwrap();
	expect_channel_pending_event!(node_c, node_a.node_id());
	store_a.wait_for_serialized_write().await;
	node_c.stop().unwrap();
	wait_for_no_peers(&node_a).await;
	let kept_before = logs_a.count(ROUND_CAN_STILL_CONFIRM);
	let commitment_hex = bitcoin::consensus::encode::serialize_hex(&commitment);
	mine_block_with(&bitcoind, &electrsd, &[commitment_hex]).await;
	for _ in 1..ANTI_REORG_DELAY {
		mine_block_with(&bitcoind, &electrsd, &[]).await;
	}
	node_a.sync_wallets().unwrap();
	drop(hold_a);

	expect_channel_pending_event!(node_a, node_c.node_id());
	expect_event!(node_a, ChannelClosed);
	assert!(logs_a.wait_for(NO_ROUND_CAN_CONFIRM).await, "the payment was not failed");
	assert!(
		logs_a.lines().iter().any(|line| line.contains(NO_ROUND_CAN_CONFIRM)
			&& line.contains(CLOSED_CHANNEL_PAYMENT_RESOLVED)),
		"the close did not fail the payment"
	);
	assert_eq!(
		logs_a.count(ROUND_CAN_STILL_CONFIRM),
		kept_before,
		"a discard while the channel was listed resolved the payment"
	);
	// The bump spends the coin in place of the round's input, so each round's discard carries a
	// contribution of its own to return.
	assert_eq!(
		logs_a.count(RECLAIMED_ADDRESSES),
		2,
		"the monitor's events did not each return the round's contribution"
	);
	// The record points at the round the wallet last heard of: the sync that delivered the close
	// saw the mempool drop the first round, and moved the record from the bump to it.
	let payment = node_a.payment(&payment_id).unwrap().expect("the splice has a payment");
	assert_eq!(payment.status, PaymentStatus::Failed);
	assert!(
		matches!(
			payment.kind,
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: Some(TransactionType::InteractiveFunding { .. }),
			} if txid == first_txo.txid || txid == bump_txo.txid
		),
		"unexpected kind {:?} for rounds {} and {}",
		payment.kind,
		first_txo.txid,
		bump_txo.txid
	);
	node_a.stop().unwrap();
}

/// A mid-negotiation failure is surfaced to the user exactly once: the initiator disconnects
/// while the interactive negotiation is in flight, LDK fails the splice with `PeerDisconnected`,
/// and one `SpliceNegotiationFailed` — carrying the reason and the splice-in's amount — reports
/// it. The splice is not retried automatically; the application initiates a
/// new one, which completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_failure_surfaced_after_disconnect_mid_negotiation() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	// The negotiation is synchronized through a log marker: LDK's peer handler logs every received
	// message, and the counterparty's `splice_ack` is the earliest point where a disconnect fails
	// the splice — any sooner and the contribution is still queued, which LDK resumes on reconnect
	// by itself and no failure occurs.
	let logger_a = Arc::new(CollectingLogWriter::new());
	let splice_ack_seen = Arc::new(tokio::sync::Notify::new());
	let mut config_a = random_config();
	config_a.log_writer = TestLogWriter::Custom(Arc::new(MarkerLogWriter::new(
		logger_a.clone(),
		"Received message SpliceAck",
		splice_ack_seen.clone(),
	)));
	// `Node::disconnect` persists a peer-store removal before severing the connection, and the
	// negotiation keeps running during that write. The default composite test store turns it into
	// several fsyncs plus a cross-store comparison, wide enough to lose the race below; a plain
	// SQLite store keeps it to a single quick write.
	config_a.store_type = TestStoreType::Sqlite;
	let node_a = setup_node(&chain_source, config_a);
	let node_b = setup_node(&chain_source, random_config());

	// Fund Node A with many small UTXOs: every input the splice contributes adds an interactive-tx
	// round trip, stretching the negotiation so the disconnect below reliably lands inside it.
	let addresses_a: Vec<Address> =
		(0..240).map(|_| node_a.onchain_payment().new_address().unwrap()).collect();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		addresses_a,
		Amount::from_sat(32_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	open_channel(&node_a, &node_b, 1_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// The 3M target forces roughly 95 of the 32k-sat UTXOs into the contribution.
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 3_000_000, None).unwrap();

	// Disconnect as soon as the negotiation is in flight. The negotiation keeps running while the
	// disconnect is processed — `Node::disconnect` first persists a peer-store removal on the
	// node's own runtime, which the negotiation is keeping busy — so in principle the negotiation
	// could still complete first, the disconnect would then not fail the splice (a signed round is
	// resumed on reconnect rather than failed) and the failure-event assert below would trip. The
	// ~95 remaining per-input round trips make that window wide enough to survive a heavily loaded
	// machine; if this ever flakes, widen the contribution further.
	tokio::time::timeout(std::time::Duration::from_secs(10), splice_ack_seen.notified())
		.await
		.expect("node A never received splice_ack");
	node_a.disconnect(node_b.node_id()).unwrap();

	// ... which fails it with `PeerDisconnected`. The failure is surfaced with the reason and the
	// splice-in's amount, and is not retried automatically.
	let (reason, parameters) = expect_splice_negotiation_failed_event!(node_a, node_b.node_id());
	assert_eq!(reason, Some(SpliceFailureReason::PeerDisconnected));
	assert_splice_in_parameters(parameters, 3_000_000);

	let node_addr_b = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.connect(node_b.node_id(), node_addr_b, false).unwrap();

	// The failed splice's inputs were released; the application initiates a new splice, which
	// completes. A second copy of the failure event would pop here instead and panic: the failure
	// is reported exactly once.
	node_a.splice_in(&user_channel_id_a, node_b.node_id(), 3_000_000, None).unwrap();
	let txo = expect_splice_negotiated_event!(node_a, node_b.node_id());

	wait_for_classified_funding_payment(&node_a, txo.txid).await;
	wait_for_tx(&electrsd.client, txo.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let payment = funding_payment(&node_a, txo.txid);
	assert_eq!(payment.status, PaymentStatus::Succeeded);
	assert!(matches!(
		payment.kind,
		PaymentKind::Onchain {
			status: ConfirmationStatus::Confirmed { .. },
			tx_type: Some(TransactionType::InteractiveFunding { .. }),
			..
		}
	));

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice LDK dropped without ever persisting it — initiated while disconnected, then the node
/// restarts — is reported once, through the failure LDK itself persisted at shutdown and replays
/// at startup: `PeerDisconnected`, with the output the splice-out would have paid. A further
/// restart stays silent, and a new splice initiated by the application completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_loss_surfaced_after_restart() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	// Set up node_a manually so it can be restarted with the same config.
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	let config_b = random_config();
	let node_b = setup_node(&chain_source, config_b);

	let (onchain_balance_before_sat, splice_out_address, user_channel_id_a) = {
		let node_a = setup_node(&chain_source, config_a.clone());

		let address_a = node_a.onchain_payment().new_address().unwrap();
		let address_b = node_b.onchain_payment().new_address().unwrap();
		let premine_amount_sat = 5_000_000;
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![address_a, address_b],
			Amount::from_sat(premine_amount_sat),
		)
		.await;

		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		// Initiate a splice-out while disconnected: LDK accepts the contribution but cannot make
		// progress before the restart below drops it, having neither negotiated nor persisted
		// the splice itself — only the failure event it queues for it at shutdown.
		node_a.disconnect(node_b.node_id()).unwrap();
		let address = node_a.onchain_payment().new_address().unwrap();
		node_a.splice_out(&user_channel_id_a, node_b.node_id(), &address, 500_000, None).unwrap();

		let onchain_balance_before_sat = node_a.list_balances().total_onchain_balance_sats;
		node_a.stop().unwrap();
		(onchain_balance_before_sat, address, user_channel_id_a)
	};

	// The one failure surfaced is LDK's replay of the event it persisted at shutdown for the
	// dropped contribution, describing the splice-out it was for.
	let node_a = setup_node(&chain_source, config_a.clone());
	node_a.sync_wallets().unwrap();

	let (reason, parameters) = expect_splice_negotiation_failed_event!(node_a, node_b.node_id());
	assert_eq!(reason, Some(SpliceFailureReason::PeerDisconnected));
	assert_eq!(
		parameters,
		Some(SpliceParameters::Out {
			outputs: vec![SpliceOutput {
				amount_sats: 500_000,
				script_pubkey: splice_out_address.script_pubkey(),
			}],
		})
	);

	// The replayed failure was consumed, so another restart must not report it again.
	node_a.stop().unwrap();
	let node_a = setup_node(&chain_source, config_a);
	node_a.sync_wallets().unwrap();
	tokio::time::sleep(std::time::Duration::from_secs(3)).await;
	assert!(node_a.next_event().is_none(), "a consumed splice failure must not be reported again");

	// The application initiates a new splice-out, which completes.
	let node_b_addr = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.connect(node_b.node_id(), node_b_addr, false).unwrap();
	node_a
		.splice_out(&user_channel_id_a, node_b.node_id(), &splice_out_address, 500_000, None)
		.unwrap();

	let txo = expect_splice_negotiated_event!(node_a, node_b.node_id());

	wait_for_tx(&electrsd.client, txo.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	assert!(
		node_a.list_balances().total_onchain_balance_sats > onchain_balance_before_sat + 400_000,
		"the new splice-out should have moved ~500k sats to the on-chain balance",
	);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice-in of all available funds keeps the anchor reserve back as an output to this node's
/// own wallet. Its failure is still reported as a splice-in, of the amount the contribution adds,
/// not as a splice-out paying that reserve output.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_with_all_failure_reports_the_amount_added() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	// Set up node_a manually so it can be restarted with the same config.
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	let node_b = setup_node(&chain_source, random_config());

	let onchain_balance_sats = {
		let node_a = setup_node(&chain_source, config_a.clone());

		let address_a = node_a.onchain_payment().new_address().unwrap();
		let address_b = node_b.onchain_payment().new_address().unwrap();
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![address_a, address_b],
			Amount::from_sat(5_000_000),
		)
		.await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		// An anchor channel, so that the splice-in of all funds below keeps the anchor reserve.
		open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();
		let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		// Initiate the splice while disconnected and restart before it is negotiated: LDK drops
		// the contribution and replays the failure it persisted for it at shutdown.
		let onchain_balance_sats = node_a.list_balances().total_onchain_balance_sats;
		node_a.disconnect(node_b.node_id()).unwrap();
		node_a.splice_in_with_all(&user_channel_id_a, node_b.node_id(), None).unwrap();
		node_a.stop().unwrap();
		onchain_balance_sats
	};

	let node_a = setup_node(&chain_source, config_a);
	node_a.sync_wallets().unwrap();
	let (reason, parameters) = expect_splice_negotiation_failed_event!(node_a, node_b.node_id());
	assert_eq!(reason, Some(SpliceFailureReason::PeerDisconnected));
	match parameters {
		Some(SpliceParameters::In { amount_sats }) => assert!(
			amount_sats > 0 && amount_sats < onchain_balance_sats,
			"a splice-in of all funds adds less than the {} sats on hand, got {}",
			onchain_balance_sats,
			amount_sats,
		),
		other => panic!("expected a splice-in, got {:?}", other),
	}

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A fee bump initiated while disconnected and dropped by a restart leaves LDK tracking the
/// negotiated splice at the original feerate. The failure LDK persisted at shutdown for the
/// dropped bump is replayed at startup and describes the splice the bump meant to replace. A new
/// bump initiated by the application replaces the funding transaction, and once the negotiated
/// splice carries the bump, further restarts stay silent.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_rbf_loss_surfaced_after_restart() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd_for_splice_rbf();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	// Set up node_a manually so it can be restarted with the same config.
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	let config_b = random_config();
	let node_b = setup_node(&chain_source, config_b);

	let (original_txo, user_channel_id_a) = {
		let node_a = setup_node(&chain_source, config_a.clone());

		let address_a = node_a.onchain_payment().new_address().unwrap();
		let address_b = node_b.onchain_payment().new_address().unwrap();
		let premine_amount_sat = 5_000_000;
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![address_a, address_b],
			Amount::from_sat(premine_amount_sat),
		)
		.await;

		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		// Negotiate a splice but leave its transaction unconfirmed so it can be fee-bumped.
		node_a.splice_in(&user_channel_id_a, node_b.node_id(), 500_000, None).unwrap();
		let original_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
		wait_for_tx(&electrsd.client, original_txo.txid).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		// Bump the fee while disconnected and restart before anything could be negotiated: LDK
		// drops the queued bump, keeping the negotiated splice at the original feerate.
		node_a.disconnect(node_b.node_id()).unwrap();
		node_a.bump_channel_funding_fee(&user_channel_id_a, node_b.node_id(), None).unwrap();
		node_a.stop().unwrap();
		(original_txo, user_channel_id_a)
	};

	// On restart, the failure LDK persisted at shutdown for the dropped bump is replayed. The bump
	// rebuilt the splice-in's contribution at a higher feerate, so the failure reports the
	// splice-in's amount.
	let node_a = setup_node(&chain_source, config_a.clone());
	node_a.sync_wallets().unwrap();

	let (reason, parameters) = expect_splice_negotiation_failed_event!(node_a, node_b.node_id());
	assert_eq!(reason, Some(SpliceFailureReason::PeerDisconnected));
	assert_splice_in_parameters(parameters, 500_000);

	// The application initiates a new fee bump, which replaces the funding transaction.
	let node_b_addr = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.connect(node_b.node_id(), node_b_addr.clone(), false).unwrap();
	node_a.bump_channel_funding_fee(&user_channel_id_a, node_b.node_id(), None).unwrap();

	let rbf_txo = expect_splice_negotiated_event!(node_a, node_b.node_id());
	assert_ne!(original_txo, rbf_txo, "the new fee bump should produce a different funding txo");

	// Restarting again must stay silent: the negotiated splice now carries the bump at the
	// intended feerate.
	node_a.stop().unwrap();
	let node_a = setup_node(&chain_source, config_a.clone());
	node_a.sync_wallets().unwrap();
	node_a.connect(node_b.node_id(), node_b_addr.clone(), false).unwrap();
	tokio::time::sleep(std::time::Duration::from_secs(3)).await;
	assert!(node_a.next_event().is_none(), "a carried fee bump must not be reported as lost");

	wait_for_tx(&electrsd.client, rbf_txo.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// A locked splice leaves nothing to fail, so a further restart must stay silent.
	node_a.stop().unwrap();
	let node_a = setup_node(&chain_source, config_a);
	node_a.sync_wallets().unwrap();
	node_a.connect(node_b.node_id(), node_b_addr, false).unwrap();
	tokio::time::sleep(std::time::Duration::from_secs(3)).await;
	assert!(node_a.next_event().is_none(), "a locked fee bump must produce no events");

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice queued behind a pending splice of this node on a confirmed channel — accepted once
/// the pending round has a confirmation — is a splice of its own: a restart fails the queued
/// contribution LDK never got to negotiate, and the replayed failure carries the queued splice's
/// amount, not the pending one's. The pending splice's payment, which graduated before the
/// restart, stays that splice's one record through its lock.
///
/// Pinned to Esplora so the nodes sync only when told to: the pending splice's lock needs the
/// counterparty's `splice_locked`, which it sends only once it has seen the confirmations.
#[cfg(feature = "chain-esplora")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn queued_splice_failure_surfaced_after_restart() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::Esplora(&electrsd);

	// Set up node_a manually so it can be restarted with the same config.
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	let node_b = setup_node(&chain_source, random_config());

	let (pending_txid, pending_payment_id, node_b_addr) = {
		let node_a = setup_node(&chain_source, config_a.clone());

		// Two coins for node_a: the queued splice-in cannot spend the pending one's unconfirmed
		// change.
		let address_a = node_a.onchain_payment().new_address().unwrap();
		let second_address_a = node_a.onchain_payment().new_address().unwrap();
		let address_b = node_b.onchain_payment().new_address().unwrap();
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![address_a, second_address_a, address_b],
			Amount::from_sat(5_000_000),
		)
		.await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();
		let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		node_a.splice_in(&user_channel_id_a, node_b.node_id(), 500_000, None).unwrap();
		let pending = expect_splice_negotiated_event!(node_a, node_b.node_id());
		wait_for_classified_funding_payment(&node_a, pending.txid).await;

		// With one confirmation, seen by node_a alone, LDK takes a further splice-in as a splice
		// of its own, queued until the pending one locks. Queueing it starts a quiescence
		// handshake LDK breaks off with a warning until then, disconnecting the peers.
		wait_for_tx(&electrsd.client, pending.txid).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
		node_a.sync_wallets().unwrap();
		node_a.splice_in(&user_channel_id_a, node_b.node_id(), 300_000, None).unwrap();

		// Five more confirmations graduate the pending splice's payment on node_a, removing its
		// record, while its lock still waits on node_b.
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 5).await;
		node_a.sync_wallets().unwrap();
		let pending_payment = funding_payment(&node_a, pending.txid);
		assert_eq!(pending_payment.status, PaymentStatus::Succeeded);

		let node_b_addr = node_b.listening_addresses().unwrap().first().unwrap().clone();
		node_a.stop().unwrap();
		(pending.txid, pending_payment.id, node_b_addr)
	};

	// LDK failed the queued contribution when it was last persisted and replays the failure at
	// startup, with the queued splice's amount.
	let node_a = setup_node(&chain_source, config_a);
	node_a.sync_wallets().unwrap();
	let (reason, parameters) = expect_splice_negotiation_failed_event!(node_a, node_b.node_id());
	assert_eq!(reason, Some(SpliceFailureReason::PeerDisconnected));
	assert_splice_in_parameters(parameters, 300_000);

	// The pending splice locks once node_b catches up, under its one record: the one that
	// graduated before the restart, not a second one the lock or the sync created.
	node_a.connect(node_b.node_id(), node_b_addr, false).unwrap();
	node_b.sync_wallets().unwrap();
	node_a.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());
	let pending_payments = node_a.list_payments_matching(
		|p| matches!(p.kind, PaymentKind::Onchain { txid, .. } if txid == pending_txid),
	);
	assert_eq!(pending_payments.len(), 1);
	assert_eq!(pending_payments[0].id, pending_payment_id);
	assert_eq!(pending_payments[0].status, PaymentStatus::Succeeded);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

/// A splice confirmed while its node was offline keeps exactly one payment record, under the id
/// recorded when the round was signed, across the restart, whether or not wallet sync had
/// observed the transaction before the node stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_payment_tracked_across_restart_before_lock() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	// Set up node_a manually so it can be restarted with the same config.
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;
	let config_b = random_config();
	let node_b = setup_node(&chain_source, config_b);

	let splice_txid = {
		let node_a = setup_node(&chain_source, config_a.clone());

		let address_a = node_a.onchain_payment().new_address().unwrap();
		let address_b = node_b.onchain_payment().new_address().unwrap();
		let premine_amount_sat = 5_000_000;
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![address_a, address_b],
			Amount::from_sat(premine_amount_sat),
		)
		.await;

		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		open_channel(&node_a, &node_b, 4_000_000, false, &electrsd).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		node_a.splice_in(&user_channel_id_a, node_b.node_id(), 500_000, None).unwrap();
		let txo = expect_splice_negotiated_event!(node_a, node_b.node_id());

		// Stop node_a as soon as the splice is negotiated. node_b broadcasts the transaction
		// either way, so it reaches the chain while node_a is offline. node_a recorded the round
		// when it signed the funding transaction; depending on timing, its wallet sync may or may
		// not also have observed the transaction before stopping — the assertions below must hold
		// in both cases.
		node_a.stop().unwrap();
		txo.txid
	};

	// Confirm the splice while node_a is offline, but keep it short of the depth at which it
	// locks, so node_a restarts with the splice still pending.
	wait_for_tx(&electrsd.client, splice_txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

	// After the restart, wallet sync must file the confirmed transaction under the `PaymentId`
	// recorded when the round was signed, whether or not it had observed the transaction before
	// the stop: exactly one payment record, and not one keyed by a txid-derived id.
	let node_a = setup_node(&chain_source, config_a);
	node_a.sync_wallets().unwrap();

	let splice_payments = |node: &Node| {
		node.list_payments_matching(
			|p| matches!(p.kind, PaymentKind::Onchain { txid, .. } if txid == splice_txid),
		)
	};
	let payments = splice_payments(&node_a);
	assert_eq!(
		payments.len(),
		1,
		"expected exactly one payment record for the splice, got {}: {:#?}",
		payments.len(),
		payments,
	);
	assert_ne!(
		payments[0].id,
		PaymentId(splice_txid.to_byte_array()),
		"the splice payment must keep the id recorded at signing, not a txid-derived fallback",
	);
	assert_eq!(payments[0].status, PaymentStatus::Pending);

	// Reconnect and let the splice lock: the single record graduates instead of gaining a
	// duplicate.
	let node_b_addr = node_b.listening_addresses().unwrap().first().unwrap().clone();
	node_a.connect(node_b.node_id(), node_b_addr, false).unwrap();
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 5).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let payments = splice_payments(&node_a);
	assert_eq!(
		payments.len(),
		1,
		"expected exactly one payment record after the splice locked, got {}: {:#?}",
		payments.len(),
		payments,
	);
	assert_eq!(payments[0].status, PaymentStatus::Succeeded);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn simple_bolt12_send_receive() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	open_channel(&node_a, &node_b, 4_000_000, true, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Sleep until we broadcasted a node announcement.
	while node_b.status().latest_node_announcement_broadcast_timestamp.is_none() {
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}

	// Sleep one more sec to make sure the node announcement propagates.
	tokio::time::sleep(std::time::Duration::from_secs(1)).await;

	let expected_amount_msat = 100_000_000;
	let offer =
		node_b.bolt12_payment().receive(expected_amount_msat, "asdf", None, Some(1)).unwrap();
	let expected_quantity = Some(1);
	let expected_payer_note = Some("Test".to_string());
	let payment_id = node_a
		.bolt12_payment()
		.send(&offer, expected_quantity, expected_payer_note.clone(), None)
		.unwrap();

	let event = node_a.next_event_async().await;
	let (invoice, payment_preimage) = match event {
		ref e @ Event::PaymentSuccessful {
			payment_id: ref evt_id,
			ref bolt12_invoice,
			ref payment_preimage,
			..
		} => {
			println!("{} got event {:?}", node_a.node_id(), e);
			assert_eq!(*evt_id, payment_id);
			assert!(
				bolt12_invoice.is_some(),
				"bolt12_invoice should be present for BOLT12 payments"
			);
			let invoice = bolt12_invoice.as_ref().unwrap().bolt12_invoice().unwrap().clone();
			let captured = (invoice, payment_preimage.unwrap());
			node_a.event_handled().unwrap();
			captured
		},
		ref e => panic!("{} got unexpected event!: {:?}", "node_a", e),
	};

	// The payer proof is built purely from what the event handed us -- nothing is read back out
	// of the payment store.
	let expected_proof_note = "Paid in full".to_string();
	let options = PayerProofOptions {
		note: Some(expected_proof_note.clone()),
		include_offer_description: true,
		include_invoice_amount: true,
		..Default::default()
	};
	let payer_proof = node_a
		.bolt12_payment()
		.create_payer_proof(payment_id, payment_preimage, &invoice, Some(options))
		.unwrap();
	assert_eq!(payer_proof.payment_preimage(), payment_preimage);
	assert_eq!(payer_proof.invoice_amount_msats(), Some(expected_amount_msat));
	assert_eq!(payer_proof.proof_note().map(|n| n.to_string()), Some(expected_proof_note));
	assert!(payer_proof.offer_description().is_some());
	// Fields we didn't ask to disclose stay absent.
	assert!(payer_proof.offer_issuer().is_none());
	assert!(payer_proof.invoice_created_at().is_none());
	let node_a_payments =
		node_a.list_payments_matching(|p| matches!(p.kind, PaymentKind::Bolt12Offer { .. }));
	assert_eq!(node_a_payments.len(), 1);
	match node_a_payments.first().unwrap().kind {
		PaymentKind::Bolt12Offer {
			hash,
			preimage,
			secret: _,
			counterparty_skimmed_fee_msat,
			offer_id,
			quantity: ref qty,
			payer_note: ref note,
		} => {
			assert!(hash.is_some());
			assert!(preimage.is_some());
			assert_eq!(counterparty_skimmed_fee_msat, None);
			assert_eq!(offer_id, offer.id());
			assert_eq!(&expected_quantity, qty);
			assert_eq!(expected_payer_note.unwrap(), note.clone().unwrap().0);
			// TODO: We should eventually set and assert the secret sender-side, too, but the BOLT12
			// API currently doesn't allow to do that.
		},
		_ => {
			panic!("Unexpected payment kind");
		},
	}
	assert_eq!(node_a_payments.first().unwrap().amount_msat, Some(expected_amount_msat));

	expect_payment_received_event!(node_b, expected_amount_msat);
	let node_b_payments =
		node_b.list_payments_matching(|p| matches!(p.kind, PaymentKind::Bolt12Offer { .. }));
	assert_eq!(node_b_payments.len(), 1);
	match node_b_payments.first().unwrap().kind {
		PaymentKind::Bolt12Offer { hash, preimage, secret, offer_id, .. } => {
			assert!(hash.is_some());
			assert!(preimage.is_some());
			assert!(secret.is_some());
			assert_eq!(offer_id, offer.id());
		},
		_ => {
			panic!("Unexpected payment kind");
		},
	}
	assert_eq!(node_b_payments.first().unwrap().amount_msat, Some(expected_amount_msat));

	// Test send_using_amount
	let offer_amount_msat = 100_000_000;
	let less_than_offer_amount = offer_amount_msat - 10_000;
	let expected_amount_msat = offer_amount_msat + 10_000;
	let offer = node_b.bolt12_payment().receive(offer_amount_msat, "asdf", None, Some(1)).unwrap();
	let expected_quantity = Some(1);
	let expected_payer_note = Some("Test".to_string());
	assert!(node_a
		.bolt12_payment()
		.send_using_amount(&offer, less_than_offer_amount, None, None, None)
		.is_err());
	let payment_id = node_a
		.bolt12_payment()
		.send_using_amount(
			&offer,
			expected_amount_msat,
			expected_quantity,
			expected_payer_note.clone(),
			None,
		)
		.unwrap();

	expect_payment_successful_event!(node_a, payment_id, None);
	let node_a_payments = node_a.list_payments_matching(|p| {
		matches!(p.kind, PaymentKind::Bolt12Offer { .. }) && p.id == payment_id
	});
	assert_eq!(node_a_payments.len(), 1);
	match node_a_payments.first().unwrap().kind {
		PaymentKind::Bolt12Offer {
			hash,
			preimage,
			secret: _,
			counterparty_skimmed_fee_msat,
			offer_id,
			quantity: ref qty,
			payer_note: ref note,
		} => {
			assert!(hash.is_some());
			assert!(preimage.is_some());
			assert_eq!(counterparty_skimmed_fee_msat, None);
			assert_eq!(offer_id, offer.id());
			assert_eq!(&expected_quantity, qty);
			assert_eq!(expected_payer_note.unwrap(), note.clone().unwrap().0);
			// TODO: We should eventually set and assert the secret sender-side, too, but the BOLT12
			// API currently doesn't allow to do that.
		},
		_ => {
			panic!("Unexpected payment kind");
		},
	};
	assert_eq!(node_a_payments.first().unwrap().amount_msat, Some(expected_amount_msat));

	let node_b_payment_id = expect_payment_received_event!(node_b, expected_amount_msat);
	let node_b_payments = node_b.list_payments_matching(|p| {
		matches!(p.kind, PaymentKind::Bolt12Offer { .. }) && p.id == node_b_payment_id
	});
	assert_eq!(node_b_payments.len(), 1);
	match node_b_payments.first().unwrap().kind {
		PaymentKind::Bolt12Offer { hash, preimage, secret, offer_id, .. } => {
			assert!(hash.is_some());
			assert!(preimage.is_some());
			assert!(secret.is_some());
			assert_eq!(offer_id, offer.id());
		},
		_ => {
			panic!("Unexpected payment kind");
		},
	}
	assert_eq!(node_b_payments.first().unwrap().amount_msat, Some(expected_amount_msat));

	// Now node_b refunds the amount node_a just overpaid.
	let overpaid_amount = expected_amount_msat - offer_amount_msat;
	let expected_quantity = Some(1);
	let expected_payer_note = Some("Test".to_string());
	let refund = node_b
		.bolt12_payment()
		.initiate_refund(
			overpaid_amount,
			3600,
			expected_quantity,
			expected_payer_note.clone(),
			None,
		)
		.unwrap();
	let _invoice = node_a.bolt12_payment().request_refund_payment(&refund).unwrap();
	let node_a_payment_id = expect_payment_received_event!(node_a, overpaid_amount);

	let node_b_payment_id = node_b
		.list_payments_matching(|p| {
			matches!(p.kind, PaymentKind::Bolt12Refund { .. })
				&& p.amount_msat == Some(overpaid_amount)
		})
		.first()
		.unwrap()
		.id;
	expect_payment_successful_event!(node_b, node_b_payment_id, None);

	let node_b_payments = node_b.list_payments_matching(|p| {
		matches!(p.kind, PaymentKind::Bolt12Refund { .. }) && p.id == node_b_payment_id
	});
	assert_eq!(node_b_payments.len(), 1);
	match node_b_payments.first().unwrap().kind {
		PaymentKind::Bolt12Refund {
			hash,
			preimage,
			secret: _,
			quantity: ref qty,
			payer_note: ref note,
		} => {
			assert!(hash.is_some());
			assert!(preimage.is_some());
			assert_eq!(&expected_quantity, qty);
			assert_eq!(expected_payer_note.unwrap(), note.clone().unwrap().0)
			// TODO: We should eventually set and assert the secret sender-side, too, but the BOLT12
			// API currently doesn't allow to do that.
		},
		_ => {
			panic!("Unexpected payment kind");
		},
	}
	assert_eq!(node_b_payments.first().unwrap().amount_msat, Some(overpaid_amount));

	let node_a_payments = node_a.list_payments_matching(|p| {
		matches!(p.kind, PaymentKind::Bolt12Refund { .. }) && p.id == node_a_payment_id
	});
	assert_eq!(node_a_payments.len(), 1);
	match node_a_payments.first().unwrap().kind {
		PaymentKind::Bolt12Refund { hash, preimage, secret, .. } => {
			assert!(hash.is_some());
			assert!(preimage.is_some());
			assert!(secret.is_some());
		},
		_ => {
			panic!("Unexpected payment kind");
		},
	}
	assert_eq!(node_a_payments.first().unwrap().amount_msat, Some(overpaid_amount));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn bolt12_send_with_quantity_records_total_amount() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	open_channel(&node_a, &node_b, 4_000_000, true, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Wait until node_b broadcasted a node announcement and node_a received it.
	let has_node_announcement = |node: &ldk_node::Node, node_id: bitcoin::secp256k1::PublicKey| {
		node.network_graph()
			.node(&NodeId::from_pubkey(&node_id))
			.map_or(false, |info| info.announcement_info.is_some())
	};
	while node_b.status().latest_node_announcement_broadcast_timestamp.is_none()
		|| !has_node_announcement(&node_a, node_b.node_id())
	{
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}

	// Paying for two items of a per-item offer must pay and record the total, not the unit price.
	let unit_amount_msat = 100_000_000;
	let quantity = 2;
	let expected_amount_msat = unit_amount_msat * quantity;
	let offer = node_b
		.bolt12_payment()
		.receive(unit_amount_msat, "multi-item", None, Some(quantity))
		.unwrap();

	// Quantities the offer doesn't support are rejected up front, leaving no payment record.
	for invalid_quantity in [0, quantity + 1] {
		assert_eq!(
			node_a.bolt12_payment().send(&offer, Some(invalid_quantity), None, None),
			Err(NodeError::InvalidQuantity)
		);
		assert_eq!(
			node_a.bolt12_payment().send_using_amount(
				&offer,
				expected_amount_msat,
				Some(invalid_quantity),
				None,
				None
			),
			Err(NodeError::InvalidQuantity)
		);
	}
	assert!(node_a
		.list_payments_matching(|p| matches!(p.kind, PaymentKind::Bolt12Offer { .. }))
		.is_empty());

	let payment_id = node_a.bolt12_payment().send(&offer, Some(quantity), None, None).unwrap();

	expect_payment_successful_event!(node_a, payment_id, None);
	expect_payment_received_event!(node_b, expected_amount_msat);

	let node_a_payment = node_a.payment(&payment_id).unwrap().unwrap();
	assert_eq!(node_a_payment.amount_msat, Some(expected_amount_msat));
	assert!(matches!(
		node_a_payment.kind,
		PaymentKind::Bolt12Offer { quantity: Some(q), .. } if q == quantity
	));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn async_payment() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	let mut config_sender = random_config();
	config_sender.node_config.listening_addresses = None;
	config_sender.node_config.node_alias = None;
	config_sender.log_writer =
		TestLogWriter::Custom(Arc::new(MultiNodeLogger::new("sender      ".to_string())));
	config_sender.async_payments_role = Some(AsyncPaymentsRole::Client);
	let node_sender = setup_node(&chain_source, config_sender);

	let mut config_sender_lsp = random_config();
	config_sender_lsp.log_writer =
		TestLogWriter::Custom(Arc::new(MultiNodeLogger::new("sender_lsp  ".to_string())));
	config_sender_lsp.async_payments_role = Some(AsyncPaymentsRole::Server);
	let node_sender_lsp = setup_node(&chain_source, config_sender_lsp);

	let mut config_receiver_lsp = random_config();
	config_receiver_lsp.log_writer =
		TestLogWriter::Custom(Arc::new(MultiNodeLogger::new("receiver_lsp".to_string())));
	config_receiver_lsp.async_payments_role = Some(AsyncPaymentsRole::Server);

	let node_receiver_lsp = setup_node(&chain_source, config_receiver_lsp);

	let mut config_receiver = random_config();
	config_receiver.node_config.listening_addresses = None;
	config_receiver.node_config.node_alias = None;
	config_receiver.log_writer =
		TestLogWriter::Custom(Arc::new(MultiNodeLogger::new("receiver    ".to_string())));
	let node_receiver = setup_node(&chain_source, config_receiver);

	let address_sender = node_sender.onchain_payment().new_address().unwrap();
	let address_sender_lsp = node_sender_lsp.onchain_payment().new_address().unwrap();
	let address_receiver_lsp = node_receiver_lsp.onchain_payment().new_address().unwrap();
	let address_receiver = node_receiver.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 4_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_sender, address_sender_lsp, address_receiver_lsp, address_receiver],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_sender.sync_wallets().unwrap();
	node_sender_lsp.sync_wallets().unwrap();
	node_receiver_lsp.sync_wallets().unwrap();
	node_receiver.sync_wallets().unwrap();

	open_channel(&node_sender, &node_sender_lsp, 400_000, false, &electrsd).await;
	open_channel(&node_sender_lsp, &node_receiver_lsp, 400_000, true, &electrsd).await;
	open_channel_push_amt(
		&node_receiver,
		&node_receiver_lsp,
		400_000,
		Some(200_000_000),
		false,
		&electrsd,
	)
	.await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_sender.sync_wallets().unwrap();
	node_sender_lsp.sync_wallets().unwrap();
	node_receiver_lsp.sync_wallets().unwrap();
	node_receiver.sync_wallets().unwrap();

	expect_channel_ready_event!(node_sender, node_sender_lsp.node_id());
	expect_channel_ready_events!(
		node_sender_lsp,
		node_sender.node_id(),
		node_receiver_lsp.node_id()
	);
	expect_channel_ready_events!(
		node_receiver_lsp,
		node_sender_lsp.node_id(),
		node_receiver.node_id()
	);
	expect_channel_ready_event!(node_receiver, node_receiver_lsp.node_id());

	let has_node_announcements = |node: &ldk_node::Node| {
		node.network_graph()
			.list_nodes()
			.iter()
			.filter(|n| {
				node.network_graph().node(n).map_or(false, |info| info.announcement_info.is_some())
			})
			.count()
			>= 2
	};

	// Wait for everyone to see all channels and node announcements.
	while node_sender.network_graph().list_channels().len() < 1
		|| node_sender_lsp.network_graph().list_channels().len() < 1
		|| node_receiver_lsp.network_graph().list_channels().len() < 1
		|| node_receiver.network_graph().list_channels().len() < 1
		|| !has_node_announcements(&node_sender)
		|| !has_node_announcements(&node_sender_lsp)
		|| !has_node_announcements(&node_receiver_lsp)
		|| !has_node_announcements(&node_receiver)
	{
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}

	let recipient_id = vec![1, 2, 3];
	let blinded_paths =
		node_receiver_lsp.bolt12_payment().blinded_paths_for_async_recipient(recipient_id).unwrap();
	node_receiver.bolt12_payment().set_paths_to_static_invoice_server(blinded_paths).unwrap();

	let offer = loop {
		if let Ok(offer) = node_receiver.bolt12_payment().receive_async() {
			break offer;
		}

		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	};

	node_receiver.stop().unwrap();

	let payment_id =
		node_sender.bolt12_payment().send_using_amount(&offer, 5_000, None, None, None).unwrap();

	// Sleep to allow the payment reach a state where the htlc is held and waiting for the receiver to come online.
	tokio::time::sleep(std::time::Duration::from_millis(3000)).await;

	node_receiver.start().unwrap();

	expect_payment_successful_event!(node_sender, payment_id, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_node_announcement_propagation() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	// Node A will use both listening and announcement addresses
	let mut config_a = random_config();
	let node_a_alias_string = "ldk-node-a".to_string();
	let mut node_a_alias_bytes = [0u8; 32];
	node_a_alias_bytes[..node_a_alias_string.as_bytes().len()]
		.copy_from_slice(node_a_alias_string.as_bytes());
	let node_a_node_alias = Some(NodeAlias(node_a_alias_bytes));
	let node_a_announcement_addresses = generate_listening_addresses();
	config_a.node_config.node_alias = node_a_node_alias.clone();
	config_a.node_config.listening_addresses = Some(generate_listening_addresses());
	config_a.node_config.announcement_addresses = Some(node_a_announcement_addresses.clone());

	// Node B will only use listening addresses
	let mut config_b = random_config();
	let node_b_alias_string = "ldk-node-b".to_string();
	let mut node_b_alias_bytes = [0u8; 32];
	node_b_alias_bytes[..node_b_alias_string.as_bytes().len()]
		.copy_from_slice(node_b_alias_string.as_bytes());
	let node_b_node_alias = Some(NodeAlias(node_b_alias_bytes));
	let node_b_listening_addresses = generate_listening_addresses();
	config_b.node_config.node_alias = node_b_node_alias.clone();
	config_b.node_config.listening_addresses = Some(node_b_listening_addresses.clone());
	config_b.node_config.announcement_addresses = None;

	let node_a = setup_node(&chain_source, config_a);
	let node_b = setup_node(&chain_source, config_b);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let premine_amount_sat = 5_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();

	// Open an announced channel from node_a to node_b
	open_channel(&node_a, &node_b, 4_000_000, true, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let has_node_announcement = |node: &ldk_node::Node, node_id: bitcoin::secp256k1::PublicKey| {
		node.network_graph()
			.node(&NodeId::from_pubkey(&node_id))
			.map_or(false, |info| info.announcement_info.is_some())
	};

	while node_a.status().latest_node_announcement_broadcast_timestamp.is_none()
		|| node_b.status().latest_node_announcement_broadcast_timestamp.is_none()
		|| !has_node_announcement(&node_b, node_a.node_id())
		|| !has_node_announcement(&node_a, node_b.node_id())
	{
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}

	// Get node info from the other node's perspective
	let node_a_info = node_b.network_graph().node(&NodeId::from_pubkey(&node_a.node_id())).unwrap();
	let node_a_announcement_info = node_a_info.announcement_info.as_ref().unwrap();

	let node_b_info = node_a.network_graph().node(&NodeId::from_pubkey(&node_b.node_id())).unwrap();
	let node_b_announcement_info = node_b_info.announcement_info.as_ref().unwrap();

	// Assert that the aliases and addresses match the expected values
	#[cfg(not(feature = "uniffi"))]
	assert_eq!(node_a_announcement_info.alias(), &node_a_node_alias.unwrap());
	#[cfg(feature = "uniffi")]
	assert_eq!(node_a_announcement_info.alias, node_a_alias_string);

	#[cfg(not(feature = "uniffi"))]
	assert_eq!(node_a_announcement_info.addresses(), &node_a_announcement_addresses);
	#[cfg(feature = "uniffi")]
	assert_eq!(node_a_announcement_info.addresses, node_a_announcement_addresses);

	#[cfg(not(feature = "uniffi"))]
	assert_eq!(node_b_announcement_info.alias(), &node_b_node_alias.unwrap());
	#[cfg(feature = "uniffi")]
	assert_eq!(node_b_announcement_info.alias, node_b_alias_string);

	#[cfg(not(feature = "uniffi"))]
	assert_eq!(node_b_announcement_info.addresses(), &node_b_listening_addresses);
	#[cfg(feature = "uniffi")]
	assert_eq!(node_b_announcement_info.addresses, node_b_listening_addresses);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn generate_bip21_uri() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let premined_sats = 5_000_000;

	let expected_amount_sats = 100_000;
	let expiry_sec = 4_000;

	// Test 1: Verify URI generation (on-chain + BOLT11) works
	// even before any channels are opened. This checks the graceful fallback behavior.
	let initial_uni_payment = node_b
		.unified_payment()
		.receive(expected_amount_sats, "asdf", expiry_sec)
		.expect("Failed to generate URI");
	println!("Initial URI (no channels): {}", initial_uni_payment);

	assert!(initial_uni_payment.contains("bitcoin:"));
	assert!(initial_uni_payment.contains("lightning="));
	assert!(!initial_uni_payment.contains("lno=")); // BOLT12 requires channels

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(premined_sats),
	)
	.await;

	node_a.sync_wallets().unwrap();
	open_channel(&node_a, &node_b, 4_000_000, true, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Test 2: Verify URI generation (on-chain + BOLT11 + BOLT12) works after channels are established.
	let uni_payment = node_b
		.unified_payment()
		.receive(expected_amount_sats, "asdf", expiry_sec)
		.expect("Failed to generate URI");

	println!("Generated URI: {}", uni_payment);
	assert!(uni_payment.contains("bitcoin:"));
	assert!(uni_payment.contains("lightning="));
	assert!(uni_payment.contains("lno="));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn unified_receive_rejects_msat_overflow() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let node = setup_node(&chain_source, random_config());

	assert_eq!(
		Err(NodeError::InvalidAmount),
		node.unified_payment().receive(u64::MAX, "asdf", 4_000)
	);
}

/// A [`KVStore`] that fails every `write` to the payments namespace once `fail_writes` is set,
/// while keeping everything else operational. Used to arm a `PersistenceFailed` regression case
/// on top of an otherwise-normal node, without needing a dedicated node/channel fixture.
struct PaymentFailingStore {
	inner: Arc<InMemoryStore>,
	fail_writes: Arc<AtomicBool>,
}

impl KVStore for PaymentFailingStore {
	fn read(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> impl Future<Output = Result<Vec<u8>, lightning::io::Error>> + 'static + Send {
		KVStore::read(&*self.inner, primary_namespace, secondary_namespace, key)
	}

	fn write(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
	) -> impl Future<Output = Result<(), lightning::io::Error>> + 'static + Send {
		let inner = Arc::clone(&self.inner);
		let fail_writes = Arc::clone(&self.fail_writes);
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let key = key.to_string();
		async move {
			// Only fail payment-store writes. Failing every write (e.g. channel monitor
			// updates) would crash the background processor, defeating the test.
			if fail_writes.load(Ordering::Acquire) && primary_namespace == "payments" {
				return Err(lightning::io::Error::new(
					lightning::io::ErrorKind::Other,
					"injected payment persistence failure",
				));
			}
			KVStore::write(&*inner, &primary_namespace, &secondary_namespace, &key, buf).await
		}
	}

	fn remove(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
	) -> impl Future<Output = Result<(), lightning::io::Error>> + 'static + Send {
		KVStore::remove(&*self.inner, primary_namespace, secondary_namespace, key, lazy)
	}

	fn list(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> impl Future<Output = Result<Vec<String>, lightning::io::Error>> + 'static + Send {
		KVStore::list(&*self.inner, primary_namespace, secondary_namespace)
	}
}

impl PaginatedKVStore for PaymentFailingStore {
	fn list_paginated(
		&self, primary_namespace: &str, secondary_namespace: &str, page_token: Option<PageToken>,
	) -> impl Future<Output = Result<PaginatedListResponse, lightning::io::Error>> + 'static + Send
	{
		PaginatedKVStore::list_paginated(
			&*self.inner,
			primary_namespace,
			secondary_namespace,
			page_token,
		)
	}
}

/// Builds `node_a` on a [`PaymentFailingStore`] the caller can arm later via `fail_writes`, and
/// `node_b` on the default store — otherwise identical to `setup_two_nodes`. Lets a single test
/// flow cover the `PersistenceFailed` fallback hazard on top of the fixture it already needs for
/// the normal unified-payment paths, instead of duplicating that fixture in a standalone test.
fn setup_two_nodes_with_failing_store_a(
	chain_source: &TestChainSource, fail_writes: Arc<AtomicBool>,
) -> (TestNode, TestNode) {
	let config_a = random_config();
	setup_builder!(builder_a, config_a.node_config);
	configure_chain_source(chain_source, &mut builder_a, &config_a);
	builder_a.set_async_payments_role(config_a.async_payments_role).unwrap();
	let failing_store = PaymentFailingStore { inner: Arc::new(InMemoryStore::new()), fail_writes };
	let node_a = builder_a.build_with_store(config_a.node_entropy.into(), failing_store).unwrap();
	node_a.start().unwrap();

	let mut config_b = random_config();
	config_b.node_config.manually_handle_unknown_bolt11_payments = true;
	let node_b = setup_node(chain_source, config_b);

	(node_a, node_b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn unified_send_receive_bip21_uri() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	let fail_writes = Arc::new(AtomicBool::new(false));
	let (node_a, node_b) =
		setup_two_nodes_with_failing_store_a(&chain_source, Arc::clone(&fail_writes));

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let premined_sats = 5_000_000;

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(premined_sats),
	)
	.await;

	node_a.sync_wallets().unwrap();
	open_channel(&node_a, &node_b, 4_000_000, true, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	// Sleep until we broadcast a node announcement.
	while node_b.status().latest_node_announcement_broadcast_timestamp.is_none() {
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}

	// Sleep one more sec to make sure the node announcement propagates.
	tokio::time::sleep(std::time::Duration::from_secs(1)).await;

	let expected_amount_sats = 100_000;
	let expiry_sec = 4_000;

	let uni_payment = node_b.unified_payment().receive(expected_amount_sats, "asdf", expiry_sec);
	let uri_str = uni_payment.clone().unwrap();

	// The offer must expire together with the rest of the URI.
	let offer_str = uri_str.split("&lno=").nth(1).unwrap().split('&').next().unwrap();
	let offer = offer_str.to_lowercase().parse::<lightning::offers::offer::Offer>().unwrap();
	let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
	let offer_expiry = offer.absolute_expiry().expect("unified offer must honor the URI expiry");
	assert!(offer_expiry > now);
	assert!(offer_expiry <= now + Duration::from_secs(expiry_sec as u64));

	let offer_payment_id: PaymentId =
		match node_a.unified_payment().send(&uri_str, None, None).await {
			Ok(UnifiedPaymentResult::Bolt12 { payment_id }) => {
				println!("\nBolt12 payment sent successfully with PaymentID: {:?}", payment_id);
				payment_id
			},
			Ok(UnifiedPaymentResult::Bolt11 { payment_id: _ }) => {
				panic!("Expected Bolt12 payment but got Bolt11");
			},
			Ok(UnifiedPaymentResult::Onchain { txid: _ }) => {
				panic!("Expected Bolt12 payment but got On-chain transaction");
			},
			Err(e) => {
				panic!("Expected Bolt12 payment but got error: {:?}", e);
			},
		};

	expect_payment_successful_event!(node_a, offer_payment_id, None);

	// Cut off the BOLT12 part to fallback to BOLT11.
	let uri_str_without_offer = uri_str.split("&lno=").next().unwrap();
	let invoice_payment_id: PaymentId =
		match node_a.unified_payment().send(uri_str_without_offer, None, None).await {
			Ok(UnifiedPaymentResult::Bolt12 { payment_id: _ }) => {
				panic!("Expected Bolt11 payment but got Bolt12");
			},
			Ok(UnifiedPaymentResult::Bolt11 { payment_id }) => {
				println!("\nBolt11 payment sent successfully with PaymentID: {:?}", payment_id);
				payment_id
			},
			Ok(UnifiedPaymentResult::Onchain { txid: _ }) => {
				panic!("Expected Bolt11 payment but got on-chain transaction");
			},
			Err(e) => {
				panic!("Expected Bolt11 payment but got error: {:?}", e);
			},
		};
	expect_payment_successful_event!(node_a, invoice_payment_id, None);

	// Regression test for https://github.com/lightningdevkit/ldk-node/issues/1033: retrying
	// the same BOLT11 invoice must return DuplicatePayment, not fall back to on-chain.
	let duplicate_result = node_a.unified_payment().send(uri_str_without_offer, None, None).await;
	match duplicate_result {
		Err(NodeError::DuplicatePayment) => {
			// Expected — this is the fix for #1033.
		},
		Ok(UnifiedPaymentResult::Onchain { txid }) => {
			panic!(
				"Regression: duplicate BOLT11 payment fell back to on-chain. txid={}. See #1033",
				txid
			);
		},
		other => panic!("Expected DuplicatePayment error on retry, got: {:?}", other),
	}

	let expect_onchain_amount_sats = 800_000;
	let onchain_uni_payment =
		node_b.unified_payment().receive(expect_onchain_amount_sats, "asdf", 4_000).unwrap();

	// Cut off any lightning part to fallback to on-chain only.
	let uri_str_without_lightning = onchain_uni_payment.split("&lightning=").next().unwrap();
	let txid = match node_a.unified_payment().send(&uri_str_without_lightning, None, None).await {
		Ok(UnifiedPaymentResult::Bolt12 { payment_id: _ }) => {
			panic!("Expected on-chain payment but got Bolt12")
		},
		Ok(UnifiedPaymentResult::Bolt11 { payment_id: _ }) => {
			panic!("Expected on-chain payment but got Bolt11");
		},
		Ok(UnifiedPaymentResult::Onchain { txid }) => {
			println!("\nOn-chain transaction successful with Txid: {}", txid);
			txid
		},
		Err(e) => {
			panic!("Expected on-chain payment but got error: {:?}", e);
		},
	};

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	wait_for_tx(&electrsd.client, txid).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	assert_eq!(node_b.list_balances().total_onchain_balance_sats, 800_000);
	assert_eq!(node_b.list_balances().total_lightning_balance_sats, 200_000);

	// Regression test: a payment-store persistence failure on the BOLT11 leg — which can occur
	// after the Lightning payment has already been initiated with the ChannelManager — must also
	// abort rather than fall back to on-chain. Arm node_a's store and send a fresh BOLT11-only
	// URI to isolate the BOLT11 leg from the BOLT12/on-chain legs already exercised above.
	fail_writes.store(true, Ordering::Release);

	let fresh_amount_sats = 50_000;
	let fresh_uri = node_b.unified_payment().receive(fresh_amount_sats, "asdf", 4_000).unwrap();
	let fresh_uri_bolt11_only = fresh_uri.split("&lno=").next().unwrap();

	let persistence_result = node_a.unified_payment().send(fresh_uri_bolt11_only, None, None).await;
	match persistence_result {
		Err(NodeError::PersistenceFailed) => {
			// Expected — the unified payment must abort, not fall back to on-chain.
		},
		Ok(UnifiedPaymentResult::Onchain { txid }) => {
			panic!("Regression: PersistenceFailed fell back to on-chain. txid={}", txid);
		},
		other => panic!("Expected PersistenceFailed error, got: {:?}", other),
	}

	let onchain_payments = node_a.list_all_payments().into_iter().any(|p| {
		matches!(p.kind, PaymentKind::Onchain { .. })
			&& p.amount_msat == Some(fresh_amount_sats as u64 * 1000)
	});
	assert!(
		!onchain_payments,
		"An on-chain payment for the fresh amount was broadcast despite PersistenceFailed"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_client_service_integration() {
	do_lsps2_client_service_integration(true).await;
	do_lsps2_client_service_integration(false).await;
}

async fn do_lsps2_client_service_integration(client_trusts_lsp: bool) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	// Setup three nodes: service, client, and payer
	let channel_opening_fee_ppm = 10_000;
	let channel_over_provisioning_ppm = 100_000;
	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm,
		channel_over_provisioning_ppm,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 1_000,
		max_client_to_self_delay: 1024,
		client_trusts_lsp,
		disable_client_reserve: false,
	};

	let service_config = random_config();
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	service_builder.enable_liquidity_provider(Some(lsps2_service_config), None, false);
	let service_node = service_builder.build(service_config.node_entropy.into()).unwrap();
	service_node.start().unwrap();

	let service_node_id = service_node.node_id();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	let mut client_config = random_config();
	client_config.node_config.manually_handle_unknown_bolt11_payments = true;
	let client_seed = [42; 64];
	#[cfg(not(feature = "uniffi"))]
	{
		client_config.node_entropy = NodeEntropy::from_seed_bytes(client_seed);
	}
	#[cfg(feature = "uniffi")]
	{
		client_config.node_entropy = NodeEntropy::from_seed_bytes(client_seed.to_vec()).unwrap();
	}
	let client_master_key =
		bitcoin::bip32::Xpriv::new_master(client_config.node_config.network, &client_seed).unwrap();
	let client_keys = lightning::sign::KeysManager::new(
		&client_master_key.private_key.secret_bytes(),
		0,
		0,
		true,
	);
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(service_node_id, service_addr, None, true);
	let client_store =
		TestSyncStore::new(client_config.node_config.storage_dir_path.clone().into());
	let client_node = client_builder
		.build_with_store(client_config.node_entropy.into(), client_store.clone())
		.unwrap();
	client_node.start().unwrap();

	let fee_test_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("fee limit")).unwrap())
			.into();
	// Distinguish client fee rejection from the LSP's LiquidityRequestFailed.
	for (amount, expected) in [
		(999, Err(NodeError::LiquidityFeeTooHigh)),
		(1_000, Err(NodeError::LiquidityRequestFailed)),
		(1_001, Ok(())),
	] {
		assert_eq!(
			client_node
				.bolt11_payment()
				.receive_via_jit_channel(amount, &fee_test_description, 1024)
				.map(|_| ()),
			expected
		);
	}

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer_node = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer_node.start().unwrap();

	// The service opens four JIT channels below without syncing in between. Each needs a coin of
	// its own: the wallet learns of a funding transaction's change only from a sync, and the
	// inputs of a funding transaction withheld for an unclaimed payment stay locked.
	let mut funded_addrs: Vec<_> =
		(0..4).map(|_| service_node.onchain_payment().new_address().unwrap()).collect();
	let client_addr = client_node.onchain_payment().new_address().unwrap();
	let payer_addr = payer_node.onchain_payment().new_address().unwrap();

	funded_addrs.extend([client_addr, payer_addr]);

	let premine_amount_sat = 10_000_000;

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		funded_addrs,
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();

	// Open a channel payer -> service that will allow paying the JIT invoice
	println!("Opening channel payer_node -> service_node!");
	open_channel(&payer_node, &service_node, 5_000_000, false, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	expect_channel_ready_event!(payer_node, service_node.node_id());
	expect_channel_ready_event!(service_node, payer_node.node_id());

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_amount_msat = 100_000_000;

	println!("Generating JIT invoice!");
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(jit_amount_msat, &invoice_description.into(), 1024)
		.unwrap();

	// Have the payer_node pay the invoice, therby triggering channel open service_node -> client_node.
	println!("Paying JIT invoice!");
	let payer_payment_id = payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_event!(service_node, PaymentForwarded);
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());

	let service_fee_msat = (jit_amount_msat * channel_opening_fee_ppm as u64) / 1_000_000;
	let expected_received_amount_msat = jit_amount_msat - service_fee_msat;
	expect_payment_successful_event!(payer_node, payer_payment_id, None);
	let client_payment_id =
		expect_payment_received_event!(client_node, expected_received_amount_msat);
	let client_payment = client_node.payment(&client_payment_id).unwrap().unwrap();
	match client_payment.kind {
		PaymentKind::Bolt11 { counterparty_skimmed_fee_msat, .. } => {
			assert_eq!(counterparty_skimmed_fee_msat, Some(service_fee_msat));
		},
		_ => panic!("Unexpected payment kind"),
	}

	let expected_channel_overprovisioning_msat =
		(expected_received_amount_msat * channel_over_provisioning_ppm as u64) / 1_000_000;
	let expected_channel_size_sat =
		(expected_received_amount_msat + expected_channel_overprovisioning_msat) / 1000;
	let channel_value_sats = client_node.list_channels().first().unwrap().channel_value_sats;
	assert_eq!(channel_value_sats, expected_channel_size_sat);

	println!("Generating regular invoice!");
	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap()).into();
	let amount_msat = 5_000_000;
	let invoice =
		client_node.bolt11_payment().receive(amount_msat, &invoice_description, 1024).unwrap();

	// Have the payer_node pay the invoice, to check regular forwards service_node -> client_node
	// are working as expected.
	println!("Paying regular invoice!");
	let payment_id = payer_node.bolt11_payment().send(&invoice, None).unwrap();
	expect_payment_successful_event!(payer_node, payment_id, None);
	expect_event!(service_node, PaymentForwarded);
	expect_payment_received_event!(client_node, amount_msat);

	// Bypass the intercept SCID using the existing service -> client channel. Re-signing a
	// smaller invoice only bypasses the sending API's amount check; the recipient gets the
	// original payment hash, secret, and metadata, as it would from a malicious payer.
	for payment_hash in [None, Some(PaymentHash::from(PaymentPreimage([44; 32])))] {
		let invoice = match payment_hash {
			None => client_node.bolt11_payment().receive_via_jit_channel(
				jit_amount_msat,
				&invoice_description,
				1024,
			),
			Some(hash) => client_node.bolt11_payment().receive_via_jit_channel_for_hash(
				jit_amount_msat,
				&invoice_description,
				1024,
				hash,
			),
		}
		.unwrap();
		let invoice: &lightning_invoice::Bolt11Invoice = &invoice;
		let underpayment = lightning_invoice::InvoiceBuilder::new(invoice.currency())
			.description("Underpay JIT invoice".to_owned())
			.payment_hash(invoice.payment_hash())
			.payment_secret(*invoice.payment_secret())
			.payment_metadata(invoice.payment_metadata().unwrap().clone())
			.amount_milli_satoshis(1_000_000)
			.current_timestamp()
			.min_final_cltv_expiry_delta(invoice.min_final_cltv_expiry_delta())
			.build_signed(|hash| {
				bitcoin::secp256k1::Secp256k1::new()
					.sign_ecdsa_recoverable(hash, &client_keys.get_node_secret_key())
			})
			.unwrap();
		assert_eq!(underpayment.recover_payee_pub_key(), client_node.node_id());
		#[cfg(feature = "uniffi")]
		let underpayment = Arc::new(underpayment.into());
		let payment_id = service_node.bolt11_payment().send(&underpayment, None).unwrap();
		tokio::select! {
			_ = async {
				expect_event!(service_node, PaymentFailed);
				assert_eq!(service_node.payment(&payment_id).unwrap().unwrap().status, PaymentStatus::Failed);
			} => {},
			event = client_node.next_event_async() => {
				panic!("JIT invoice accepted an underpayment (custom hash: {}): {:?}", payment_hash.is_some(), event);
			},
		}
	}

	////////////////////////////////////////////////////////////////////////////
	// receive_via_jit_channel_for_hash and claim_for_id
	////////////////////////////////////////////////////////////////////////////
	println!("Generating JIT invoice!");
	// Increase the amount to make sure it does not fit into the existing channels.
	let jit_amount_msat = 200_000_000;
	let manual_preimage = PaymentPreimage([42u8; 32]);
	let manual_payment_hash: PaymentHash = manual_preimage.into();
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel_for_hash(
			jit_amount_msat,
			&invoice_description,
			1024,
			manual_payment_hash,
		)
		.unwrap();

	// Have the payer_node pay the invoice, therby triggering channel open service_node -> client_node.
	println!("Paying JIT invoice!");
	let payer_payment_id = payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());

	let service_fee_msat = (jit_amount_msat * channel_opening_fee_ppm as u64) / 1_000_000;
	let expected_received_amount_msat = jit_amount_msat - service_fee_msat;
	let (client_payment_id, _) = expect_payment_claimable_event!(
		client_node,
		manual_payment_hash,
		expected_received_amount_msat
	);
	assert_ne!(client_payment_id.0, manual_payment_hash.0);
	assert_eq!(
		client_node.payment(&client_payment_id).unwrap().unwrap().amount_msat,
		Some(expected_received_amount_msat)
	);
	println!("Claiming payment!");
	client_node.bolt11_payment().claim_for_id(client_payment_id, manual_preimage).unwrap();

	expect_event!(service_node, PaymentForwarded);
	expect_payment_successful_event!(payer_node, payer_payment_id, None);
	let received_payment_id =
		expect_payment_received_event!(client_node, expected_received_amount_msat);
	assert_eq!(received_payment_id, client_payment_id);
	let client_payment = client_node.payment(&client_payment_id).unwrap().unwrap();
	match client_payment.kind {
		PaymentKind::Bolt11 { counterparty_skimmed_fee_msat, .. } => {
			assert_eq!(counterparty_skimmed_fee_msat, Some(service_fee_msat));
		},
		_ => panic!("Unexpected payment kind"),
	}

	////////////////////////////////////////////////////////////////////////////
	// receive_via_jit_channel_for_hash and fail_for_id
	////////////////////////////////////////////////////////////////////////////
	println!("Generating JIT invoice!");
	// Increase the amount to make sure it does not fit into the existing channels.
	let jit_amount_msat = 400_000_000;
	let manual_preimage = PaymentPreimage([43u8; 32]);
	let manual_payment_hash: PaymentHash = manual_preimage.into();
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel_for_hash(
			jit_amount_msat,
			&invoice_description,
			1024,
			manual_payment_hash,
		)
		.unwrap();

	// Have the payer_node pay the invoice, therby triggering channel open service_node -> client_node.
	println!("Paying JIT invoice!");
	let _payer_payment_id = payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());

	let service_fee_msat = (jit_amount_msat * channel_opening_fee_ppm as u64) / 1_000_000;
	let expected_received_amount_msat = jit_amount_msat - service_fee_msat;
	let (client_payment_id, _) = expect_payment_claimable_event!(
		client_node,
		manual_payment_hash,
		expected_received_amount_msat
	);
	assert_ne!(client_payment_id.0, manual_payment_hash.0);
	println!("Failing payment!");
	client_node.bolt11_payment().fail_for_id(client_payment_id).unwrap();

	expect_event!(payer_node, PaymentFailed);
	assert_eq!(
		client_node.payment(&client_payment_id).unwrap().unwrap().status,
		PaymentStatus::Failed
	);

	// Variable-amount fees must be computed from the gross payment.
	let variable_invoice = client_node
		.bolt11_payment()
		.receive_variable_amount_via_jit_channel(&invoice_description, 1024)
		.unwrap();
	let variable_amount_msat = 20_000_000;
	let variable_fee_msat = (variable_amount_msat * channel_opening_fee_ppm as u64) / 1_000_000;
	let variable_payment_id = payer_node
		.bolt11_payment()
		.send_using_amount(&variable_invoice, variable_amount_msat, None)
		.unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());
	expect_payment_received_event!(client_node, variable_amount_msat - variable_fee_msat);
	expect_event!(service_node, PaymentForwarded);
	expect_payment_successful_event!(payer_node, variable_payment_id, None);

	// BOLT11 receives are one-off, so none of the above may leave a replacement lease behind.
	assert!(KVStore::list(&client_store, "lsps2_leases", "").await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn bolt12_lsps2_client_service_integration() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	let channel_opening_fee_ppm = 10_000;
	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm,
		channel_over_provisioning_ppm: 100_000,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 0,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: true,
		disable_client_reserve: false,
	};

	let service_config = random_config();
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	service_builder.enable_liquidity_provider(Some(lsps2_service_config), None, false);
	let service_node = service_builder.build(service_config.node_entropy.into()).unwrap();
	service_node.start().unwrap();

	let service_node_id = service_node.node_id();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	let client_config = random_config();
	let client_store =
		TestSyncStore::new(client_config.node_config.storage_dir_path.clone().into());
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(service_node_id, service_addr.clone(), None, true);
	let client_node = client_builder
		.build_with_store(client_config.node_entropy.into(), client_store.clone())
		.unwrap();
	client_node.start().unwrap();

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer_node = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer_node.start().unwrap();

	let client_addr = client_node.listening_addresses().unwrap().first().unwrap().clone();
	payer_node.connect(client_node.node_id(), client_addr, false).unwrap();

	// The service opens three JIT channels below without mining or syncing in between. Each
	// needs a coin of its own: a funding transaction's inputs stay locked until the wallet sees
	// it confirm, and the wallet learns of its change only from a sync.
	let mut funded_addrs: Vec<_> =
		(0..3).map(|_| service_node.onchain_payment().new_address().unwrap()).collect();
	let client_onchain_addr = client_node.onchain_payment().new_address().unwrap();
	let payer_onchain_addr = payer_node.onchain_payment().new_address().unwrap();
	funded_addrs.extend([client_onchain_addr, payer_onchain_addr]);
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		funded_addrs,
		Amount::from_sat(10_000_000),
	)
	.await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();

	open_channel(&payer_node, &service_node, 5_000_000, true, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	expect_channel_ready_event!(payer_node, service_node.node_id());
	expect_channel_ready_event!(service_node, payer_node.node_id());
	while payer_node.status().latest_node_announcement_broadcast_timestamp.is_none() {
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}
	tokio::time::sleep(std::time::Duration::from_secs(1)).await;

	let fixed_amount_msat = 100_000_000;
	// A unified URI's offer must register a lease target as well, so that its first payer need not
	// wait for an on-demand negotiation. The client has no channel yet, so a lease is negotiated
	// in the background right away.
	assert!(client_node.list_channels().is_empty());
	assert!(KVStore::list(&client_store, "lsps2_leases", "").await.unwrap().is_empty());
	let unified_uri =
		client_node.unified_payment().receive(fixed_amount_msat / 1_000, "unified", 3_600).unwrap();
	assert!(unified_uri.to_lowercase().contains("lno="), "unified URI should carry an offer");
	tokio::time::timeout(std::time::Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
		while KVStore::list(&client_store, "lsps2_leases", "").await.unwrap().is_empty() {
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("unified offer should pre-negotiate a lease");

	// The recipient has no channel yet, but the connected payer gives the default message router a
	// peer through which it can construct an offer path. This keeps the long-lived offer addressed
	// by a blinded node path; the single-use intercept SCID is introduced only in the invoice.
	assert!(client_node.list_channels().is_empty());
	let fixed_offer =
		client_node.bolt12_payment().receive(fixed_amount_msat, "fixed", None, None).unwrap();
	assert!(!fixed_offer.paths().is_empty());
	assert_ne!(fixed_offer.issuer_signing_pubkey(), Some(client_node.node_id()));
	let fixed_payment_id =
		payer_node.bolt12_payment().send(&fixed_offer, None, None, None).unwrap();

	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_event!(service_node, PaymentForwarded);
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());
	expect_payment_successful_event!(payer_node, fixed_payment_id, None);
	let fixed_fee_msat = fixed_amount_msat * channel_opening_fee_ppm as u64 / 1_000_000;
	let fixed_received_msat = fixed_amount_msat - fixed_fee_msat;
	let fixed_receiver_payment_id =
		expect_payment_received_event!(client_node, fixed_received_msat);
	match client_node.payment(&fixed_receiver_payment_id).unwrap().unwrap().kind {
		PaymentKind::Bolt12Offer { counterparty_skimmed_fee_msat, .. } => {
			assert_eq!(counterparty_skimmed_fee_msat, Some(fixed_fee_msat));
		},
		_ => panic!("Unexpected payment kind"),
	}

	// The over-provisioned part of the first JIT channel can receive this payment in full. The
	// offers flow must therefore keep the ordinary blinded path and avoid negotiating or exposing a
	// second intercept SCID.
	let client_channel_count = client_node.list_channels().len();
	let service_channel_count = service_node.list_channels().len();
	let ordinary_amount_msat = 5_000_000;
	let ordinary_offer = client_node
		.bolt12_payment()
		.receive(ordinary_amount_msat, "existing inbound", None, None)
		.unwrap();
	let ordinary_payment_id =
		payer_node.bolt12_payment().send(&ordinary_offer, None, None, None).unwrap();

	expect_event!(service_node, PaymentForwarded);
	expect_payment_successful_event!(payer_node, ordinary_payment_id, None);
	let ordinary_receiver_payment_id =
		expect_payment_received_event!(client_node, ordinary_amount_msat);
	match client_node.payment(&ordinary_receiver_payment_id).unwrap().unwrap().kind {
		PaymentKind::Bolt12Offer { counterparty_skimmed_fee_msat, .. } => {
			assert_eq!(counterparty_skimmed_fee_msat, None);
		},
		_ => panic!("Unexpected payment kind"),
	}
	assert_eq!(client_node.list_channels().len(), client_channel_count);
	assert_eq!(service_node.list_channels().len(), service_channel_count);

	let persisted_lease_key =
		tokio::time::timeout(std::time::Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
			loop {
				let keys = KVStore::list(&client_store, "lsps2_leases", "").await.unwrap();
				if let Some(key) = keys.first() {
					return key.clone();
				}
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("replacement lease should be persisted");
	assert!(KVStore::read(&client_store, "lsps2_leases", "", &persisted_lease_key).await.is_ok());

	let client_node_id = client_node.node_id();
	client_node.stop().unwrap();
	drop(client_node);
	tokio::time::timeout(std::time::Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
		while payer_node.list_peers().iter().any(|peer| peer.node_id == client_node_id)
			|| service_node.list_peers().iter().any(|peer| peer.node_id == client_node_id)
		{
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("peers should observe the stopped client");

	setup_builder!(restarted_client_builder, client_config.node_config);
	restarted_client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	restarted_client_builder.add_liquidity_source(
		service_node_id,
		service_addr.clone(),
		None,
		true,
	);
	let client_node = restarted_client_builder
		.build_with_store(client_config.node_entropy.into(), client_store.clone())
		.unwrap();
	assert_eq!(client_node.node_id(), client_node_id);
	assert!(KVStore::read(&client_store, "lsps2_leases", "", &persisted_lease_key).await.is_ok());
	client_node.start().unwrap();
	let client_addr = client_node.listening_addresses().unwrap().first().unwrap().clone();
	payer_node.connect(client_node.node_id(), client_addr, false).unwrap();

	let restored_payment_id =
		payer_node.bolt12_payment().send(&fixed_offer, None, None, None).unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_event!(service_node, PaymentForwarded);
	loop {
		let event = tokio::time::timeout(
			std::time::Duration::from_secs(common::INTEROP_TIMEOUT_SECS),
			client_node.next_event_async(),
		)
		.await
		.expect("restored client should receive a payment event");
		match event {
			Event::ChannelPending { counterparty_node_id, .. } => {
				assert_eq!(counterparty_node_id, service_node.node_id());
				client_node.event_handled().unwrap();
				break;
			},
			Event::PaymentReceived { payment_id, amount_msat, .. } => {
				assert_eq!(payment_id, ordinary_receiver_payment_id);
				assert_eq!(amount_msat, ordinary_amount_msat);
				client_node.event_handled().unwrap();
			},
			unexpected => panic!("Unexpected event after restoring client: {unexpected:?}"),
		}
	}
	expect_channel_ready_event!(client_node, service_node.node_id());
	expect_payment_successful_event!(payer_node, restored_payment_id, None);
	let restored_receiver_payment_id =
		expect_payment_received_event!(client_node, fixed_received_msat);
	match client_node.payment(&restored_receiver_payment_id).unwrap().unwrap().kind {
		PaymentKind::Bolt12Offer { counterparty_skimmed_fee_msat, .. } => {
			assert_eq!(counterparty_skimmed_fee_msat, Some(fixed_fee_msat));
		},
		_ => panic!("Unexpected payment kind"),
	}
	assert!(
		KVStore::read(&client_store, "lsps2_leases", "", &persisted_lease_key).await.is_err(),
		"the restored lease must be consumed instead of renegotiating"
	);

	// The fixed JIT channels cannot carry this larger variable payment. The variable offer disables
	// MPP, so the payer must use the fresh JIT path rather than splitting across the existing paths.
	let variable_amount_msat = 200_000_000;
	let variable_offer =
		client_node.bolt12_payment().receive_variable_amount("variable", None).unwrap();
	let variable_payment_id = payer_node
		.bolt12_payment()
		.send_using_amount(&variable_offer, variable_amount_msat, None, None, None)
		.unwrap();

	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_event!(service_node, PaymentForwarded);
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());
	expect_payment_successful_event!(payer_node, variable_payment_id, None);
	let variable_fee_msat = variable_amount_msat * channel_opening_fee_ppm as u64 / 1_000_000;
	let variable_received_msat = variable_amount_msat - variable_fee_msat;
	let variable_receiver_payment_id =
		expect_payment_received_event!(client_node, variable_received_msat);
	match client_node.payment(&variable_receiver_payment_id).unwrap().unwrap().kind {
		PaymentKind::Bolt12Offer { counterparty_skimmed_fee_msat, .. } => {
			assert_eq!(counterparty_skimmed_fee_msat, Some(variable_fee_msat));
		},
		_ => panic!("Unexpected payment kind"),
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn facade_logging() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	let logger = init_log_logger(LevelFilter::Trace);
	let mut config = random_config();
	config.log_writer = TestLogWriter::LogFacade;

	println!("== Facade logging starts ==");
	let _node = setup_node(&chain_source, config);

	assert!(!logger.retrieve_logs().is_empty());
	for (_, entry) in logger.retrieve_logs().iter().enumerate() {
		validate_log_entry(entry);
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn spontaneous_send_with_custom_preimage() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	let premine_sat = 1_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(premine_sat),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	open_channel(&node_a, &node_b, 500_000, true, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_a, node_b.node_id());
	expect_channel_ready_event!(node_b, node_a.node_id());

	let seed = b"test_payment_preimage";
	let bytes: Sha256Hash = Sha256Hash::hash(seed);
	let custom_bytes = bytes.to_byte_array();
	let custom_preimage = PaymentPreimage(custom_bytes);

	let amount_msat = 100_000;
	let payment_id = node_a
		.spontaneous_payment()
		.send_with_preimage(amount_msat, node_b.node_id(), custom_preimage, None)
		.unwrap();

	// check payment status and verify stored preimage
	expect_payment_successful_event!(node_a, payment_id, None);
	let details: PaymentDetails =
		node_a.list_payments_matching(|p| p.id == payment_id).first().unwrap().clone();
	assert_eq!(details.status, PaymentStatus::Succeeded);
	if let PaymentKind::Spontaneous { preimage: Some(pi), .. } = details.kind {
		assert_eq!(pi.0, custom_bytes);
	} else {
		panic!("Expected a spontaneous PaymentKind with a preimage");
	}

	// Verify receiver side (node_b)
	expect_payment_received_event!(node_b, amount_msat);
	let receiver_payments: Vec<PaymentDetails> = node_b.list_payments_matching(|p| {
		p.direction == PaymentDirection::Inbound
			&& matches!(p.kind, PaymentKind::Spontaneous { .. })
	});

	assert_eq!(receiver_payments.len(), 1);
	let receiver_details = &receiver_payments[0];
	assert_eq!(receiver_details.status, PaymentStatus::Succeeded);
	assert_eq!(receiver_details.amount_msat, Some(amount_msat));
	assert_eq!(receiver_details.direction, PaymentDirection::Inbound);

	// Verify receiver also has the same preimage
	if let PaymentKind::Spontaneous { preimage: Some(pi), .. } = &receiver_details.kind {
		assert_eq!(pi.0, custom_bytes);
	} else {
		panic!("Expected receiver to have spontaneous PaymentKind with preimage");
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn live_node_apis_return_not_running_after_stop() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let address_a = node_a.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![address_a],
		Amount::from_sat(1_000_000),
	)
	.await;
	node_a.sync_wallets().unwrap();

	let description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("test")).unwrap());
	let invoice = node_b.bolt11_payment().receive(1_000_000, &description.clone().into(), 3600);
	let invoice = invoice.unwrap();
	let node_b_id = node_b.node_id();
	let node_b_addr = node_b.listening_addresses().unwrap().first().unwrap().clone();
	let btc_address = node_b.onchain_payment().new_address().unwrap();

	node_a.stop().unwrap();

	let payment_id = PaymentId([0; 32]);
	let preimage = PaymentPreimage([0; 32]);
	let user_channel_id = ldk_node::UserChannelId(0);

	// On-chain.
	assert_eq!(
		node_a.onchain_payment().send_to_address(&btc_address, 10_000, None),
		Err(NodeError::NotRunning)
	);
	assert_eq!(
		node_a.onchain_payment().send_all_to_address(&btc_address, true, None),
		Err(NodeError::NotRunning)
	);
	assert_eq!(node_a.onchain_payment().bump_fee_rbf(payment_id, None), Err(NodeError::NotRunning));

	// Channels.
	assert_eq!(
		node_a.open_channel(node_b_id, node_b_addr.clone(), 100_000, None, None, None),
		Err(NodeError::NotRunning)
	);
	assert_eq!(
		node_a.splice_in(&user_channel_id, node_b_id, 10_000, None),
		Err(NodeError::NotRunning)
	);
	assert_eq!(
		node_a.splice_out(&user_channel_id, node_b_id, &btc_address, 10_000, None),
		Err(NodeError::NotRunning)
	);
	assert_eq!(
		node_a.splice_out_max(&user_channel_id, node_b_id, &btc_address, None),
		Err(NodeError::NotRunning)
	);
	assert_eq!(
		node_a.bump_channel_funding_fee(&user_channel_id, node_b_id, None),
		Err(NodeError::NotRunning)
	);
	assert_eq!(node_a.close_channel(&user_channel_id, node_b_id), Err(NodeError::NotRunning));
	assert_eq!(
		node_a.force_close_channel(&user_channel_id, node_b_id, None),
		Err(NodeError::NotRunning)
	);
	assert_eq!(
		node_a.update_channel_config(&user_channel_id, node_b_id, Default::default()),
		Err(NodeError::NotRunning)
	);
	assert_eq!(node_a.connect(node_b_id, node_b_addr.clone(), false), Err(NodeError::NotRunning));
	assert_eq!(node_a.sync_wallets(), Err(NodeError::NotRunning));

	// Payments.
	assert_eq!(node_a.bolt11_payment().send(&invoice, None), Err(NodeError::NotRunning));
	assert_eq!(
		node_a.bolt11_payment().claim_for_id(payment_id, preimage),
		Err(NodeError::NotRunning)
	);
	assert_eq!(node_a.bolt11_payment().fail_for_id(payment_id), Err(NodeError::NotRunning));
	assert_eq!(
		node_a.bolt11_payment().receive_via_jit_channel(1_000_000, &description.into(), 3600),
		Err(NodeError::NotRunning)
	);
	assert_eq!(
		node_a.bolt12_payment().initiate_refund(1_000, 3600, None, None, None).map(|_| ()),
		Err(NodeError::NotRunning)
	);
	assert_eq!(
		node_a.spontaneous_payment().send(1_000, node_b_id, None),
		Err(NodeError::NotRunning)
	);

	// Liquidity.
	assert_eq!(
		node_a.liquidity().add_liquidity_source(node_b_id, node_b_addr, None, false),
		Err(NodeError::NotRunning)
	);

	// The node is fully functional again after a restart.
	node_a.start().unwrap();
	node_a.sync_wallets().unwrap();
	assert!(node_a.onchain_payment().send_to_address(&btc_address, 10_000, None).is_ok());

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn drop_in_async_context() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let config = random_config();
	let node = setup_node(&chain_source, config);
	node.stop().unwrap();
}

/// The LSPS2 service only opens a JIT channel if the client's `to_self_delay` stays within the
/// `max_client_to_self_delay` agreed upon in the selected opening fee parameters. The client uses
/// LDK's default of `BREAKDOWN_TIMEOUT`, so a limit one block below it aborts the open, while a
/// limit equal to it lets the open go through.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_service_enforces_max_client_to_self_delay() {
	do_lsps2_service_enforces_max_client_to_self_delay(BREAKDOWN_TIMEOUT as u32 - 1, false).await;
	do_lsps2_service_enforces_max_client_to_self_delay(BREAKDOWN_TIMEOUT as u32, true).await;
}

async fn do_lsps2_service_enforces_max_client_to_self_delay(
	max_client_to_self_delay: u32, expect_open: bool,
) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm: 10_000,
		channel_over_provisioning_ppm: 100_000,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 1_000,
		max_client_to_self_delay,
		client_trusts_lsp: false,
		disable_client_reserve: false,
	};

	let service_config = random_config();
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	service_builder.enable_liquidity_provider(Some(lsps2_service_config), None, false);
	let service_node = service_builder.build(service_config.node_entropy.into()).unwrap();
	service_node.start().unwrap();

	let service_node_id = service_node.node_id();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	let client_config = random_config();
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(service_node_id, service_addr, None, false);
	let client_node = client_builder.build(client_config.node_entropy.into()).unwrap();
	client_node.start().unwrap();

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer_node = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer_node.start().unwrap();

	let service_addr = service_node.onchain_payment().new_address().unwrap();
	let payer_addr = payer_node.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![service_addr, payer_addr],
		Amount::from_sat(10_000_000),
	)
	.await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();

	open_channel(&payer_node, &service_node, 5_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	expect_channel_ready_event!(payer_node, service_node.node_id());
	expect_channel_ready_event!(service_node, payer_node.node_id());

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(100_000_000, &invoice_description.into(), 1024)
		.unwrap();
	payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();

	if expect_open {
		expect_channel_pending_event!(service_node, client_node.node_id());
		expect_channel_pending_event!(client_node, service_node.node_id());
	} else {
		// The client's `accept_channel` exceeds our `to_self_delay` limit, so the channel is
		// closed before it is ever funded.
		expect_event!(service_node, ChannelClosed);
		expect_event!(client_node, ChannelClosed);
		assert!(service_node
			.list_channels()
			.iter()
			.all(|c| c.counterparty.node_id != client_node.node_id()));
		assert!(client_node.list_channels().is_empty());
	}

	service_node.stop().unwrap();
	client_node.stop().unwrap();
	payer_node.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_client_trusts_lsp() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();

	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	// Setup three nodes: service, client, and payer
	let channel_opening_fee_ppm = 10_000;
	let channel_over_provisioning_ppm = 100_000;
	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm,
		channel_over_provisioning_ppm,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 0,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: true,
		disable_client_reserve: false,
	};

	let service_config = random_config();
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	service_builder.enable_liquidity_provider(Some(lsps2_service_config), None, false);
	let service_node = service_builder.build(service_config.node_entropy.into()).unwrap();
	service_node.start().unwrap();
	let service_node_id = service_node.node_id();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	let mut client_config = random_config();
	client_config.node_config.manually_handle_unknown_bolt11_payments = true;
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(service_node_id, service_addr.clone(), None, true);
	let client_node = client_builder.build(client_config.node_entropy.into()).unwrap();
	client_node.start().unwrap();
	let client_node_id = client_node.node_id();

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer_node = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer_node.start().unwrap();

	let service_addr_onchain = service_node.onchain_payment().new_address().unwrap();
	let client_addr_onchain = client_node.onchain_payment().new_address().unwrap();
	let payer_addr_onchain = payer_node.onchain_payment().new_address().unwrap();

	let premine_amount_sat = 10_000_000;

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![service_addr_onchain, client_addr_onchain, payer_addr_onchain],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	println!("Premine complete!");
	// Open a channel payer -> service that will allow paying the JIT invoice
	open_channel(&payer_node, &service_node, 5_000_000, false, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	expect_channel_ready_event!(payer_node, service_node.node_id());
	expect_channel_ready_event!(service_node, payer_node.node_id());

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_amount_msat = 100_000_000;

	println!("Generating JIT invoice!");
	let manual_preimage = PaymentPreimage([42u8; 32]);
	let manual_payment_hash: PaymentHash = manual_preimage.into();
	let res = client_node
		.bolt11_payment()
		.receive_via_jit_channel_for_hash(
			jit_amount_msat,
			&invoice_description.into(),
			1024,
			manual_payment_hash,
		)
		.unwrap();

	// Have the payer_node pay the invoice, therby triggering channel open service_node -> client_node.
	println!("Paying JIT invoice!");
	let payer_payment_id = payer_node.bolt11_payment().send(&res, None).unwrap();
	println!("Payment ID: {:?}", payer_payment_id);
	let funding_txo = expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());

	// Check the funding transaction hasn't been broadcasted yet and nodes aren't seeing it.
	println!("Try to find funding tx... It won't be found yet, as the client has not claimed it.");
	tokio::time::sleep(std::time::Duration::from_secs(3)).await;
	let mempool = bitcoind.client.get_raw_mempool().unwrap().into_model().unwrap();
	let funding_tx_found = mempool.0.iter().any(|txid| *txid == funding_txo.txid);
	assert!(!funding_tx_found, "Funding transaction should NOT be broadcast yet");

	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	assert_eq!(
		client_node
			.list_channels()
			.iter()
			.find(|c| c.counterparty.node_id == service_node_id)
			.unwrap()
			.confirmations,
		Some(0)
	);
	assert_eq!(
		service_node
			.list_channels()
			.iter()
			.find(|c| c.counterparty.node_id == client_node_id)
			.unwrap()
			.confirmations,
		Some(0)
	);

	// Now claim the JIT payment, which should release the funding transaction
	let service_fee_msat = (jit_amount_msat * channel_opening_fee_ppm as u64) / 1_000_000;
	let expected_received_amount_msat = jit_amount_msat - service_fee_msat;

	let (client_payment_id, _) = expect_payment_claimable_event!(
		client_node,
		manual_payment_hash,
		expected_received_amount_msat
	);

	client_node.bolt11_payment().claim_for_id(client_payment_id, manual_preimage).unwrap();

	expect_payment_successful_event!(payer_node, payer_payment_id, None);

	let received_payment_id =
		expect_payment_received_event!(client_node, expected_received_amount_msat);
	assert_eq!(received_payment_id, client_payment_id);

	// Check the nodes pick up on the confirmed funding tx now.
	wait_for_tx(&electrsd.client, funding_txo.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	assert_eq!(
		client_node
			.list_channels()
			.iter()
			.find(|c| c.counterparty.node_id == service_node_id)
			.unwrap()
			.confirmations,
		Some(6)
	);
	assert_eq!(
		service_node
			.list_channels()
			.iter()
			.find(|c| c.counterparty.node_id == client_node_id)
			.unwrap()
			.confirmations,
		Some(6)
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_lsp_trusts_client_but_client_does_not_claim() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();

	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	// Setup three nodes: service, client, and payer
	let channel_opening_fee_ppm = 10_000;
	let channel_over_provisioning_ppm = 100_000;
	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm,
		channel_over_provisioning_ppm,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 0,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: false,
		disable_client_reserve: false,
	};

	let service_config = random_config();
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	service_builder.enable_liquidity_provider(Some(lsps2_service_config), None, false);
	let service_node = service_builder.build(service_config.node_entropy.into()).unwrap();
	service_node.start().unwrap();

	let service_node_id = service_node.node_id();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	let mut client_config = random_config();
	client_config.node_config.manually_handle_unknown_bolt11_payments = true;
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(service_node_id, service_addr.clone(), None, true);
	let client_node = client_builder.build(client_config.node_entropy.into()).unwrap();
	client_node.start().unwrap();

	let client_node_id = client_node.node_id();

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer_node = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer_node.start().unwrap();

	let service_addr_onchain = service_node.onchain_payment().new_address().unwrap();
	let client_addr_onchain = client_node.onchain_payment().new_address().unwrap();
	let payer_addr_onchain = payer_node.onchain_payment().new_address().unwrap();

	let premine_amount_sat = 10_000_000;

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![service_addr_onchain, client_addr_onchain, payer_addr_onchain],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	println!("Premine complete!");
	// Open a channel payer -> service that will allow paying the JIT invoice
	open_channel(&payer_node, &service_node, 5_000_000, false, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	expect_channel_ready_event!(payer_node, service_node.node_id());
	expect_channel_ready_event!(service_node, payer_node.node_id());

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_amount_msat = 100_000_000;

	println!("Generating JIT invoice!");
	let manual_preimage = PaymentPreimage([42u8; 32]);
	let manual_payment_hash: PaymentHash = manual_preimage.into();
	let res = client_node
		.bolt11_payment()
		.receive_via_jit_channel_for_hash(
			jit_amount_msat,
			&invoice_description.into(),
			1024,
			manual_payment_hash,
		)
		.unwrap();

	// Have the payer_node pay the invoice, therby triggering channel open service_node -> client_node.
	println!("Paying JIT invoice!");
	let _payment_id = payer_node.bolt11_payment().send(&res, None).unwrap();
	let funding_txo = expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());
	println!("Waiting for funding transaction to be broadcast...");

	// Check the nodes pick up on the confirmed funding tx now.
	wait_for_tx(&electrsd.client, funding_txo.txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	assert_eq!(
		client_node
			.list_channels()
			.iter()
			.find(|c| c.counterparty.node_id == service_node_id)
			.unwrap()
			.confirmations,
		Some(6)
	);
	assert_eq!(
		service_node
			.list_channels()
			.iter()
			.find(|c| c.counterparty.node_id == client_node_id)
			.unwrap()
			.confirmations,
		Some(6)
	);
}

/// Sets up an LSPS2 service around `service_store`, a client of it, and a payer with a channel to
/// the service. The service's on-chain wallet is funded with the given amount, and the client
/// accepts the service's channels without confirmations if `client_trusts_0conf` is set.
async fn setup_lsps2_nodes<S: PaginatedKVStore + Send + Sync + 'static>(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, service_store: S, service_funds_sat: u64,
	client_trusts_0conf: bool,
) -> (TestNode, TestNode, TestNode) {
	let (service_node, client_node, payer_node, _) = setup_lsps2_nodes_with_client_config(
		bitcoind,
		electrsd,
		service_store,
		service_funds_sat,
		client_trusts_0conf,
	)
	.await;
	(service_node, client_node, payer_node)
}

async fn setup_lsps2_nodes_with_client_config<S: PaginatedKVStore + Send + Sync + 'static>(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, service_store: S, service_funds_sat: u64,
	client_trusts_0conf: bool,
) -> (TestNode, TestNode, TestNode, TestConfig) {
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm: 10_000,
		channel_over_provisioning_ppm: 100_000,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 0,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: false,
		disable_client_reserve: false,
	};

	let service_config = random_config();
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	service_builder.enable_liquidity_provider(Some(lsps2_service_config), None, false);
	let service_node = service_builder
		.build_with_store(service_config.node_entropy.into(), service_store)
		.unwrap();
	service_node.start().unwrap();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	let client_config = random_config();
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(
		service_node.node_id(),
		service_addr,
		None,
		client_trusts_0conf,
	);
	let client_node = client_builder.build(client_config.node_entropy.into()).unwrap();
	client_node.start().unwrap();

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer_node = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer_node.start().unwrap();

	premine_blocks(&bitcoind.client, &electrsd.client).await;
	for (node, funds_sat) in
		[(&service_node, service_funds_sat), (&client_node, 10_000_000), (&payer_node, 10_000_000)]
	{
		let addr = node.onchain_payment().new_address().unwrap();
		distribute_funds_unconfirmed(
			&bitcoind.client,
			&electrsd.client,
			vec![addr],
			Amount::from_sat(funds_sat),
		)
		.await;
	}
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();

	open_channel(&payer_node, &service_node, 5_000_000, false, electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	expect_channel_ready_event!(payer_node, service_node.node_id());
	expect_channel_ready_event!(service_node, payer_node.node_id());

	(service_node, client_node, payer_node, client_config)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_service_prunes_closed_channel_state() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let service_store = TestSyncStore::new(random_config().node_config.storage_dir_path.into());
	let (service_node, client_node, payer_node) =
		setup_lsps2_nodes(&bitcoind, &electrsd, service_store.clone(), 10_000_000, true).await;

	let list_lsps2_peer_states = || async {
		KVStore::list(&service_store, "lightning_liquidity_state", "lsps2_service").await.unwrap()
	};

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_amount_msat = 100_000_000;
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(jit_amount_msat, &invoice_description.into(), 1024)
		.unwrap();

	let payer_payment_id = payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_event!(service_node, PaymentForwarded);
	expect_channel_pending_event!(client_node, service_node.node_id());
	let client_user_channel_id = expect_channel_ready_event!(client_node, service_node.node_id());
	expect_payment_successful_event!(payer_node, payer_payment_id, None);
	expect_payment_received_event!(client_node, jit_amount_msat * 99 / 100);

	assert_eq!(list_lsps2_peer_states().await, vec![client_node.node_id().to_string()]);

	// The client may still be persisting the monitor updates for the claim it just made, and LDK
	// won't begin a cooperative shutdown while one is in flight.
	tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
		while client_node.close_channel(&client_user_channel_id, service_node.node_id()).is_err() {
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("the client should be able to close the channel");
	expect_event!(client_node, ChannelClosed);
	expect_event!(service_node, ChannelClosed);

	// The service drops the client's state once it holds no channel anymore, which happens in the
	// background.
	tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
		while !list_lsps2_peer_states().await.is_empty() {
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("the service should prune the state of the closed JIT channel");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_service_fails_payment_if_it_cannot_open_channel() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	// The service can cover the Anchor reserve for the payer's channel, but not the JIT channel.
	let service_store = TestSyncStore::new(random_config().node_config.storage_dir_path.into());
	let (service_node, client_node, payer_node) =
		setup_lsps2_nodes(&bitcoind, &electrsd, service_store, 60_000, true).await;

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_amount_msat = 100_000_000;
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(jit_amount_msat, &invoice_description.into(), 1024)
		.unwrap();

	payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_event!(payer_node, PaymentFailed);

	// Once the service can open the channel, a retry of the payment succeeds.
	let service_addr = service_node.onchain_payment().new_address().unwrap();
	distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![service_addr],
		Amount::from_sat(10_000_000),
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	service_node.sync_wallets().unwrap();

	let payer_payment_id = payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_event!(service_node, PaymentForwarded);
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());
	expect_payment_successful_event!(payer_node, payer_payment_id, None);
	expect_payment_received_event!(client_node, jit_amount_msat * 99 / 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_service_fails_payment_if_client_is_disconnected() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let service_store = TestSyncStore::new(random_config().node_config.storage_dir_path.into());
	let (service_node, client_node, payer_node) =
		setup_lsps2_nodes(&bitcoind, &electrsd, service_store, 10_000_000, true).await;

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_amount_msat = 100_000_000;
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(jit_amount_msat, &invoice_description.into(), 1024)
		.unwrap();

	client_node.stop().unwrap();
	tokio::time::timeout(Duration::from_secs(common::INTEROP_TIMEOUT_SECS), async {
		while service_node
			.list_peers()
			.iter()
			.any(|p| p.node_id == client_node.node_id() && p.is_connected)
		{
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("the service should notice the client disconnecting");

	payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_event!(payer_node, PaymentFailed);

	// Once the client is reachable again, a retry of the payment succeeds.
	client_node.start().unwrap();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();
	client_node.connect(service_node.node_id(), service_addr, false).unwrap();

	let payer_payment_id = payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_event!(service_node, PaymentForwarded);
	expect_channel_pending_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());
	expect_payment_successful_event!(payer_node, payer_payment_id, None);
	expect_payment_received_event!(client_node, jit_amount_msat * 99 / 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_client_receives_jit_payment_before_discovering_lsp() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let service_store = TestSyncStore::new(random_config().node_config.storage_dir_path.into());
	let (service_node, client_node, payer_node, client_config) =
		setup_lsps2_nodes_with_client_config(&bitcoind, &electrsd, service_store, 10_000_000, true)
			.await;
	let service_node_id = service_node.node_id();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();
	let client_node_id = client_node.node_id();
	let client_addr = client_node.listening_addresses().unwrap().first().unwrap().clone();

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_amount_msat = 100_000_000;
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(jit_amount_msat, &invoice_description.clone().into(), 1024)
		.unwrap();

	// Restart the client while the service is down, so that it cannot learn which protocols its
	// LSP supports.
	client_node.stop().unwrap();
	drop(client_node);
	service_node.stop().unwrap();

	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());
	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url, Some(sync_config));
	client_builder.add_liquidity_source(service_node_id, service_addr.clone(), None, true);
	let client_node = client_builder.build(client_config.node_entropy.into()).unwrap();
	client_node.start().unwrap();

	// Protocol discovery is retried with a growing delay, first after 5 and then after another
	// 10 seconds. Bring the service back right after the first retry failed, so that the payment
	// below reaches the client before the second one.
	tokio::time::sleep(Duration::from_secs(6)).await;
	service_node.start().unwrap();
	service_node.connect(client_node_id, client_addr, false).unwrap();
	payer_node.connect(service_node_id, service_addr, false).unwrap();
	wait_for_channel_ready_to_send(&payer_node, &service_node, jit_amount_msat).await;

	let payer_payment_id = payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_channel_pending_event!(client_node, service_node.node_id());

	// Requesting another JIT channel only fails this way while the client doesn't know of any LSP
	// supporting LSPS2, i.e., the channel above was accepted before discovery succeeded.
	assert_eq!(
		client_node.bolt11_payment().receive_via_jit_channel(
			jit_amount_msat,
			&invoice_description.into(),
			1024
		),
		Err(NodeError::LiquiditySourceUnavailable)
	);

	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_event!(service_node, PaymentForwarded);
	expect_channel_ready_event!(client_node, service_node.node_id());
	expect_payment_successful_event!(payer_node, payer_payment_id, None);
	expect_payment_received_event!(client_node, jit_amount_msat * 99 / 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_service_fails_payment_if_channel_closes_before_ready() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	// The client doesn't trust the service's unconfirmed channels, leaving the JIT channel pending
	// until its funding confirms.
	let service_store = TestSyncStore::new(random_config().node_config.storage_dir_path.into());
	let (service_node, client_node, payer_node) =
		setup_lsps2_nodes(&bitcoind, &electrsd, service_store, 10_000_000, false).await;

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap());
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(100_000_000, &invoice_description.into(), 1024)
		.unwrap();

	payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();
	expect_channel_pending_event!(service_node, client_node.node_id());
	expect_channel_pending_event!(client_node, service_node.node_id());

	let client_user_channel_id = client_node.list_channels().first().unwrap().user_channel_id;
	client_node.force_close_channel(&client_user_channel_id, service_node.node_id(), None).unwrap();
	expect_event!(client_node, ChannelClosed);
	expect_event!(service_node, ChannelClosed);
	expect_event!(payer_node, PaymentFailed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn payment_persistence_after_restart() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	// Setup nodes manually so we can restart node_a with the same config
	println!("== Node A ==");
	let mut config_a = random_config();
	config_a.store_type = TestStoreType::Sqlite;

	let num_payments = 200;
	let payment_amount_msat = 1_000_000; // 1000 sats per payment

	{
		let node_a = setup_node(&chain_source, config_a.clone());

		println!("\n== Node B ==");
		let config_b = random_config();
		let node_b = setup_node(&chain_source, config_b);

		let addr_a = node_a.onchain_payment().new_address().unwrap();
		let addr_b = node_b.onchain_payment().new_address().unwrap();

		// Premine sufficient funds for a large channel and many payments
		let premine_amount_sat = 10_000_000;
		premine_and_distribute_funds(
			&bitcoind.client,
			&electrsd.client,
			vec![addr_a, addr_b],
			Amount::from_sat(premine_amount_sat),
		)
		.await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();
		assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
		assert_eq!(node_b.list_balances().spendable_onchain_balance_sats, premine_amount_sat);

		// Open a large channel from node_a to node_b
		let channel_amount_sat = 5_000_000;
		open_channel(&node_a, &node_b, channel_amount_sat, true, &electrsd).await;
		generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();
		expect_channel_ready_event!(node_a, node_b.node_id());
		expect_channel_ready_event!(node_b, node_a.node_id());

		// Send 200 payments from node_a to node_b
		println!("\nSending {} payments from A to B...", num_payments);
		let invoice_description =
			Bolt11InvoiceDescription::Direct(Description::new(String::from("test")).unwrap());

		for i in 0..num_payments {
			let invoice = node_b
				.bolt11_payment()
				.receive(payment_amount_msat, &invoice_description.clone().into(), 3600)
				.unwrap();
			let payment_id = node_a.bolt11_payment().send(&invoice, None).unwrap();
			expect_event!(node_a, PaymentSuccessful);
			expect_event!(node_b, PaymentReceived);

			if (i + 1) % 50 == 0 {
				println!("Completed {} payments", i + 1);
			}

			// Verify payment succeeded
			assert_eq!(
				node_a.payment(&payment_id).unwrap().unwrap().status,
				PaymentStatus::Succeeded
			);
		}
		println!("All {} payments completed successfully", num_payments);

		// Verify node_a has 200 outbound Bolt11 payments before shutdown
		let outbound_payments_before = node_a.list_payments_matching(|p| {
			p.direction == PaymentDirection::Outbound
				&& matches!(p.kind, PaymentKind::Bolt11 { .. })
		});
		assert_eq!(outbound_payments_before.len(), num_payments);

		// Shut down both nodes
		println!("\nShutting down nodes...");
		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}

	// Restart node_a with the same config
	println!("\nRestarting node A...");
	let restarted_node_a = setup_node(&chain_source, config_a);

	// Assert all 200 payments are still in the store
	let outbound_payments_after = restarted_node_a.list_payments_matching(|p| {
		p.direction == PaymentDirection::Outbound && matches!(p.kind, PaymentKind::Bolt11 { .. })
	});
	assert_eq!(
		outbound_payments_after.len(),
		num_payments,
		"Expected {} payments after restart, found {}",
		num_payments,
		outbound_payments_after.len()
	);

	// Verify all payments have the correct status
	for payment in &outbound_payments_after {
		assert_eq!(
			payment.status,
			PaymentStatus::Succeeded,
			"Payment {:?} has unexpected status {:?}",
			payment.id,
			payment.status
		);
		assert_eq!(payment.amount_msat, Some(payment_amount_msat));
	}

	println!(
		"Successfully verified {} payments persisted after restart",
		outbound_payments_after.len()
	);

	restarted_node_a.stop().unwrap();
}

enum OldLdkVersion {
	V0_6_2,
	V0_7_0,
}

async fn build_0_6_2_node(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, storage_path: String, esplora_url: String,
	seed_bytes: [u8; 64],
) -> (u64, bitcoin::secp256k1::PublicKey, Txid) {
	let mut builder_old = ldk_node_062::Builder::new();
	builder_old.set_network(bitcoin::Network::Regtest);
	builder_old.set_storage_dir_path(storage_path);
	builder_old.set_entropy_seed_bytes(seed_bytes);
	builder_old.set_chain_source_esplora(esplora_url, None);
	let node_old = builder_old.build().unwrap();

	node_old.start().unwrap();
	let addr_old = node_old.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_old],
		Amount::from_sat(100_000),
	)
	.await;
	node_old.sync_wallets().unwrap();

	// Pay ourselves so the upgraded node holds funds on both the external and internal keychains.
	let self_addr = node_old.onchain_payment().new_address().unwrap();
	let self_send_txid =
		node_old.onchain_payment().send_to_address(&self_addr, 50_000, None).unwrap();
	wait_for_tx(&electrsd.client, self_send_txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_old.sync_wallets().unwrap();

	let balance = node_old.list_balances().spendable_onchain_balance_sats;
	assert!(balance > 0);
	let node_id = node_old.node_id();

	// Workaround necessary as v0.6.2's runtime wasn't dropsafe in a tokio context.
	tokio::task::block_in_place(move || {
		node_old.stop().unwrap();
		drop(node_old);
	});

	(balance, node_id, self_send_txid)
}

async fn build_0_7_0_node(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, esplora_url: String, seed_bytes: [u8; 64],
	config: &TestConfig,
) -> (u64, bitcoin::secp256k1::PublicKey, Txid) {
	let mut builder_old = ldk_node_070::Builder::new();
	builder_old.set_network(bitcoin::Network::Regtest);
	builder_old.set_storage_dir_path(config.node_config.storage_dir_path.clone());
	builder_old.set_entropy_seed_bytes(seed_bytes);
	builder_old.set_chain_source_esplora(esplora_url, None);
	let node_old = match config.store_type {
		#[cfg(feature = "storage-filesystem")]
		TestStoreType::FilesystemStore => builder_old.build_with_fs_store().unwrap(),
		#[cfg(feature = "storage-sqlite")]
		TestStoreType::Sqlite => builder_old.build().unwrap(),
		TestStoreType::TestSyncStore => panic!("TestSyncStore not supported in v0.7.0 builder"),
	};

	node_old.start().unwrap();
	let addr_old = node_old.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_old],
		Amount::from_sat(100_000),
	)
	.await;
	node_old.sync_wallets().unwrap();

	// Pay ourselves so the upgraded node holds funds on both the external and internal keychains.
	let self_addr = node_old.onchain_payment().new_address().unwrap();
	let self_send_txid =
		node_old.onchain_payment().send_to_address(&self_addr, 50_000, None).unwrap();
	wait_for_tx(&electrsd.client, self_send_txid).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_old.sync_wallets().unwrap();

	let balance = node_old.list_balances().spendable_onchain_balance_sats;
	assert!(balance > 0);
	let node_id = node_old.node_id();

	node_old.stop().unwrap();

	(balance, node_id, self_send_txid)
}

async fn do_persistence_backwards_compatibility(version: OldLdkVersion) {
	let (bitcoind, electrsd) = common::setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let storage_path = common::random_storage_path().to_str().unwrap().to_owned();
	let seed_bytes = [42u8; 64];

	let (old_balance, old_node_id, self_send_txid) = match version {
		OldLdkVersion::V0_6_2 => {
			build_0_6_2_node(
				&bitcoind,
				&electrsd,
				storage_path.clone(),
				esplora_url.clone(),
				seed_bytes,
			)
			.await
		},
		OldLdkVersion::V0_7_0 => {
			let mut config = TestConfig::default();
			config.store_type = TestStoreType::Sqlite;
			config.node_config.storage_dir_path = storage_path.clone();
			build_0_7_0_node(&bitcoind, &electrsd, esplora_url.clone(), seed_bytes, &config).await
		},
	};

	// Now ensure we can still reinit from the same backend.
	#[cfg(feature = "uniffi")]
	let builder_new = Builder::new();
	#[cfg(not(feature = "uniffi"))]
	let mut builder_new = Builder::new();
	builder_new.set_network(bitcoin::Network::Regtest);
	builder_new.set_storage_dir_path(storage_path);
	builder_new.set_chain_source_esplora(esplora_url, None);

	#[cfg(feature = "uniffi")]
	let node_entropy = NodeEntropy::from_seed_bytes(seed_bytes.to_vec()).unwrap();
	#[cfg(not(feature = "uniffi"))]
	let node_entropy = NodeEntropy::from_seed_bytes(seed_bytes);
	let node_new = builder_new.build(node_entropy.into()).unwrap();

	node_new.start().unwrap();
	node_new.sync_wallets().unwrap();

	let new_balance = node_new.list_balances().spendable_onchain_balance_sats;
	let new_node_id = node_new.node_id();

	assert_eq!(old_node_id, new_node_id);
	assert_eq!(old_balance, new_balance);

	// Spending both outputs of the self-payment requires signing for both keychains with the
	// keys derived by the upgraded node.
	let sweep_addr = bitcoind.client.new_address().unwrap();
	let sweep_txid =
		node_new.onchain_payment().send_all_to_address(&sweep_addr, false, None).unwrap();
	wait_for_tx(&electrsd.client, sweep_txid).await;
	let sweep_tx = electrsd.client.transaction_get(&sweep_txid).unwrap();
	let mut spent_vouts: Vec<u32> = sweep_tx
		.input
		.iter()
		.map(|input| {
			assert_eq!(input.previous_output.txid, self_send_txid);
			input.previous_output.vout
		})
		.collect();
	spent_vouts.sort();
	assert_eq!(spent_vouts, vec![0, 1]);

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_new.sync_wallets().unwrap();
	assert_eq!(node_new.list_balances().total_onchain_balance_sats, 0);

	node_new.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn persistence_backwards_compatibility() {
	do_persistence_backwards_compatibility(OldLdkVersion::V0_6_2).await;
	do_persistence_backwards_compatibility(OldLdkVersion::V0_7_0).await;
}

#[cfg(feature = "storage-filesystem")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn fs_store_persistence_backwards_compatibility() {
	let (bitcoind, electrsd) = common::setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let storage_path = common::random_storage_path().to_str().unwrap().to_owned();
	let seed_bytes = [42u8; 64];

	// Build a node using v0.7.0's build_with_fs_store (FilesystemStore v1).
	let mut config = TestConfig::default();
	config.node_config.storage_dir_path = storage_path.clone();
	config.store_type = TestStoreType::FilesystemStore;
	let (old_balance, old_node_id, _) =
		build_0_7_0_node(&bitcoind, &electrsd, esplora_url.clone(), seed_bytes, &config).await;

	// Now reopen with current code's build_with_fs_store, which should
	// auto-migrate from FilesystemStore v1 to FilesystemStoreV2.
	#[cfg(feature = "uniffi")]
	let builder_new = Builder::new();
	#[cfg(not(feature = "uniffi"))]
	let mut builder_new = Builder::new();
	builder_new.set_network(bitcoin::Network::Regtest);
	builder_new.set_storage_dir_path(storage_path);
	builder_new.set_chain_source_esplora(esplora_url, None);

	#[cfg(feature = "uniffi")]
	let node_entropy = NodeEntropy::from_seed_bytes(seed_bytes.to_vec()).unwrap();
	#[cfg(not(feature = "uniffi"))]
	let node_entropy = NodeEntropy::from_seed_bytes(seed_bytes);
	let node_new = builder_new.build_with_fs_store(node_entropy.into()).unwrap();

	node_new.start().unwrap();
	node_new.sync_wallets().unwrap();

	let new_balance = node_new.list_balances().spendable_onchain_balance_sats;
	let new_node_id = node_new.node_id();

	assert_eq!(old_node_id, new_node_id);
	assert_eq!(old_balance, new_balance);

	node_new.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_fee_bump_rbf_twice_before_sync() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a.clone(), addr_b],
		Amount::from_sat(500_000),
	)
	.await;
	node_b.sync_wallets().unwrap();
	let txid = node_b.onchain_payment().send_to_address(&addr_a, 100_000, None).unwrap();
	wait_for_tx(&electrsd.client, txid).await;
	node_b.sync_wallets().unwrap();
	let payment_id = PaymentId(txid.to_byte_array());
	let first_fee = node_b.payment(&payment_id).unwrap().unwrap().fee_paid_msat.unwrap();

	let first_replacement = node_b.onchain_payment().bump_fee_rbf(payment_id, None).unwrap();
	let second_replacement = node_b.onchain_payment().bump_fee_rbf(payment_id, None).unwrap();
	assert_ne!(first_replacement, second_replacement);
	let payment = node_b.payment(&payment_id).unwrap().unwrap();
	assert!(payment.fee_paid_msat.unwrap() > first_fee);
	assert!(
		matches!(payment.kind, PaymentKind::Onchain { txid, .. } if txid == second_replacement)
	);
	wait_for_tx(&electrsd.client, second_replacement).await;
	node_b.sync_wallets().unwrap();
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_b.sync_wallets().unwrap();
	assert_eq!(node_b.payment(&payment_id).unwrap().unwrap().status, PaymentStatus::Succeeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_fee_bump_rbf() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	// Fund both nodes
	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();

	let premine_amount_sat = 500_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a.clone(), addr_b.clone()],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Send a transaction from node_b to node_a that we'll later bump
	let amount_to_send_sats = 100_000;
	let txid =
		node_b.onchain_payment().send_to_address(&addr_a, amount_to_send_sats, None).unwrap();
	let payment_id = PaymentId(txid.to_byte_array());
	let original_payment = node_b
		.payment(&payment_id)
		.expect("payment lookup must succeed")
		.expect("outbound payment must be recorded before wallet sync");
	let original_fee = original_payment.fee_paid_msat.unwrap();

	wait_for_tx(&electrsd.client, txid).await;
	// Give the chain source time to index the unconfirmed transaction before syncing.
	// Without this, Esplora may not yet have the tx, causing sync to miss it and
	// leaving the BDK wallet graph empty.
	tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	node_a.sync_wallets().unwrap();

	// Non-existent payment id
	let fake_txid =
		Txid::from_str("0000000000000000000000000000000000000000000000000000000000000000").unwrap();
	let invalid_payment_id = PaymentId(fake_txid.to_byte_array());
	assert_eq!(
		Err(NodeError::InvalidPaymentId),
		node_b.onchain_payment().bump_fee_rbf(invalid_payment_id, None)
	);

	// Bump an inbound payment
	assert_eq!(
		Err(NodeError::InvalidPaymentId),
		node_a.onchain_payment().bump_fee_rbf(payment_id, None)
	);

	// Successful fee bump
	let new_txid = node_b.onchain_payment().bump_fee_rbf(payment_id, None).unwrap();
	wait_for_tx(&electrsd.client, new_txid).await;
	// Give the chain source time to index the unconfirmed transaction before syncing.
	// Without this, Esplora may not yet have the tx, causing sync to miss it and
	// leaving the BDK wallet graph empty.
	tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Verify fee increased and txid updated for node_b
	let new_payment = node_b.payment(&payment_id).unwrap().unwrap();
	assert!(
		new_payment.fee_paid_msat > Some(original_fee),
		"Fee should increase after RBF bump. Original: {}, New: {}",
		original_fee,
		new_payment.fee_paid_msat.unwrap()
	);
	match &new_payment.kind {
		PaymentKind::Onchain { txid, .. } => {
			assert_eq!(
				*txid, new_txid,
				"node_b payment txid should be updated to the replacement txid"
			);
		},
		_ => panic!("Unexpected payment kind"),
	}

	// Multiple consecutive bumps
	let second_bump_txid = node_b.onchain_payment().bump_fee_rbf(payment_id, None).unwrap();
	wait_for_tx(&electrsd.client, second_bump_txid).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// Verify second bump payment exists and txid updated for node_b
	let second_payment = node_b.payment(&payment_id).unwrap().unwrap();
	assert!(
		second_payment.fee_paid_msat > new_payment.fee_paid_msat,
		"Second bump should have higher fee than first bump"
	);
	match &second_payment.kind {
		PaymentKind::Onchain { txid, .. } => {
			assert_eq!(
				*txid, second_bump_txid,
				"node_b payment txid should be updated to the second replacement txid"
			);
		},
		_ => panic!("Unexpected payment kind"),
	}

	// Confirm the transaction and try to bump again (should fail)
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	assert_eq!(
		Err(NodeError::InvalidPaymentId),
		node_b.onchain_payment().bump_fee_rbf(payment_id, None)
	);

	// Verify final payment is confirmed
	let final_payment = node_b.payment(&payment_id).unwrap().unwrap();
	assert_eq!(final_payment.status, PaymentStatus::Succeeded);
	match final_payment.kind {
		PaymentKind::Onchain { status, .. } => {
			assert!(matches!(status, ConfirmationStatus::Confirmed { .. }));
		},
		_ => panic!("Unexpected payment kind"),
	}

	// Verify node A received the funds correctly
	let node_a_received_payment = node_a.list_payments_matching(|p| {
		p.id == payment_id && matches!(p.kind, PaymentKind::Onchain { .. })
	});

	assert_eq!(node_a_received_payment.len(), 1);
	match &node_a_received_payment[0].kind {
		PaymentKind::Onchain { txid: inbound_txid, .. } => {
			assert_eq!(
				*inbound_txid, second_bump_txid,
				"node_a inbound payment txid should be updated to the second replacement txid"
			);
		},
		_ => panic!("Unexpected payment kind"),
	}
	assert_eq!(node_a_received_payment[0].amount_msat, Some(amount_to_send_sats * 1000));
	assert_eq!(node_a_received_payment[0].status, PaymentStatus::Succeeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn onchain_fee_bump_rbf_respects_anchor_reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();

	let premine_amount_sat = 1_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a.clone(), addr_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	open_channel(&node_b, &node_a, 200_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	expect_channel_ready_event!(node_b, node_a.node_id());

	let balances_before = node_b.list_balances();
	let reserve = balances_before.total_anchor_channels_reserve_sats;
	assert!(reserve > 0, "Anchor reserve should be non-zero after channel open");
	let spendable_before = balances_before.spendable_onchain_balance_sats;

	let buffer_sats = 5_000;
	assert!(spendable_before > buffer_sats);
	let amount_to_send_sats = spendable_before - buffer_sats;
	let txid =
		node_b.onchain_payment().send_to_address(&addr_a, amount_to_send_sats, None).unwrap();
	wait_for_tx(&electrsd.client, txid).await;
	tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	node_b.sync_wallets().unwrap();

	let payment_id = PaymentId(txid.to_byte_array());
	let high_fee_rate = bitcoin::FeeRate::from_sat_per_kwu(20_000);
	assert_eq!(
		Err(NodeError::InsufficientFunds),
		node_b.onchain_payment().bump_fee_rbf(payment_id, Some(high_fee_rate.into()))
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn open_channel_with_all_with_anchors() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();

	let premine_amount_sat = 1_000_000;

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a, addr_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, premine_amount_sat);

	let funding_txo = open_channel_with_all(&node_a, &node_b, false, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let _user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let _user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	// After opening a channel with all balance, the remaining on-chain balance should only
	// be the anchor reserve (25k sats by default) plus a small margin for change
	let anchor_reserve_sat = 25_000;
	let remaining_balance = node_a.list_balances().spendable_onchain_balance_sats;
	assert!(
		remaining_balance < anchor_reserve_sat + 500,
		"Remaining balance {remaining_balance} should be close to the anchor reserve {anchor_reserve_sat}"
	);

	// Verify a channel was opened with most of the funds
	let channels = node_a.list_channels();
	assert_eq!(channels.len(), 1);
	let channel = &channels[0];
	assert!(channel.channel_value_sats > premine_amount_sat - anchor_reserve_sat - 500);
	assert_eq!(channel.counterparty.node_id, node_b.node_id());
	assert_eq!(channel.funding_txo.unwrap(), funding_txo);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[derive(Clone, Copy)]
enum OpenChannelVariant {
	Standard,
	Announced,
	ZeroReserve,
	StandardWithAll,
	AnnouncedWithAll,
	ZeroReserveWithAll,
}

impl OpenChannelVariant {
	fn label(&self) -> &'static str {
		match self {
			Self::Standard => "open_channel",
			Self::Announced => "open_announced_channel",
			Self::ZeroReserve => "open_0reserve_channel",
			Self::StandardWithAll => "open_channel_with_all",
			Self::AnnouncedWithAll => "open_announced_channel_with_all",
			Self::ZeroReserveWithAll => "open_0reserve_channel_with_all",
		}
	}
}

fn open_channel_variant(
	variant: OpenChannelVariant, node_a: &Node, node_b: &Node, channel_amount_sats: u64,
) -> Result<(), NodeError> {
	let address = node_b.listening_addresses().unwrap().first().unwrap().clone();
	match variant {
		OpenChannelVariant::Standard => node_a
			.open_channel(node_b.node_id(), address, channel_amount_sats, None, None, None)
			.map(|_| ()),
		OpenChannelVariant::Announced => node_a
			.open_announced_channel(
				node_b.node_id(),
				address,
				channel_amount_sats,
				None,
				None,
				None,
			)
			.map(|_| ()),
		OpenChannelVariant::ZeroReserve => node_a
			.open_0reserve_channel(node_b.node_id(), address, channel_amount_sats, None, None, None)
			.map(|_| ()),
		OpenChannelVariant::StandardWithAll => {
			node_a.open_channel_with_all(node_b.node_id(), address, None, None, None).map(|_| ())
		},
		OpenChannelVariant::AnnouncedWithAll => node_a
			.open_announced_channel_with_all(node_b.node_id(), address, None, None, None)
			.map(|_| ()),
		OpenChannelVariant::ZeroReserveWithAll => node_a
			.open_0reserve_channel_with_all(node_b.node_id(), address, None, None, None)
			.map(|_| ()),
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn open_channel_variants_reserve_funds_for_anchor_peers() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);

	// Each node pair covers one exact-amount and one all-funds variant, as every node holds
	// connections to bitcoind, which only accepts a limited number of HTTP clients.
	let variants = [
		(OpenChannelVariant::Standard, OpenChannelVariant::StandardWithAll),
		(OpenChannelVariant::Announced, OpenChannelVariant::AnnouncedWithAll),
		(OpenChannelVariant::ZeroReserve, OpenChannelVariant::ZeroReserveWithAll),
	];

	let premine_amount_sat = 1_000_000;
	let exact_channel_amount_sat = premine_amount_sat - 10_000;
	let anchor_reserve_sat = 25_000;

	let mut addresses = Vec::new();
	let mut cases = Vec::new();
	for (exact_variant, with_all_variant) in variants {
		let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);
		addresses.push(node_a.onchain_payment().new_address().unwrap());
		addresses.push(node_b.onchain_payment().new_address().unwrap());
		cases.push((exact_variant, with_all_variant, node_a, node_b));
	}

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		addresses,
		Amount::from_sat(premine_amount_sat),
	)
	.await;

	for (_, _, node_a, node_b) in cases.iter() {
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();
		assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
		assert_eq!(node_b.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
	}

	for (exact_variant, _, node_a, node_b) in cases.iter() {
		assert_eq!(
			Err(NodeError::InsufficientFunds),
			open_channel_variant(*exact_variant, node_a, node_b, exact_channel_amount_sat),
			"{} should require funds for the channel amount plus anchor reserve",
			exact_variant.label()
		);
		assert!(node_a.list_channels().is_empty());
		assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, premine_amount_sat);
	}

	let mut opened_with_all_cases = Vec::new();
	for (_, variant, node_a, node_b) in cases {
		open_channel_variant(variant, &node_a, &node_b, 0)
			.unwrap_or_else(|e| panic!("{} failed: {e:?}", variant.label()));

		let funding_txo_a = expect_channel_pending_event!(node_a, node_b.node_id());
		let funding_txo_b = expect_channel_pending_event!(node_b, node_a.node_id());
		assert_eq!(funding_txo_a, funding_txo_b, "{} funding txo mismatch", variant.label());
		wait_for_tx(&electrsd.client, funding_txo_a.txid).await;

		opened_with_all_cases.push((variant, node_a, node_b, funding_txo_a));
	}

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	for (variant, node_a, node_b, funding_txo) in opened_with_all_cases {
		node_a.sync_wallets().unwrap();
		node_b.sync_wallets().unwrap();

		let _user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
		let _user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

		let balances = node_a.list_balances();
		assert_eq!(balances.total_onchain_balance_sats, anchor_reserve_sat - 1);
		assert_eq!(balances.total_anchor_channels_reserve_sats, anchor_reserve_sat - 1);
		assert_eq!(balances.spendable_onchain_balance_sats, 0);

		let channels = node_a.list_channels();
		assert_eq!(channels.len(), 1, "{} should have one channel", variant.label());
		let channel = &channels[0];
		// Also subtract the fees spent to open the channel
		assert_eq!(channel.channel_value_sats, premine_amount_sat - anchor_reserve_sat - 155);
		assert_eq!(channel.counterparty.node_id, node_b.node_id());
		assert!(channel.counterparty.features.supports_anchors_zero_fee_htlc_tx());
		assert!(!channel.counterparty.features.requires_anchors_zero_fee_htlc_tx());
		assert_eq!(channel.funding_txo.unwrap(), funding_txo);
		assert_eq!(channel.reserve_type, Some(ReserveType::Adaptive));

		node_a.stop().unwrap();
		node_b.stop().unwrap();
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn splice_in_with_all_balance() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	let addr_a = node_a.onchain_payment().new_address().unwrap();
	let addr_b = node_b.onchain_payment().new_address().unwrap();

	let premine_amount_sat = 5_000_000;
	let channel_amount_sat = 1_000_000;

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr_a, addr_b],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();
	assert_eq!(node_a.list_balances().spendable_onchain_balance_sats, premine_amount_sat);

	// Open a channel with a fixed amount first
	let funding_txo = open_channel(&node_a, &node_b, channel_amount_sat, false, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let user_channel_id_a = expect_channel_ready_event!(node_a, node_b.node_id());
	let _user_channel_id_b = expect_channel_ready_event!(node_b, node_a.node_id());

	let channels = node_a.list_channels();
	assert_eq!(channels.len(), 1);
	assert_eq!(channels[0].channel_value_sats, channel_amount_sat);
	assert_eq!(channels[0].funding_txo.unwrap(), funding_txo);

	let balance_before_splice = node_a.list_balances().spendable_onchain_balance_sats;
	assert!(balance_before_splice > 0);

	// Splice in with all remaining on-chain funds
	splice_in_with_all(&node_a, &node_b, &user_channel_id_a, &electrsd).await;

	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;

	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	let _user_channel_id_a2 = expect_channel_ready_event!(node_a, node_b.node_id());
	let _user_channel_id_b2 = expect_channel_ready_event!(node_b, node_a.node_id());

	// After splicing with all balance, channel value should be close to the premined amount
	// minus fees and anchor reserve
	let anchor_reserve_sat = 25_000;
	let channels = node_a.list_channels();
	assert_eq!(channels.len(), 1);
	let channel = &channels[0];
	assert!(
		channel.channel_value_sats > premine_amount_sat - anchor_reserve_sat - 1000,
		"Channel value {} should be close to premined amount {} minus anchor reserve {} and fees",
		channel.channel_value_sats,
		premine_amount_sat,
		anchor_reserve_sat,
	);

	// Remaining on-chain balance should be close to just the anchor reserve
	let remaining_balance = node_a.list_balances().spendable_onchain_balance_sats;
	assert!(
		remaining_balance < anchor_reserve_sat + 500,
		"Remaining balance {remaining_balance} should be close to the anchor reserve {anchor_reserve_sat}"
	);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_multi_lsp_picks_cheapest() {
	do_lsps2_multi_lsp_picks_cheapest(false, None).await;
	do_lsps2_multi_lsp_picks_cheapest(true, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_multi_lsp_rejects_fees_above_limit() {
	do_lsps2_multi_lsp_picks_cheapest(false, Some(999_999)).await;
}

async fn do_lsps2_multi_lsp_picks_cheapest(
	reverse_order: bool, max_total_lsp_fee_limit_msat: Option<u64>,
) {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	// Cheap LSP: 10_000 ppm.
	let cheap_opening_fee_ppm = 10_000;
	let cheap_cfg = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm: cheap_opening_fee_ppm,
		channel_over_provisioning_ppm: 100_000,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 10,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: true,
		disable_client_reserve: false,
	};
	let cheap_node_config = random_config();
	setup_builder!(cheap_builder, cheap_node_config.node_config);
	cheap_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	cheap_builder.enable_liquidity_provider(Some(cheap_cfg), None, false);
	let cheap = cheap_builder.build(cheap_node_config.node_entropy.into()).unwrap();
	cheap.start().unwrap();
	let cheap_id = cheap.node_id();
	let cheap_addr = cheap.listening_addresses().unwrap().first().unwrap().clone();

	// Expensive LSP: 20_000 ppm.
	let expensive_cfg = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm: 20_000,
		channel_over_provisioning_ppm: 200_000,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 5,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: true,
		disable_client_reserve: false,
	};
	let expensive_node_config = random_config();
	setup_builder!(expensive_builder, expensive_node_config.node_config);
	expensive_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	expensive_builder.enable_liquidity_provider(Some(expensive_cfg), None, false);
	let expensive = expensive_builder.build(expensive_node_config.node_entropy.into()).unwrap();
	expensive.start().unwrap();
	let expensive_id = expensive.node_id();
	let expensive_addr = expensive.listening_addresses().unwrap().first().unwrap().clone();

	// Client knows both LSPs. Registration order is varied to confirm selection isn't order-based.
	let mut client_config = random_config();
	client_config.node_config.lsps2_max_total_lsp_fee_limit_msat = max_total_lsp_fee_limit_msat;
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	if reverse_order {
		client_builder.add_liquidity_source(expensive_id, expensive_addr, None, true);
		client_builder.add_liquidity_source(cheap_id, cheap_addr, None, true);
	} else {
		client_builder.add_liquidity_source(cheap_id, cheap_addr, None, true);
		client_builder.add_liquidity_source(expensive_id, expensive_addr, None, true);
	}
	let client = client_builder.build(client_config.node_entropy.into()).unwrap();
	client.start().unwrap();

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer.start().unwrap();

	let client_addr = client.listening_addresses().unwrap().first().unwrap().clone();
	payer.connect(client.node_id(), client_addr, false).unwrap();

	let cheap_onchain_addr = cheap.onchain_payment().new_address().unwrap();
	let client_onchain_addr = client.onchain_payment().new_address().unwrap();
	let payer_onchain_addr = payer.onchain_payment().new_address().unwrap();
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![cheap_onchain_addr, client_onchain_addr, payer_onchain_addr],
		Amount::from_sat(10_000_000),
	)
	.await;
	cheap.sync_wallets().unwrap();
	client.sync_wallets().unwrap();
	payer.sync_wallets().unwrap();

	open_channel(&payer, &cheap, 5_000_000, true, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	cheap.sync_wallets().unwrap();
	payer.sync_wallets().unwrap();
	expect_channel_ready_event!(payer, cheap.node_id());
	expect_channel_ready_event!(cheap, payer.node_id());
	while payer.status().latest_node_announcement_broadcast_timestamp.is_none() {
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}
	tokio::time::sleep(std::time::Duration::from_secs(1)).await;

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("asdf")).unwrap()).into();
	let jit_invoice_result =
		client.bolt11_payment().receive_via_jit_channel(100_000_000, &invoice_description, 1024);
	if max_total_lsp_fee_limit_msat.is_some() {
		assert!(matches!(jit_invoice_result, Err(NodeError::LiquidityFeeTooHigh)));
		let offer = client.bolt12_payment().receive(100_000_000, "multi LSP", None, None).unwrap();
		let payment_id = payer.bolt12_payment().send(&offer, None, None, None).unwrap();
		expect_event!(payer, PaymentFailed);
		assert_eq!(payer.payment(&payment_id).unwrap().unwrap().status, PaymentStatus::Failed);
		assert!(client.list_channels().is_empty());
		payer.stop().unwrap();
		client.stop().unwrap();
		cheap.stop().unwrap();
		expensive.stop().unwrap();
		return;
	}
	let jit_invoice = jit_invoice_result.unwrap();

	// The route hint's src_node_id is the LSP the client picked.
	let route_hints = jit_invoice.route_hints();
	let first_hint = route_hints.first().expect("JIT invoice should have a route hint");
	#[cfg(feature = "uniffi")]
	let first_hop = first_hint.first();
	#[cfg(not(feature = "uniffi"))]
	let first_hop = first_hint.0.first();
	let route_hint_src = first_hop.expect("route hint should have at least one hop").src_node_id;
	assert_eq!(route_hint_src, cheap_id, "expected cheaper LSP to be selected.");

	// The BOLT11 receive leaves no lease behind. The BOLT12 flow negotiates its own and must
	// retain the same cheapest-LSP selection regardless of registration order.
	let payment_amount_msat = 100_000_000;
	let offer =
		client.bolt12_payment().receive(payment_amount_msat, "multi LSP", None, None).unwrap();
	let payment_id = payer.bolt12_payment().send(&offer, None, None, None).unwrap();

	expect_channel_pending_event!(cheap, client.node_id());
	expect_channel_ready_event!(cheap, client.node_id());
	expect_event!(cheap, PaymentForwarded);
	expect_channel_pending_event!(client, cheap.node_id());
	expect_channel_ready_event!(client, cheap.node_id());
	expect_payment_successful_event!(payer, payment_id, None);
	let fee_msat = payment_amount_msat * cheap_opening_fee_ppm as u64 / 1_000_000;
	let receiver_payment_id =
		expect_payment_received_event!(client, payment_amount_msat - fee_msat);
	match client.payment(&receiver_payment_id).unwrap().unwrap().kind {
		PaymentKind::Bolt12Offer { counterparty_skimmed_fee_msat, .. } => {
			assert_eq!(counterparty_skimmed_fee_msat, Some(fee_msat));
		},
		_ => panic!("Unexpected payment kind"),
	}

	payer.stop().unwrap();
	client.stop().unwrap();
	cheap.stop().unwrap();
	expensive.stop().unwrap();
}

fn tx_fee_rate_sat_per_vb<E: ElectrumApi>(electrs: &E, txid: Txid) -> f64 {
	let tx = electrs.transaction_get(&txid).unwrap();
	let input_sats: u64 = tx
		.input
		.iter()
		.map(|txin| {
			let prev_tx = electrs.transaction_get(&txin.previous_output.txid).unwrap();
			prev_tx.output[txin.previous_output.vout as usize].value.to_sat()
		})
		.sum();
	let output_sats: u64 = tx.output.iter().map(|txout| txout.value.to_sat()).sum();
	(input_sats - output_sats) as f64 / (tx.weight().to_wu() as f64 / 4.0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn open_channel_with_fee_rate_override() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);
	let (node_c, node_d) = setup_two_nodes(&chain_source, false, false);

	let premine_amount_sat = 1_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![
			node_a.onchain_payment().new_address().unwrap(),
			node_c.onchain_payment().new_address().unwrap(),
		],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_c.sync_wallets().unwrap();

	// Well above the ~1 sat/vB the estimator yields on regtest.
	let fee_rate_sat_per_vb = 25;
	let fee_rate = bitcoin::FeeRate::from_sat_per_vb(fee_rate_sat_per_vb).unwrap();

	// Exact amount.
	node_a
		.open_channel(
			node_b.node_id(),
			node_b.listening_addresses().unwrap().first().unwrap().clone(),
			500_000,
			None,
			Some(fee_rate.into()),
			None,
		)
		.unwrap();
	let funding_txo_a = expect_channel_pending_event!(node_a, node_b.node_id());
	expect_channel_pending_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, funding_txo_a.txid).await;
	let actual = tx_fee_rate_sat_per_vb(&electrsd.client, funding_txo_a.txid);
	assert!(
		(actual - fee_rate_sat_per_vb as f64).abs() < 0.5,
		"funding tx paid {actual} sat/vB, expected {fee_rate_sat_per_vb} sat/vB"
	);

	// Max amount: the amount must be computed at the overridden rate, otherwise funding fails.
	node_c
		.open_channel_with_all(
			node_d.node_id(),
			node_d.listening_addresses().unwrap().first().unwrap().clone(),
			None,
			Some(fee_rate.into()),
			None,
		)
		.unwrap();
	let funding_txo_c = expect_channel_pending_event!(node_c, node_d.node_id());
	expect_channel_pending_event!(node_d, node_c.node_id());
	wait_for_tx(&electrsd.client, funding_txo_c.txid).await;
	let actual = tx_fee_rate_sat_per_vb(&electrsd.client, funding_txo_c.txid);
	assert!(
		(actual - fee_rate_sat_per_vb as f64).abs() < 0.5,
		"funding tx paid {actual} sat/vB, expected {fee_rate_sat_per_vb} sat/vB"
	);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
	node_c.stop().unwrap();
	node_d.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn open_channel_fee_does_not_spend_anchor_reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = random_chain_source(&bitcoind, &electrsd);
	let (node_a, node_b) = setup_two_nodes(&chain_source, false, false);

	// Node B needs funds of its own to retain an anchor reserve, otherwise it rejects the anchor
	// channel and we fall back to a channel type without one.
	let premine_amount_sat = 1_000_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![
			node_a.onchain_payment().new_address().unwrap(),
			node_b.onchain_payment().new_address().unwrap(),
		],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	node_a.sync_wallets().unwrap();
	node_b.sync_wallets().unwrap();

	// The channel amount and the anchor reserve fit in our funds, but at 100 sat/vB the funding
	// transaction's fee of about 15,000 sats would have to come out of the reserve.
	let anchor_reserve_sat = 25_000;
	let channel_amount_sat = premine_amount_sat - anchor_reserve_sat - 5_000;
	let fee_rate = bitcoin::FeeRate::from_sat_per_vb(100).unwrap();
	let address_b = node_b.listening_addresses().unwrap().first().unwrap().clone();
	assert_eq!(
		Err(NodeError::InsufficientFunds),
		node_a.open_channel(
			node_b.node_id(),
			address_b.clone(),
			channel_amount_sat,
			None,
			Some(fee_rate.into()),
			None,
		)
	);
	assert!(node_a.list_channels().is_empty());

	// At the ~1 sat/vB the estimator yields on regtest, the fee fits next to the reserve.
	node_a.open_channel(node_b.node_id(), address_b, channel_amount_sat, None, None, None).unwrap();
	let funding_txo = expect_channel_pending_event!(node_a, node_b.node_id());
	expect_channel_pending_event!(node_b, node_a.node_id());
	wait_for_tx(&electrsd.client, funding_txo.txid).await;

	node_a.sync_wallets().unwrap();
	let balances = node_a.list_balances();
	assert!(
		balances.total_onchain_balance_sats >= anchor_reserve_sat,
		"the funding transaction left {}sats on-chain, less than the {}sats anchor reserve",
		balances.total_onchain_balance_sats,
		anchor_reserve_sat,
	);
	assert_eq!(balances.total_anchor_channels_reserve_sats, anchor_reserve_sat);

	node_a.stop().unwrap();
	node_b.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps2_service_funding_fee_does_not_spend_anchor_reserve() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());

	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	let channel_opening_fee_ppm = 10_000;
	let channel_over_provisioning_ppm = 100_000;
	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm,
		channel_over_provisioning_ppm,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 1_000,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: false,
		disable_client_reserve: false,
	};

	let service_config = random_config();
	let service_logs = Arc::new(CollectingLogWriter::new());
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	service_builder.enable_liquidity_provider(Some(lsps2_service_config), None, false);
	service_builder.set_custom_logger(service_logs.clone());
	let service_node = service_builder.build(service_config.node_entropy.into()).unwrap();
	service_node.start().unwrap();
	let service_node_id = service_node.node_id();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	let client_config = random_config();
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(service_node_id, service_addr, None, true);
	let client_node = client_builder.build(client_config.node_entropy.into()).unwrap();
	client_node.start().unwrap();

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer_node = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer_node.start().unwrap();

	// The service opens a channel for the payment minus the opening fee, plus over-provisioning.
	let jit_amount_msat = 100_000_000;
	let opening_fee_msat = jit_amount_msat * channel_opening_fee_ppm as u64 / 1_000_000;
	let amt_to_forward_msat = jit_amount_msat - opening_fee_msat;
	let over_provisioning_msat =
		amt_to_forward_msat * channel_over_provisioning_ppm as u64 / 1_000_000;
	let channel_amount_sat = (amt_to_forward_msat + over_provisioning_msat) / 1000;

	// The service's funds cover the channel and the anchor reserves of both the payer's channel
	// and the new one, but not the funding transaction's fee on top.
	let anchor_reserve_sat = 25_000;
	let service_funds_sat = channel_amount_sat + 2 * anchor_reserve_sat + 100;

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![payer_node.onchain_payment().new_address().unwrap()],
		Amount::from_sat(10_000_000),
	)
	.await;
	distribute_funds_unconfirmed(
		&bitcoind.client,
		&electrsd.client,
		vec![service_node.onchain_payment().new_address().unwrap()],
		Amount::from_sat(service_funds_sat),
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();

	open_channel(&payer_node, &service_node, 5_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	expect_channel_ready_event!(payer_node, service_node.node_id());
	expect_channel_ready_event!(service_node, payer_node.node_id());

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("reserve")).unwrap());
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(jit_amount_msat, &invoice_description.into(), 1024)
		.unwrap();
	payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();

	// The check for the channel amount plus the anchor reserves passes, but the one counting the
	// funding fee doesn't, so the service doesn't open the channel.
	assert!(
		service_logs
			.wait_for("Unable to create channel due to insufficient funds. Requested:")
			.await,
		"the service didn't refuse to open the channel"
	);
	assert!(
		!service_logs.contains("Unable to create channel due to insufficient funds. Available:")
	);
	assert!(service_node
		.list_channels()
		.iter()
		.all(|channel| channel.counterparty.node_id != client_node.node_id()));
	assert_eq!(
		service_node.list_balances().spendable_onchain_balance_sats,
		service_funds_sat - anchor_reserve_sat
	);

	service_node.stop().unwrap();
	client_node.stop().unwrap();
	payer_node.stop().unwrap();
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn wallet_birthday_survives_restart_before_first_sync() {
	let birthday_margin = (ANTI_REORG_DELAY * 2) as usize;
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let chain_source = TestChainSource::BitcoindRpcSync(&bitcoind);

	// Learn one of the wallet's addresses via a throwaway node sharing the entropy.
	let helper_config = random_config();
	let node_entropy = helper_config.node_entropy;
	let helper_node = setup_node(&chain_source, helper_config);
	let addr = helper_node.onchain_payment().new_address().unwrap();
	helper_node.stop().unwrap();

	// Pay before the default scan window of the nodes under test.
	let premine_amount_sat = 100_000;
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![addr],
		Amount::from_sat(premine_amount_sat),
	)
	.await;
	// Put the payment before the default checkpoint, outside the birthday margin.
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, birthday_margin + 6).await;

	let tip_height: u32 = bitcoind.client.get_blockchain_info().unwrap().blocks.try_into().unwrap();
	for chain_source in
		[TestChainSource::BitcoindRpcSync(&bitcoind), TestChainSource::BitcoindRestSync(&bitcoind)]
	{
		for rescan_height in [None, Some(tip_height), Some(0)] {
			let mut config = random_config();
			config.node_entropy = node_entropy;
			config.wallet_rescan_from_height = rescan_height;
			let store = NamespaceWriteFailingStore::new_for_key("bdk_wallet", "local_chain");
			let build_node = || {
				setup_builder!(builder, config.node_config);
				configure_chain_source(&chain_source, &mut builder, &config);
				builder.build_with_store(config.node_entropy.into(), store.clone()).unwrap()
			};

			// Build the node for the first time, but drop it before it ever syncs. Its birthday
			// must be part of the first write of the wallet's chain state, as a wallet persisted
			// without it would reload at genesis.
			drop(build_node());
			assert_eq!(store.write_attempts.load(Ordering::Acquire), 1);

			generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 1).await;

			let node = build_node();
			assert_eq!(store.write_attempts.load(Ordering::Acquire), 1);
			node.start().unwrap();
			node.sync_wallets().unwrap();

			// Only a wallet asked to rescan from genesis sees the earlier payment.
			let expected_balance_sat =
				if rescan_height == Some(0) { premine_amount_sat } else { 0 };
			assert_eq!(node.list_balances().total_onchain_balance_sats, expected_balance_sat);
			node.stop().unwrap();
		}
	}
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn wallet_birthday_margin_survives_reorg() {
	let birthday_margin = (ANTI_REORG_DELAY * 2) as usize;
	let tip_height = (50 + birthday_margin) as u32;
	for use_rest in [false, true] {
		for (start_before_reorg, rescan_height) in
			[(false, None), (true, None), (false, Some(tip_height)), (true, Some(tip_height))]
		{
			let mut core_config = corepc_node::Conf::default();
			core_config.network = "regtest";
			core_config.args.push("-rest");
			let bitcoind = BitcoinD::with_conf(
				std::env::var("BITCOIND_EXE").expect("set BITCOIND_EXE"),
				&core_config,
			)
			.unwrap();
			let mining_address = bitcoind.client.new_address().unwrap();
			let chain_source = if use_rest {
				TestChainSource::BitcoindRestSync(&bitcoind)
			} else {
				TestChainSource::BitcoindRpcSync(&bitcoind)
			};
			let mut config = random_config();
			setup_builder!(builder, config.node_config);
			configure_chain_source(&chain_source, &mut builder, &config);

			// Learn addresses without leaving wallet state for the node under test.
			let helper =
				builder.build_with_store(config.node_entropy.into(), InMemoryStore::new()).unwrap();
			let old_address = helper.onchain_payment().new_address().unwrap();
			let replacement_address = helper.onchain_payment().new_address().unwrap();
			drop(helper);
			bitcoind.client.generate_to_address(49, &mining_address).unwrap();
			// Height 50 must be excluded; height 51 must be scanned.
			bitcoind.client.generate_to_address(1, &old_address).unwrap();
			let old_blocks = bitcoind.client.generate_to_address(1, &old_address).unwrap();
			bitcoind.client.generate_to_address(birthday_margin - 1, &mining_address).unwrap();
			// Even an explicit rescan from the tip must retain the birthday margin.
			config.wallet_rescan_from_height = rescan_height;
			configure_chain_source(&chain_source, &mut builder, &config);
			let store = NamespaceWriteFailingStore::new_for_key("bdk_wallet", "local_chain");
			let build_node =
				|| builder.build_with_store(config.node_entropy.into(), store.clone()).unwrap();
			let mut node = build_node();
			assert_eq!(store.write_attempts.load(Ordering::Acquire), 1);
			if start_before_reorg {
				node.start().unwrap();
				node.sync_wallets().unwrap();
				assert_eq!(node.list_balances().total_onchain_balance_sats, 50 * 100_000_000);
			}

			// Replace the entire birthday margin, keeping the checkpoint at height 50. The first
			// replacement block pays the wallet, so skipping any replayed blocks loses funds.
			bitcoind.client.invalidate_block(old_blocks.0[0].parse().unwrap()).unwrap();
			let replacement_blocks =
				bitcoind.client.generate_to_address(1, &replacement_address).unwrap();
			let replacement_block =
				bitcoind.client.get_block(replacement_blocks.0[0].parse().unwrap()).unwrap();
			let replacement_txid = replacement_block.txdata[0].compute_txid();
			bitcoind.client.generate_to_address(birthday_margin, &mining_address).unwrap();
			if !start_before_reorg {
				// Reload the original checkpoint, rather than choosing a new birthday at 51.
				drop(node);
				node = build_node();
				assert_eq!(store.write_attempts.load(Ordering::Acquire), 1);
				node.start().unwrap();
			}
			node.sync_wallets().unwrap();
			assert_eq!(node.list_balances().total_onchain_balance_sats, 50 * 100_000_000);
			assert!(
				node.list_all_payments().iter().any(|payment| matches!(
					payment.kind,
					PaymentKind::Onchain {
						txid,
						status: ConfirmationStatus::Confirmed { height: 51, .. },
						..
					} if txid == replacement_txid
				)),
				"replacement payment must be confirmed, REST={use_rest}, started={start_before_reorg}, rescan={rescan_height:?}"
			);
			node.stop().unwrap();
			drop(node);
			let node = build_node();
			node.start().unwrap();
			node.sync_wallets().unwrap();
			assert_eq!(node.list_balances().total_onchain_balance_sats, 50 * 100_000_000);
			assert!(
				node.list_all_payments().iter().any(|payment| matches!(
					payment.kind,
					PaymentKind::Onchain {
						txid,
						status: ConfirmationStatus::Confirmed { height: 51, .. },
						..
					} if txid == replacement_txid
				)),
				"replacement payment must be confirmed, REST={use_rest}, started={start_before_reorg}, rescan={rescan_height:?}"
			);
			node.stop().unwrap();
		}
	}
}

#[cfg(feature = "chain-bitcoind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn wallet_birthday_margin_handles_short_chains() {
	let birthday_margin = (ANTI_REORG_DELAY * 2) as usize;
	for use_rest in [false, true] {
		for height in [0, 1, birthday_margin - 1, birthday_margin, birthday_margin + 1] {
			let mut core_config = corepc_node::Conf::default();
			core_config.network = "regtest";
			core_config.args.push("-rest");
			let bitcoind = BitcoinD::with_conf(
				std::env::var("BITCOIND_EXE").expect("set BITCOIND_EXE"),
				&core_config,
			)
			.unwrap();
			let chain_source = if use_rest {
				TestChainSource::BitcoindRestSync(&bitcoind)
			} else {
				TestChainSource::BitcoindRpcSync(&bitcoind)
			};
			let mut config = random_config();
			setup_builder!(builder, config.node_config);
			configure_chain_source(&chain_source, &mut builder, &config);
			let helper =
				builder.build_with_store(config.node_entropy.into(), InMemoryStore::new()).unwrap();
			let address = helper.onchain_payment().new_address().unwrap();
			drop(helper);
			if height > 0 {
				bitcoind.client.generate_to_address(1, &address).unwrap();
			}
			if height > 1 {
				let mining_address = bitcoind.client.new_address().unwrap();
				bitcoind.client.generate_to_address(height - 1, &mining_address).unwrap();
			}
			for rescan_height in [None, Some(height as u32), Some(0)] {
				config.wallet_rescan_from_height = rescan_height;
				configure_chain_source(&chain_source, &mut builder, &config);
				let node = builder
					.build_with_store(config.node_entropy.into(), InMemoryStore::new())
					.unwrap();
				node.start().unwrap();
				node.sync_wallets().unwrap();
				let expected =
					if height > 0 && (height <= birthday_margin || rescan_height == Some(0)) {
						50 * 100_000_000
					} else {
						0
					};
				assert_eq!(
					node.list_balances().total_onchain_balance_sats,
					expected,
					"REST={use_rest}, tip={height}, rescan={rescan_height:?}"
				);
				node.stop().unwrap();
			}
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps5_webhook_registration() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());
	let sync_config = EsploraSyncConfig::default();

	// Setup LSPS5 service provider node
	let service_config = random_config();
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let lsps5_service_config = LSPS5ServiceConfig { max_webhooks_per_client: 2 };
	service_builder.enable_liquidity_provider(None, Some(lsps5_service_config), false);
	let service_node = service_builder.build(service_config.node_entropy.into()).unwrap();
	service_node.start().unwrap();
	let service_node_id = service_node.node_id();
	let service_addr = service_node.onchain_payment().new_address().unwrap();
	let service_socket_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	// Setup LSPS5 client node
	let client_config = random_config();
	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(service_node_id, service_socket_addr.clone(), None, false);
	let client_node = client_builder.build(client_config.node_entropy.into()).unwrap();
	client_node.start().unwrap();
	let client_node_id = client_node.node_id();
	let client_addr = client_node.onchain_payment().new_address().unwrap();

	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		vec![service_addr, client_addr],
		Amount::from_sat(10_000_000),
	)
	.await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();

	let lsps5_client = client_node.liquidity().lsps5();

	// Invalid app names and URLs are rejected before anything is sent to the LSP.
	assert_eq!(
		lsps5_client
			.set_webhook("a".repeat(65), "https://example.com/webhook".to_string(), service_node_id)
			.err(),
		Some(NodeError::LiquidityWebhookInvalid),
		"Expected an error for an app name longer than 64 bytes"
	);
	assert_eq!(
		lsps5_client
			.set_webhook(
				"test-app".to_string(),
				"http://example.com/webhook".to_string(),
				service_node_id
			)
			.err(),
		Some(NodeError::LiquidityWebhookInvalid),
		"Expected an error for a webhook URL that doesn't use https"
	);

	// The LSP only accepts registrations from clients it has prior activity with, and we don't have
	// a channel with it yet.
	assert_eq!(
		lsps5_client
			.set_webhook(
				"test-app".to_string(),
				"https://example.com/webhook".to_string(),
				service_node_id
			)
			.err(),
		Some(NodeError::LiquidityWebhookNoPriorActivity),
		"Expected an error when registering without prior activity"
	);

	open_channel(&client_node, &service_node, 5_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	expect_channel_ready_event!(client_node, service_node.node_id());
	expect_channel_ready_event!(service_node, client_node.node_id());

	// Test webhook registration
	let app_name_1 = "test-app".to_string();
	let webhook_url_1 = "https://example.com/webhook".to_string();

	// Register first webhook
	let response = lsps5_client
		.set_webhook(app_name_1.clone(), webhook_url_1.clone(), service_node_id)
		.expect("Failed to register webhook");
	assert_eq!(response.num_webhooks, 1, "Expected 1 webhook after first registration");
	assert_eq!(response.max_webhooks, 2, "Expected max_webhooks to be 2");
	assert!(!response.no_change, "Expected no_change to be false for new registration");

	// Register second webhook with different app name
	let app_name_2 = "test-app-2".to_string();
	let webhook_url_2 = "https://example.com/webhook-2".to_string();
	let response = lsps5_client
		.set_webhook(app_name_2.clone(), webhook_url_2.clone(), service_node_id)
		.expect("Failed to register second webhook");
	assert_eq!(response.num_webhooks, 2, "Expected 2 webhooks after second registration");
	assert_eq!(response.max_webhooks, 2, "Expected max_webhooks to be 2");
	assert!(!response.no_change, "Expected no_change to be false for new registration");

	// Register the same webhook again - should return no_change=true
	let response = lsps5_client
		.set_webhook(app_name_2.clone(), webhook_url_2.clone(), service_node_id)
		.expect("Failed to re-register webhook");
	assert_eq!(response.num_webhooks, 2, "Expected 2 webhooks after re-registering same webhook");
	assert_eq!(response.max_webhooks, 2, "Expected max_webhooks to be 2");
	assert!(response.no_change, "Expected no_change to be true for duplicate registration");

	// Attempt to register a third webhook - should fail due to max_webhooks_per_client=2
	let app_name_3 = "test-app-3".to_string();
	let webhook_url_3 = "https://example.com/webhook-3".to_string();
	let response =
		lsps5_client.set_webhook(app_name_3.clone(), webhook_url_3.clone(), service_node_id);
	assert_eq!(
		response.err(),
		Some(NodeError::LiquidityWebhookLimitExceeded),
		"Expected error when exceeding max webhooks"
	);

	// List registered webhooks
	let registered_webhooks =
		lsps5_client.list_webhooks(service_node_id).expect("Failed to list webhooks");
	assert_eq!(registered_webhooks.app_names.len(), 2, "Expected 2 registered webhooks");
	assert!(
		registered_webhooks.app_names.iter().any(|name| name.as_str() == app_name_1),
		"Expected app_name_1 in registered webhooks"
	);
	assert!(
		registered_webhooks.app_names.iter().any(|name| name.as_str() == app_name_2),
		"Expected app_name_2 in registered webhooks"
	);
	assert_eq!(registered_webhooks.max_webhooks, 2, "Expected max_webhooks to be 2");

	// Attempt to delete non-existing webhook - should fail
	let non_existing_app_name = "non-existing-app".to_string();
	let response = lsps5_client.remove_webhook(non_existing_app_name.clone(), service_node_id);
	assert_eq!(
		response.err(),
		Some(NodeError::LiquidityWebhookAppNameNotFound),
		"Expected error when removing non-existing webhook"
	);

	// Delete a registered webhook
	lsps5_client
		.remove_webhook(app_name_1.clone(), service_node_id)
		.expect("Failed to delete first webhook");

	// Verify webhook was deleted
	let registered_webhooks = lsps5_client
		.list_webhooks(service_node_id)
		.expect("Failed to list webhooks after deletion");
	assert_eq!(registered_webhooks.app_names.len(), 1, "Expected 1 webhook after deletion");
	assert!(
		registered_webhooks.app_names.iter().any(|name| name.as_str() == app_name_2),
		"Expected app_name_2 to remain after deletion"
	);
	assert!(
		!registered_webhooks.app_names.iter().any(|name| name.as_str() == app_name_1),
		"Expected app_name_1 to be removed"
	);

	// Requests targeting an LSP we don't know about should fail rather than silently fall back to
	// another LSP.
	let unknown_node_id = client_node_id;
	assert_eq!(
		lsps5_client.list_webhooks(unknown_node_id).err(),
		Some(NodeError::LiquiditySourceUnavailable),
		"Expected an error when targeting a node that is not a configured LSPS5 LSP"
	);
	assert_eq!(
		lsps5_client.set_webhook(app_name_1.clone(), webhook_url_1.clone(), unknown_node_id).err(),
		Some(NodeError::LiquiditySourceUnavailable),
		"Expected an error when targeting a node that is not a configured LSPS5 LSP"
	);

	// A node that isn't running the LSPS5 service can't notify anyone.
	assert_eq!(
		client_node
			.liquidity()
			.lsps5_service()
			.notify_liquidity_management_request(service_node_id)
			.err(),
		Some(NodeError::LiquiditySourceUnavailable),
		"Expected an error when notifying without a configured LSPS5 service"
	);

	// Test service-side notifications.
	let lsps5_service = service_node.liquidity().lsps5_service();

	// The client is connected, so there's no need to wake it and the call is a no-op.
	lsps5_service
		.notify_liquidity_management_request(client_node_id)
		.expect("notify_liquidity_management_request failed for a connected client");

	// Notifications only go to offline clients, so take the client offline and wait for the
	// service to observe the disconnect.
	client_node.stop().unwrap();
	exponential_backoff_poll(|| {
		let connected =
			service_node.list_peers().iter().any(|p| p.node_id == client_node_id && p.is_connected);
		(!connected).then_some(())
	})
	.await;

	lsps5_service
		.notify_liquidity_management_request(client_node_id)
		.expect("notify_liquidity_management_request failed");

	// Notifications are rate limited per client, so an immediate second notification is rejected.
	assert_eq!(
		lsps5_service.notify_liquidity_management_request(client_node_id).err(),
		Some(NodeError::LiquidityNotifyWebhookRateLimited),
		"Expected the notification to be rate limited"
	);

	service_node.stop().unwrap();

	// Neither handle can be used once its node is stopped.
	assert_eq!(
		lsps5_client.list_webhooks(service_node_id).err(),
		Some(NodeError::NotRunning),
		"Expected an error when using the client handle of a stopped node"
	);
	assert_eq!(
		lsps5_service.notify_liquidity_management_request(client_node_id).err(),
		Some(NodeError::NotRunning),
		"Expected an error when using the service handle of a stopped node"
	);
}

/// Sets up an LSPS5 service, also offering LSPS2 if `lsps2_service_config` is given, a client of
/// it, and a payer with a channel to the service, all funded on-chain. Webhook notifications leave
/// no trace in any store, so the service's logs are returned for tests to observe them through.
async fn setup_lsps5_nodes(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, lsps2_service_config: Option<LSPS2ServiceConfig>,
) -> (TestNode, TestNode, TestNode, Arc<CollectingLogWriter>) {
	setup_lsps5_nodes_with_client_config(bitcoind, electrsd, lsps2_service_config, random_config())
		.await
}

async fn setup_lsps5_nodes_with_client_config(
	bitcoind: &BitcoinD, electrsd: &ElectrsD, lsps2_service_config: Option<LSPS2ServiceConfig>,
	client_config: TestConfig,
) -> (TestNode, TestNode, TestNode, Arc<CollectingLogWriter>) {
	let esplora_url = format!("http://{}", electrsd.esplora_url.as_ref().unwrap());
	let mut sync_config = EsploraSyncConfig::default();
	sync_config.background_sync_config = None;

	let service_logger = Arc::new(CollectingLogWriter::new());
	let service_config = random_config();
	setup_builder!(service_builder, service_config.node_config);
	service_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	service_builder.set_custom_logger(service_logger.clone());
	service_builder.enable_liquidity_provider(
		lsps2_service_config,
		Some(LSPS5ServiceConfig { max_webhooks_per_client: 2 }),
		false,
	);
	let service_node = service_builder.build(service_config.node_entropy.into()).unwrap();
	service_node.start().unwrap();
	let service_addr = service_node.listening_addresses().unwrap().first().unwrap().clone();

	setup_builder!(client_builder, client_config.node_config);
	client_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	client_builder.add_liquidity_source(service_node.node_id(), service_addr, None, false);
	let client_node = client_builder.build(client_config.node_entropy.into()).unwrap();
	client_node.start().unwrap();

	let payer_config = random_config();
	setup_builder!(payer_builder, payer_config.node_config);
	payer_builder.set_chain_source_esplora(esplora_url.clone(), Some(sync_config));
	let payer_node = payer_builder.build(payer_config.node_entropy.into()).unwrap();
	payer_node.start().unwrap();

	let addrs = vec![
		service_node.onchain_payment().new_address().unwrap(),
		client_node.onchain_payment().new_address().unwrap(),
		payer_node.onchain_payment().new_address().unwrap(),
	];
	premine_and_distribute_funds(
		&bitcoind.client,
		&electrsd.client,
		addrs,
		Amount::from_sat(10_000_000),
	)
	.await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();

	open_channel(&payer_node, &service_node, 5_000_000, false, electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	payer_node.sync_wallets().unwrap();
	expect_channel_ready_event!(payer_node, service_node.node_id());
	expect_channel_ready_event!(service_node, payer_node.node_id());

	(service_node, client_node, payer_node, service_logger)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps5_payment_incoming_notification() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();

	// LSPS2 is enabled alongside LSPS5 so this also covers intercept dispatch: HTLCs for one of
	// our channels must go to LSPS5 even while LSPS2 intercepts its own SCIDs.
	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm: 0,
		channel_over_provisioning_ppm: 100_000,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 0,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: false,
		disable_client_reserve: false,
	};
	let (service_node, client_node, payer_node, service_logger) =
		setup_lsps5_nodes(&bitcoind, &electrsd, Some(lsps2_service_config)).await;

	// Opened service -> client so the LSP has outbound liquidity towards the client, leaving the
	// client being offline as the only reason the forward below can fail.
	open_channel(&service_node, &client_node, 5_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());

	// The LSP only accepts registrations from clients it has prior activity with, which the channel
	// opened above satisfies.
	client_node
		.liquidity()
		.lsps5()
		.set_webhook(
			"test-app".to_string(),
			"https://127.0.0.1:1/webhook".to_string(),
			service_node.node_id(),
		)
		.expect("Failed to register webhook");

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("lsps5")).unwrap()).into();
	let invoice = client_node
		.bolt11_payment()
		.receive(100_000_000, &invoice_description, 1024)
		.expect("Failed to create invoice");

	// Stopped rather than just disconnected so that the client cannot reconnect on its own.
	client_node.stop().unwrap();

	// Wait for the service to observe the disconnect, so the payment does not race against a
	// channel that still looks live.
	exponential_backoff_poll(|| {
		let connected = service_node
			.list_peers()
			.iter()
			.any(|p| p.node_id == client_node.node_id() && p.is_connected);
		(!connected).then_some(())
	})
	.await;

	// Not waiting on the payment to resolve: the forward failure we trigger on happens on the first
	// attempt, while the payer keeps retrying in the background.
	payer_node.bolt11_payment().send(&invoice, None).unwrap();

	// Matching on the method keeps this distinct from the `lsps5.webhook_registered` notification
	// the registration above already sent.
	let notification_sent = service_logger.wait_for("LSPS5PaymentIncoming").await;
	assert!(
		notification_sent,
		"Expected an HTLC held for an offline client to trigger a payment_incoming notification."
	);

	service_node.stop().unwrap();
	payer_node.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps5_onion_message_incoming_notification() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let (service_node, client_node, payer_node, service_logger) =
		setup_lsps5_nodes(&bitcoind, &electrsd, None).await;

	open_channel(&service_node, &client_node, 5_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());
	client_node
		.liquidity()
		.lsps5()
		.set_webhook(
			"test-app".to_string(),
			"https://127.0.0.1:1/webhook".to_string(),
			service_node.node_id(),
		)
		.expect("Failed to register webhook");

	// With the LSP as its only peer, the client uses it as the introduction node of the offer's
	// blinded paths, so the payer's invoice request has to go through the LSP.
	let offer = client_node.bolt12_payment().receive(100_000_000, "lsps5", None, None).unwrap();

	// Stopped rather than just disconnected so that the client cannot reconnect on its own.
	client_node.stop().unwrap();
	exponential_backoff_poll(|| {
		let connected = service_node
			.list_peers()
			.iter()
			.any(|p| p.node_id == client_node.node_id() && p.is_connected);
		(!connected).then_some(())
	})
	.await;

	// Paying the offer starts with an invoice request onion message to the client, which the LSP
	// has to hold until the client is back. Not waiting on the payment, which can't complete.
	payer_node.bolt12_payment().send(&offer, None, None, None).unwrap();

	let notification_sent = service_logger.wait_for("LSPS5OnionMessageIncoming").await;
	assert!(
		notification_sent,
		"Expected an onion message held for an offline client to trigger an onion_message_incoming notification."
	);

	service_node.stop().unwrap();
	payer_node.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps5_expiry_soon_notification() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let mut client_config = random_config();
	// Lets the client accept a payment for a hash it doesn't know the preimage of, so that it can
	// leave the HTLC pending by never claiming it.
	client_config.node_config.manually_handle_unknown_bolt11_payments = true;
	let (service_node, client_node, payer_node, service_logger) =
		setup_lsps5_nodes_with_client_config(&bitcoind, &electrsd, None, client_config).await;
	let client_node_id = client_node.node_id();

	open_channel(&service_node, &client_node, 5_000_000, false, &electrsd).await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	expect_channel_ready_event!(service_node, client_node.node_id());
	expect_channel_ready_event!(client_node, service_node.node_id());
	client_node
		.liquidity()
		.lsps5()
		.set_webhook(
			"test-app".to_string(),
			"https://127.0.0.1:1/webhook".to_string(),
			service_node.node_id(),
		)
		.expect("Failed to register webhook");

	// The client doesn't claim the payment, which leaves the HTLC on the LSP's channel to the
	// client pending.
	let amount_msat = 100_000_000;
	let payment_hash = PaymentHash::from(PaymentPreimage([42; 32]));
	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("lsps5")).unwrap()).into();
	let invoice = client_node
		.bolt11_payment()
		.receive_for_hash(amount_msat, &invoice_description, 3600, payment_hash)
		.unwrap();
	payer_node.bolt11_payment().send(&invoice, None).unwrap();
	expect_payment_claimable_event!(client_node, payment_hash, amount_msat);

	// Stopped rather than just disconnected so that the client cannot reconnect on its own.
	client_node.stop().unwrap();
	exponential_backoff_poll(|| {
		let connected = service_node
			.list_peers()
			.iter()
			.any(|p| p.node_id == client_node.node_id() && p.is_connected);
		(!connected).then_some(())
	})
	.await;

	let htlc_expiry = service_node
		.list_channels()
		.iter()
		.find(|c| c.counterparty.node_id == client_node_id)
		.and_then(|c| c.pending_outbound_htlcs.first().map(|htlc| htlc.cltv_expiry))
		.expect("Expected an HTLC pending towards the client");

	// bLIP-55 only allows `expiry_soon` once the HTLC is within 24 blocks of its deadline.
	let current_height = service_node.status().current_best_block.height;
	let blocks_to_mine = (htlc_expiry - 24).saturating_sub(current_height) as usize;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, blocks_to_mine).await;
	service_node.sync_wallets().unwrap();

	// The LSP checks for expiring HTLCs once a minute, so allow for up to two checks. The deadline
	// we report for an outbound HTLC is its `cltv_expiry`.
	let expected_notification = format!("LSPS5ExpirySoon {{ timeout: {} }}", htlc_expiry);
	let notification_sent = tokio::time::timeout(Duration::from_secs(150), async {
		while !service_logger.contains(&expected_notification) {
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.is_ok();
	assert!(
		notification_sent,
		"Expected an HTLC nearing expiry on an offline client's channel to trigger an expiry_soon notification."
	);

	service_node.stop().unwrap();
	payer_node.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps5_intercepted_htlc_hold() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let (service_node, client_node, payer_node, service_logger) =
		setup_lsps5_nodes(&bitcoind, &electrsd, None).await;
	let service_node_id = service_node.node_id();

	// The client opens its channel so that it reconnects to the LSP as soon as it's restarted. Half
	// the funds are pushed to the LSP so it can forward payments to the client.
	open_channel_push_amt(
		&client_node,
		&service_node,
		5_000_000,
		Some(2_500_000_000),
		false,
		&electrsd,
	)
	.await;
	generate_blocks_and_wait(&bitcoind.client, &electrsd.client, 6).await;
	service_node.sync_wallets().unwrap();
	client_node.sync_wallets().unwrap();
	expect_channel_ready_event!(client_node, service_node_id);
	expect_channel_ready_event!(service_node, client_node.node_id());

	client_node
		.liquidity()
		.lsps5()
		.set_webhook(
			"test-app".to_string(),
			"https://127.0.0.1:1/webhook".to_string(),
			service_node_id,
		)
		.expect("Failed to register webhook");

	let amount_msat = 100_000_000;
	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("lsps5")).unwrap());

	// A payment to an offline client is held, and forwarded once the client comes back online.
	let invoice = client_node
		.bolt11_payment()
		.receive(amount_msat, &invoice_description.clone().into(), 3600)
		.unwrap();
	// Stopped rather than just disconnected so that the client cannot reconnect on its own.
	client_node.stop().unwrap();
	exponential_backoff_poll(|| {
		let connected = service_node
			.list_peers()
			.iter()
			.any(|p| p.node_id == client_node.node_id() && p.is_connected);
		(!connected).then_some(())
	})
	.await;

	let payment_id = payer_node.bolt11_payment().send(&invoice, None).unwrap();
	let notification_sent = service_logger.wait_for("LSPS5PaymentIncoming").await;
	assert!(notification_sent, "Expected the HTLC to be held for the offline client.");

	client_node.start().unwrap();
	expect_payment_received_event!(client_node, amount_msat);
	expect_payment_successful_event!(payer_node, payment_id, None);

	// A payment to a client that stays offline is failed back once the hold expires.
	let invoice = client_node
		.bolt11_payment()
		.receive(amount_msat, &invoice_description.into(), 3600)
		.unwrap();
	client_node.stop().unwrap();
	exponential_backoff_poll(|| {
		let connected = service_node
			.list_peers()
			.iter()
			.any(|p| p.node_id == client_node.node_id() && p.is_connected);
		(!connected).then_some(())
	})
	.await;

	let sent_at = std::time::Instant::now();
	payer_node.bolt11_payment().send(&invoice, None).unwrap();
	expect_event!(payer_node, PaymentFailed);
	assert!(
		sent_at.elapsed() >= LSPS5_INTERCEPT_HOLD_TIMEOUT,
		"Expected the HTLC to be held before being failed back."
	);

	service_node.stop().unwrap();
	payer_node.stop().unwrap();
}

/// A JIT channel payment to an offline client fails as in
/// [`lsps2_service_fails_payment_if_client_is_disconnected`], but with LSPS5 also enabled the LSP
/// first wakes the client through its webhook, so that the client is online if the payment is
/// retried. The client registers that webhook without having a channel with the LSP, as its
/// in-flight LSPS2 request counts as prior activity.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn lsps5_jit_channel_payment_incoming_notification() {
	let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
	let lsps2_service_config = LSPS2ServiceConfig {
		require_token: None,
		channel_opening_fee_ppm: 10_000,
		channel_over_provisioning_ppm: 100_000,
		max_payment_size_msat: 1_000_000_000,
		min_payment_size_msat: 0,
		min_channel_lifetime: 100,
		min_channel_opening_fee_msat: 1_000,
		max_client_to_self_delay: 1024,
		client_trusts_lsp: false,
		disable_client_reserve: false,
	};
	let (service_node, client_node, payer_node, service_logger) =
		setup_lsps5_nodes(&bitcoind, &electrsd, Some(lsps2_service_config)).await;

	let invoice_description =
		Bolt11InvoiceDescription::Direct(Description::new(String::from("lsps5")).unwrap()).into();
	let jit_invoice = client_node
		.bolt11_payment()
		.receive_via_jit_channel(100_000_000, &invoice_description, 1024)
		.unwrap();

	client_node
		.liquidity()
		.lsps5()
		.set_webhook(
			"test-app".to_string(),
			"https://127.0.0.1:1/webhook".to_string(),
			service_node.node_id(),
		)
		.expect("Failed to register webhook");

	// Stopped rather than just disconnected so that the client cannot reconnect on its own.
	client_node.stop().unwrap();
	exponential_backoff_poll(|| {
		let connected = service_node
			.list_peers()
			.iter()
			.any(|p| p.node_id == client_node.node_id() && p.is_connected);
		(!connected).then_some(())
	})
	.await;

	// The LSP can't open the JIT channel to the offline client, so it wakes it instead. Not waiting
	// on the payment, which fails.
	payer_node.bolt11_payment().send(&jit_invoice, None).unwrap();

	let notification_sent = service_logger.wait_for("LSPS5PaymentIncoming").await;
	assert!(
		notification_sent,
		"Expected a JIT channel payment to an offline client to trigger a payment_incoming notification."
	);

	service_node.stop().unwrap();
	payer_node.stop().unwrap();
}
