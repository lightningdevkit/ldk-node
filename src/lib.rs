// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

#![crate_name = "ldk_node"]

//! # LDK Node
//! A ready-to-go Lightning node library built using [LDK](https://lightningdevkit.org/) and
//! [BDK](https://bitcoindevkit.org/).
//!
//! LDK Node is a self-custodial Lightning node in library form. Its central goal is to provide a
//! small, simple, and straightforward interface that enables users to easily set up and run a
//! Lightning node with an integrated on-chain wallet. While minimalism is at its core, LDK Node
//! aims to be sufficiently modular and configurable to be useful for a variety of use cases.
//!
//! ## Getting Started
//!
//! The primary abstraction of the library is the [`Node`], which can be retrieved by setting up
//! and configuring a [`Builder`] to your liking and calling [`build`]. `Node` can then be
//! controlled via commands such as [`start`], [`stop`], [`open_channel`], [`send`], etc.:
//!
//! ```no_run
//! # #[cfg(not(feature = "uniffi"))]
//! # {
//! use std::str::FromStr;
//!
//! use ldk_node::bip39::{Mnemonic, WordCount};
//! use ldk_node::bitcoin::secp256k1::PublicKey;
//! use ldk_node::bitcoin::Network;
//! use ldk_node::entropy::NodeEntropy;
//! use ldk_node::lightning::ln::msgs::SocketAddress;
//! use ldk_node::lightning_invoice::Bolt11Invoice;
//! use ldk_node::Builder;
//!
//! fn main() {
//! 	let mut builder = Builder::new();
//! 	builder.set_network(Network::Testnet);
//! 	builder.set_chain_source_esplora("https://blockstream.info/testnet/api".to_string(), None);
//! 	builder.set_gossip_source_rgs(
//! 		"https://rapidsync.lightningdevkit.org/testnet/v2/snapshot".to_string(),
//! 	);
//!
//! 	let mnemonic = Mnemonic::generate(WordCount::Words24).unwrap();
//! 	let node_entropy = NodeEntropy::from_bip39_mnemonic(mnemonic, None);
//! 	let node = builder.build(node_entropy).unwrap();
//!
//! 	node.start().unwrap();
//!
//! 	let funding_address = node.onchain_payment().new_address();
//!
//! 	// .. fund address ..
//!
//! 	let node_id = PublicKey::from_str("NODE_ID").unwrap();
//! 	let node_addr = SocketAddress::from_str("IP_ADDR:PORT").unwrap();
//! 	node.open_channel(node_id, node_addr, 10000, None, None, None).unwrap();
//!
//! 	let event = node.wait_next_event();
//! 	println!("EVENT: {:?}", event);
//! 	node.event_handled();
//!
//! 	let invoice = Bolt11Invoice::from_str("INVOICE_STR").unwrap();
//! 	node.bolt11_payment().send(&invoice, None).unwrap();
//!
//! 	node.stop().unwrap();
//! }
//! # }
//! ```
//!
//! [`build`]: Builder::build
//! [`start`]: Node::start
//! [`stop`]: Node::stop
//! [`open_channel`]: Node::open_channel
//! [`send`]: Bolt11Payment::send
#![cfg_attr(not(feature = "uniffi"), deny(missing_docs))]
#![deny(rustdoc::broken_intra_doc_links)]
#![deny(rustdoc::private_intra_doc_links)]
#![allow(bare_trait_objects)]
#![allow(ellipsis_inclusive_range_patterns)]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(not(any(feature = "chain-esplora", feature = "chain-bitcoind")))]
compile_error!("at least one chain source feature must be enabled");

mod balance;
mod builder;
mod chain;
pub mod config;
mod connection;
mod data_store;
pub mod entropy;
mod error;
mod event;
mod fee_estimator;
mod ffi;
mod gossip;
pub mod graph;
mod hex_utils;
pub mod io;
pub mod liquidity;
mod lnurl_auth;
pub mod logger;
mod message_handler;
pub mod payment;
mod peer_store;
pub mod probing;
mod runtime;
mod scoring;
mod tx_broadcaster;
mod types;
mod util;
mod wallet;

use std::default::Default;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(cycle_tests)]
use std::{any::Any, sync::Weak};

pub use balance::{BalanceDetails, LightningBalance, PendingSweepBalance};
pub use bip39;
pub use bitcoin;
use bitcoin::secp256k1::PublicKey;
#[cfg(feature = "uniffi")]
pub use bitcoin::FeeRate;
use bitcoin::{Address, Amount, BlockHash, Network};
pub use builder::{BuildError, Builder};
use chain::ChainSource;
use config::{
	default_user_config, may_announce_channel, AsyncPaymentsRole, ChannelConfig, Config,
	LNURL_AUTH_TIMEOUT_SECS, NODE_ANN_BCAST_INTERVAL, PAYJOIN_RESUME_INTERVAL,
	PAYJOIN_SESSION_CLEANUP_INTERVAL, PEER_RECONNECTION_INTERVAL, RGS_SYNC_INTERVAL,
};
use connection::ConnectionManager;
pub use error::Error as NodeError;
use error::Error;
pub use event::{Event, SpliceFailureReason, SpliceOutput, SpliceParameters};
use event::{EventHandler, EventQueue};
use fee_estimator::{
	max_funding_feerate, rbf_splice_feerates, ConfirmationTarget, FeeEstimator, OnchainFeeEstimator,
};
#[cfg(feature = "uniffi")]
use ffi::*;
use gossip::GossipSource;
use graph::NetworkGraph;
use io::utils::update_and_persist_node_metrics;
pub use lightning;
use lightning::chain::BlockLocator;
use lightning::impl_writeable_tlv_based;
use lightning::ln::channel_state::ChannelDetails as LdkChannelDetails;
pub use lightning::ln::channel_state::{
	ChannelShutdownState, InboundHTLCDetails, InboundHTLCStateDetails, OutboundHTLCDetails,
	OutboundHTLCStateDetails,
};
use lightning::ln::channelmanager::PaymentId;
use lightning::ln::funding::{
	FundingBuilder, FundingContribution, FundingContributionError, FundingTemplate,
};
use lightning::ln::msgs::{BaseMessageHandler, SocketAddress};
use lightning::ln::peer_handler::CustomMessageHandler;
use lightning::routing::gossip::NodeAlias;
use lightning::sign::EntropySource;
use lightning::util::config::{ChannelConfig as LdkChannelConfig, ChannelConfigUpdate};
use lightning::util::persist::KVStore;
use lightning::util::wallet_utils::{ConfirmedUtxo, Wallet as LdkWallet};
use lightning_background_processor::process_events_async;
pub use lightning_invoice;
pub use lightning_liquidity;
pub use lightning_types;
use lightning_types::features::{
	ChannelTypeFeatures, InitFeatures, NodeFeatures as LdkNodeFeatures,
};
use liquidity::LiquiditySource;
use lnurl_auth::LnurlAuth;
use logger::{log_debug, log_error, log_info, log_trace, LdkLogger, Logger};
use payment::asynchronous::om_mailbox::OnionMessageMailbox;
use payment::asynchronous::static_invoice_store::StaticInvoiceStore;
pub use payment::forwarding_store::aggregate_channel_pair_stats;
use payment::forwarding_store::{run_forwarded_payment_aggregation, ForwardingStore};
use payment::{
	Bolt11Payment, Bolt12Payment, ForwardingAnalytics, NodeOffersMessageHandler, OnchainPayment,
	PaymentDetails, PaymentDetailsPage, SpontaneousPayment,
};
#[cfg(feature = "unified-payments")]
use payment::{HRNResolver, UnifiedPayment};
use peer_store::{PeerInfo, PeerStore};
#[cfg(feature = "uniffi")]
pub use probing::ArcedProbingConfigBuilder as ProbingConfigBuilder;
pub use probing::ProbingConfigError;
use probing::{run_prober, Prober};
use runtime::Runtime;
pub use tokio;
use types::{
	Broadcaster, BumpTransactionEventHandler, ChainMonitor, ChannelManager, DynStore, Graph,
	KeysManager, OnionMessenger, PaymentStore, PeerManager, Router, Scorer, Sweeper, Wallet,
};
pub use types::{
	ChannelCounterparty, ChannelDetails, CustomTlvRecord, PeerDetails, ReserveType, UserChannelId,
};
#[cfg(feature = "storage-vss")]
pub use vss_client;

use crate::config::{LIQUIDITY_DISCOVERY_RETRY_INITIAL_DELAY, LIQUIDITY_DISCOVERY_RETRY_MAX_DELAY};
use crate::ffi::{maybe_deref, maybe_map_fee_rate_opt, maybe_wrap, FfiFeeRate};
use crate::liquidity::Liquidity;
use crate::payment::payjoin::manager::PayjoinManager;
use crate::payment::PayjoinPayment;
use crate::scoring::setup_background_pathfinding_scores_sync;
use crate::wallet::{FundingAmount, DUST_LIMIT_SATS};

#[cfg(not(feature = "uniffi"))]
type NodeFeatures = LdkNodeFeatures;
#[cfg(feature = "uniffi")]
type NodeFeatures = Arc<crate::ffi::NodeFeatures>;

#[cfg(feature = "uniffi")]
uniffi::include_scaffolding!("ldk_node");

#[cfg(cycle_tests)]
/// A list of [`Weak`]s which can be used to check that a [`Node`]'s inner fields are being
/// properly released after the [`Node`] is dropped.
pub struct LeakChecker(Vec<Weak<dyn Any + Send + Sync>>);

#[cfg(cycle_tests)]
impl LeakChecker {
	/// Asserts that all the stored [`Weak`]s point to contents which have been freed.
	///
	/// This will (obviously) panic if the [`Node`] has not yet been dropped.
	pub fn assert_no_leaks(&self) {
		for weak in self.0.iter() {
			assert_eq!(weak.strong_count(), 0);
		}
	}
}

fn peer_may_negotiate_anchor_channel_type(
	config: &Config, their_init_features: &InitFeatures,
) -> bool {
	their_init_features.supports_anchors_zero_fee_htlc_tx()
		|| (config.anchor_channels_config.enable_zero_fee_commitments
			&& their_init_features.supports_anchor_zero_fee_commitments())
}

fn requires_anchor_channel_type(channel_type: &ChannelTypeFeatures) -> bool {
	channel_type.requires_anchors_zero_fee_htlc_tx()
		|| channel_type.requires_anchor_zero_fee_commitments()
}

/// The main interface object of LDK Node, wrapping the necessary LDK and BDK functionalities.
///
/// Needs to be initialized and instantiated through [`Builder::build`].
pub struct Node {
	runtime: Arc<Runtime>,
	stop_sender: tokio::sync::watch::Sender<()>,
	background_processor_stop_sender: tokio::sync::watch::Sender<()>,
	config: Arc<Config>,
	wallet: Arc<Wallet>,
	chain_source: Arc<ChainSource>,
	tx_broadcaster: Arc<Broadcaster>,
	fee_estimator: Arc<OnchainFeeEstimator>,
	event_queue: Arc<EventQueue<Arc<Logger>>>,
	channel_manager: Arc<ChannelManager>,
	chain_monitor: Arc<ChainMonitor>,
	output_sweeper: Arc<Sweeper>,
	peer_manager: Arc<PeerManager>,
	onion_messenger: Arc<OnionMessenger>,
	offers_message_handler: Arc<NodeOffersMessageHandler>,
	connection_manager: Arc<ConnectionManager<Arc<Logger>>>,
	keys_manager: Arc<KeysManager>,
	network_graph: Arc<Graph>,
	gossip_source: Arc<GossipSource>,
	pathfinding_scores_sync_url: Option<String>,
	liquidity_source: Arc<LiquiditySource<Arc<Logger>>>,
	kv_store: Arc<DynStore>,
	logger: Arc<Logger>,
	_router: Arc<Router>,
	scorer: Arc<Mutex<Scorer>>,
	peer_store: Arc<PeerStore<Arc<Logger>>>,
	payment_store: Arc<PaymentStore>,
	forwarding_store: Arc<ForwardingStore>,
	forwarded_payment_aggregation_retention_secs: u64,
	lnurl_auth: Arc<LnurlAuth>,
	is_running: Arc<RwLock<bool>>,
	node_metrics: Arc<PersistedNodeMetrics>,
	om_mailbox: Option<Arc<OnionMessageMailbox>>,
	async_payments_role: Option<AsyncPaymentsRole>,
	pending_funding_fee_rates: Arc<Mutex<std::collections::HashMap<u128, bitcoin::FeeRate>>>,
	#[cfg(feature = "unified-payments")]
	hrn_resolver: HRNResolver,
	prober: Option<Arc<Prober>>,
	#[cfg(cycle_tests)]
	_leak_checker: LeakChecker,
	payjoin_manager: Option<Arc<PayjoinManager>>,
}

impl Node {
	/// Starts the necessary background tasks, such as handling events coming from user input,
	/// LDK/BDK, and the peer-to-peer network.
	///
	/// This will try to auto-detect an outer pre-existing runtime, e.g., to avoid stacking Tokio
	/// runtime contexts. Note we require the outer runtime to be of the `multithreaded` flavor.
	///
	/// After this returns, the [`Node`] instance can be controlled via the provided API methods in
	/// a thread-safe manner.
	pub fn start(&self) -> Result<(), Error> {
		// Acquire a run lock and hold it until we're setup.
		let mut is_running_lock = self.is_running.write().expect("lock");
		if *is_running_lock {
			return Err(Error::AlreadyRunning);
		}

		match self.start_inner(&mut is_running_lock) {
			Ok(()) => Ok(()),
			Err(e) => {
				// Startup spawns background tasks before it can fail, e.g., when binding our
				// listening addresses. Wind them all back down rather than leaving them running
				// behind a node that never came up.
				self.shutdown();
				Err(e)
			},
		}
	}

	fn start_inner(&self, is_running_lock: &mut bool) -> Result<(), Error> {
		log_info!(
			self.logger,
			"Starting up LDK Node with node ID {} on network: {}",
			self.node_id(),
			self.config.network
		);

		self.runtime.allow_cancellable_background_task_spawns();

		let manager_owns_any_0fc_channels =
			self.channel_manager.list_channels().into_iter().any(|channel| {
				channel
					.channel_shutdown_state
					.map_or(true, |s| s != ChannelShutdownState::ShutdownComplete)
					&& channel
						.channel_type
						.as_ref()
						.map_or(false, |c| c.requires_anchor_zero_fee_commitments())
			});
		let monitor_owns_any_0fc_channels =
			self.chain_monitor.list_monitors().into_iter().any(|channel_id| {
				self.chain_monitor
					.get_monitor(channel_id)
					.map(|monitor| {
						monitor.channel_type_features().requires_anchor_zero_fee_commitments()
					})
					.unwrap_or(false)
			});
		let zero_fee_commitments_support_required = manager_owns_any_0fc_channels
			|| monitor_owns_any_0fc_channels
			|| self.config.anchor_channels_config.enable_zero_fee_commitments;

		// Record the node's channel outputs for channels not reported by a producer: ones opened
		// before this node recorded channel facts, and ones whose report failed in an earlier session.
		// Before anything syncs, so that a close or a sweep the first sync finds is classified
		// against them.
		self.runtime.block_on(self.wallet.record_channel_outputs());

		// A splice round recorded when this node signed it is taken back once LDK reports the
		// negotiation failed or the channel closed. LDK reports the loss of a negotiation its last
		// channel manager write carried mid-way, but a round committed, negotiated and signed
		// since that write gets no report if the node stopped before the next one, so drop what
		// LDK's persisted state does not track before anything runs on the records: nothing has
		// synced and no background task has started yet, so a failure here fails the start
		// cleanly. A channel LDK no longer lists is left to its `ChannelClosed` event.
		let channels = self.channel_manager.list_channels();

		// Channels opened before LDK made splice depths independent of the channel's minimum
		// depth, or while the counterparty's trust differed, get the splice depths we'd set now.
		for channel in &channels {
			let trusted = trusts_peer_0conf(
				&self.config,
				&self.liquidity_source,
				&channel.counterparty.node_id,
			);
			if let Err(e) =
				apply_zero_conf_splice_min_depths(&self.channel_manager, channel, trusted)
			{
				log_error!(
					self.logger,
					"Failed to set splice minimum depths of zero-conf channel {}: {:?}",
					channel.channel_id,
					e
				);
			}
		}

		self.runtime.block_on(self.wallet.drop_splice_rounds_lost_across_restart(
			|channel_id| {
				channels.iter().find(|channel| channel.channel_id == channel_id).map(|channel| {
					wallet::tracked_splice_rounds(
						channel.splice_details.as_ref(),
						channel.funding_txo,
					)
				})
			},
		))?;

		// See `Wallet::unlock_unreferenced_outpoints`. The locks still needed are those of a splice
		// round LDK still tracks, which lists the inputs this node contributed to it, and those
		// the wallet recorded for the funding transaction of a channel that is still around.
		// Without that record for a channel awaiting its funding's confirmation, its locks cannot
		// be told apart from leftovers, and every lock is kept. An output this releases although a
		// broadcast transaction spends it is spent again in the wallet's view by the next sync.
		let mut referenced: std::collections::HashSet<bitcoin::OutPoint> = channels
			.iter()
			.filter_map(|channel| channel.splice_details.as_ref())
			.flat_map(|splice| splice.candidates.iter())
			.filter_map(|candidate| candidate.contribution.as_ref())
			.flat_map(|contribution| contribution.inputs().iter().map(|input| input.outpoint()))
			.collect();
		let mut has_untracked_funding = false;
		for channel in channels.iter().filter(|channel| channel.is_outbound) {
			let Some(funding_txo) = channel.funding_txo else {
				continue;
			};
			let inputs =
				self.runtime.block_on(self.wallet.locked_funding_inputs(&funding_txo.txid));
			has_untracked_funding |= inputs.is_empty()
				&& channel.confirmations.map_or(true, |confirmations| confirmations == 0);
			referenced.extend(inputs);
		}
		self.runtime.block_on(self.wallet.unlock_unreferenced_outpoints(|outpoint| {
			has_untracked_funding || referenced.contains(outpoint)
		}))?;

		// Synchronize Lightning chain state before peers or event processing can act on stale
		// confirmations. Each restored ChannelMonitor may have been persisted at a different tip.
		self.runtime.block_on(self.chain_source.initialize_wallets(
			self.stop_sender.subscribe(),
			Arc::clone(&self.wallet),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.offers_message_handler),
			Arc::clone(&self.chain_monitor),
			Arc::clone(&self.output_sweeper),
			zero_fee_commitments_support_required,
		))?;

		// Spawn background task continuously syncing onchain, lightning, and fee rate cache.
		let stop_sync_receiver = self.stop_sender.subscribe();
		let chain_source = Arc::clone(&self.chain_source);
		let sync_wallet = Arc::clone(&self.wallet);
		let sync_cman = Arc::clone(&self.channel_manager);
		let sync_offers = Arc::clone(&self.offers_message_handler);
		let sync_cmon = Arc::clone(&self.chain_monitor);
		let sync_sweeper = Arc::clone(&self.output_sweeper);
		self.runtime.spawn_background_task(async move {
			chain_source
				.continuously_sync_wallets(
					stop_sync_receiver,
					sync_wallet,
					sync_cman,
					sync_offers,
					sync_cmon,
					sync_sweeper,
				)
				.await;
		});

		if self.gossip_source.is_rgs() {
			let gossip_source = Arc::clone(&self.gossip_source);
			let gossip_sync_logger = Arc::clone(&self.logger);
			let mut stop_gossip_sync = self.stop_sender.subscribe();
			self.runtime.spawn_cancellable_background_task(async move {
				let mut interval = tokio::time::interval(RGS_SYNC_INTERVAL);
				loop {
					tokio::select! {
						_ = stop_gossip_sync.changed() => {
							log_debug!(
								gossip_sync_logger,
								"Stopping background syncing RGS gossip data.",
							);
							return;
						}
						_ = interval.tick() => {
							let now = Instant::now();
							match gossip_source.update_rgs_snapshot().await {
								Ok(_updated_timestamp) => {
									log_info!(
										gossip_sync_logger,
										"Background sync of RGS gossip data finished in {}ms.",
										now.elapsed().as_millis()
									);
								}
								Err(e) => {
									log_error!(
										gossip_sync_logger,
										"Background sync of RGS gossip data failed: {}",
										e
									);
								}
							}
						}
					}
				}
			});
		}

		if let Some(pathfinding_scores_sync_url) = self.pathfinding_scores_sync_url.as_ref() {
			setup_background_pathfinding_scores_sync(
				pathfinding_scores_sync_url.clone(),
				Arc::clone(&self.scorer),
				Arc::clone(&self.node_metrics),
				Arc::clone(&self.kv_store),
				Arc::clone(&self.logger),
				Arc::clone(&self.runtime),
				self.stop_sender.subscribe(),
			);
		}

		if let Some(listening_addresses) = &self.config.listening_addresses {
			// Setup networking
			let peer_manager_connection_handler = Arc::clone(&self.peer_manager);
			let listening_logger = Arc::clone(&self.logger);

			let logger = Arc::clone(&listening_logger);
			let listening_addrs = listening_addresses.clone();
			let listeners = self.runtime.block_on(async move {
				let mut bind_addrs = Vec::with_capacity(listening_addrs.len());

				for listening_addr in &listening_addrs {
					let resolved =
						tokio::net::lookup_host(listening_addr.to_string()).await.map_err(|e| {
							log_error!(
								logger,
								"Unable to resolve listening address: {:?}. Error details: {}",
								listening_addr,
								e,
							);
							Error::InvalidSocketAddress
						})?;
					bind_addrs.extend(resolved);
				}

				let mut listeners = Vec::new();

				// Try to bind to all addresses
				for addr in &bind_addrs {
					match tokio::net::TcpListener::bind(addr).await {
						Ok(listener) => {
							log_trace!(logger, "Listener bound to {}", addr);
							listeners.push(listener);
						},
						Err(e) => {
							log_error!(
								logger,
								"Failed to bind to {}: {} - is something else already listening?",
								addr,
								e
							);
							return Err(Error::InvalidSocketAddress);
						},
					}
				}

				Ok(listeners)
			})?;

			for listener in listeners {
				let logger = Arc::clone(&listening_logger);
				let peer_mgr = Arc::clone(&peer_manager_connection_handler);
				let mut stop_listen = self.stop_sender.subscribe();
				let runtime = Arc::clone(&self.runtime);
				self.runtime.spawn_cancellable_background_task(async move {
					loop {
						tokio::select! {
							_ = stop_listen.changed() => {
								log_debug!(
									logger,
									"Stopping listening to inbound connections."
								);
								break;
							}
							res = listener.accept() => {
								let tcp_stream = match res {
									Ok((tcp_stream, _)) => tcp_stream,
									Err(e) => {
										log_error!(logger, "Failed to accept inbound connection: {}", e);
										continue;
									},
								};
								let peer_mgr = Arc::clone(&peer_mgr);
								let logger = Arc::clone(&logger);
								runtime.spawn_cancellable_background_task(async move {
									let tcp_stream = match tcp_stream.into_std() {
										Ok(tcp_stream) => tcp_stream,
										Err(e) => {
											log_error!(logger, "Failed to convert inbound connection: {}", e);
											return;
										},
									};
									lightning_net_tokio::setup_inbound(
										Arc::clone(&peer_mgr),
										tcp_stream,
									)
										.await;
								});
							}
						}
					}
				});
			}
		}

		if !self.config.disable_lightning_connections {
			// Regularly reconnect to persisted peers.
			let connect_cm = Arc::clone(&self.connection_manager);
			let connect_pm = Arc::clone(&self.peer_manager);
			let connect_logger = Arc::clone(&self.logger);
			let connect_peer_store = Arc::clone(&self.peer_store);
			let mut stop_connect = self.stop_sender.subscribe();
			self.runtime.spawn_cancellable_background_task(async move {
				let mut interval = tokio::time::interval(PEER_RECONNECTION_INTERVAL);
				interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
				loop {
					tokio::select! {
							_ = stop_connect.changed() => {
								log_debug!(
									connect_logger,
									"Stopping reconnecting known peers."
								);
								return;
							}
							_ = interval.tick() => {
								let pm_peers = connect_pm
									.list_peers()
									.iter()
									.map(|peer| peer.counterparty_node_id)
									.collect::<Vec<_>>();

								for peer_info in connect_peer_store.list_peers().iter().filter(|info| !pm_peers.contains(&info.node_id)) {
									let _ = connect_cm.do_connect_peer(
										peer_info.node_id,
										peer_info.address.clone(),
										).await;
								}
							}
					}
				}
			});
		} else {
			log_info!(
				self.logger,
				"Lightning peer networking is disabled for both inbound and outbound connections."
			);
		}

		// Periodically prune LSPS2 state so expired leases and cache targets don't accumulate.
		let lsps2_client = self.liquidity_source.lsps2_client();
		let prune_logger = Arc::clone(&self.logger);
		let mut stop_pruning = self.stop_sender.subscribe();
		self.runtime.spawn_cancellable_background_task(async move {
			let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
			interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
			loop {
				tokio::select! {
					_ = stop_pruning.changed() => return,
					_ = interval.tick() => {
						if let Err(error) = lsps2_client.prune_stale_leases().await {
							log_error!(prune_logger, "Failed pruning stale LSPS2 leases: {}", error);
						}
						if let Err(error) = lsps2_client.prune_stale_cache_targets().await {
							log_error!(prune_logger, "Failed pruning stale LSPS2 cache targets: {}", error);
						}
					},
				}
			}
		});

		// Regularly broadcast node announcements.
		let bcast_cm = Arc::clone(&self.channel_manager);
		let bcast_pm = Arc::clone(&self.peer_manager);
		let bcast_config = Arc::clone(&self.config);
		let bcast_store = Arc::clone(&self.kv_store);
		let bcast_logger = Arc::clone(&self.logger);
		let bcast_node_metrics = Arc::clone(&self.node_metrics);
		let mut stop_bcast = self.stop_sender.subscribe();
		let node_alias = self.config.node_alias.clone();
		if may_announce_channel(&self.config).is_ok() {
			self.runtime.spawn_cancellable_background_task(async move {
				// We check every 30 secs whether our last broadcast is NODE_ANN_BCAST_INTERVAL away.
				#[cfg(not(test))]
				let mut interval = tokio::time::interval(Duration::from_secs(30));
				#[cfg(test)]
				let mut interval = tokio::time::interval(Duration::from_secs(5));
				loop {
					tokio::select! {
						_ = stop_bcast.changed() => {
							log_debug!(
								bcast_logger,
								"Stopping broadcasting node announcements.",
								);
							return;
						}
						_ = interval.tick() => {
							let skip_broadcast = match bcast_node_metrics.read().expect("lock").latest_node_announcement_broadcast_timestamp {
								Some(latest_bcast_time_secs) => {
									// Skip if the time hasn't elapsed yet.
									let next_bcast_unix_time = SystemTime::UNIX_EPOCH + Duration::from_secs(latest_bcast_time_secs) + NODE_ANN_BCAST_INTERVAL;
									next_bcast_unix_time.elapsed().is_err()
								}
								None => {
									// Don't skip if we haven't broadcasted before.
									false
								}
							};

							if skip_broadcast {
								continue;
							}

							if !bcast_cm.list_channels().iter().any(|chan| chan.is_announced && chan.is_channel_ready) {
								// Skip if we don't have any public channels that are ready.
								continue;
							}

							if bcast_pm.list_peers().is_empty() {
								// Skip if we don't have any connected peers to gossip to.
								continue;
							}

							let addresses = if let Some(announcement_addresses) = bcast_config.announcement_addresses.clone() {
								announcement_addresses
							} else if let Some(listening_addresses) = bcast_config.listening_addresses.clone() {
								listening_addresses
							} else {
								debug_assert!(false, "We checked whether the node may announce, so listening addresses should always be set");
								continue;
							};

							if let Some(node_alias) = node_alias.as_ref() {
								bcast_pm.broadcast_node_announcement([0; 3], node_alias.0, addresses);

								let unix_time_secs_opt =
									SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
								update_and_persist_node_metrics(
									&bcast_node_metrics,
									&*bcast_store,
									Arc::clone(&bcast_logger),
									|m| m.latest_node_announcement_broadcast_timestamp = unix_time_secs_opt,
								)
								.await
								.unwrap_or_else(|e| {
									log_error!(bcast_logger, "Persistence failed: {}", e);
								});
							} else {
								debug_assert!(false, "We checked whether the node may announce, so node alias should always be set");
								continue
							}
						}
					}
				}
			});
		}

		let stop_tx_bcast = self.stop_sender.subscribe();
		let chain_source = Arc::clone(&self.chain_source);
		self.runtime.spawn_cancellable_background_task(async move {
			chain_source.continuously_process_broadcast_queue(stop_tx_bcast).await
		});

		let retention_secs = self.forwarded_payment_aggregation_retention_secs;
		let stop_aggregation = self.stop_sender.subscribe();
		let forwarding_store = Arc::clone(&self.forwarding_store);
		self.runtime.spawn_cancellable_background_task(async move {
			run_forwarded_payment_aggregation(stop_aggregation, forwarding_store, retention_secs)
				.await;
		});

		let bump_tx_event_handler = Arc::new(BumpTransactionEventHandler::new(
			Arc::clone(&self.tx_broadcaster),
			Arc::new(LdkWallet::new(Arc::clone(&self.wallet), Arc::clone(&self.logger))),
			Arc::clone(&self.keys_manager),
			Arc::clone(&self.logger),
		));

		let static_invoice_store = if let Some(AsyncPaymentsRole::Server) = self.async_payments_role
		{
			Some(StaticInvoiceStore::new(Arc::clone(&self.kv_store)))
		} else {
			None
		};

		let event_handler = Arc::new(EventHandler::new(
			Arc::clone(&self.event_queue),
			Arc::clone(&self.wallet),
			bump_tx_event_handler,
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.chain_monitor),
			Arc::clone(&self.connection_manager),
			Arc::clone(&self.output_sweeper),
			Arc::clone(&self.network_graph),
			Arc::clone(&self.liquidity_source),
			Arc::clone(&self.payment_store),
			Arc::clone(&self.forwarding_store),
			Arc::clone(&self.peer_store),
			Arc::clone(&self.keys_manager),
			static_invoice_store,
			Arc::clone(&self.onion_messenger),
			self.om_mailbox.clone(),
			self.prober.clone(),
			Arc::clone(&self.runtime),
			Arc::clone(&self.logger),
			Arc::clone(&self.config),
			Arc::clone(&self.pending_funding_fee_rates),
		));

		if let Some(prober) = self.prober.clone() {
			let stop_rx = self.stop_sender.subscribe();
			self.runtime.spawn_cancellable_background_task(async move {
				run_prober(prober, stop_rx).await;
			});
		}

		// Setup background processing
		let background_persister = Arc::clone(&self.kv_store);
		let background_event_handler = Arc::clone(&event_handler);
		let background_chain_mon = Arc::clone(&self.chain_monitor);
		let background_chan_man = Arc::clone(&self.channel_manager);
		let background_gossip_sync = self.gossip_source.as_gossip_sync();
		let background_peer_man = Arc::clone(&self.peer_manager);
		let background_liquidity_man = self.liquidity_source.liquidity_manager();
		let background_sweeper = Arc::clone(&self.output_sweeper);
		let background_onion_messenger = Arc::clone(&self.onion_messenger);
		let background_logger = Arc::clone(&self.logger);
		let background_error_logger = Arc::clone(&self.logger);
		let background_scorer = Arc::clone(&self.scorer);
		let stop_bp = self.background_processor_stop_sender.subscribe();
		let sleeper_logger = Arc::clone(&self.logger);
		let sleeper = move |d| {
			let mut stop = stop_bp.clone();
			let sleeper_logger = Arc::clone(&sleeper_logger);
			Box::pin(async move {
				tokio::select! {
					_ = stop.changed() => {
						log_debug!(
							sleeper_logger,
							"Stopping processing events.",
						);
						true
					}
					_ = tokio::time::sleep(d) => {
						false
					}
				}
			})
		};

		self.runtime.spawn_background_processor_task(async move {
			process_events_async(
				background_persister,
				|e| background_event_handler.handle_event(e),
				background_chain_mon,
				background_chan_man,
				Some(background_onion_messenger),
				background_gossip_sync,
				background_peer_man,
				Some(background_liquidity_man),
				Some(background_sweeper),
				background_logger,
				Some(background_scorer),
				sleeper,
				true,
				|| {
					Some(
						SystemTime::now()
							.duration_since(SystemTime::UNIX_EPOCH)
							.expect("current time should not be earlier than the Unix epoch"),
					)
				},
			)
			.await
			.unwrap_or_else(|e| {
				log_error!(background_error_logger, "Failed to process events: {}", e);
				panic!("Failed to process events");
			});
		});

		let mut stop_liquidity_handler = self.stop_sender.subscribe();
		let liquidity_handler = Arc::clone(&self.liquidity_source);
		let liquidity_logger = Arc::clone(&self.logger);
		let discovery_cm = Arc::clone(&self.connection_manager);
		let disable_lightning_connections = self.config.disable_lightning_connections;
		self.runtime.spawn_background_task(async move {
			// Spawn discovery for configured LSPs in parallel.
			let discovery_logger = Arc::clone(&liquidity_logger);
			let mut discovery_set = tokio::task::JoinSet::new();
			if !disable_lightning_connections {
				for (node_id, address) in liquidity_handler.get_all_lsp_details() {
					let cm = Arc::clone(&discovery_cm);
					let logger = Arc::clone(&discovery_logger);
					let ls = Arc::clone(&liquidity_handler);
					discovery_set.spawn(async move {
						connect_and_discover_lsp(&cm, &ls, &logger, node_id, address).await;
					});
				}
			}

			let mut discovery_done = false;
			loop {
				tokio::select! {
					  _ = stop_liquidity_handler.changed() => {
						  log_debug!(
							  liquidity_logger,
							  "Stopping processing liquidity events.",
						  );
						   discovery_set.shutdown().await;
						  return;
					  }
					  _ = liquidity_handler.handle_next_event() => {}
					  res = discovery_set.join_next(), if !discovery_done => {
						if res.is_none() {
							liquidity_handler.mark_discovery_done();
							discovery_done = true;
							log_info!(
								liquidity_logger,
								"LSP protocols discovery complete.",
							);
							if let Err(error) = liquidity_handler
								.lsps2_client()
								.refill_cached_leases(&discovery_cm)
								.await
							{
								log_error!(
									liquidity_logger,
									"Failed scheduling LSPS2 lease cache refills: {}",
									error
								);
							}
						}
					}
				}
			}
		});

		if !self.config.disable_lightning_connections {
			// Retry protocol discovery for any LSPs that failed the startup batch, backing off up to a
			// cap and then retrying at that cap until every configured LSP has been discovered.
			let mut stop_retry = self.stop_sender.subscribe();
			let retry_ls = Arc::clone(&self.liquidity_source);
			let retry_logger = Arc::clone(&self.logger);
			let retry_cm = Arc::clone(&self.connection_manager);
			self.runtime.spawn_cancellable_background_task(async move {
				let mut backoff = LIQUIDITY_DISCOVERY_RETRY_INITIAL_DELAY;
				loop {
					tokio::select! {
							_ = stop_retry.changed() => return,
							_ = tokio::time::sleep(backoff) => {},
					}

					let undiscovered_lsps = retry_ls.get_undiscovered_lsps();
					if undiscovered_lsps.is_empty() {
						break;
					}

					let mut discovery_set = tokio::task::JoinSet::new();
					for (node_id, address) in undiscovered_lsps {
						let cm = Arc::clone(&retry_cm);
						let ls = Arc::clone(&retry_ls);
						let logger = Arc::clone(&retry_logger);
						discovery_set.spawn(async move {
							connect_and_discover_lsp(&cm, &ls, &logger, node_id, address).await;
						});
					}
					discovery_set.join_all().await;
					backoff = (backoff * 2).min(LIQUIDITY_DISCOVERY_RETRY_MAX_DELAY);
				}
			});
		}

		if let Some(payjoin_manager) = self.payjoin_manager.as_ref() {
			// Periodically resume payjoin sessions.
			let resume_payjoin_manager = Arc::clone(payjoin_manager);
			let resume_logger = Arc::clone(&self.logger);
			let mut stop_resume = self.stop_sender.subscribe();
			self.runtime.spawn_cancellable_background_task(async move {
				let mut interval = tokio::time::interval(PAYJOIN_RESUME_INTERVAL);
				interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
				loop {
					tokio::select! {
						_ = stop_resume.changed() => {
							log_debug!(resume_logger, "Stopping payjoin session resume task.");
							return;
						}
						_ = interval.tick() => {
							if let Err(e) = resume_payjoin_manager.resume_payjoin_sessions(stop_resume.clone()).await {
								log_error!(resume_logger, "Failed to resume payjoin sessions: {:?}", e);
							}
						}
					}
				}
			});

			// Rebroadcast pending payjoin fallbacks on chain tip changes. Kept apart from the resume
			// task so a session that holds up resumption can't hold up the fallbacks too.
			let fallback_payjoin_manager = Arc::clone(payjoin_manager);
			let fallback_logger = Arc::clone(&self.logger);
			let mut stop_fallback = self.stop_sender.subscribe();
			self.runtime.spawn_cancellable_background_task(async move {
				let mut interval = tokio::time::interval(PAYJOIN_RESUME_INTERVAL);
				interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
				loop {
					tokio::select! {
						_ = stop_fallback.changed() => {
							log_debug!(fallback_logger, "Stopping payjoin fallback rebroadcast task.");
							return;
						}
						_ = interval.tick() => {
							fallback_payjoin_manager.rebroadcast_pending_fallbacks().await;
						}
					}
				}
			});

			// Periodically clean up old completed/failed payjoin sessions.
			let cleanup_payjoin_manager = Arc::clone(payjoin_manager);
			let cleanup_logger = Arc::clone(&self.logger);
			let mut stop_cleanup = self.stop_sender.subscribe();
			self.runtime.spawn_cancellable_background_task(async move {
				let mut interval = tokio::time::interval(PAYJOIN_SESSION_CLEANUP_INTERVAL);
				interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
				loop {
					tokio::select! {
						_ = stop_cleanup.changed() => {
							log_debug!(cleanup_logger, "Stopping payjoin session cleanup task.");
							return;
						}
						_ = interval.tick() => {
							if let Err(e) = cleanup_payjoin_manager.cleanup_old_sessions().await {
								log_error!(cleanup_logger, "Failed to cleanup old payjoin sessions: {:?}", e);
							}
						}
					}
				}
			});
		}

		log_info!(self.logger, "Startup complete.");
		*is_running_lock = true;
		Ok(())
	}

	/// Disconnects all peers, stops all running background tasks, and shuts down [`Node`].
	///
	/// After this returns most API methods will return [`Error::NotRunning`].
	pub fn stop(&self) -> Result<(), Error> {
		let mut is_running_lock = self.is_running.write().expect("lock");
		if !*is_running_lock {
			return Err(Error::NotRunning);
		}

		log_info!(self.logger, "Shutting down LDK Node with node ID {}...", self.node_id());

		self.shutdown();

		log_info!(self.logger, "Shutdown complete.");
		*is_running_lock = false;
		Ok(())
	}

	/// Winds down everything [`Node::start_inner`] may have brought up.
	///
	/// Unlike [`Node::stop`], this makes no assumption about how far startup progressed: it is
	/// also used to clean up after a [`Node::start`] that failed part-way through, in which case
	/// some of the background tasks below were never spawned and the shutdown signals accordingly
	/// find no receivers.
	fn shutdown(&self) {
		// Stop background tasks.
		match self.stop_sender.send(()) {
			Ok(()) => log_trace!(self.logger, "Sent shutdown signal to background tasks."),
			Err(_) => log_trace!(self.logger, "No background tasks to signal shutdown to."),
		}

		// Cancel cancellable background tasks
		self.runtime.abort_cancellable_background_tasks();

		// Disconnect all peers.
		self.peer_manager.disconnect_all_peers();
		log_debug!(self.logger, "Disconnected all network peers.");

		// Wait until non-cancellable background tasks (mod LDK's background processor) are done.
		self.runtime.wait_on_background_tasks();

		// Stop the background processor.
		match self.background_processor_stop_sender.send(()) {
			Ok(()) => log_trace!(self.logger, "Sent shutdown signal to background processor."),
			Err(_) => log_trace!(self.logger, "No background processor to signal shutdown to."),
		}

		// Finally, wait until background processing stopped, at least until a timeout is reached.
		self.runtime.wait_on_background_processor_task();

		#[cfg(tokio_unstable)]
		self.runtime.log_metrics();
	}

	/// Returns the status of the [`Node`].
	pub fn status(&self) -> NodeStatus {
		let is_running = *self.is_running.read().expect("lock");
		let network = self.config.network;
		let current_best_block = self.channel_manager.current_best_block().into();
		let locked_node_metrics = self.node_metrics.read().expect("lock");
		let latest_lightning_wallet_sync_timestamp =
			locked_node_metrics.latest_lightning_wallet_sync_timestamp;
		let latest_onchain_wallet_sync_timestamp =
			locked_node_metrics.latest_onchain_wallet_sync_timestamp;
		let latest_fee_rate_cache_update_timestamp =
			locked_node_metrics.latest_fee_rate_cache_update_timestamp;
		let latest_rgs_snapshot_timestamp =
			self.network_graph.get_last_rapid_gossip_sync_timestamp().map(|val| val as u64);
		let latest_pathfinding_scores_sync_timestamp =
			locked_node_metrics.latest_pathfinding_scores_sync_timestamp;
		let latest_node_announcement_broadcast_timestamp =
			locked_node_metrics.latest_node_announcement_broadcast_timestamp;
		let node_features = maybe_wrap(self.node_features());

		NodeStatus {
			is_running,
			network,
			current_best_block,
			latest_lightning_wallet_sync_timestamp,
			latest_onchain_wallet_sync_timestamp,
			latest_fee_rate_cache_update_timestamp,
			latest_rgs_snapshot_timestamp,
			latest_pathfinding_scores_sync_timestamp,
			latest_node_announcement_broadcast_timestamp,
			node_features,
		}
	}

	/// Returns the config with which the [`Node`] was initialized.
	pub fn config(&self) -> Config {
		self.config.as_ref().clone()
	}

	/// Returns the next event in the event queue, if currently available.
	///
	/// Will return `Some(..)` if an event is available and `None` otherwise.
	///
	/// **Note:** this will always return the same event until handling is confirmed via [`Node::event_handled`].
	///
	/// **Caution:** Users must handle events as quickly as possible to prevent a large event backlog,
	/// which can increase the memory footprint of [`Node`].
	pub fn next_event(&self) -> Option<Event> {
		self.event_queue.next_event()
	}

	/// Returns the next event in the event queue.
	///
	/// Will asynchronously poll the event queue until the next event is ready.
	///
	/// **Note:** this will always return the same event until handling is confirmed via [`Node::event_handled`].
	///
	/// **Caution:** Users must handle events as quickly as possible to prevent a large event backlog,
	/// which can increase the memory footprint of [`Node`].
	pub async fn next_event_async(&self) -> Event {
		self.event_queue.next_event_async().await
	}

	/// Returns the next event in the event queue.
	///
	/// Will block the current thread until the next event is available.
	///
	/// **Note:** this will always return the same event until handling is confirmed via [`Node::event_handled`].
	///
	/// **Caution:** Users must handle events as quickly as possible to prevent a large event backlog,
	/// which can increase the memory footprint of [`Node`].
	pub fn wait_next_event(&self) -> Event {
		let fut = self.event_queue.next_event_async();
		// We use our runtime for the sync variant to ensure `tokio::task::block_in_place` is
		// always called if we'd ever hit this in an outer runtime context.
		self.runtime.block_on(fut)
	}

	/// Confirm the last retrieved event handled.
	///
	/// **Note:** This **MUST** be called after each event has been handled.
	pub fn event_handled(&self) -> Result<(), Error> {
		// We use our runtime for the sync variant to ensure `tokio::task::block_in_place` is
		// always called if we'd ever hit this in an outer runtime context.
		let fut = self.event_queue.event_handled();
		self.runtime.block_on(fut).map_err(|e| {
			log_error!(
				self.logger,
				"Couldn't mark event handled due to persistence failure: {}",
				e
			);
			e
		})
	}

	/// Returns our own node id
	pub fn node_id(&self) -> PublicKey {
		self.channel_manager.get_our_node_id()
	}

	/// Returns our own listening addresses.
	pub fn listening_addresses(&self) -> Option<Vec<SocketAddress>> {
		self.config.listening_addresses.clone()
	}

	/// Returns the addresses that the node will announce to the network.
	pub fn announcement_addresses(&self) -> Option<Vec<SocketAddress>> {
		self.config
			.announcement_addresses
			.clone()
			.or_else(|| self.config.listening_addresses.clone())
	}

	/// Returns our node alias.
	pub fn node_alias(&self) -> Option<NodeAlias> {
		self.config.node_alias
	}

	/// Returns a payment handler allowing to create and pay [BOLT 11] invoices.
	///
	/// [BOLT 11]: https://github.com/lightning/bolts/blob/master/11-payment-encoding.md
	#[cfg(not(feature = "uniffi"))]
	pub fn bolt11_payment(&self) -> Bolt11Payment {
		Bolt11Payment::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.connection_manager),
			Arc::clone(&self.liquidity_source),
			Arc::clone(&self.payment_store),
			Arc::clone(&self.peer_store),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
		)
	}

	/// Returns a payment handler allowing to create and pay [BOLT 11] invoices.
	///
	/// [BOLT 11]: https://github.com/lightning/bolts/blob/master/11-payment-encoding.md
	#[cfg(feature = "uniffi")]
	pub fn bolt11_payment(&self) -> Arc<Bolt11Payment> {
		Arc::new(Bolt11Payment::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.connection_manager),
			Arc::clone(&self.liquidity_source),
			Arc::clone(&self.payment_store),
			Arc::clone(&self.peer_store),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
		))
	}

	/// Returns a payment handler allowing to create and pay [BOLT 12] offers and refunds.
	///
	/// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
	#[cfg(not(feature = "uniffi"))]
	pub fn bolt12_payment(&self) -> Bolt12Payment {
		Bolt12Payment::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.liquidity_source),
			Arc::clone(&self.connection_manager),
			Arc::clone(&self.keys_manager),
			Arc::clone(&self.payment_store),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
			self.async_payments_role,
		)
	}

	/// Returns a payment handler allowing to create and pay [BOLT 12] offers and refunds.
	///
	/// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
	#[cfg(feature = "uniffi")]
	pub fn bolt12_payment(&self) -> Arc<Bolt12Payment> {
		Arc::new(Bolt12Payment::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.liquidity_source),
			Arc::clone(&self.connection_manager),
			Arc::clone(&self.keys_manager),
			Arc::clone(&self.payment_store),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
			self.async_payments_role,
		))
	}

	/// Returns a payment handler allowing to send spontaneous ("keysend") payments.
	#[cfg(not(feature = "uniffi"))]
	pub fn spontaneous_payment(&self) -> SpontaneousPayment {
		SpontaneousPayment::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.keys_manager),
			Arc::clone(&self.payment_store),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
		)
	}

	/// Returns a payment handler allowing to send spontaneous ("keysend") payments.
	#[cfg(feature = "uniffi")]
	pub fn spontaneous_payment(&self) -> Arc<SpontaneousPayment> {
		Arc::new(SpontaneousPayment::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.keys_manager),
			Arc::clone(&self.payment_store),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
		))
	}

	/// Returns a payment handler allowing to send and receive on-chain payments.
	#[cfg(not(feature = "uniffi"))]
	pub fn onchain_payment(&self) -> OnchainPayment {
		OnchainPayment::new(
			Arc::clone(&self.wallet),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.runtime),
			Arc::clone(&self.logger),
		)
	}

	/// Returns a payment handler allowing to send and receive on-chain payments.
	#[cfg(feature = "uniffi")]
	pub fn onchain_payment(&self) -> Arc<OnchainPayment> {
		Arc::new(OnchainPayment::new(
			Arc::clone(&self.wallet),
			Arc::clone(&self.channel_manager),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.runtime),
			Arc::clone(&self.logger),
		))
	}

	/// Returns a payment handler that supports creating and paying to [BIP 21] URIs with on-chain,
	/// [BOLT 11], and [BOLT 12] payment options.
	///
	/// Also supports sending payments to [BIP 353] Human-Readable Names.
	///
	/// [BOLT 11]: https://github.com/lightning/bolts/blob/master/11-payment-encoding.md
	/// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
	/// [BIP 21]: https://github.com/bitcoin/bips/blob/master/bip-0021.mediawiki
	/// [BIP 353]: https://github.com/bitcoin/bips/blob/master/bip-0353.mediawiki
	#[cfg(all(feature = "unified-payments", not(feature = "uniffi")))]
	pub fn unified_payment(&self) -> UnifiedPayment {
		UnifiedPayment::new(
			self.onchain_payment().into(),
			self.bolt11_payment().into(),
			self.bolt12_payment().into(),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
			Arc::clone(&self.runtime),
			self.hrn_resolver.clone(),
		)
	}

	/// Returns a payment handler allowing to receive [Payjoin] payments.
	///
	/// If no [`PayjoinConfig`] was set via [`Builder::set_payjoin_config`], the handler's methods
	/// return [`Error::PayjoinNotConfigured`].
	///
	/// [Payjoin]: https://payjoin.org
	/// [`PayjoinConfig`]: crate::config::PayjoinConfig
	#[cfg(not(feature = "uniffi"))]
	pub fn payjoin_payment(&self) -> PayjoinPayment {
		PayjoinPayment::new(
			self.payjoin_manager.clone(),
			Arc::clone(&self.runtime),
			Arc::clone(&self.is_running),
		)
	}

	/// Returns a payment handler allowing to receive [Payjoin] payments.
	///
	/// If no [`PayjoinConfig`] was set via [`Builder::set_payjoin_config`], the handler's methods
	/// return [`Error::PayjoinNotConfigured`].
	///
	/// [Payjoin]: https://payjoin.org
	/// [`PayjoinConfig`]: crate::config::PayjoinConfig
	#[cfg(feature = "uniffi")]
	pub fn payjoin_payment(&self) -> Arc<PayjoinPayment> {
		Arc::new(PayjoinPayment::new(
			self.payjoin_manager.clone(),
			Arc::clone(&self.runtime),
			Arc::clone(&self.is_running),
		))
	}
}

#[cfg(all(feature = "unified-payments", feature = "uniffi"))]
#[uniffi::export]
impl Node {
	/// Returns a payment handler that supports creating and paying to [BIP 21] URIs with on-chain,
	/// [BOLT 11], and [BOLT 12] payment options.
	///
	/// Also supports sending payments to [BIP 353] Human-Readable Names.
	///
	/// [BOLT 11]: https://github.com/lightning/bolts/blob/master/11-payment-encoding.md
	/// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
	/// [BIP 21]: https://github.com/bitcoin/bips/blob/master/bip-0021.mediawiki
	/// [BIP 353]: https://github.com/bitcoin/bips/blob/master/bip-0353.mediawiki
	pub fn unified_payment(&self) -> Arc<UnifiedPayment> {
		Arc::new(UnifiedPayment::new(
			self.onchain_payment(),
			self.bolt11_payment(),
			self.bolt12_payment(),
			Arc::clone(&self.config),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
			Arc::clone(&self.runtime),
			self.hrn_resolver.clone(),
		))
	}
}

impl Node {
	/// Returns a handler allowing to query forwarded payments and forwarding statistics.
	#[cfg(not(feature = "uniffi"))]
	pub fn forwarding_analytics(&self) -> ForwardingAnalytics {
		ForwardingAnalytics::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.forwarding_store),
			Arc::clone(&self.config),
		)
	}

	/// Returns a handler allowing to query forwarded payments and forwarding statistics.
	#[cfg(feature = "uniffi")]
	pub fn forwarding_analytics(&self) -> Arc<ForwardingAnalytics> {
		Arc::new(ForwardingAnalytics::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.forwarding_store),
			Arc::clone(&self.config),
		))
	}

	/// Authenticates the user via [LNURL-auth] for the given LNURL string.
	///
	/// [LNURL-auth]: https://github.com/lnurl/luds/blob/luds/04.md
	pub fn lnurl_auth(&self, lnurl: String) -> Result<(), Error> {
		let auth = Arc::clone(&self.lnurl_auth);
		self.runtime.block_on(async move {
			let res = tokio::time::timeout(
				Duration::from_secs(LNURL_AUTH_TIMEOUT_SECS),
				auth.authenticate(&lnurl),
			)
			.await;

			match res {
				Ok(Ok(())) => Ok(()),
				Ok(Err(e)) => Err(e),
				Err(_) => Err(Error::LnurlAuthTimeout),
			}
		})
	}

	/// Returns a liquidity handler allowing to manage LSP connections and request channels.
	#[cfg(not(feature = "uniffi"))]
	pub fn liquidity(&self) -> Liquidity {
		Liquidity::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.wallet),
			Arc::clone(&self.connection_manager),
			Arc::clone(&self.liquidity_source),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
		)
	}

	/// Returns a liquidity handler allowing to manage LSP connections and request channels.
	#[cfg(feature = "uniffi")]
	pub fn liquidity(&self) -> Arc<Liquidity> {
		Arc::new(Liquidity::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.wallet),
			Arc::clone(&self.connection_manager),
			Arc::clone(&self.liquidity_source),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
		))
	}

	/// Returns a reference to the [`Prober`], or `None` if no probing strategy is configured.
	#[cfg(not(feature = "uniffi"))]
	pub fn prober(&self) -> Option<&Prober> {
		self.prober.as_deref()
	}

	/// Returns the [`Prober`], or `None` if no probing strategy is configured.
	#[cfg(feature = "uniffi")]
	pub fn prober(&self) -> Option<Arc<Prober>> {
		self.prober.clone()
	}

	/// Retrieve a list of known channels.
	pub fn list_channels(&self) -> Vec<ChannelDetails> {
		self.channel_manager
			.list_channels()
			.into_iter()
			.map(|c| ChannelDetails::from_ldk(c, &self.config.anchor_channels_config))
			.collect()
	}

	/// Connect to a node on the peer-to-peer network.
	///
	/// If `persist` is set to `true`, we'll remember the peer and reconnect to it on restart.
	/// Outbound connection attempts fail with [`Error::ConnectionFailed`] if
	/// [`Config::disable_lightning_connections`] is set to `true`.
	pub fn connect(
		&self, node_id: PublicKey, address: SocketAddress, persist: bool,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let peer_info = PeerInfo { node_id, address };

		let con_node_id = peer_info.node_id;
		let con_addr = peer_info.address.clone();
		let con_cm = Arc::clone(&self.connection_manager);

		// We need to use our main runtime here as a local runtime might not be around to poll
		// connection futures going forward.
		self.runtime.block_on(async move {
			con_cm.connect_peer_if_necessary(con_node_id, con_addr).await
		})?;

		log_info!(self.logger, "Connected to peer {}@{}. ", peer_info.node_id, peer_info.address);

		if persist {
			self.runtime.block_on(self.peer_store.add_peer(peer_info))?;
		}

		Ok(())
	}

	/// Disconnects the peer with the given node id.
	///
	/// Will also remove the peer from the peer store, i.e., after this has been called we won't
	/// try to reconnect on restart.
	///
	/// If removing the peer from the peer store fails, we still disconnect the current session,
	/// but return the error, as we'd otherwise keep reconnecting to the peer.
	pub fn disconnect(&self, counterparty_node_id: PublicKey) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		log_info!(self.logger, "Disconnecting peer {}..", counterparty_node_id);

		let res = self
			.runtime
			.block_on(self.peer_store.remove_peer(&counterparty_node_id))
			.map_err(|e| {
				log_error!(self.logger, "Failed to remove peer {}: {}", counterparty_node_id, e);
				e
			});

		self.peer_manager.disconnect_by_node_id(counterparty_node_id);
		res
	}

	fn open_channel_inner(
		&self, node_id: PublicKey, address: SocketAddress, channel_amount_sats: FundingAmount,
		push_to_counterparty_msat: Option<u64>, fee_rate: Option<bitcoin::FeeRate>,
		channel_config: Option<ChannelConfig>, announce_for_forwarding: bool,
		disable_counterparty_reserve: bool,
	) -> Result<UserChannelId, Error> {
		let peer_info = PeerInfo { node_id, address };

		let con_node_id = peer_info.node_id;
		let con_addr = peer_info.address.clone();
		let con_cm = Arc::clone(&self.connection_manager);

		// We need to use our main runtime here as a local runtime might not be around to poll
		// connection futures going forward.
		self.runtime.block_on(async move {
			con_cm.connect_peer_if_necessary(con_node_id, con_addr).await
		})?;

		let funding_fee_rate = fee_rate.unwrap_or_else(|| {
			self.fee_estimator.estimate_fee_rate(ConfirmationTarget::ChannelFunding)
		});

		let channel_amount_sats = match channel_amount_sats {
			FundingAmount::Exact { amount_sats } => {
				// Check funds availability after connection (includes anchor reserve and
				// funding fee calculation).
				self.check_sufficient_onchain_funds(
					amount_sats,
					&peer_info.node_id,
					Some(funding_fee_rate),
				)?;
				amount_sats
			},
			FundingAmount::Max => {
				// Determine max funding amount from all available on-chain funds.
				let cur_anchor_reserve_sats =
					total_anchor_channels_reserve_sats(&self.channel_manager, &self.config);
				let new_channel_reserve =
					self.new_channel_anchor_reserve_sats(&peer_info.node_id)?;
				let total_anchor_reserve_sats =
					cur_anchor_reserve_sats.saturating_add(new_channel_reserve);

				let amount = self
					.wallet
					.get_max_funding_amount(total_anchor_reserve_sats, funding_fee_rate)?;

				log_info!(
					self.logger,
					"Opening channel with all balance: {}sats (fee rate: {} sat/kw, anchor reserve: {}sats)",
					amount,
					funding_fee_rate.to_sat_per_kwu(),
					total_anchor_reserve_sats,
				);

				amount
			},
		};

		let mut user_config = default_user_config(&self.config);
		user_config.channel_handshake_config.announce_for_forwarding = announce_for_forwarding;
		user_config.channel_config.apply(&channel_config.unwrap_or_default().into());

		// Unannounced channels rely on LDK's default of 100% inbound HTLC value-in-flight
		// to support large initial payments via LSPS2.
		if !announce_for_forwarding {
			debug_assert_eq!(
				user_config
					.channel_handshake_config
					.unannounced_channel_max_inbound_htlc_value_in_flight_percentage,
				100
			);
		}

		let push_msat = push_to_counterparty_msat.unwrap_or(0);
		let user_channel_id: u128 = u128::from_ne_bytes(
			self.keys_manager.get_secure_random_bytes()[..16]
				.try_into()
				.expect("a 16-byte slice should convert into a [u8; 16]"),
		);

		// Register the fee-rate override before creating the channel, as the
		// `FundingGenerationReady` event may be handled before `create_channel` returns.
		if let Some(fee_rate) = fee_rate {
			self.pending_funding_fee_rates.lock().expect("lock").insert(user_channel_id, fee_rate);
		}

		let result = if disable_counterparty_reserve {
			self.channel_manager.create_channel_to_trusted_peer_0reserve(
				peer_info.node_id,
				channel_amount_sats,
				push_msat,
				user_channel_id,
				None,
				Some(user_config),
			)
		} else {
			self.channel_manager.create_channel(
				peer_info.node_id,
				channel_amount_sats,
				push_msat,
				user_channel_id,
				None,
				Some(user_config),
			)
		};

		let zero_reserve_string = if disable_counterparty_reserve { "0reserve " } else { "" };

		match result {
			Ok(_) => {
				log_info!(
					self.logger,
					"Initiated {}channel creation with peer {}. ",
					zero_reserve_string,
					peer_info.node_id
				);
				self.runtime.block_on(self.peer_store.add_peer(peer_info))?;
				Ok(UserChannelId(user_channel_id))
			},
			Err(e) => {
				log_error!(
					self.logger,
					"Failed to initiate {}channel creation: {:?}",
					zero_reserve_string,
					e
				);
				self.pending_funding_fee_rates.lock().expect("lock").remove(&user_channel_id);
				Err(Error::ChannelCreationFailed)
			},
		}
	}

	fn new_channel_anchor_reserve_sats(&self, peer_node_id: &PublicKey) -> Result<u64, Error> {
		let init_features = self
			.peer_manager
			.peer_by_node_id(peer_node_id)
			.ok_or(Error::ConnectionFailed)?
			.init_features;
		let anchor_channel = peer_may_negotiate_anchor_channel_type(&self.config, &init_features);
		Ok(new_channel_anchor_reserve_sats(&self.config, peer_node_id, anchor_channel))
	}

	fn check_sufficient_onchain_funds(
		&self, amount_sats: u64, peer_node_id: &PublicKey,
		new_channel_with_funding_fee_rate: Option<bitcoin::FeeRate>,
	) -> Result<(), Error> {
		let action_str = if new_channel_with_funding_fee_rate.is_some() {
			"create channel"
		} else {
			"splice-in"
		};
		let cur_anchor_reserve_sats =
			total_anchor_channels_reserve_sats(&self.channel_manager, &self.config);
		let spendable_amount_sats = if new_channel_with_funding_fee_rate.is_some() {
			self.wallet.get_spendable_amount_sats(cur_anchor_reserve_sats).unwrap_or(0)
		} else {
			// A splice-in only spends confirmed outputs, and the check of its built contribution
			// leaves out unconfirmed change, so check against the same funds before coin selection.
			self.wallet.get_confirmed_unlocked_amount_sats().saturating_sub(cur_anchor_reserve_sats)
		};

		if spendable_amount_sats < amount_sats {
			log_error!(
				self.logger,
				"Unable to {} due to insufficient funds. Available: {}sats, Required: {}sats",
				action_str,
				spendable_amount_sats,
				amount_sats
			);
			return Err(Error::InsufficientFunds);
		}

		if let Some(fee_rate) = new_channel_with_funding_fee_rate {
			let new_channel_reserve = self.new_channel_anchor_reserve_sats(peer_node_id)?;
			let required_funds_sats = amount_sats.saturating_add(new_channel_reserve);

			if spendable_amount_sats < required_funds_sats {
				log_error!(self.logger,
					"Unable to create channel due to insufficient funds. Available: {}sats, Required: {}sats",
					spendable_amount_sats, required_funds_sats
				);
				return Err(Error::InsufficientFunds);
			}

			// The funding transaction's fee is paid from the same on-chain funds, so we can't
			// fund more than we would when opening the channel with all of them.
			let total_anchor_reserve_sats =
				cur_anchor_reserve_sats.saturating_add(new_channel_reserve);
			let max_amount =
				self.wallet.get_max_funding_amount(total_anchor_reserve_sats, fee_rate)?;
			if amount_sats > max_amount {
				log_error!(
					self.logger,
					"Unable to create channel due to insufficient funds. Requested: {}sats, Maximum: {}sats (fee rate: {} sat/kw, anchor reserve: {}sats)",
					amount_sats,
					max_amount,
					fee_rate.to_sat_per_kwu(),
					total_anchor_reserve_sats,
				);
				return Err(Error::InsufficientFunds);
			}
		}

		Ok(())
	}

	/// Checks, now that the fee of `contribution` is known, that it leaves the anchor reserve in
	/// place. Otherwise, fails with [`Error::ChannelSplicingFailed`], after returning the inputs
	/// and outputs `contribution` reserved for itself to the wallet via
	/// `Wallet::release_inputs_and_outputs`. Those it inherited from a pending splice stay
	/// reserved.
	///
	/// Once the transaction of `contribution` confirms, we hold `confirmed_unlocked_sats`, read
	/// before `contribution` was built as building it locks the inputs it selects, plus the inputs
	/// of `prior_contribution`, the contribution it replaces, which are ours again unless
	/// `contribution` spends them too. What `contribution` may take from our wallet at most, see
	/// [`max_wallet_spend_sats`], must leave the anchor reserve of those funds, unless it takes no
	/// more than `prior_contribution` already may.
	fn check_sufficient_onchain_funds_for_contribution(
		&self, contribution: FundingContribution, prior_contribution: Option<&FundingContribution>,
		confirmed_unlocked_sats: u64,
	) -> Result<FundingContribution, Error> {
		let required_funds_sats = max_wallet_spend_sats(&contribution);
		if required_funds_sats <= prior_contribution.map_or(0, max_wallet_spend_sats) {
			return Ok(contribution);
		}

		let prior_inputs_sats: u64 = prior_contribution.map_or(0, |prior_contribution| {
			prior_contribution.inputs().iter().map(|input| input.output().value.to_sat()).sum()
		});
		let cur_anchor_reserve_sats =
			total_anchor_channels_reserve_sats(&self.channel_manager, &self.config);
		let available_funds_sats = confirmed_unlocked_sats
			.saturating_add(prior_inputs_sats)
			.saturating_sub(cur_anchor_reserve_sats);
		if required_funds_sats <= available_funds_sats {
			return Ok(contribution);
		}

		let action_str =
			if prior_contribution.is_some() { "bump the splice fee" } else { "splice-in" };
		log_error!(
			self.logger,
			"Unable to {} due to insufficient funds. Available: {}sats, Required: {}sats (including fees)",
			action_str,
			available_funds_sats,
			required_funds_sats,
		);

		// Return what was set aside for the contribution we drop, but nothing it inherited from a
		// pending splice: that splice's transaction may still confirm.
		let inputs = contribution.reserved_inputs().map(|input| input.outpoint()).collect();
		let outputs = contribution.reserved_outputs().cloned().collect();
		if let Err(e) =
			self.runtime.block_on(self.wallet.release_inputs_and_outputs(inputs, outputs))
		{
			log_error!(
				self.logger,
				"Failed to release the inputs of a dropped splice contribution: {}",
				e
			);
		}
		Err(Error::ChannelSplicingFailed)
	}

	/// Connect to a node and open a new unannounced channel.
	///
	/// To open an announced channel, see [`Node::open_announced_channel`].
	///
	/// Disconnects and reconnects are handled automatically.
	///
	/// If `push_to_counterparty_msat` is set, the given value will be pushed (read: sent) to the
	/// channel counterparty on channel open. This can be useful to start out with the balance not
	/// entirely shifted to one side, therefore allowing to receive payments from the getgo.
	///
	/// If Anchor channels are enabled, this will ensure the configured
	/// [`AnchorChannelsConfig::per_channel_reserve_sats`] is available and will be retained before
	/// opening the channel.
	///
	/// If `fee_rate` is set it will be used for the funding transaction. Otherwise we'll
	/// retrieve a reasonable estimate from the configured chain source. As the funding
	/// transaction's fee is paid from the same on-chain funds, `channel_amount_sats` can be at most
	/// what [`Node::open_channel_with_all`] would fund at that fee rate.
	///
	/// Returns a [`UserChannelId`] allowing to locally keep track of the channel.
	///
	/// [`AnchorChannelsConfig::per_channel_reserve_sats`]: crate::config::AnchorChannelsConfig::per_channel_reserve_sats
	pub fn open_channel(
		&self, node_id: PublicKey, address: SocketAddress, channel_amount_sats: u64,
		push_to_counterparty_msat: Option<u64>, fee_rate: Option<FfiFeeRate>,
		channel_config: Option<ChannelConfig>,
	) -> Result<UserChannelId, Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let fee_rate_opt = maybe_map_fee_rate_opt(fee_rate);
		self.open_channel_inner(
			node_id,
			address,
			FundingAmount::Exact { amount_sats: channel_amount_sats },
			push_to_counterparty_msat,
			fee_rate_opt,
			channel_config,
			false,
			false,
		)
	}

	/// Connect to a node and open a new announced channel.
	///
	/// This will return an error if the node has not been sufficiently configured to operate as a
	/// forwarding node that can properly announce its existence to the publip network graph, i.e.,
	/// [`Config::listening_addresses`] and [`Config::node_alias`] are unset.
	///
	/// To open an unannounced channel, see [`Node::open_channel`].
	///
	/// Disconnects and reconnects are handled automatically.
	///
	/// If `push_to_counterparty_msat` is set, the given value will be pushed (read: sent) to the
	/// channel counterparty on channel open. This can be useful to start out with the balance not
	/// entirely shifted to one side, therefore allowing to receive payments from the getgo.
	///
	/// If Anchor channels are enabled, this will ensure the configured
	/// [`AnchorChannelsConfig::per_channel_reserve_sats`] is available and will be retained before
	/// opening the channel.
	///
	/// If `fee_rate` is set it will be used for the funding transaction. Otherwise we'll
	/// retrieve a reasonable estimate from the configured chain source. As the funding
	/// transaction's fee is paid from the same on-chain funds, `channel_amount_sats` can be at most
	/// what [`Node::open_announced_channel_with_all`] would fund at that fee rate.
	///
	/// Returns a [`UserChannelId`] allowing to locally keep track of the channel.
	///
	/// [`AnchorChannelsConfig::per_channel_reserve_sats`]: crate::config::AnchorChannelsConfig::per_channel_reserve_sats
	pub fn open_announced_channel(
		&self, node_id: PublicKey, address: SocketAddress, channel_amount_sats: u64,
		push_to_counterparty_msat: Option<u64>, fee_rate: Option<FfiFeeRate>,
		channel_config: Option<ChannelConfig>,
	) -> Result<UserChannelId, Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		if let Err(err) = may_announce_channel(&self.config) {
			log_error!(self.logger, "Failed to open announced channel as the node hasn't been sufficiently configured to act as a forwarding node: {}", err);
			return Err(Error::ChannelCreationFailed);
		}

		let fee_rate_opt = maybe_map_fee_rate_opt(fee_rate);
		self.open_channel_inner(
			node_id,
			address,
			FundingAmount::Exact { amount_sats: channel_amount_sats },
			push_to_counterparty_msat,
			fee_rate_opt,
			channel_config,
			true,
			false,
		)
	}

	/// Connect to a node and open a new unannounced channel, using all available on-chain funds
	/// minus fees and anchor reserves.
	///
	/// To open an announced channel, see [`Node::open_announced_channel_with_all`].
	///
	/// Disconnects and reconnects are handled automatically.
	///
	/// If `push_to_counterparty_msat` is set, the given value will be pushed (read: sent) to the
	/// channel counterparty on channel open. This can be useful to start out with the balance not
	/// entirely shifted to one side, therefore allowing to receive payments from the getgo.
	///
	/// If `fee_rate` is set it will be used for the funding transaction. Otherwise we'll
	/// retrieve a reasonable estimate from the configured chain source.
	///
	/// Returns a [`UserChannelId`] allowing to locally keep track of the channel.
	///
	/// [`AnchorChannelsConfig::per_channel_reserve_sats`]: crate::config::AnchorChannelsConfig::per_channel_reserve_sats
	pub fn open_channel_with_all(
		&self, node_id: PublicKey, address: SocketAddress, push_to_counterparty_msat: Option<u64>,
		fee_rate: Option<FfiFeeRate>, channel_config: Option<ChannelConfig>,
	) -> Result<UserChannelId, Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let fee_rate_opt = maybe_map_fee_rate_opt(fee_rate);
		self.open_channel_inner(
			node_id,
			address,
			FundingAmount::Max,
			push_to_counterparty_msat,
			fee_rate_opt,
			channel_config,
			false,
			false,
		)
	}

	/// Connect to a node and open a new announced channel, using all available on-chain funds
	/// minus fees and anchor reserves.
	///
	/// This will return an error if the node has not been sufficiently configured to operate as a
	/// forwarding node that can properly announce its existence to the public network graph, i.e.,
	/// [`Config::listening_addresses`] and [`Config::node_alias`] are unset.
	///
	/// To open an unannounced channel, see [`Node::open_channel_with_all`].
	///
	/// Disconnects and reconnects are handled automatically.
	///
	/// If `push_to_counterparty_msat` is set, the given value will be pushed (read: sent) to the
	/// channel counterparty on channel open. This can be useful to start out with the balance not
	/// entirely shifted to one side, therefore allowing to receive payments from the getgo.
	///
	/// If `fee_rate` is set it will be used for the funding transaction. Otherwise we'll
	/// retrieve a reasonable estimate from the configured chain source.
	///
	/// Returns a [`UserChannelId`] allowing to locally keep track of the channel.
	///
	/// [`AnchorChannelsConfig::per_channel_reserve_sats`]: crate::config::AnchorChannelsConfig::per_channel_reserve_sats
	pub fn open_announced_channel_with_all(
		&self, node_id: PublicKey, address: SocketAddress, push_to_counterparty_msat: Option<u64>,
		fee_rate: Option<FfiFeeRate>, channel_config: Option<ChannelConfig>,
	) -> Result<UserChannelId, Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		if let Err(err) = may_announce_channel(&self.config) {
			log_error!(self.logger, "Failed to open announced channel as the node hasn't been sufficiently configured to act as a forwarding node: {err}");
			return Err(Error::ChannelCreationFailed);
		}

		let fee_rate_opt = maybe_map_fee_rate_opt(fee_rate);
		self.open_channel_inner(
			node_id,
			address,
			FundingAmount::Max,
			push_to_counterparty_msat,
			fee_rate_opt,
			channel_config,
			true,
			false,
		)
	}

	/// Connect to a node and open a new unannounced channel, in which the target node can
	/// spend its entire balance.
	///
	/// This channel allows the target node to try to steal your channel balance with no
	/// financial penalty, so this channel should only be opened to nodes you trust.
	///
	/// Disconnects and reconnects are handled automatically.
	///
	/// If `push_to_counterparty_msat` is set, the given value will be pushed (read: sent) to the
	/// channel counterparty on channel open. This can be useful to start out with the balance not
	/// entirely shifted to one side, therefore allowing to receive payments from the getgo.
	///
	/// If Anchor channels are enabled, this will ensure the configured
	/// [`AnchorChannelsConfig::per_channel_reserve_sats`] is available and will be retained before
	/// opening the channel.
	///
	/// If `fee_rate` is set it will be used for the funding transaction. Otherwise we'll
	/// retrieve a reasonable estimate from the configured chain source. As the funding
	/// transaction's fee is paid from the same on-chain funds, `channel_amount_sats` can be at most
	/// what [`Node::open_0reserve_channel_with_all`] would fund at that fee rate.
	///
	/// Returns a [`UserChannelId`] allowing to locally keep track of the channel.
	///
	/// [`AnchorChannelsConfig::per_channel_reserve_sats`]: crate::config::AnchorChannelsConfig::per_channel_reserve_sats
	pub fn open_0reserve_channel(
		&self, node_id: PublicKey, address: SocketAddress, channel_amount_sats: u64,
		push_to_counterparty_msat: Option<u64>, fee_rate: Option<FfiFeeRate>,
		channel_config: Option<ChannelConfig>,
	) -> Result<UserChannelId, Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let fee_rate_opt = maybe_map_fee_rate_opt(fee_rate);
		self.open_channel_inner(
			node_id,
			address,
			FundingAmount::Exact { amount_sats: channel_amount_sats },
			push_to_counterparty_msat,
			fee_rate_opt,
			channel_config,
			false,
			true,
		)
	}

	/// Connect to a node and open a new unannounced channel, using all available on-chain funds
	/// minus fees and anchor reserves. The target node will be able to spend its entire channel
	/// balance.
	///
	/// This channel allows the target node to try to steal your channel balance with no
	/// financial penalty, so this channel should only be opened to nodes you trust.
	///
	/// Disconnects and reconnects are handled automatically.
	///
	/// If `push_to_counterparty_msat` is set, the given value will be pushed (read: sent) to the
	/// channel counterparty on channel open. This can be useful to start out with the balance not
	/// entirely shifted to one side, therefore allowing to receive payments from the getgo.
	///
	/// If `fee_rate` is set it will be used for the funding transaction. Otherwise we'll
	/// retrieve a reasonable estimate from the configured chain source.
	///
	/// Returns a [`UserChannelId`] allowing to locally keep track of the channel.
	pub fn open_0reserve_channel_with_all(
		&self, node_id: PublicKey, address: SocketAddress, push_to_counterparty_msat: Option<u64>,
		fee_rate: Option<FfiFeeRate>, channel_config: Option<ChannelConfig>,
	) -> Result<UserChannelId, Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let fee_rate_opt = maybe_map_fee_rate_opt(fee_rate);
		self.open_channel_inner(
			node_id,
			address,
			FundingAmount::Max,
			push_to_counterparty_msat,
			fee_rate_opt,
			channel_config,
			false,
			true,
		)
	}

	fn splice_in_inner(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey,
		splice_amount_sats: FundingAmount, min_fee_rate: Option<bitcoin::FeeRate>,
	) -> Result<(), Error> {
		let open_channels =
			self.channel_manager.list_channels_with_counterparty(&counterparty_node_id);
		if let Some(channel_details) =
			open_channels.iter().find(|c| c.user_channel_id == user_channel_id.0)
		{
			let min_feerate = min_fee_rate.unwrap_or_else(|| {
				self.fee_estimator.estimate_fee_rate(ConfirmationTarget::ChannelFunding)
			});
			let max_feerate = max_funding_feerate(min_feerate);

			let funding_template = self
				.channel_manager
				.splice_channel(&channel_details.channel_id, &counterparty_node_id)
				.map_err(|e| {
					log_error!(self.logger, "Failed to splice channel: {:?}", e);
					Error::ChannelSplicingFailed
				})?;

			if funding_template.prior_contribution().is_some() {
				log_error!(
					self.logger,
					"Failed to splice channel: a prior splice contribution is pending; use bump_channel_funding_fee to bump its fee"
				);
				return Err(Error::ChannelSplicingFailed);
			}

			// When contributing to a pending splice, the funding template requires at least the RBF
			// minimum feerate to replace the in-flight transaction. Use it in place of our funding
			// feerate estimate when it's higher, as long as it stays within our max.
			let feerate = match funding_template.min_rbf_feerate() {
				Some(min_rbf_feerate) if min_rbf_feerate <= max_feerate => {
					min_feerate.max(min_rbf_feerate)
				},
				_ => min_feerate,
			};

			let contribution = match splice_amount_sats {
				FundingAmount::Exact { amount_sats } => {
					// Only checked here, so that a pending splice of ours, whose inputs are locked,
					// fails above as such rather than for lack of funds.
					self.check_sufficient_onchain_funds(amount_sats, &counterparty_node_id, None)?;

					// Coin selection locks the inputs it picks, so read our funds before it.
					let confirmed_unlocked_sats = self.wallet.get_confirmed_unlocked_amount_sats();

					let contribution = self
						.runtime
						.block_on(funding_template.splice_in(
							Amount::from_sat(amount_sats),
							feerate,
							max_feerate,
							Arc::clone(&self.wallet),
						))
						.map_err(|e| {
							log_error!(self.logger, "Failed to splice channel: {}", e);
							Error::ChannelSplicingFailed
						})?;

					// The fee for our contribution is paid from the same on-chain funds as the
					// amount, and coin selection doesn't keep the anchor reserve aside.
					self.check_sufficient_onchain_funds_for_contribution(
						contribution,
						None,
						confirmed_unlocked_sats,
					)?
				},
				FundingAmount::Max => self.splice_in_with_all_contribution(
					funding_template,
					Vec::new(),
					feerate,
					max_feerate,
				)?,
			};

			self.channel_manager
				.funding_contributed(
					&channel_details.channel_id,
					&counterparty_node_id,
					contribution,
					None,
				)
				.map_err(|e| {
					log_error!(self.logger, "Failed to splice channel: {:?}", e);
					Error::ChannelSplicingFailed
				})
		} else {
			log_error!(
				self.logger,
				"Channel not found for user_channel_id {} and counterparty {}",
				user_channel_id,
				counterparty_node_id
			);
			Err(Error::ChannelSplicingFailed)
		}
	}

	/// Builds a contribution splicing in all confirmed on-chain funds, consumed in full, with any
	/// anchor reserve retained as an output to one of our own addresses. `pending_inputs` are the
	/// inputs of a pending splice round to spend as well, which the wallet may already count as
	/// spent by that round's transaction. The contribution replaces any prior one of the template.
	fn splice_in_with_all_contribution(
		&self, funding_template: FundingTemplate, pending_inputs: Vec<ConfirmedUtxo>,
		feerate: bitcoin::FeeRate, max_feerate: bitcoin::FeeRate,
	) -> Result<FundingContribution, Error> {
		let cur_anchor_reserve_sats =
			total_anchor_channels_reserve_sats(&self.channel_manager, &self.config);
		// A reserve below the dust limit cannot be kept as an output of its own, so keep the dust
		// limit instead.
		let reserve_output_sats = if cur_anchor_reserve_sats == 0 {
			0
		} else {
			cur_anchor_reserve_sats.max(DUST_LIMIT_SATS)
		};

		// Splicing in all funds spends every confirmed UTXO in full, so the inputs are chosen here
		// rather than by coin selection against an amount. The fee is only known once the
		// contribution is built, so first check that the inputs can at least retain the anchor
		// reserve and still add a non-dust amount, rather than asking LDK to build a contribution
		// from nothing.
		let mut inputs = pending_inputs;
		for input in self.wallet.list_confirmed_funding_inputs().map_err(|e| {
			log_error!(self.logger, "Failed to list confirmed UTXOs: {e:?}");
			Error::ChannelSplicingFailed
		})? {
			if !inputs.iter().any(|pending| pending.outpoint() == input.outpoint()) {
				inputs.push(input);
			}
		}
		let input_total_sats: u64 = inputs.iter().map(|input| input.output().value.to_sat()).sum();
		if input_total_sats.saturating_sub(reserve_output_sats) < DUST_LIMIT_SATS {
			log_error!(
				self.logger,
				"Unable to splice-in due to insufficient funds. Confirmed: {}sats, anchor reserve: {}sats",
				input_total_sats,
				reserve_output_sats,
			);
			return Err(Error::InsufficientFunds);
		}

		// Manually selected inputs are consumed in full with no change output: the amount added to
		// the channel is what remains after fees, and a later fee bump lowers that amount instead of
		// needing further inputs. The anchor reserve is retained as an explicit output to one of our
		// own addresses, which stays fixed across fee bumps. The address is reserved so that other
		// change-address consumers skip it until the splice transaction reaches the wallet.
		let reserve_output = if reserve_output_sats > 0 {
			let script_pubkey =
				self.runtime.block_on(self.wallet.reserve_internal_address())?.script_pubkey();
			Some(bitcoin::TxOut { value: Amount::from_sat(reserve_output_sats), script_pubkey })
		} else {
			None
		};

		let builder = funding_template.without_prior_contribution(feerate, max_feerate);
		let built = self.build_splice_in_with_all_contribution(
			builder,
			inputs,
			reserve_output.clone(),
			feerate,
		);
		let built = built.and_then(|contribution| {
			// These inputs were not chosen by the wallet's coin selection, which would have locked
			// them. LDK reports them once it lets the contribution go.
			let outpoints = contribution.inputs().iter().map(|input| input.outpoint()).collect();
			self.runtime.block_on(self.wallet.lock_outpoints(outpoints))?;
			Ok(contribution)
		});
		match built {
			Ok(contribution) => Ok(contribution),
			Err(e) => {
				// LDK never took the contribution, so no `DiscardFunding` event will free the
				// reserved address; release it here instead.
				if let Some(reserve_output) = reserve_output {
					if let Err(e) =
						self.runtime.block_on(self.wallet.release_outputs(vec![reserve_output]))
					{
						log_error!(
							self.logger,
							"Failed to release the anchor reserve address: {e:?}"
						);
					}
				}
				Err(e)
			},
		}
	}

	/// Builds the contribution for splicing in all on-chain funds: `inputs` are consumed in full
	/// and `reserve_output`, if any, keeps the anchor reserve on-chain. Fails with
	/// [`Error::InsufficientFunds`] when the inputs cannot cover the reserve and the fee, or when
	/// fees would leave less than dust to add to the channel. `feerate` is the builder's, for
	/// logging.
	fn build_splice_in_with_all_contribution(
		&self, builder: FundingBuilder, inputs: Vec<ConfirmedUtxo>,
		reserve_output: Option<bitcoin::TxOut>, feerate: bitcoin::FeeRate,
	) -> Result<FundingContribution, Error> {
		let cur_anchor_reserve_sats =
			reserve_output.as_ref().map_or(0, |output| output.value.to_sat());

		let contribution = builder
			.add_inputs(inputs)
			.and_then(|builder| builder.add_outputs(reserve_output.into_iter().collect()).build())
			.map_err(|e| {
				log_error!(self.logger, "Failed to splice channel: {}", e);
				match e {
					FundingContributionError::ManuallySelectedInputsInsufficient => {
						Error::InsufficientFunds
					},
					_ => Error::ChannelSplicingFailed,
				}
			})?;

		let value_added_sats = contribution.value_added().to_sat();
		if value_added_sats < DUST_LIMIT_SATS {
			log_error!(
				self.logger,
				"Unable to splice-in: available funds would be consumed entirely by fees. Remaining: {}sats, fee: {}sats",
				value_added_sats,
				contribution.estimated_fee().to_sat(),
			);
			return Err(Error::InsufficientFunds);
		}

		log_info!(
			self.logger,
			"Splicing in with all balance: {}sats (fee rate: {} sat/kw, anchor reserve: {}sats)",
			value_added_sats,
			feerate.to_sat_per_kwu(),
			cur_anchor_reserve_sats,
		);

		Ok(contribution)
	}

	/// Add funds to an existing channel from a transaction output you control.
	///
	/// This provides for increasing a channel's outbound liquidity without re-balancing or closing
	/// it. Once negotiation with the counterparty is complete, the channel remains operational
	/// while waiting for a new funding transaction to confirm.
	///
	/// If `min_fee_rate` is set, it will be used as the minimum feerate for our contribution to the
	/// splice transaction instead of a feerate estimate retrieved from the configured chain source.
	/// As with the estimate, we may pay up to 1.5 times this feerate: when the channel already has a
	/// pending splice that requires a higher feerate to be replaced, or when the counterparty
	/// initiates a splice concurrently and our contribution is added to theirs.
	///
	/// The fee for our contribution is paid from the same on-chain funds as `splice_amount_sats`.
	/// Together with the most we may pay in fees, as described above, the amount must fit within our
	/// confirmed on-chain funds beyond the anchor reserve. If the amount alone doesn't, this fails
	/// with [`NodeError::InsufficientFunds`], and if the fees don't, with
	/// [`NodeError::ChannelSplicingFailed`].
	///
	/// # Experimental API
	///
	/// This API is experimental. Currently, a splice-in will be marked as an outbound payment, but
	/// this classification may change in the future.
	pub fn splice_in(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey,
		splice_amount_sats: u64, min_fee_rate: Option<FfiFeeRate>,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		self.splice_in_inner(
			user_channel_id,
			counterparty_node_id,
			FundingAmount::Exact { amount_sats: splice_amount_sats },
			maybe_map_fee_rate_opt(min_fee_rate),
		)
	}

	/// Add all available on-chain funds into an existing channel.
	///
	/// This is similar to [`Node::splice_in`] but uses all available confirmed on-chain funds
	/// instead of requiring a specific amount.
	///
	/// This provides for increasing a channel's outbound liquidity without re-balancing or closing
	/// it. Once negotiation with the counterparty is complete, the channel remains operational
	/// while waiting for a new funding transaction to confirm.
	///
	/// If `min_fee_rate` is set, it will be used as the minimum feerate for our contribution to the
	/// splice transaction instead of a feerate estimate retrieved from the configured chain source.
	/// As with the estimate, we may pay up to 1.5 times this feerate: when the channel already has a
	/// pending splice that requires a higher feerate to be replaced, or when the counterparty
	/// initiates a splice concurrently and our contribution is added to theirs.
	///
	/// The amount spliced in is what the confirmed on-chain funds leave after the anchor reserve
	/// and the transaction fee at the feerate used: `min_fee_rate`, or the estimate if unset, or a
	/// pending splice's RBF minimum if that is higher. A later [`Node::bump_channel_funding_fee`]
	/// pays its higher fee from the same funds and so reduces the amount spliced in.
	///
	/// # Experimental API
	///
	/// This API is experimental. Currently, a splice-in will be marked as an outbound payment, but
	/// this classification may change in the future.
	pub fn splice_in_with_all(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey,
		min_fee_rate: Option<FfiFeeRate>,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}
		self.splice_in_inner(
			user_channel_id,
			counterparty_node_id,
			FundingAmount::Max,
			maybe_map_fee_rate_opt(min_fee_rate),
		)
	}

	/// Remove funds from an existing channel, sending them to an on-chain address.
	///
	/// `splice_amount_sats` is the value to be sent to the destination address.
	/// This value plus transaction fees must fit within [`ChannelDetails::next_splice_out_maximum_sat`].
	/// Use [`Node::splice_out_max`] to send on-chain the maximum available balance from the
	/// channel.
	///
	/// This provides for decreasing a channel's outbound liquidity without re-balancing or closing
	/// it. Once negotiation with the counterparty is complete, the channel remains operational
	/// while waiting for a new funding transaction to confirm.
	///
	/// If `min_fee_rate` is set, it will be used as the minimum feerate for our contribution to the
	/// splice transaction instead of a feerate estimate retrieved from the configured chain source.
	/// As with the estimate, we may pay up to 1.5 times this feerate: when the channel already has a
	/// pending splice that requires a higher feerate to be replaced, or when the counterparty
	/// initiates a splice concurrently and our contribution is added to theirs.
	///
	/// # Experimental API
	///
	/// This API is experimental. Currently, a splice-out will be marked as an inbound payment if
	/// paid to an address associated with the on-chain wallet, but this classification may change
	/// in the future.
	pub fn splice_out(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey, address: &Address,
		splice_amount_sats: u64, min_fee_rate: Option<FfiFeeRate>,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		self.splice_out_inner(
			user_channel_id,
			counterparty_node_id,
			address,
			FundingAmount::Exact { amount_sats: splice_amount_sats },
			maybe_map_fee_rate_opt(min_fee_rate),
		)
	}

	/// Remove the maximum available funds from a channel, sending them to an on-chain address.
	///
	/// This is similar to [`Node::splice_out`], but calculates the destination output value by
	/// subtracting splice transaction fees from [`ChannelDetails::next_splice_out_maximum_sat`].
	/// The channel stays open and retains its required reserve and commitment fee budget.
	/// Returns [`NodeError::ChannelSplicingFailed`] if the available amount cannot cover fees and
	/// a non-dust output.
	///
	/// `min_fee_rate` has the same meaning as in [`Node::splice_out`]. The output is calculated
	/// using that rate, or the chain source estimate if unset, raised to the minimum RBF feerate
	/// when required and within our fee-rate ceiling.
	///
	/// The maximum is read when this call constructs the contribution. Changes to channel state
	/// or fees can cause negotiation to fail. A concurrent peer-initiated splice can change our
	/// fee share, leaving some of the available balance unwithdrawn. Using the full budget also
	/// leaves no channel balance available for a higher transaction fee.
	///
	/// [`Node::bump_channel_funding_fee`] preserves the destination output value, including for
	/// maximum withdrawals. If the channel cannot cover the higher fee, it may fund the entire
	/// output and fees from the on-chain wallet instead, leaving the channel balance unwithdrawn,
	/// or fail with [`NodeError::ChannelSplicingFailed`] if that would spend part of the anchor
	/// reserve. It does not reduce the destination output to pay the additional fee.
	///
	/// Success means the contribution was submitted, not that the splice has completed. Monitor
	/// [`Event::SpliceNegotiated`] or [`Event::SpliceNegotiationFailed`] for the negotiation result,
	/// and [`Event::ChannelReady`] for the channel's transition to the new funding output.
	///
	/// # Experimental API
	///
	/// This API is experimental. Currently, a splice-out will be marked as an inbound payment if
	/// paid to an address associated with the on-chain wallet, but this classification may change
	/// in the future.
	pub fn splice_out_max(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey, address: &Address,
		min_fee_rate: Option<FfiFeeRate>,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}
		self.splice_out_inner(
			user_channel_id,
			counterparty_node_id,
			address,
			FundingAmount::Max,
			maybe_map_fee_rate_opt(min_fee_rate),
		)
	}

	fn splice_out_inner(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey, address: &Address,
		splice_amount: FundingAmount, min_fee_rate: Option<bitcoin::FeeRate>,
	) -> Result<(), Error> {
		let open_channels =
			self.channel_manager.list_channels_with_counterparty(&counterparty_node_id);
		if let Some(channel_details) =
			open_channels.iter().find(|c| c.user_channel_id == user_channel_id.0)
		{
			if let FundingAmount::Exact { amount_sats } = &splice_amount {
				if *amount_sats > channel_details.next_splice_out_maximum_sat {
					return Err(Error::ChannelSplicingFailed);
				}
			}

			self.wallet.parse_and_validate_address(address)?;

			let min_feerate = min_fee_rate.unwrap_or_else(|| {
				self.fee_estimator.estimate_fee_rate(ConfirmationTarget::ChannelFunding)
			});
			let max_feerate = max_funding_feerate(min_feerate);

			let funding_template = self
				.channel_manager
				.splice_channel(&channel_details.channel_id, &counterparty_node_id)
				.map_err(|e| {
					log_error!(self.logger, "Failed to splice channel: {:?}", e);
					Error::ChannelSplicingFailed
				})?;

			if funding_template.prior_contribution().is_some() {
				log_error!(
					self.logger,
					"Failed to splice channel: a prior splice contribution is pending; use bump_channel_funding_fee to bump its fee"
				);
				return Err(Error::ChannelSplicingFailed);
			}

			// When contributing to a pending splice, the funding template requires at least the RBF
			// minimum feerate to replace the in-flight transaction. Use it in place of our funding
			// feerate estimate when it's higher, as long as it stays within our max.
			let feerate = match funding_template.min_rbf_feerate() {
				Some(min_rbf_feerate) if min_rbf_feerate <= max_feerate => {
					min_feerate.max(min_rbf_feerate)
				},
				_ => min_feerate,
			};

			let script_pubkey = address.script_pubkey();
			let output = match splice_amount {
				FundingAmount::Exact { amount_sats } => {
					bitcoin::TxOut { value: Amount::from_sat(amount_sats), script_pubkey }
				},
				FundingAmount::Max => max_splice_out_output(
					&funding_template,
					script_pubkey,
					Amount::from_sat(channel_details.next_splice_out_maximum_sat),
					feerate,
				)
				.map_err(|e| {
					log_error!(self.logger, "Failed to calculate maximum splice output: {}", e);
					Error::ChannelSplicingFailed
				})?,
			};
			let contribution =
				funding_template.splice_out(vec![output], feerate, max_feerate).map_err(|e| {
					log_error!(self.logger, "Failed to splice channel: {}", e);
					Error::ChannelSplicingFailed
				})?;

			self.channel_manager
				.funding_contributed(
					&channel_details.channel_id,
					&counterparty_node_id,
					contribution,
					None,
				)
				.map_err(|e| {
					log_error!(self.logger, "Failed to splice channel: {:?}", e);
					Error::ChannelSplicingFailed
				})
		} else {
			log_error!(
				self.logger,
				"Channel not found for user_channel_id {} and counterparty {}",
				user_channel_id,
				counterparty_node_id
			);
			Err(Error::ChannelSplicingFailed)
		}
	}

	/// Fee-bumps the pending splice on a channel by replacing its in-flight funding transaction
	/// (RBF). The splice's amount and destination are preserved; only the fee rate is raised.
	/// Errors if the channel has no pending splice to bump.
	///
	/// For a splice-out, additional fees are taken from the channel balance when possible. If
	/// that balance is insufficient, wallet inputs may fund the entire withdrawal output and
	/// fees, leaving the channel balance unwithdrawn. This also applies to withdrawals created
	/// with [`Node::splice_out_max`]; the output is not reduced to cover the higher fee.
	///
	/// The replacement may take more from our on-chain funds than the pending splice, such as for
	/// the higher fee of a splice-in or a withdrawal funded by wallet inputs. If so, our confirmed
	/// on-chain funds must still cover the anchor reserve once it confirms, even at the most we may
	/// pay in fees as described below. Otherwise, this fails with
	/// [`NodeError::ChannelSplicingFailed`].
	///
	/// A splice of all on-chain funds (see [`Node::splice_in_with_all`]) has no amount to preserve:
	/// the bump is paid by adding less to the channel, or, if that would leave less than dust to
	/// add, the splice is rebuilt from all confirmed funds, including any confirmed since.
	///
	/// If `min_fee_rate` is set, it will be used as the minimum feerate for the replacement instead
	/// of a feerate estimate retrieved from the configured chain source. As with the estimate, we
	/// pay the feerate required to replace the pending splice if it is higher, but no more than 1.5
	/// times this feerate: if replacing it requires more, the bump fails.
	pub fn bump_channel_funding_fee(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey,
		min_fee_rate: Option<FfiFeeRate>,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let min_fee_rate = maybe_map_fee_rate_opt(min_fee_rate);

		let open_channels =
			self.channel_manager.list_channels_with_counterparty(&counterparty_node_id);
		if let Some(channel_details) =
			open_channels.iter().find(|c| c.user_channel_id == user_channel_id.0)
		{
			let min_feerate = min_fee_rate.unwrap_or_else(|| {
				self.fee_estimator.estimate_fee_rate(ConfirmationTarget::ChannelFunding)
			});

			let funding_template = self
				.channel_manager
				.splice_channel(&channel_details.channel_id, &counterparty_node_id)
				.map_err(|e| {
					log_error!(self.logger, "Failed to RBF channel: {:?}", e);
					Error::ChannelSplicingFailed
				})?;

			let Some(min_rbf_feerate) = funding_template.min_rbf_feerate() else {
				log_error!(self.logger, "Failed to RBF channel: no pending splice to replace");
				return Err(Error::ChannelSplicingFailed);
			};

			let Some((target_feerate, max_feerate)) =
				rbf_splice_feerates(min_feerate, min_rbf_feerate)
			else {
				log_error!(
					self.logger,
					"Failed to RBF channel: the RBF minimum feerate exceeds our maximum"
				);
				return Err(Error::ChannelSplicingFailed);
			};

			// Coin selection for the replacement, if LDK needs one, locks the inputs it picks, so
			// read our funds before it.
			let confirmed_unlocked_sats = self.wallet.get_confirmed_unlocked_amount_sats();

			let rbf_template = funding_template.clone();
			let prior_value_added_sats = funding_template
				.prior_contribution()
				.map_or(0, |contribution| contribution.value_added().to_sat());
			let adjusted = match self.runtime.block_on(rbf_template.rbf_prior_contribution(
				Some(target_feerate),
				max_feerate,
				Arc::clone(&self.wallet),
			)) {
				// LDK pays the bump of a contribution of manually selected inputs by adding less
				// to the channel, with no floor on the amount. Rebuild one that would add less
				// than dust below, where the amount is checked.
				Ok(contribution)
					if contribution.value_added().to_sat() < prior_value_added_sats
						&& contribution.value_added().to_sat() < DUST_LIMIT_SATS =>
				{
					None
				},
				Ok(contribution) => Some(contribution),
				// LDK adjusts a contribution of manually selected inputs only as far as its inputs
				// can pay and never supplements it by coin selection.
				Err(FundingContributionError::ManuallySelectedInputsInsufficient) => None,
				Err(e) => {
					log_error!(self.logger, "Failed to RBF channel: {}", e);
					return Err(Error::ChannelSplicingFailed);
				},
			};
			let contribution = match adjusted {
				// The replacement may take more from our wallet than the pending splice does: a
				// splice-in pays the higher fee from its change or newly selected coins, and a
				// splice-out whose channel balance can't cover it is funded from our wallet
				// entirely. Neither keeps the anchor reserve aside.
				Some(contribution) => self.check_sufficient_onchain_funds_for_contribution(
					contribution,
					funding_template.prior_contribution(),
					confirmed_unlocked_sats,
				)?,
				// The pending splice spends manually selected inputs, as a splice-in of all funds
				// does, so replace it with one built the same way from all confirmed funds: its
				// inputs and any coins confirmed since.
				None => {
					let pending_inputs = funding_template
						.prior_contribution()
						.map_or(Vec::new(), |contribution| contribution.inputs().to_vec());
					self.splice_in_with_all_contribution(
						funding_template,
						pending_inputs,
						target_feerate,
						max_feerate,
					)?
				},
			};

			self.channel_manager
				.funding_contributed(
					&channel_details.channel_id,
					&counterparty_node_id,
					contribution,
					None,
				)
				.map_err(|e| {
					log_error!(self.logger, "Failed to RBF channel: {:?}", e);
					Error::ChannelSplicingFailed
				})
		} else {
			log_error!(
				self.logger,
				"Channel not found for user_channel_id {} and counterparty {}",
				user_channel_id,
				counterparty_node_id
			);
			Err(Error::ChannelSplicingFailed)
		}
	}

	/// Manually sync the LDK and BDK wallets with the current chain state and update the fee rate
	/// cache.
	///
	/// **Note:** The wallets are regularly synced in the background if background syncing is enabled
	/// via [`EsploraSyncConfig::background_sync_config`]. Therefore, using this blocking sync method
	/// is almost always redundant when background syncing is enabled and should be avoided where possible.
	/// However, if background syncing is disabled (i.e., `background_sync_config` is set to `None`),
	/// this method must be called manually to keep wallets in sync with the chain state.
	///
	/// [`EsploraSyncConfig::background_sync_config`]: crate::config::EsploraSyncConfig::background_sync_config
	pub fn sync_wallets(&self) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let chain_source = Arc::clone(&self.chain_source);
		let sync_wallet = Arc::clone(&self.wallet);
		let sync_cman = Arc::clone(&self.channel_manager);
		let sync_offers = Arc::clone(&self.offers_message_handler);
		let sync_cmon = Arc::clone(&self.chain_monitor);
		let sync_sweeper = Arc::clone(&self.output_sweeper);
		self.runtime.block_on(async move {
			if chain_source.is_transaction_based() {
				chain_source.update_fee_rate_estimates().await?;
				chain_source
					.sync_lightning_wallet(
						sync_cman,
						sync_offers,
						sync_cmon,
						Arc::clone(&sync_sweeper),
					)
					.await?;
				chain_source.sync_onchain_wallet(sync_wallet).await?;
			} else {
				chain_source.update_fee_rate_estimates().await?;
				chain_source
					.poll_and_update_listeners(
						sync_wallet,
						sync_cman,
						sync_offers,
						sync_cmon,
						Arc::clone(&sync_sweeper),
					)
					.await?;
			}
			let _ = sync_sweeper.regenerate_and_broadcast_spend_if_necessary().await;
			Ok(())
		})
	}

	/// Close a previously opened channel.
	///
	/// Will attempt to close a channel coopertively. If this fails, users might need to resort to
	/// [`Node::force_close_channel`].
	pub fn close_channel(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}
		self.close_channel_internal(user_channel_id, counterparty_node_id, false, None)
	}

	/// Force-close a previously opened channel.
	///
	/// Will force-close the channel, potentially broadcasting our latest state. Note that in
	/// contrast to cooperative closure, force-closing will have the channel funds time-locked,
	/// i.e., they will only be available after the counterparty had time to contest our claim.
	/// Force-closing channels also more costly in terms of on-chain fees. So cooperative closure
	/// should always be preferred (and tried first).
	///
	/// Broadcasting the closing transactions will be omitted for Anchor channels if we trust the
	/// counterparty to broadcast for us (see [`AnchorChannelsConfig::trusted_peers_no_reserve`]
	/// for more information).
	///
	/// [`AnchorChannelsConfig::trusted_peers_no_reserve`]: crate::config::AnchorChannelsConfig::trusted_peers_no_reserve
	pub fn force_close_channel(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey,
		reason: Option<String>,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}
		self.close_channel_internal(user_channel_id, counterparty_node_id, true, reason)
	}

	fn close_channel_internal(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey, force: bool,
		force_close_reason: Option<String>,
	) -> Result<(), Error> {
		debug_assert!(
			force_close_reason.is_none() || force,
			"Reason can only be set for force closures"
		);
		let open_channels: Vec<LdkChannelDetails> =
			self.channel_manager.list_channels_with_counterparty(&counterparty_node_id);
		if let Some(channel_details) =
			open_channels.iter().find(|c| c.user_channel_id == user_channel_id.0)
		{
			if force {
				self.channel_manager
					.force_close_broadcasting_latest_txn(
						&channel_details.channel_id,
						&counterparty_node_id,
						force_close_reason.unwrap_or_default(),
					)
					.map_err(|e| {
						log_error!(self.logger, "Failed to force-close channel: {:?}", e);
						Error::ChannelClosingFailed
					})?;
			} else {
				self.channel_manager
					.close_channel(&channel_details.channel_id, &counterparty_node_id)
					.map_err(|e| {
						log_error!(self.logger, "Failed to close channel: {:?}", e);
						Error::ChannelClosingFailed
					})?;
			}

			// Peer store cleanup is handled centrally in the `ChannelClosed` event handler,
			// which retains a force-closed peer through one recovery reconnect before
			// dropping it. This lets `channel_reestablish` drive the recovery flow, which is
			// especially important against LND peers that don't always handle force-closure
			// error messages correctly.

			Ok(())
		} else {
			log_error!(
				self.logger,
				"Failed to {} channel: no matching channel found for user_channel_id {} and counterparty {}",
				if force { "force-close" } else { "close" },
				user_channel_id,
				counterparty_node_id
			);
			Err(Error::ChannelClosingFailed)
		}
	}

	/// Update the config for a previously opened channel.
	pub fn update_channel_config(
		&self, user_channel_id: &UserChannelId, counterparty_node_id: PublicKey,
		channel_config: ChannelConfig,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let open_channels: Vec<LdkChannelDetails> =
			self.channel_manager.list_channels_with_counterparty(&counterparty_node_id);
		if let Some(channel_details) =
			open_channels.iter().find(|c| c.user_channel_id == user_channel_id.0)
		{
			self.channel_manager
				.update_partial_channel_config(
					&counterparty_node_id,
					&[channel_details.channel_id],
					&channel_config.into(),
				)
				.map_err(|_| Error::ChannelConfigUpdateFailed)
		} else {
			Err(Error::ChannelConfigUpdateFailed)
		}
	}

	/// Retrieve the details of a specific payment with the given id.
	///
	/// Returns `Ok(Some(..))` if the payment was known and `Ok(None)` otherwise. Returns an error
	/// if the payment could not be retrieved from the store.
	pub fn payment(&self, payment_id: &PaymentId) -> Result<Option<PaymentDetails>, Error> {
		self.runtime.block_on(self.payment_store.get(payment_id))
	}

	/// Remove the payment with the given id from the store.
	pub fn remove_payment(&self, payment_id: &PaymentId) -> Result<(), Error> {
		self.runtime.block_on(self.wallet.remove_payment(payment_id))
	}

	/// Retrieves an overview of all known balances.
	pub fn list_balances(&self) -> BalanceDetails {
		let cur_anchor_reserve_sats =
			total_anchor_channels_reserve_sats(&self.channel_manager, &self.config);
		let (total_onchain_balance_sats, spendable_onchain_balance_sats) =
			self.wallet.get_balances(cur_anchor_reserve_sats).unwrap_or((0, 0));

		let total_anchor_channels_reserve_sats =
			std::cmp::min(cur_anchor_reserve_sats, total_onchain_balance_sats);

		let mut total_lightning_balance_sats = 0;
		let mut lightning_balances = Vec::new();
		for channel_id in self.chain_monitor.list_monitors() {
			match self.chain_monitor.get_monitor(channel_id) {
				Ok(monitor) => {
					let counterparty_node_id = monitor.get_counterparty_node_id();
					for ldk_balance in monitor.get_claimable_balances() {
						total_lightning_balance_sats += ldk_balance.claimable_amount_satoshis();
						lightning_balances.push(LightningBalance::from_ldk_balance(
							channel_id,
							counterparty_node_id,
							ldk_balance,
						));
					}
				},
				Err(()) => {
					continue;
				},
			}
		}

		let pending_balances_from_channel_closures = self
			.output_sweeper
			.tracked_spendable_outputs()
			.into_iter()
			.map(PendingSweepBalance::from_tracked_spendable_output)
			.collect();

		BalanceDetails {
			total_onchain_balance_sats,
			spendable_onchain_balance_sats,
			total_anchor_channels_reserve_sats,
			total_lightning_balance_sats,
			lightning_balances,
			pending_balances_from_channel_closures,
		}
	}

	/// Retrieves a page of payments, ordered from most recently created to least recently created.
	///
	/// Pass `None` to start at the most recently created payment, and the
	/// [`PaymentDetailsPage::next_page_token`] returned by the previous call to continue from
	/// where it left off. Ordering, pagination, and token lifetime are determined by the configured
	/// storage backend, including whether a token remains valid across restarts of the node.
	///
	/// Payments created or removed while paginating may or may not be observed. Because the
	/// ordering is by creation, a payment that exists throughout is never skipped nor returned
	/// twice, but a page may hold fewer payments than the backend's page size. Iterate until
	/// `next_page_token` is `None` rather than until a short page.
	///
	/// Note that migrating between storage backends does not preserve the relative creation order
	/// of pre-existing payments, so their order may change once after such a migration.
	///
	/// For example, you could retrieve all stored outbound payments as follows:
	/// ```
	/// # #[cfg(not(feature = "uniffi"))]
	/// # fn main() -> Result<(), ldk_node::NodeError> {
	/// # use ldk_node::Builder;
	/// # use ldk_node::config::Config;
	/// # use ldk_node::payment::{PaymentDetails, PaymentDirection};
	/// # use ldk_node::bitcoin::Network;
	/// # use ldk_node::bip39::{Mnemonic, WordCount};
	/// # use ldk_node::entropy::NodeEntropy;
	/// # use rand::distr::Alphanumeric;
	/// # use rand::{rng, Rng};
	/// # let mut config = Config::default();
	/// # config.network = Network::Regtest;
	/// # let mut temp_path = std::env::temp_dir();
	/// # let rand_dir: String = (0..7).map(|_| rng().sample(Alphanumeric) as char).collect();
	/// # temp_path.push(rand_dir);
	/// # config.storage_dir_path = temp_path.display().to_string();
	/// # let builder = Builder::from_config(config);
	/// # let mnemonic = Mnemonic::generate(WordCount::Words24).unwrap();
	/// # let node_entropy = NodeEntropy::from_bip39_mnemonic(mnemonic, None);
	/// # let node = builder.build(node_entropy.into()).unwrap();
	/// let mut outbound = Vec::new();
	/// let mut page_token = None;
	/// loop {
	/// 	let page = node.list_payments(page_token)?;
	/// 	outbound.extend(
	/// 		page.payments.into_iter().filter(|p| p.direction == PaymentDirection::Outbound),
	/// 	);
	/// 	match page.next_page_token {
	/// 		Some(token) => page_token = Some(token),
	/// 		None => break,
	/// 	}
	/// }
	/// # Ok(())
	/// # }
	/// # #[cfg(feature = "uniffi")]
	/// # fn main() {}
	/// ```
	pub fn list_payments(
		&self, page_token: Option<payment::PageToken>,
	) -> Result<PaymentDetailsPage, Error> {
		let ldk_page_token = page_token.as_ref().map(|token| maybe_deref(token).clone());
		let page = self.runtime.block_on(self.payment_store.list_page(ldk_page_token))?;
		Ok(PaymentDetailsPage {
			payments: page.objects,
			next_page_token: page.next_page_token.map(maybe_wrap),
		})
	}

	/// Retrieves a list of known peers.
	pub fn list_peers(&self) -> Vec<PeerDetails> {
		let mut peers = Vec::new();

		// First add all connected peers, preferring to list the connected address if available.
		let connected_peers = self.peer_manager.list_peers();
		let connected_peers_len = connected_peers.len();
		for connected_peer in connected_peers {
			let node_id = connected_peer.counterparty_node_id;
			let stored_peer = self.peer_store.get_peer(&node_id);
			let stored_addr_opt = stored_peer.as_ref().map(|p| p.address.clone());
			let address = match (connected_peer.socket_address, stored_addr_opt) {
				(Some(con_addr), _) => con_addr,
				(None, Some(stored_addr)) => stored_addr,
				(None, None) => continue,
			};

			let is_persisted = stored_peer.is_some();
			let is_connected = true;
			let details = PeerDetails { node_id, address, is_persisted, is_connected };
			peers.push(details);
		}

		// Now add all known-but-offline peers, too.
		for p in self.peer_store.list_peers() {
			if peers.iter().take(connected_peers_len).any(|d| d.node_id == p.node_id) {
				continue;
			}

			let details = PeerDetails {
				node_id: p.node_id,
				address: p.address,
				is_persisted: true,
				is_connected: false,
			};

			peers.push(details);
		}

		peers
	}

	/// Returns a handler allowing to query the network graph.
	#[cfg(not(feature = "uniffi"))]
	pub fn network_graph(&self) -> NetworkGraph {
		NetworkGraph::new(Arc::clone(&self.network_graph))
	}

	/// Returns a handler allowing to query the network graph.
	#[cfg(feature = "uniffi")]
	pub fn network_graph(&self) -> Arc<NetworkGraph> {
		Arc::new(NetworkGraph::new(Arc::clone(&self.network_graph)))
	}

	/// Creates a digital ECDSA signature of a message with the node's secret key.
	///
	/// A receiver knowing the corresponding `PublicKey` (e.g. the node’s id) and the message
	/// can be sure that the signature was generated by the caller.
	/// Signatures are EC recoverable, meaning that given the message and the
	/// signature the `PublicKey` of the signer can be extracted.
	///
	/// Returns [`Error::MessageSigningFailed`] if the prefixed message would serialize as a signed
	/// gossip message, as the signature could otherwise be replayed as a forged gossip signature.
	pub fn sign_message(&self, msg: &[u8]) -> Result<String, Error> {
		self.keys_manager.sign_message(msg).map_err(|()| Error::MessageSigningFailed)
	}

	/// Verifies that the given ECDSA signature was created for the given message with the
	/// secret key corresponding to the given public key.
	pub fn verify_signature(&self, msg: &[u8], sig: &str, pkey: &PublicKey) -> bool {
		self.keys_manager.verify_signature(msg, sig, pkey)
	}

	/// Exports the current state of the scorer. The result can be shared with and merged by light nodes that only have
	/// a limited view of the network.
	pub fn export_pathfinding_scores(&self) -> Result<Vec<u8>, Error> {
		self.runtime
			.block_on(KVStore::read(
				&*self.kv_store,
				lightning::util::persist::SCORER_PERSISTENCE_PRIMARY_NAMESPACE,
				lightning::util::persist::SCORER_PERSISTENCE_SECONDARY_NAMESPACE,
				lightning::util::persist::SCORER_PERSISTENCE_KEY,
			))
			.map_err(|e| {
				log_error!(
					self.logger,
					"Failed to access store while exporting pathfinding scores: {}",
					e
				);
				Error::PersistenceFailed
			})
	}

	/// Return the features used in node announcement.
	fn node_features(&self) -> LdkNodeFeatures {
		let gossip_features = match self.gossip_source.as_gossip_sync() {
			lightning_background_processor::GossipSync::P2P(p2p_gossip_sync) => {
				p2p_gossip_sync.provided_node_features()
			},
			lightning_background_processor::GossipSync::Rapid(_) => LdkNodeFeatures::empty(),
			lightning_background_processor::GossipSync::None => {
				unreachable!("We must always have a gossip sync!")
			},
		};
		self.channel_manager.node_features()
			| self.chain_monitor.provided_node_features()
			| self.onion_messenger.provided_node_features()
			| gossip_features
			| self.liquidity_source.liquidity_manager().provided_node_features()
	}
}

// TODO: Replace this helper with upstream LDK drain-output construction so the contribution
// retains maximum-withdrawal semantics through RBF.
// See https://git.rust-bitcoin.org/lightningdevkit/rust-lightning/issues/5305
fn max_splice_out_output(
	funding_template: &FundingTemplate, script_pubkey: bitcoin::ScriptBuf, maximum: Amount,
	feerate: bitcoin::FeeRate,
) -> Result<bitcoin::TxOut, FundingContributionError> {
	let minimum_output = script_pubkey.minimal_non_dust();
	let mut output = bitcoin::TxOut { value: minimum_output, script_pubkey };
	let fee = funding_template
		.clone()
		.splice_out(vec![output.clone()], feerate, feerate)?
		.estimated_fee();
	output.value = maximum
		.checked_sub(fee)
		.filter(|value| *value >= minimum_output)
		.ok_or(FundingContributionError::InvalidSpliceValue)?;
	Ok(output)
}

/// The most `contribution` may take from our on-chain wallet once its transaction confirms: its
/// inputs, less the least change it may return.
///
/// After we built `contribution`, LDK may still raise its fee up to its maximum feerate, when our
/// contribution joins a splice the counterparty initiated or the RBF minimum feerate rises. It
/// pays the difference from the change, and drops the change entirely if less than dust would be
/// left.
fn max_wallet_spend_sats(contribution: &FundingContribution) -> u64 {
	let inputs_sats: u64 =
		contribution.inputs().iter().map(|input| input.output().value.to_sat()).sum();
	let Some(change_output) = contribution.change_output() else {
		return inputs_sats;
	};

	// At the same weight, the fee scales with the feerate, and as the acceptor we pay for less
	// weight. Fees are rounded up, so this is at least the increase LDK may apply.
	let fee_sats = contribution.estimated_fee().to_sat();
	let feerate_sat_per_kwu = contribution.feerate().to_sat_per_kwu();
	let max_feerate_sat_per_kwu = contribution.max_feerate().to_sat_per_kwu();
	let max_fee_increase_sats = if feerate_sat_per_kwu == 0 {
		0
	} else {
		fee_sats
			.saturating_mul(max_feerate_sat_per_kwu.saturating_sub(feerate_sat_per_kwu))
			.div_ceil(feerate_sat_per_kwu)
	};

	let dust_limit_sats = change_output.script_pubkey.minimal_non_dust().to_sat();
	let min_change_sats = match change_output.value.to_sat().checked_sub(max_fee_increase_sats) {
		Some(change_sats) if change_sats >= dust_limit_sats => change_sats,
		_ => 0,
	};
	inputs_sats.saturating_sub(min_change_sats)
}

impl Drop for Node {
	fn drop(&mut self) {
		let _ = self.stop();
	}
}

/// The best known block as identified by its hash and height.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct BestBlock {
	/// The block's hash.
	pub block_hash: BlockHash,
	/// The height at which the block was confirmed.
	pub height: u32,
}

impl From<BlockLocator> for BestBlock {
	fn from(locator: BlockLocator) -> Self {
		Self { block_hash: locator.block_hash, height: locator.height }
	}
}

/// Represents the status of the [`Node`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct NodeStatus {
	/// Indicates whether the [`Node`] is running.
	pub is_running: bool,
	/// Network (e.g. mainnet, testnet4, signet) on which the [`Node`] is running.
	pub network: Network,
	/// The best block to which our Lightning wallet is currently synced.
	pub current_best_block: BestBlock,
	/// The timestamp, in seconds since start of the UNIX epoch, when we last successfully synced
	/// our Lightning wallet to the chain tip.
	///
	/// Will be `None` if the wallet hasn't been synced yet.
	pub latest_lightning_wallet_sync_timestamp: Option<u64>,
	/// The timestamp, in seconds since start of the UNIX epoch, when we last successfully synced
	/// our on-chain wallet to the chain tip.
	///
	/// Will be `None` if the wallet hasn't been synced yet.
	pub latest_onchain_wallet_sync_timestamp: Option<u64>,
	/// The timestamp, in seconds since start of the UNIX epoch, when we last successfully update
	/// our fee rate cache.
	///
	/// Will be `None` if the cache hasn't been updated yet.
	pub latest_fee_rate_cache_update_timestamp: Option<u64>,
	/// The timestamp, in seconds since start of the UNIX epoch, when the last rapid gossip sync
	/// (RGS) snapshot we successfully applied was generated.
	///
	/// Will be `None` if RGS isn't configured or the snapshot hasn't been updated yet.
	pub latest_rgs_snapshot_timestamp: Option<u64>,
	/// The timestamp, in seconds since start of the UNIX epoch, when we last successfully merged external scores.
	pub latest_pathfinding_scores_sync_timestamp: Option<u64>,
	/// The timestamp, in seconds since start of the UNIX epoch, when we last broadcasted a node
	/// announcement.
	///
	/// Will be `None` if we have no public channels or we haven't broadcasted yet.
	pub latest_node_announcement_broadcast_timestamp: Option<u64>,
	/// The features advertised in this node's `node_announcement` message.
	pub node_features: NodeFeatures,
}

/// Status fields that are persisted across restarts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NodeMetrics {
	latest_lightning_wallet_sync_timestamp: Option<u64>,
	latest_onchain_wallet_sync_timestamp: Option<u64>,
	latest_fee_rate_cache_update_timestamp: Option<u64>,
	latest_pathfinding_scores_sync_timestamp: Option<u64>,
	latest_node_announcement_broadcast_timestamp: Option<u64>,
}

impl Default for NodeMetrics {
	fn default() -> Self {
		Self {
			latest_lightning_wallet_sync_timestamp: None,
			latest_onchain_wallet_sync_timestamp: None,
			latest_fee_rate_cache_update_timestamp: None,
			latest_pathfinding_scores_sync_timestamp: None,
			latest_node_announcement_broadcast_timestamp: None,
		}
	}
}

pub(crate) struct PersistedNodeMetrics {
	metrics: RwLock<NodeMetrics>,
	mutation_lock: tokio::sync::Mutex<()>,
}

impl PersistedNodeMetrics {
	pub(crate) fn new(metrics: NodeMetrics) -> Self {
		Self { metrics: RwLock::new(metrics), mutation_lock: tokio::sync::Mutex::new(()) }
	}

	/// Returns the current in-memory metrics.
	///
	/// The async mutation lock serializes persistence updates, but this synchronous reader cannot
	/// wait on it. Until metrics reads are async, callers may observe metrics changes that are
	/// still being persisted.
	pub(crate) fn read(
		&self,
	) -> std::sync::LockResult<std::sync::RwLockReadGuard<'_, NodeMetrics>> {
		self.metrics.read()
	}

	/// Returns the in-memory metrics write lock.
	///
	/// Persistence updates should go through `update_and_persist_node_metrics` so writers are
	/// serialized by the async mutation lock.
	pub(crate) fn write(
		&self,
	) -> std::sync::LockResult<std::sync::RwLockWriteGuard<'_, NodeMetrics>> {
		self.metrics.write()
	}

	pub(crate) async fn lock_mutation(&self) -> tokio::sync::MutexGuard<'_, ()> {
		self.mutation_lock.lock().await
	}
}

impl_writeable_tlv_based!(NodeMetrics, {
	(0, latest_lightning_wallet_sync_timestamp, option),
	(1, latest_pathfinding_scores_sync_timestamp, option),
	(2, latest_onchain_wallet_sync_timestamp, option),
	(4, latest_fee_rate_cache_update_timestamp, option),
	// 6 used to be latest_rgs_snapshot_timestamp
	(6, _legacy_latest_rgs_snapshot_timestamp, (legacy, u32, |_| Ok(()), |_: &NodeMetrics| None::<Option<u32>> )),
	(8, latest_node_announcement_broadcast_timestamp, option),
	// 10 used to be latest_channel_monitor_archival_height
	(10, _legacy_latest_channel_monitor_archival_height, (legacy, u32, |_| Ok(()), |_: &NodeMetrics| None::<Option<u32>> )),
});

/// Whether we trust the given peer not to double-spend funds it contributes to a channel before
/// they confirm, i.e., whether we accept zero-conf channels from it.
pub(crate) fn trusts_peer_0conf(
	config: &Config, liquidity_source: &LiquiditySource<Arc<Logger>>, node_id: &PublicKey,
) -> bool {
	config.trusted_peers_0conf.contains(node_id)
		|| liquidity_source.get_lsp_trust_0conf(node_id) == Some(true)
}

/// Keeps splices on a zero-conf channel zero-conf where it is safe to do so.
///
/// LDK waits for `outbound_splice_min_depth` confirmations of a splice we contribute to, and for
/// `inbound_splice_min_depth` confirmations of one the counterparty contributes to, before sending
/// `splice_locked`. Both default to six, independent of the channel's own minimum depth. On a
/// zero-conf channel, we lower the former to zero, and the latter too if we trust the counterparty
/// for zero-conf channels. Splices on zero-conf channels cannot be fee-bumped either way.
///
/// Channels requiring confirmations are left untouched.
pub(crate) fn apply_zero_conf_splice_min_depths(
	channel_manager: &ChannelManager, channel: &LdkChannelDetails, trusts_peer_0conf: bool,
) -> Result<(), lightning::util::errors::APIError> {
	// A locked splice replaces the reported minimum depth with the depth it required, so a channel
	// whose outbound splice depth we already zeroed, which we only ever do here, is still treated
	// as zero-conf.
	let marked_zero_conf =
		channel.config.map_or(false, |config| config.outbound_splice_min_depth == 0);
	if channel.confirmations_required != Some(0) && !marked_zero_conf {
		return Ok(());
	}
	let inbound_splice_min_depth =
		if trusts_peer_0conf { 0 } else { LdkChannelConfig::default().inbound_splice_min_depth };
	let update = ChannelConfigUpdate {
		inbound_splice_min_depth: Some(inbound_splice_min_depth),
		outbound_splice_min_depth: Some(0),
		..Default::default()
	};
	channel_manager.update_partial_channel_config(
		&channel.counterparty.node_id,
		&[channel.channel_id],
		&update,
	)
}

pub(crate) fn total_anchor_channels_reserve_sats(
	channel_manager: &ChannelManager, config: &Config,
) -> u64 {
	let num_reserved_channels = channel_manager
		.list_channels()
		.into_iter()
		.filter(|c| {
			!config
				.anchor_channels_config
				.trusted_peers_no_reserve
				.contains(&c.counterparty.node_id)
				&& c.channel_shutdown_state
					.map_or(true, |s| s != ChannelShutdownState::ShutdownComplete)
				&& c.channel_type.as_ref().map_or(true, requires_anchor_channel_type)
		})
		.count() as u64;
	num_reserved_channels.saturating_mul(config.anchor_channels_config.per_channel_reserve_sats)
}

pub(crate) fn new_channel_anchor_reserve_sats(
	config: &Config, peer_node_id: &PublicKey, anchor_channel: bool,
) -> u64 {
	if !anchor_channel {
		return 0;
	}

	if config.anchor_channels_config.trusted_peers_no_reserve.contains(peer_node_id) {
		0
	} else {
		config.anchor_channels_config.per_channel_reserve_sats
	}
}

async fn connect_and_discover_lsp(
	connection_manager: &ConnectionManager<Arc<Logger>>,
	liquidity_source: &LiquiditySource<Arc<Logger>>, logger: &Logger, node_id: PublicKey,
	address: SocketAddress,
) {
	if let Err(e) = connection_manager.connect_peer_if_necessary(node_id, address).await {
		log_debug!(logger, "Failed to connect to LSP {} for protocol discovery: {}", node_id, e);
		return;
	}
	match liquidity_source.discover_lsp_protocols(&node_id).await {
		Ok(protocols) => {
			log_info!(logger, "Discovered protocols for LSP {}: {:?}", node_id, protocols);
		},
		Err(e) => {
			log_debug!(logger, "Protocol discovery failed for LSP {}: {:?}", node_id, e);
		},
	}
}

#[cfg(test)]
mod tests {
	use lightning::util::ser::{Readable, Writeable};

	use super::*;

	#[test]
	fn node_metrics_reads_legacy_rgs_snapshot_timestamp() {
		// Pre-#615, `NodeMetrics` persisted `latest_rgs_snapshot_timestamp` as an optional
		// `u32` at TLV slot 6. The field has since been retired, but we must still read
		// records written by older versions without failing. The shadow struct below
		// mirrors main's `NodeMetrics` layout 1:1 so the byte stream we decode matches
		// what an older on-disk record actually looked like.
		#[derive(Debug)]
		struct OldNodeMetrics {
			latest_lightning_wallet_sync_timestamp: Option<u64>,
			latest_onchain_wallet_sync_timestamp: Option<u64>,
			latest_fee_rate_cache_update_timestamp: Option<u64>,
			latest_rgs_snapshot_timestamp: Option<u32>,
			latest_pathfinding_scores_sync_timestamp: Option<u64>,
			latest_node_announcement_broadcast_timestamp: Option<u64>,
		}
		impl_writeable_tlv_based!(OldNodeMetrics, {
			(0, latest_lightning_wallet_sync_timestamp, option),
			(1, latest_pathfinding_scores_sync_timestamp, option),
			(2, latest_onchain_wallet_sync_timestamp, option),
			(4, latest_fee_rate_cache_update_timestamp, option),
			(6, latest_rgs_snapshot_timestamp, option),
			(8, latest_node_announcement_broadcast_timestamp, option),
			// 10 used to be latest_channel_monitor_archival_height
			(10, _legacy_latest_channel_monitor_archival_height, (legacy, u32, |_| Ok(()), |_: &OldNodeMetrics| None::<Option<u32>> )),
		});

		let old = OldNodeMetrics {
			latest_lightning_wallet_sync_timestamp: Some(1_000),
			latest_onchain_wallet_sync_timestamp: Some(1_100),
			latest_fee_rate_cache_update_timestamp: Some(1_200),
			latest_rgs_snapshot_timestamp: Some(1_700_000_000),
			latest_pathfinding_scores_sync_timestamp: Some(1_300),
			latest_node_announcement_broadcast_timestamp: Some(2_000),
		};
		let bytes = old.encode();

		let new = NodeMetrics::read(&mut &bytes[..]).unwrap();
		assert_eq!(new.latest_lightning_wallet_sync_timestamp, Some(1_000));
		assert_eq!(new.latest_onchain_wallet_sync_timestamp, Some(1_100));
		assert_eq!(new.latest_fee_rate_cache_update_timestamp, Some(1_200));
		assert_eq!(new.latest_pathfinding_scores_sync_timestamp, Some(1_300));
		assert_eq!(new.latest_node_announcement_broadcast_timestamp, Some(2_000));
	}

	fn test_p2wpkh_script(seed: u8) -> bitcoin::ScriptBuf {
		use bitcoin::hashes::Hash;
		bitcoin::ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::from_byte_array([seed; 20]))
	}

	/// A contribution spending a 100,000 sat coin, with the given change, whose fee of 1,001 sats
	/// at 1,000 sat/kwu may rise up to `max_feerate_sat_per_kwu`.
	fn test_splice_in_contribution(
		change_sat: Option<u64>, max_feerate_sat_per_kwu: u64,
	) -> FundingContribution {
		let prevtx = bitcoin::Transaction {
			version: bitcoin::transaction::Version::TWO,
			lock_time: bitcoin::absolute::LockTime::ZERO,
			input: vec![bitcoin::TxIn::default()],
			output: vec![bitcoin::TxOut {
				value: Amount::from_sat(100_000),
				script_pubkey: test_p2wpkh_script(1),
			}],
		};
		let change_output = change_sat.map(|change_sat| bitcoin::TxOut {
			value: Amount::from_sat(change_sat),
			script_pubkey: test_p2wpkh_script(2),
		});
		crate::wallet::test_utils::test_funding_contribution_with_parts(
			1_001,
			1_000,
			max_feerate_sat_per_kwu,
			&[prevtx],
			&[],
			change_output.as_ref(),
		)
	}

	#[test]
	fn max_wallet_spend_without_change_is_all_inputs() {
		assert_eq!(max_wallet_spend_sats(&test_splice_in_contribution(None, 1_500)), 100_000);
	}

	#[test]
	fn max_wallet_spend_holds_back_change_for_a_higher_fee() {
		// At 1.5 times the feerate, the fee of 1,001 sats may rise by 500.5 sats, rounded up.
		assert_eq!(
			max_wallet_spend_sats(&test_splice_in_contribution(Some(10_000), 1_500)),
			100_000 - 10_000 + 501
		);
		// Without room to raise the feerate, all of the change comes back.
		assert_eq!(
			max_wallet_spend_sats(&test_splice_in_contribution(Some(10_000), 1_000)),
			100_000 - 10_000
		);
	}

	#[test]
	fn max_wallet_spend_counts_change_left_below_dust_as_spent() {
		let dust_limit_sat = test_p2wpkh_script(2).minimal_non_dust().to_sat();
		// Change left at the dust limit after the higher fee is kept.
		assert_eq!(
			max_wallet_spend_sats(&test_splice_in_contribution(Some(501 + dust_limit_sat), 1_500)),
			100_000 - dust_limit_sat
		);
		// Below it, the change is dropped and spent along with the inputs.
		assert_eq!(
			max_wallet_spend_sats(&test_splice_in_contribution(
				Some(501 + dust_limit_sat - 1),
				1_500
			)),
			100_000
		);
		// So is change that can't even cover the higher fee.
		assert_eq!(max_wallet_spend_sats(&test_splice_in_contribution(Some(400), 1_500)), 100_000);
	}
}
