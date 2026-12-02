// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use bitcoin::transaction::Version;
use bitcoin::{BlockHash, FeeRate, Network, OutPoint, Transaction, Txid};
use lightning::chain::chaininterface::ConfirmationTarget as LdkConfirmationTarget;
use lightning::chain::transaction::TransactionData;
use lightning::chain::{BlockLocator, Listen};
use lightning::ln::types::ChannelId;
use lightning::util::ser::Writeable;
use lightning_block_sync::gossip::UtxoSource;
use lightning_block_sync::http::{HttpClientError, JsonResponse};
use lightning_block_sync::init::{synchronize_listeners, validate_best_block_header};
use lightning_block_sync::poll::{ChainPoller, ChainTip, ValidatedBlockHeader};
use lightning_block_sync::rest::RestClient;
use lightning_block_sync::rpc::{RpcClient, RpcClientError};
use lightning_block_sync::{
	BlockData, BlockHeaderData, BlockSource, BlockSourceError, BlockSourceErrorKind,
	BlockSourceResult, HeaderCache, SpvClient,
};
use serde::Serialize;

use super::{ChainListener, WalletSyncGuard, WalletSyncStatus};
use crate::config::{
	BitcoindRestClientConfig, Config, DEFAULT_FEE_RATE_CACHE_UPDATE_TIMEOUT_SECS,
	DEFAULT_TX_BROADCAST_TIMEOUT_SECS,
};
use crate::fee_estimator::{
	apply_post_estimation_adjustments, get_all_conf_targets, get_fallback_fee_rate_for_network,
	get_num_block_defaults_for_target, ConfirmationTarget, OnchainFeeEstimator,
};
use crate::io::utils::update_and_persist_node_metrics;
use crate::logger::{
	log_bytes, log_debug, log_error, log_info, log_trace, log_warn, LdkLogger, Logger,
};
use crate::payment::NodeOffersMessageHandler;
use crate::tx_broadcaster::SortedTransactions;
use crate::types::{Broadcaster, ChainMonitor, ChannelManager, DynStore, Sweeper, Wallet};
use crate::{Error, PersistedNodeMetrics};

const CHAIN_POLLING_INTERVAL_SECS: u64 = 2;
const CHAIN_POLLING_TIMEOUT_SECS: u64 = 10;

type BitcoindSpvClient =
	SpvClient<ChainPoller<Arc<BitcoindClient>, BitcoindClient>, Arc<ChainListener>>;

#[cfg(test)]
mod startup_tests;

/// Replays chain data to one restored monitor before aggregate polling begins.
struct ChannelMonitorListener<'a> {
	channel_id: ChannelId,
	chain_monitor: &'a ChainMonitor,
	tx_broadcaster: &'a Broadcaster,
	fee_estimator: &'a OnchainFeeEstimator,
	logger: &'a Logger,
}

impl Listen for ChannelMonitorListener<'_> {
	fn filtered_block_connected(
		&self, header: &bitcoin::block::Header, txdata: &TransactionData, height: u32,
	) {
		let monitor = self.chain_monitor.get_monitor(self.channel_id).expect("loaded monitor");
		// Bitcoin Core supplies full blocks, so newly watched outputs need no registration.
		monitor.block_connected(
			header,
			txdata,
			height,
			self.tx_broadcaster,
			self.fee_estimator,
			self.logger,
		);
	}

	fn blocks_disconnected(&self, fork_point: BlockLocator) {
		let monitor = self.chain_monitor.get_monitor(self.channel_id).expect("loaded monitor");
		monitor.blocks_disconnected(
			fork_point,
			self.tx_broadcaster,
			self.fee_estimator,
			self.logger,
		);
	}
}

async fn synchronize_chain_listeners<B: BlockSource>(
	block_source: &B, network: Network, chain_monitor: &ChainMonitor, tx_broadcaster: &Broadcaster,
	fee_estimator: &OnchainFeeEstimator, logger: &Logger,
	chain_listeners: Vec<(BlockLocator, &(dyn Listen + Send + Sync))>,
) -> BlockSourceResult<(HeaderCache, ValidatedBlockHeader)> {
	// A single checkpoint for the aggregate ChainMonitor would miss disconnects for monitors
	// persisted farther ahead on a stale fork. Pair every monitor with its own current locator,
	// including on retries after a partially completed synchronization.
	let monitor_listeners: Vec<_> = chain_monitor
		.list_monitors()
		.into_iter()
		.map(|channel_id| ChannelMonitorListener {
			channel_id,
			chain_monitor,
			tx_broadcaster,
			fee_estimator,
			logger,
		})
		.collect();
	let mut listeners: Vec<_> = monitor_listeners
		.iter()
		.map(|listener| {
			let best_block = chain_monitor
				.get_monitor(listener.channel_id)
				.expect("loaded monitor")
				.current_best_block();
			(best_block, listener as &(dyn Listen + Send + Sync))
		})
		.collect();
	listeners.extend(chain_listeners);
	// Replay need not be persisted here: it is repeated on restart, as permitted by
	// ChainMonitor::load_existing_monitor. Peers and event processing must remain stopped.
	synchronize_listeners(block_source, network, listeners).await
}

async fn acquire_initial_wallet_sync_guard<'a>(
	wallet_polling_status: &'a Mutex<WalletSyncStatus>,
	stop_sync_receiver: &mut tokio::sync::watch::Receiver<()>,
) -> Option<WalletSyncGuard<'a>> {
	loop {
		let mut pending_sync = {
			let mut status_lock = wallet_polling_status.lock().expect("lock");
			match status_lock.register_or_subscribe_pending_sync() {
				Some(pending_sync) => pending_sync,
				None => {
					return Some(WalletSyncGuard::new(
						wallet_polling_status,
						Error::WalletOperationFailed,
					));
				},
			}
		};
		tokio::select! {
			biased;
			_ = stop_sync_receiver.changed() => return None,
			_ = pending_sync.recv() => {},
		}
	}
}

pub(super) struct BitcoindChainSource {
	api_client: Arc<BitcoindClient>,
	spv_client: tokio::sync::Mutex<Option<BitcoindSpvClient>>,
	latest_chain_tip: RwLock<Option<ValidatedBlockHeader>>,
	wallet_polling_status: Mutex<WalletSyncStatus>,
	fee_estimator: Arc<OnchainFeeEstimator>,
	kv_store: Arc<DynStore>,
	config: Arc<Config>,
	logger: Arc<Logger>,
	node_metrics: Arc<PersistedNodeMetrics>,
}

impl BitcoindChainSource {
	pub(crate) fn new_rpc(
		rpc_host: String, rpc_port: u16, rpc_user: String, rpc_password: String,
		fee_estimator: Arc<OnchainFeeEstimator>, kv_store: Arc<DynStore>, config: Arc<Config>,
		logger: Arc<Logger>, node_metrics: Arc<PersistedNodeMetrics>,
	) -> Self {
		let api_client = Arc::new(BitcoindClient::new_rpc(
			rpc_host.clone(),
			rpc_port.clone(),
			rpc_user.clone(),
			rpc_password.clone(),
		));

		let latest_chain_tip = RwLock::new(None);
		let spv_client = tokio::sync::Mutex::new(None);
		let wallet_polling_status = Mutex::new(WalletSyncStatus::Completed);
		Self {
			api_client,
			spv_client,
			latest_chain_tip,
			wallet_polling_status,
			fee_estimator,
			kv_store,
			config,
			logger: Arc::clone(&logger),
			node_metrics,
		}
	}

	pub(crate) fn new_rest(
		rpc_host: String, rpc_port: u16, rpc_user: String, rpc_password: String,
		fee_estimator: Arc<OnchainFeeEstimator>, kv_store: Arc<DynStore>, config: Arc<Config>,
		rest_client_config: BitcoindRestClientConfig, logger: Arc<Logger>,
		node_metrics: Arc<PersistedNodeMetrics>,
	) -> Self {
		let api_client = Arc::new(BitcoindClient::new_rest(
			rest_client_config.rest_host,
			rest_client_config.rest_port,
			rpc_host,
			rpc_port,
			rpc_user,
			rpc_password,
		));

		let latest_chain_tip = RwLock::new(None);
		let spv_client = tokio::sync::Mutex::new(None);
		let wallet_polling_status = Mutex::new(WalletSyncStatus::Completed);

		Self {
			api_client,
			spv_client,
			latest_chain_tip,
			wallet_polling_status,
			fee_estimator,
			kv_store,
			config,
			logger: Arc::clone(&logger),
			node_metrics,
		}
	}

	pub(super) fn as_utxo_source(&self) -> UtxoSourceClient {
		self.api_client.utxo_source()
	}

	pub(super) async fn validate_zero_fee_commitments_support(&self) -> Result<(), Error> {
		let node_version_result = tokio::time::timeout(
			Duration::from_secs(CHAIN_POLLING_TIMEOUT_SECS),
			self.api_client.get_node_version(),
		)
		.await
		.map_err(|e| {
			log_error!(self.logger, "Failed to get node version: {:?}", e);
			Error::ConnectionFailed
		})?;

		let node_version = node_version_result.map_err(|e| {
			log_error!(self.logger, "Failed to get node version: {:?}", e);
			Error::ConnectionFailed
		})?;

		// v26 first shipped the `submitpackage` RPC, but we need v29 to relay ephemeral dust
		if node_version < 290000 {
			log_error!(self.logger, "Bitcoin backend MUST be greater than or equal to v29");
			return Err(Error::ChainSourceNotSupported);
		}
		Ok(())
	}

	pub(super) async fn initialize_wallets(
		&self, mut stop_sync_receiver: tokio::sync::watch::Receiver<()>,
		onchain_wallet: Arc<Wallet>, channel_manager: Arc<ChannelManager>,
		offers_message_handler: Arc<NodeOffersMessageHandler>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>, tx_broadcaster: &Broadcaster,
	) -> Result<(), Error> {
		// First register for the wallet polling status to make sure `Node::sync_wallets` calls
		// wait on the result before proceeding.
		let Some(initial_sync_guard) =
			acquire_initial_wallet_sync_guard(&self.wallet_polling_status, &mut stop_sync_receiver)
				.await
		else {
			log_trace!(self.logger, "Stopping initial chain sync.");
			return Err(Error::TxSyncFailed);
		};

		log_info!(
			self.logger,
			"Starting initial synchronization of chain listeners. This might take a while..",
		);

		// if the stop_sync_sender has been dropped, we should just exit
		if stop_sync_receiver.has_changed().unwrap_or(true) {
			log_trace!(self.logger, "Stopping initial chain sync.");
			return Err(Error::TxSyncFailed);
		}

		let onchain_wallet_best_block = onchain_wallet.current_best_block();
		let channel_manager_best_block = channel_manager.current_best_block();
		let offers_best_block = offers_message_handler.current_best_block();
		let sweeper_best_block = output_sweeper.current_best_block();

		let chain_listeners = vec![
			(onchain_wallet_best_block, &*onchain_wallet as &(dyn Listen + Send + Sync)),
			(channel_manager_best_block, &*channel_manager as &(dyn Listen + Send + Sync)),
			(offers_best_block, &*offers_message_handler as &(dyn Listen + Send + Sync)),
			(sweeper_best_block, &*output_sweeper as &(dyn Listen + Send + Sync)),
		];

		let now = SystemTime::now();
		match synchronize_chain_listeners(
			self.api_client.as_ref(),
			self.config.network,
			&chain_monitor,
			tx_broadcaster,
			&self.fee_estimator,
			&self.logger,
			chain_listeners.clone(),
		)
		.await
		{
			Ok((header_cache, chain_tip)) => {
				let spv_client = self.new_spv_client(
					chain_tip,
					header_cache,
					Arc::clone(&onchain_wallet),
					Arc::clone(&channel_manager),
					Arc::clone(&offers_message_handler),
					Arc::clone(&chain_monitor),
					Arc::clone(&output_sweeper),
				);
				*self.spv_client.lock().await = Some(spv_client);
				{
					let elapsed_ms = now.elapsed().map(|d| d.as_millis()).unwrap_or(0);
					log_info!(self.logger, "Finished synchronizing listeners in {}ms", elapsed_ms,);
					*self.latest_chain_tip.write().expect("lock") = Some(chain_tip);
					let unix_time_secs_opt =
						SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
					update_and_persist_node_metrics(
						&self.node_metrics,
						&*self.kv_store,
						&*self.logger,
						|m| {
							m.latest_lightning_wallet_sync_timestamp = unix_time_secs_opt;
							m.latest_onchain_wallet_sync_timestamp = unix_time_secs_opt;
						},
					)
					.await
					.unwrap_or_else(|e| {
						log_error!(self.logger, "Failed to persist node metrics: {}", e);
					});
				}
			},

			Err(e) => {
				log_error!(self.logger, "Failed to synchronize chain listeners: {:?}", e);
				initial_sync_guard.complete(Err(Error::TxSyncFailed));
				return Err(Error::TxSyncFailed);
			},
		}

		// Now propagate the initial result to unblock waiting subscribers.
		initial_sync_guard.complete(Ok(()));
		Ok(())
	}

	pub(super) async fn continuously_sync_wallets(
		&self, mut stop_sync_receiver: tokio::sync::watch::Receiver<()>,
		onchain_wallet: Arc<Wallet>, channel_manager: Arc<ChannelManager>,
		offers_message_handler: Arc<NodeOffersMessageHandler>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>,
	) {
		let mut chain_polling_interval =
			tokio::time::interval(Duration::from_secs(CHAIN_POLLING_INTERVAL_SECS));
		chain_polling_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

		let mut fee_rate_update_interval =
			tokio::time::interval(Duration::from_secs(CHAIN_POLLING_INTERVAL_SECS));
		// When starting up, we just blocked on updating, so skip the first tick.
		fee_rate_update_interval.reset();
		fee_rate_update_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

		log_info!(self.logger, "Starting continuous polling for chain updates.");

		// Start the polling loop.
		let mut last_best_block_hash = None;
		loop {
			tokio::select! {
				biased;
				_ = stop_sync_receiver.changed() => {
					log_trace!(
						self.logger,
						"Stopping polling for new chain data.",
					);
					return;
				}
				_ = chain_polling_interval.tick() => {
					tokio::select! {
						biased;
						_ = stop_sync_receiver.changed() => {
							log_trace!(
								self.logger,
								"Stopping polling for new chain data.",
							);
							return;
						}
						_ = self.poll_and_update_listeners(
							Arc::clone(&onchain_wallet),
							Arc::clone(&channel_manager),
							Arc::clone(&offers_message_handler),
							Arc::clone(&chain_monitor),
							Arc::clone(&output_sweeper)
						) => {}
					}
				}
				_ = fee_rate_update_interval.tick() => {
					if last_best_block_hash != Some(channel_manager.current_best_block().block_hash) {
						tokio::select! {
							biased;
							_ = stop_sync_receiver.changed() => {
								log_trace!(
									self.logger,
									"Stopping polling for new chain data.",
								);
								return;
							}
							update_res = self.update_fee_rate_estimates() => {
								if update_res.is_ok() {
									last_best_block_hash = Some(channel_manager.current_best_block().block_hash);
								}
							}
						}
					}
				}
			}
		}
	}

	pub(super) async fn poll_best_block(&self) -> Result<BlockLocator, Error> {
		self.poll_chain_tip().await.map(|tip| tip.to_block_locator())
	}

	async fn poll_chain_tip(&self) -> Result<ValidatedBlockHeader, Error> {
		let validate_res = tokio::time::timeout(
			Duration::from_secs(CHAIN_POLLING_TIMEOUT_SECS),
			validate_best_block_header(self.api_client.as_ref()),
		)
		.await
		.map_err(|e| {
			log_error!(self.logger, "Failed to poll for chain data: {:?}", e);
			Error::TxSyncTimeout
		})?;

		match validate_res {
			Ok(tip) => {
				*self.latest_chain_tip.write().expect("lock") = Some(tip);
				Ok(tip)
			},
			Err(e) => {
				log_error!(self.logger, "Failed to poll for chain data: {:?}", e);
				return Err(Error::TxSyncFailed);
			},
		}
	}

	pub(super) async fn poll_and_update_listeners(
		&self, onchain_wallet: Arc<Wallet>, channel_manager: Arc<ChannelManager>,
		offers_message_handler: Arc<NodeOffersMessageHandler>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>,
	) -> Result<(), Error> {
		let receiver_res = {
			let mut status_lock = self.wallet_polling_status.lock().expect("lock");
			status_lock.register_or_subscribe_pending_sync()
		};

		if let Some(mut sync_receiver) = receiver_res {
			log_debug!(self.logger, "Sync in progress, skipping.");
			return sync_receiver.recv().await.map_err(|e| {
				debug_assert!(false, "Failed to receive wallet polling result: {:?}", e);
				log_error!(self.logger, "Failed to receive wallet polling result: {:?}", e);
				Error::WalletOperationFailed
			})?;
		}
		let sync_guard =
			WalletSyncGuard::new(&self.wallet_polling_status, Error::WalletOperationFailed);

		let res = self
			.poll_and_update_listeners_inner(
				onchain_wallet,
				channel_manager,
				offers_message_handler,
				chain_monitor,
				output_sweeper,
			)
			.await;

		sync_guard.complete(res);

		res
	}

	async fn poll_and_update_listeners_inner(
		&self, onchain_wallet: Arc<Wallet>, channel_manager: Arc<ChannelManager>,
		offers_message_handler: Arc<NodeOffersMessageHandler>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>,
	) -> Result<(), Error> {
		let mut spv_client_lock = self.spv_client.lock().await;
		if spv_client_lock.is_none() {
			let latest_chain_tip_opt = self.latest_chain_tip.read().expect("lock").clone();
			let chain_tip = if let Some(tip) = latest_chain_tip_opt {
				tip
			} else {
				self.poll_chain_tip().await?
			};
			*spv_client_lock = Some(self.new_spv_client(
				chain_tip,
				HeaderCache::new(),
				Arc::clone(&onchain_wallet),
				Arc::clone(&channel_manager),
				Arc::clone(&offers_message_handler),
				chain_monitor,
				output_sweeper,
			));
		}
		let spv_client = spv_client_lock.as_mut().expect("initialized above");

		let now = SystemTime::now();
		match spv_client.poll_best_tip().await {
			Ok((ChainTip::Better(tip), true)) => {
				let elapsed_ms = now.elapsed().map(|d| d.as_millis()).unwrap_or(0);
				log_trace!(self.logger, "Finished polling best tip in {}ms", elapsed_ms);
				*self.latest_chain_tip.write().expect("lock") = Some(tip);
			},
			Ok(_) => {},
			Err(e) => {
				log_error!(self.logger, "Failed to poll for chain data: {:?}", e);
				return Err(Error::TxSyncFailed);
			},
		}
		drop(spv_client_lock);

		let cur_height = channel_manager.current_best_block().height;

		let now = SystemTime::now();
		let bdk_unconfirmed_txids = onchain_wallet.get_unconfirmed_txids();
		match self
			.api_client
			.get_updated_mempool_transactions(cur_height, bdk_unconfirmed_txids)
			.await
		{
			Ok((unconfirmed_txs, evicted_txids)) => {
				let elapsed_ms = now.elapsed().map(|d| d.as_millis()).unwrap_or(0);
				log_trace!(
					self.logger,
					"Finished polling mempool of size {} and {} evicted transactions in {}ms",
					unconfirmed_txs.len(),
					evicted_txids.len(),
					elapsed_ms,
				);
				onchain_wallet
					.apply_mempool_txs(unconfirmed_txs, evicted_txids)
					.await
					.unwrap_or_else(|e| {
						log_error!(self.logger, "Failed to apply mempool transactions: {:?}", e);
					});
			},
			Err(e) => {
				log_error!(self.logger, "Failed to poll for mempool transactions: {:?}", e);
				return Err(Error::TxSyncFailed);
			},
		}

		let unix_time_secs_opt =
			SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
		update_and_persist_node_metrics(&self.node_metrics, &*self.kv_store, &*self.logger, |m| {
			m.latest_lightning_wallet_sync_timestamp = unix_time_secs_opt;
			m.latest_onchain_wallet_sync_timestamp = unix_time_secs_opt;
		})
		.await?;

		Ok(())
	}

	fn new_spv_client(
		&self, chain_tip: ValidatedBlockHeader, header_cache: HeaderCache,
		onchain_wallet: Arc<Wallet>, channel_manager: Arc<ChannelManager>,
		offers_message_handler: Arc<NodeOffersMessageHandler>, chain_monitor: Arc<ChainMonitor>,
		output_sweeper: Arc<Sweeper>,
	) -> BitcoindSpvClient {
		let chain_poller = ChainPoller::new(Arc::clone(&self.api_client), self.config.network);
		let chain_listener = Arc::new(ChainListener {
			onchain_wallet: Arc::downgrade(&onchain_wallet),
			channel_manager: Arc::downgrade(&channel_manager),
			offers_message_handler: Arc::downgrade(&offers_message_handler),
			chain_monitor: Arc::downgrade(&chain_monitor),
			output_sweeper: Arc::downgrade(&output_sweeper),
		});
		SpvClient::new(chain_tip, chain_poller, header_cache, chain_listener)
	}

	pub(super) async fn update_fee_rate_estimates(&self) -> Result<(), Error> {
		macro_rules! get_fee_rate_update {
			($estimation_fut:expr) => {{
				let update_res = tokio::time::timeout(
					Duration::from_secs(DEFAULT_FEE_RATE_CACHE_UPDATE_TIMEOUT_SECS),
					$estimation_fut,
				)
				.await
				.map_err(|e| {
					log_error!(self.logger, "Updating fee rate estimates timed out: {}", e);
					Error::FeerateEstimationUpdateTimeout
				})?;
				update_res
			}};
		}
		let confirmation_targets = get_all_conf_targets();

		let mut estimates = Vec::with_capacity(confirmation_targets.len());
		let now = Instant::now();
		for target in confirmation_targets {
			let fee_rate_update_res = match target {
				ConfirmationTarget::Lightning(
					LdkConfirmationTarget::MinAllowedAnchorChannelRemoteFee,
				) => {
					let estimation_fut = self.api_client.get_mempool_minimum_fee_rate();
					get_fee_rate_update!(estimation_fut)
				},
				ConfirmationTarget::Lightning(LdkConfirmationTarget::MaximumFeeEstimate) => {
					let num_blocks = get_num_block_defaults_for_target(target);
					let estimation_mode = FeeRateEstimationMode::Conservative;
					let estimation_fut =
						self.api_client.get_fee_estimate_for_target(num_blocks, estimation_mode);
					get_fee_rate_update!(estimation_fut)
				},
				ConfirmationTarget::Lightning(LdkConfirmationTarget::UrgentOnChainSweep) => {
					let num_blocks = get_num_block_defaults_for_target(target);
					let estimation_mode = FeeRateEstimationMode::Conservative;
					let estimation_fut =
						self.api_client.get_fee_estimate_for_target(num_blocks, estimation_mode);
					get_fee_rate_update!(estimation_fut)
				},
				_ => {
					// Otherwise, we default to economical block-target estimate.
					let num_blocks = get_num_block_defaults_for_target(target);
					let estimation_mode = FeeRateEstimationMode::Economical;
					let estimation_fut =
						self.api_client.get_fee_estimate_for_target(num_blocks, estimation_mode);
					get_fee_rate_update!(estimation_fut)
				},
			};

			let estimate = match fee_rate_update_res {
				Ok(rate) => Some(rate),
				Err(e) => {
					// Note `estimatesmartfee` errors out if it has no estimate for the requested
					// block count, which on `regtest`/`signet` is the case for every target, so
					// we keep quiet there.
					if matches!(self.config.network, Network::Regtest | Network::Signet) {
						log_trace!(
							self.logger,
							"Failed to retrieve fee rate estimate for {:?}: {}",
							target,
							e,
						);
					} else {
						log_debug!(
							self.logger,
							"Failed to retrieve fee rate estimate for {:?}: {}",
							target,
							e,
						);
					}
					None
				},
			};
			estimates.push((target, estimate));
		}

		let (new_fee_rate_cache, fell_back_targets) =
			build_fee_rate_cache(&estimates, self.config.network).map_err(|e| {
				log_error!(
					self.logger,
					"Failed to retrieve fee rate estimates: Bitcoin Core didn't return any usable estimates. This is disallowed on Mainnet.",
				);
				e
			})?;

		// On `regtest`/`signet` we expect to fall back for every target, so a warning would be
		// pure noise there. Elsewhere it means we're pricing transactions off defaults rather
		// than off the chain, which shouldn't pass silently.
		if !fell_back_targets.is_empty()
			&& !matches!(self.config.network, Network::Regtest | Network::Signet)
		{
			log_warn!(
				self.logger,
				"Received no usable fee rate estimate for {:?}, falling back to their defaults.",
				fell_back_targets,
			);
		}

		for target in confirmation_targets {
			if let Some(fee_rate) = new_fee_rate_cache.get(&target) {
				log_trace!(
					self.logger,
					"Fee rate estimation updated for {:?}: {} sats/kwu",
					target,
					fee_rate.to_sat_per_kwu(),
				);
			}
		}

		if self.fee_estimator.set_fee_rate_cache(new_fee_rate_cache) {
			// We only log if the values changed, as it might be very spammy otherwise.
			log_debug!(
				self.logger,
				"Fee rate cache update finished in {}ms.",
				now.elapsed().as_millis()
			);
		}

		let unix_time_secs_opt =
			SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
		update_and_persist_node_metrics(&self.node_metrics, &*self.kv_store, &*self.logger, |m| {
			m.latest_fee_rate_cache_update_timestamp = unix_time_secs_opt
		})
		.await?;

		Ok(())
	}

	fn log_broadcast_error(
		&self, e: impl core::fmt::Display, txids: &[Txid], txs: &SortedTransactions,
	) {
		log_error!(self.logger, "Failed to broadcast transaction(s) {:?}: {}", txids, e);
		log_trace!(self.logger, "Failed broadcast transaction bytes:");
		for tx in txs.iter() {
			log_trace!(self.logger, "{}", log_bytes!(tx.encode()));
		}
	}

	pub(crate) async fn process_transaction_broadcast(&self, txs: SortedTransactions) {
		let all_txs_are_v3 = txs.iter().all(|tx| tx.version == Version::non_standard(3));
		match txs.len() {
			2.. if all_txs_are_v3 => {
				let txids: Vec<_> = txs.iter().map(|tx| tx.compute_txid()).collect();
				let timeout_fut = tokio::time::timeout(
					Duration::from_secs(DEFAULT_TX_BROADCAST_TIMEOUT_SECS),
					self.api_client.submit_package(&txs),
				);
				match timeout_fut.await {
					Ok(res) => match res {
						Ok(result) => {
							log_trace!(self.logger, "Successfully broadcast package {:?}", txids);
							log_trace!(self.logger, "Successfully broadcast package {}", result);
						},
						Err(e) => self.log_broadcast_error(e, &txids, &txs),
					},
					Err(e) => self.log_broadcast_error(e, &txids, &txs),
				}
			},
			_ => {
				for tx in txs.iter() {
					let txid = tx.compute_txid();
					let timeout_fut = tokio::time::timeout(
						Duration::from_secs(DEFAULT_TX_BROADCAST_TIMEOUT_SECS),
						self.api_client.broadcast_transaction(tx),
					);
					match timeout_fut.await {
						Ok(res) => match res {
							Ok(id) => {
								debug_assert_eq!(id, txid);
								log_trace!(
									self.logger,
									"Successfully broadcast transaction {}",
									txid
								);
							},
							Err(e) => self.log_broadcast_error(e, &[txid], &txs),
						},
						Err(e) => self.log_broadcast_error(e, &[txid], &txs),
					}
				}
			},
		}
	}
}

#[derive(Clone)]
pub(crate) enum UtxoSourceClient {
	Rpc(Arc<RpcClient>),
	Rest(Arc<RestClient>),
}

impl BlockSource for UtxoSourceClient {
	fn get_header<'a>(
		&'a self, header_hash: &'a BlockHash, height_hint: Option<u32>,
	) -> impl Future<Output = Result<BlockHeaderData, BlockSourceError>> + 'a {
		async move {
			match self {
				Self::Rpc(client) => client.get_header(header_hash, height_hint).await,
				Self::Rest(client) => client.get_header(header_hash, height_hint).await,
			}
		}
	}

	fn get_block<'a>(
		&'a self, header_hash: &'a BlockHash,
	) -> impl Future<Output = Result<BlockData, BlockSourceError>> + 'a {
		async move {
			match self {
				Self::Rpc(client) => client.get_block(header_hash).await,
				Self::Rest(client) => client.get_block(header_hash).await,
			}
		}
	}

	fn get_best_block<'a>(
		&'a self,
	) -> impl Future<Output = Result<(BlockHash, Option<u32>), BlockSourceError>> + 'a {
		async move {
			match self {
				Self::Rpc(client) => client.get_best_block().await,
				Self::Rest(client) => client.get_best_block().await,
			}
		}
	}
}

impl UtxoSource for UtxoSourceClient {
	fn get_block_hash_by_height<'a>(
		&'a self, block_height: u32,
	) -> impl Future<Output = Result<BlockHash, BlockSourceError>> + 'a {
		async move {
			match self {
				Self::Rpc(client) => client.get_block_hash_by_height(block_height).await,
				Self::Rest(client) => client.get_block_hash_by_height(block_height).await,
			}
		}
	}

	fn is_output_unspent<'a>(
		&'a self, outpoint: OutPoint,
	) -> impl Future<Output = Result<bool, BlockSourceError>> + 'a {
		async move {
			match self {
				Self::Rpc(client) => client.is_output_unspent(outpoint).await,
				Self::Rest(client) => client.is_output_unspent(outpoint).await,
			}
		}
	}
}

pub enum BitcoindClient {
	Rpc {
		rpc_client: Arc<RpcClient>,
		mempool_eviction_timestamp: AtomicU64,
		mempool_entries_cache: tokio::sync::Mutex<HashMap<Txid, CachedMempoolEntry>>,
		mempool_txs_cache: tokio::sync::Mutex<HashMap<Txid, (Transaction, u64)>>,
	},
	Rest {
		rest_client: Arc<RestClient>,
		rpc_client: Arc<RpcClient>,
		mempool_eviction_timestamp: AtomicU64,
		mempool_entries_cache: tokio::sync::Mutex<HashMap<Txid, CachedMempoolEntry>>,
		mempool_txs_cache: tokio::sync::Mutex<HashMap<Txid, (Transaction, u64)>>,
	},
}

impl BitcoindClient {
	/// Creates a new RPC API client for the chain interactions with Bitcoin Core.
	pub(crate) fn new_rpc(host: String, port: u16, rpc_user: String, rpc_password: String) -> Self {
		let url = base_url(host, port);
		let rpc_credentials = rpc_credentials(rpc_user, rpc_password);

		let rpc_client = Arc::new(RpcClient::new(&rpc_credentials, url));

		let mempool_eviction_timestamp = AtomicU64::new(0);

		let mempool_entries_cache = tokio::sync::Mutex::new(HashMap::new());
		let mempool_txs_cache = tokio::sync::Mutex::new(HashMap::new());
		Self::Rpc {
			rpc_client,
			mempool_eviction_timestamp,
			mempool_entries_cache,
			mempool_txs_cache,
		}
	}

	/// Creates a new, primarily REST API client for the chain interactions
	/// with Bitcoin Core.
	///
	/// Aside the required REST host and port, we provide RPC configuration
	/// options for necessary calls not supported by the REST interface.
	pub(crate) fn new_rest(
		rest_host: String, rest_port: u16, rpc_host: String, rpc_port: u16, rpc_user: String,
		rpc_password: String,
	) -> Self {
		let rest_url = format!("{}/rest", base_url(rest_host, rest_port));
		let rest_client = Arc::new(RestClient::new(rest_url));

		let rpc_url = base_url(rpc_host, rpc_port);
		let rpc_credentials = rpc_credentials(rpc_user, rpc_password);
		let rpc_client = Arc::new(RpcClient::new(&rpc_credentials, rpc_url));

		let mempool_eviction_timestamp = AtomicU64::new(0);

		let mempool_entries_cache = tokio::sync::Mutex::new(HashMap::new());
		let mempool_txs_cache = tokio::sync::Mutex::new(HashMap::new());

		Self::Rest {
			rest_client,
			rpc_client,
			mempool_eviction_timestamp,
			mempool_entries_cache,
			mempool_txs_cache,
		}
	}

	fn utxo_source(&self) -> UtxoSourceClient {
		match self {
			Self::Rpc { rpc_client, .. } => UtxoSourceClient::Rpc(Arc::clone(&rpc_client)),
			Self::Rest { rest_client, .. } => UtxoSourceClient::Rest(Arc::clone(&rest_client)),
		}
	}

	pub(crate) async fn get_node_version(&self) -> Result<u64, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { rpc_client, .. } => {
				Self::get_node_version_inner(Arc::clone(rpc_client))
					.await
					.map_err(BitcoindClientError::Rpc)
			},
			BitcoindClient::Rest { rpc_client, .. } => {
				// Bitcoin Core's REST interface does not support `getnetworkinfo`
				// so we use the RPC client.
				Self::get_node_version_inner(Arc::clone(rpc_client))
					.await
					.map_err(BitcoindClientError::Rpc)
			},
		}
	}

	async fn get_node_version_inner(rpc_client: Arc<RpcClient>) -> Result<u64, RpcClientError> {
		rpc_client.call_method::<serde_json::Value>("getnetworkinfo", &[]).await.and_then(|value| {
			value["version"].as_u64().ok_or(RpcClientError::InvalidData(String::from(
				"The version field in the `getnetworkinfo` response should be a u64",
			)))
		})
	}

	/// Broadcasts the provided transaction.
	pub(crate) async fn broadcast_transaction(
		&self, tx: &Transaction,
	) -> Result<Txid, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { rpc_client, .. } => {
				Self::broadcast_transaction_inner(Arc::clone(rpc_client), tx)
					.await
					.map_err(BitcoindClientError::Rpc)
			},
			BitcoindClient::Rest { rpc_client, .. } => {
				// Bitcoin Core's REST interface does not support broadcasting transactions
				// so we use the RPC client.
				Self::broadcast_transaction_inner(Arc::clone(rpc_client), tx)
					.await
					.map_err(BitcoindClientError::Rpc)
			},
		}
	}

	async fn broadcast_transaction_inner(
		rpc_client: Arc<RpcClient>, tx: &Transaction,
	) -> Result<Txid, RpcClientError> {
		let tx_serialized = bitcoin::consensus::encode::serialize_hex(tx);
		let tx_json = serde_json::json!(tx_serialized);
		rpc_client.call_method::<Txid>("sendrawtransaction", &[tx_json]).await
	}

	/// Submits the provided package
	pub(crate) async fn submit_package(
		&self, package: &SortedTransactions,
	) -> Result<String, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { rpc_client, .. } => {
				Self::submit_package_inner(Arc::clone(rpc_client), package)
					.await
					.map_err(BitcoindClientError::Rpc)
			},
			BitcoindClient::Rest { rpc_client, .. } => {
				// Bitcoin Core's REST interface does not support submitting packages
				// so we use the RPC client.
				Self::submit_package_inner(Arc::clone(rpc_client), package)
					.await
					.map_err(BitcoindClientError::Rpc)
			},
		}
	}

	async fn submit_package_inner(
		rpc_client: Arc<RpcClient>, package: &SortedTransactions,
	) -> Result<String, RpcClientError> {
		let package_serialized: Vec<_> =
			package.iter().map(|tx| bitcoin::consensus::encode::serialize_hex(tx)).collect();
		let package_json = serde_json::json!(package_serialized);
		rpc_client
			.call_method::<SubmitPackageResponse>("submitpackage", &[package_json])
			.await
			.map(|response| response.0)
	}

	/// Retrieve the fee estimate needed for a transaction to begin
	/// confirmation within the provided `num_blocks`.
	pub(crate) async fn get_fee_estimate_for_target(
		&self, num_blocks: usize, estimation_mode: FeeRateEstimationMode,
	) -> Result<FeeRate, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { rpc_client, .. } => Self::get_fee_estimate_for_target_inner(
				Arc::clone(rpc_client),
				num_blocks,
				estimation_mode,
			)
			.await
			.map_err(BitcoindClientError::Rpc),
			BitcoindClient::Rest { rpc_client, .. } => {
				// We rely on the internal RPC client to make this call, as this
				// operation is not supported by Bitcoin Core's REST interface.
				Self::get_fee_estimate_for_target_inner(
					Arc::clone(rpc_client),
					num_blocks,
					estimation_mode,
				)
				.await
				.map_err(BitcoindClientError::Rpc)
			},
		}
	}

	/// Estimate the fee rate for the provided target number of blocks.
	async fn get_fee_estimate_for_target_inner(
		rpc_client: Arc<RpcClient>, num_blocks: usize, estimation_mode: FeeRateEstimationMode,
	) -> Result<FeeRate, RpcClientError> {
		let num_blocks_json = serde_json::json!(num_blocks);
		let estimation_mode_json = serde_json::json!(estimation_mode);
		rpc_client
			.call_method::<FeeResponse>(
				"estimatesmartfee",
				&[num_blocks_json, estimation_mode_json],
			)
			.await
			.map(|resp| resp.0)
	}

	/// Gets the mempool minimum fee rate.
	pub(crate) async fn get_mempool_minimum_fee_rate(
		&self,
	) -> Result<FeeRate, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { rpc_client, .. } => {
				Self::get_mempool_minimum_fee_rate_rpc(Arc::clone(rpc_client))
					.await
					.map_err(BitcoindClientError::Rpc)
			},
			BitcoindClient::Rest { rest_client, .. } => {
				Self::get_mempool_minimum_fee_rate_rest(Arc::clone(rest_client))
					.await
					.map_err(BitcoindClientError::Rest)
			},
		}
	}

	/// Get the mempool minimum fee rate via RPC interface.
	async fn get_mempool_minimum_fee_rate_rpc(
		rpc_client: Arc<RpcClient>,
	) -> Result<FeeRate, RpcClientError> {
		rpc_client
			.call_method::<MempoolMinFeeResponse>("getmempoolinfo", &[])
			.await
			.map(|resp| resp.0)
	}

	/// Get the mempool minimum fee rate via REST interface.
	async fn get_mempool_minimum_fee_rate_rest(
		rest_client: Arc<RestClient>,
	) -> Result<FeeRate, HttpClientError> {
		rest_client
			.request_resource::<JsonResponse, MempoolMinFeeResponse>("mempool/info.json")
			.await
			.map(|resp| resp.0)
	}

	/// Gets the raw transaction for the provided transaction ID. Returns `None` if not found.
	pub(crate) async fn get_raw_transaction(
		&self, txid: &Txid,
	) -> Result<Option<Transaction>, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { rpc_client, .. } => {
				Self::get_raw_transaction_rpc(Arc::clone(rpc_client), txid)
					.await
					.map_err(BitcoindClientError::Rpc)
			},
			BitcoindClient::Rest { rest_client, .. } => {
				Self::get_raw_transaction_rest(Arc::clone(rest_client), txid)
					.await
					.map_err(BitcoindClientError::Rest)
			},
		}
	}

	/// Retrieve raw transaction for provided transaction ID via the RPC interface.
	async fn get_raw_transaction_rpc(
		rpc_client: Arc<RpcClient>, txid: &Txid,
	) -> Result<Option<Transaction>, RpcClientError> {
		let txid_hex = txid.to_string();
		let txid_json = serde_json::json!(txid_hex);
		match rpc_client
			.call_method::<GetRawTransactionResponse>("getrawtransaction", &[txid_json])
			.await
		{
			Ok(resp) => Ok(Some(resp.0)),
			// Check if it's the 'not found' error code.
			Err(RpcClientError::Rpc(rpc_error)) if rpc_error.code == -5 => Ok(None),
			Err(e) => Err(e),
		}
	}

	/// Retrieve raw transaction for provided transaction ID via the REST interface.
	async fn get_raw_transaction_rest(
		rest_client: Arc<RestClient>, txid: &Txid,
	) -> Result<Option<Transaction>, HttpClientError> {
		let txid_hex = txid.to_string();
		let tx_path = format!("tx/{}.json", txid_hex);
		match rest_client
			.request_resource::<JsonResponse, GetRawTransactionResponse>(&tx_path)
			.await
		{
			Ok(resp) => Ok(Some(resp.0)),
			// Check if it's the HTTP NOT_FOUND error code.
			Err(HttpClientError::Http(http_error)) if http_error.status_code == 404 => Ok(None),
			Err(e) => Err(e),
		}
	}

	/// Retrieves the raw mempool.
	pub(crate) async fn get_raw_mempool(&self) -> Result<HashSet<Txid>, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { rpc_client, .. } => {
				Self::get_raw_mempool_rpc(Arc::clone(rpc_client))
					.await
					.map_err(BitcoindClientError::Rpc)
			},
			BitcoindClient::Rest { rest_client, .. } => {
				Self::get_raw_mempool_rest(Arc::clone(rest_client))
					.await
					.map_err(BitcoindClientError::Rest)
			},
		}
	}

	/// Retrieves the raw mempool via the RPC interface.
	async fn get_raw_mempool_rpc(
		rpc_client: Arc<RpcClient>,
	) -> Result<HashSet<Txid>, RpcClientError> {
		let verbose_flag_json = serde_json::json!(false);
		rpc_client
			.call_method::<GetRawMempoolResponse>("getrawmempool", &[verbose_flag_json])
			.await
			.map(|resp| resp.0)
	}

	/// Retrieves the raw mempool via the REST interface.
	async fn get_raw_mempool_rest(
		rest_client: Arc<RestClient>,
	) -> Result<HashSet<Txid>, HttpClientError> {
		rest_client
			.request_resource::<JsonResponse, GetRawMempoolResponse>(
				"mempool/contents.json?verbose=false",
			)
			.await
			.map(|resp| resp.0)
	}

	/// Retrieves an entry from the mempool if it exists, else return `None`.
	pub(crate) async fn get_mempool_entry(
		&self, txid: Txid,
	) -> Result<Option<MempoolEntry>, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { rpc_client, .. } => {
				Self::get_mempool_entry_inner(Arc::clone(rpc_client), txid)
					.await
					.map_err(BitcoindClientError::Rpc)
			},
			BitcoindClient::Rest { rpc_client, .. } => {
				Self::get_mempool_entry_inner(Arc::clone(rpc_client), txid)
					.await
					.map_err(BitcoindClientError::Rpc)
			},
		}
	}

	/// Retrieves the mempool entry of the provided transaction ID.
	async fn get_mempool_entry_inner(
		client: Arc<RpcClient>, txid: Txid,
	) -> Result<Option<MempoolEntry>, RpcClientError> {
		let txid_hex = txid.to_string();
		let txid_json = serde_json::json!(txid_hex);

		match client.call_method::<GetMempoolEntryResponse>("getmempoolentry", &[txid_json]).await {
			Ok(resp) => Ok(Some(MempoolEntry { txid, time: resp.time, height: resp.height })),
			// Check if it's the 'not found' error code.
			Err(RpcClientError::Rpc(rpc_error)) if rpc_error.code == -5 => Ok(None),
			Err(e) => Err(e),
		}
	}

	pub(crate) async fn update_mempool_entries_cache(&self) -> Result<(), BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { mempool_entries_cache, .. } => {
				self.update_mempool_entries_cache_inner(mempool_entries_cache).await
			},
			BitcoindClient::Rest { mempool_entries_cache, .. } => {
				self.update_mempool_entries_cache_inner(mempool_entries_cache).await
			},
		}
	}

	async fn update_mempool_entries_cache_inner(
		&self, mempool_entries_cache: &tokio::sync::Mutex<HashMap<Txid, CachedMempoolEntry>>,
	) -> Result<(), BitcoindClientError> {
		let mempool_txids = self.get_raw_mempool().await?;

		let mut mempool_entries_cache = mempool_entries_cache.lock().await;
		mempool_entries_cache.retain(|txid, _| mempool_txids.contains(txid));

		if let Some(difference) = mempool_txids.len().checked_sub(mempool_entries_cache.capacity())
		{
			mempool_entries_cache.reserve(difference)
		}

		for txid in mempool_txids {
			if mempool_entries_cache.contains_key(&txid) {
				continue;
			}

			if let Some(entry) = self.get_mempool_entry(txid).await? {
				mempool_entries_cache.insert(txid, CachedMempoolEntry { entry, emitted: false });
			}
		}

		mempool_entries_cache.shrink_to_fit();

		Ok(())
	}

	/// Returns two `Vec`s:
	/// - mempool transactions, alongside their first-seen unix timestamps.
	/// - transactions that have been evicted from the mempool, alongside the last time they were seen absent.
	pub(crate) async fn get_updated_mempool_transactions(
		&self, best_processed_height: u32, bdk_unconfirmed_txids: Vec<Txid>,
	) -> Result<(Vec<(Transaction, u64)>, Vec<(Txid, u64)>), BitcoindClientError> {
		let mempool_txs =
			self.get_mempool_transactions_and_timestamp_at_height(best_processed_height).await?;
		let evicted_txids =
			self.get_evicted_mempool_txids_and_timestamp(bdk_unconfirmed_txids).await?;
		Ok((mempool_txs, evicted_txids))
	}

	/// Get mempool transactions, alongside their first-seen unix timestamps.
	///
	/// This method is an adapted version of `bdk_bitcoind_rpc::Emitter::mempool`. It emits each
	/// transaction only once, unless we cannot assume the transaction's ancestors are already
	/// emitted.
	pub(crate) async fn get_mempool_transactions_and_timestamp_at_height(
		&self, best_processed_height: u32,
	) -> Result<Vec<(Transaction, u64)>, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc {
				mempool_eviction_timestamp,
				mempool_entries_cache,
				mempool_txs_cache,
				..
			} => {
				self.get_mempool_transactions_and_timestamp_at_height_inner(
					mempool_eviction_timestamp,
					mempool_entries_cache,
					mempool_txs_cache,
					best_processed_height,
				)
				.await
			},
			BitcoindClient::Rest {
				mempool_eviction_timestamp,
				mempool_entries_cache,
				mempool_txs_cache,
				..
			} => {
				self.get_mempool_transactions_and_timestamp_at_height_inner(
					mempool_eviction_timestamp,
					mempool_entries_cache,
					mempool_txs_cache,
					best_processed_height,
				)
				.await
			},
		}
	}

	async fn get_mempool_transactions_and_timestamp_at_height_inner(
		&self, mempool_eviction_timestamp: &AtomicU64,
		mempool_entries_cache: &tokio::sync::Mutex<HashMap<Txid, CachedMempoolEntry>>,
		mempool_txs_cache: &tokio::sync::Mutex<HashMap<Txid, (Transaction, u64)>>,
		best_processed_height: u32,
	) -> Result<Vec<(Transaction, u64)>, BitcoindClientError> {
		let mut latest_time = mempool_eviction_timestamp.load(Ordering::Relaxed);

		self.update_mempool_entries_cache().await?;

		let mut mempool_entries_cache = mempool_entries_cache.lock().await;
		let mut mempool_txs_cache = mempool_txs_cache.lock().await;

		if let Some(newest_entry_time) =
			mempool_entries_cache.values().map(|cached| cached.entry.time).max()
		{
			latest_time = latest_time.max(newest_entry_time);
		}

		let txs_to_emit = emit_new_mempool_txs(
			&mut mempool_entries_cache,
			&mut mempool_txs_cache,
			best_processed_height,
			|txid| async move { self.get_raw_transaction(&txid).await },
		)
		.await?;

		if !txs_to_emit.is_empty() {
			mempool_eviction_timestamp.store(latest_time, Ordering::Release);
		}
		Ok(txs_to_emit)
	}

	// Retrieve a list of Txids that have been evicted from the mempool.
	//
	// To this end, we first update our local mempool_entries_cache and then return all unconfirmed
	// wallet `Txid`s that don't appear in the mempool still.
	async fn get_evicted_mempool_txids_and_timestamp(
		&self, bdk_unconfirmed_txids: Vec<Txid>,
	) -> Result<Vec<(Txid, u64)>, BitcoindClientError> {
		match self {
			BitcoindClient::Rpc { mempool_eviction_timestamp, mempool_entries_cache, .. } => {
				Self::get_evicted_mempool_txids_and_timestamp_inner(
					mempool_eviction_timestamp,
					mempool_entries_cache,
					bdk_unconfirmed_txids,
				)
				.await
			},
			BitcoindClient::Rest { mempool_eviction_timestamp, mempool_entries_cache, .. } => {
				Self::get_evicted_mempool_txids_and_timestamp_inner(
					mempool_eviction_timestamp,
					mempool_entries_cache,
					bdk_unconfirmed_txids,
				)
				.await
			},
		}
	}

	async fn get_evicted_mempool_txids_and_timestamp_inner(
		mempool_eviction_timestamp: &AtomicU64,
		mempool_entries_cache: &tokio::sync::Mutex<HashMap<Txid, CachedMempoolEntry>>,
		bdk_unconfirmed_txids: Vec<Txid>,
	) -> Result<Vec<(Txid, u64)>, BitcoindClientError> {
		let mempool_eviction_timestamp = mempool_eviction_timestamp.load(Ordering::Relaxed);
		let mempool_entries_cache = mempool_entries_cache.lock().await;
		let evicted_txids = bdk_unconfirmed_txids
			.into_iter()
			.filter(|txid| !mempool_entries_cache.contains_key(txid))
			.map(|txid| (txid, mempool_eviction_timestamp))
			.collect();
		Ok(evicted_txids)
	}
}

impl BlockSource for BitcoindClient {
	fn get_header<'a>(
		&'a self, header_hash: &'a bitcoin::BlockHash, height_hint: Option<u32>,
	) -> impl Future<Output = Result<BlockHeaderData, BlockSourceError>> + 'a {
		async move {
			match self {
				BitcoindClient::Rpc { rpc_client, .. } => {
					rpc_client.get_header(header_hash, height_hint).await
				},
				BitcoindClient::Rest { rest_client, rpc_client, .. } => {
					match rest_client.get_header(header_hash, height_hint).await {
						Err(e) if e.kind() == BlockSourceErrorKind::Persistent => {
							rpc_client.get_header(header_hash, height_hint).await
						},
						result => result,
					}
				},
			}
		}
	}

	fn get_block<'a>(
		&'a self, header_hash: &'a bitcoin::BlockHash,
	) -> impl Future<Output = Result<BlockData, BlockSourceError>> + 'a {
		async move {
			match self {
				BitcoindClient::Rpc { rpc_client, .. } => rpc_client.get_block(header_hash).await,
				BitcoindClient::Rest { rest_client, .. } => {
					rest_client.get_block(header_hash).await
				},
			}
		}
	}

	fn get_best_block<'a>(
		&'a self,
	) -> impl Future<Output = Result<(bitcoin::BlockHash, Option<u32>), BlockSourceError>> + 'a
	{
		async move {
			match self {
				BitcoindClient::Rpc { rpc_client, .. } => rpc_client.get_best_block().await,
				BitcoindClient::Rest { rest_client, .. } => rest_client.get_best_block().await,
			}
		}
	}
}

pub(crate) struct FeeResponse(pub FeeRate);

impl TryInto<FeeResponse> for JsonResponse {
	type Error = String;
	fn try_into(self) -> Result<FeeResponse, String> {
		if !self.0["errors"].is_null() {
			return Err(self.0["errors"].to_string());
		}
		let fee_rate_btc_per_kvbyte =
			self.0["feerate"].as_f64().ok_or("Failed to parse fee rate".to_string())?;
		// Bitcoin Core gives us a feerate in BTC/KvB.
		// Thus, we multiply by 25_000_000 (10^8 / 4) to get satoshis/kwu.
		let fee_rate = {
			let fee_rate_sat_per_kwu = (fee_rate_btc_per_kvbyte * 25_000_000.0).round() as u64;
			FeeRate::from_sat_per_kwu(fee_rate_sat_per_kwu)
		};
		Ok(FeeResponse(fee_rate))
	}
}

pub(crate) struct MempoolMinFeeResponse(pub FeeRate);

impl TryInto<MempoolMinFeeResponse> for JsonResponse {
	type Error = String;
	fn try_into(self) -> Result<MempoolMinFeeResponse, String> {
		let fee_rate_btc_per_kvbyte =
			self.0["mempoolminfee"].as_f64().ok_or("Failed to parse fee rate".to_string())?;
		// Bitcoin Core gives us a feerate in BTC/KvB.
		// Thus, we multiply by 25_000_000 (10^8 / 4) to get satoshis/kwu.
		let fee_rate = {
			let fee_rate_sat_per_kwu = (fee_rate_btc_per_kvbyte * 25_000_000.0).round() as u64;
			FeeRate::from_sat_per_kwu(fee_rate_sat_per_kwu)
		};
		Ok(MempoolMinFeeResponse(fee_rate))
	}
}

pub(crate) struct GetRawTransactionResponse(pub Transaction);

impl TryInto<GetRawTransactionResponse> for JsonResponse {
	type Error = String;
	fn try_into(self) -> Result<GetRawTransactionResponse, String> {
		// Accept both the bare hex-encoded TX from RPC, and the REST response
		// of a JSON object with the hex-encoded TX in the 'hex' field.
		let tx = self
			.0
			.as_str()
			.or_else(|| self.0.get("hex").and_then(|v| v.as_str()))
			.ok_or("Failed to parse getrawtransaction response".to_string())
			.and_then(|s| {
				bitcoin::consensus::encode::deserialize_hex(s)
					.map_err(|_| "Failed to parse getrawtransaction response".to_string())
			})?;

		Ok(GetRawTransactionResponse(tx))
	}
}

pub struct GetRawMempoolResponse(HashSet<Txid>);

impl TryInto<GetRawMempoolResponse> for JsonResponse {
	type Error = String;
	fn try_into(self) -> Result<GetRawMempoolResponse, String> {
		let res = self.0.as_array().ok_or("Failed to parse getrawmempool response".to_string())?;

		let mut mempool_transactions = HashSet::with_capacity(res.len());

		for hex in res {
			let txid = if let Some(hex_str) = hex.as_str() {
				match hex_str.parse::<Txid>() {
					Ok(txid) => txid,
					Err(_) => {
						return Err("Failed to parse getrawmempool response".to_string());
					},
				}
			} else {
				return Err("Failed to parse getrawmempool response".to_string());
			};

			mempool_transactions.insert(txid);
		}

		Ok(GetRawMempoolResponse(mempool_transactions))
	}
}

pub struct GetMempoolEntryResponse {
	time: u64,
	height: u32,
}

impl TryInto<GetMempoolEntryResponse> for JsonResponse {
	type Error = String;
	fn try_into(self) -> Result<GetMempoolEntryResponse, String> {
		let res =
			self.0.as_object().ok_or("Failed to parse getmempoolentry response".to_string())?;

		let time = match res["time"].as_u64() {
			Some(time) => time,
			None => {
				return Err("Failed to parse getmempoolentry response".to_string());
			},
		};

		let height = match res["height"].as_u64().and_then(|h| h.try_into().ok()) {
			Some(height) => height,
			None => {
				return Err("Failed to parse getmempoolentry response".to_string());
			},
		};

		Ok(GetMempoolEntryResponse { time, height })
	}
}

pub struct SubmitPackageResponse(String);

impl TryInto<SubmitPackageResponse> for JsonResponse {
	type Error = String;
	fn try_into(self) -> Result<SubmitPackageResponse, String> {
		let response = self.0.to_string();
		let res = self.0.as_object().ok_or("Failed to parse submitpackage response".to_string())?;

		match res["package_msg"].as_str() {
			Some("success") => Ok(SubmitPackageResponse(response)),
			Some(_) | None => {
				return Err(response);
			},
		}
	}
}

/// Returns the mempool transactions we haven't handed out yet, and marks them as emitted.
///
/// Entry times only have second resolution, so we track what we emitted per entry rather than
/// comparing times. Entries are only marked once all transactions were fetched, so a failed call
/// doesn't mark transactions the receiver never got.
async fn emit_new_mempool_txs<F, Fut, E>(
	mempool_entries: &mut HashMap<Txid, CachedMempoolEntry>,
	mempool_txs: &mut HashMap<Txid, (Transaction, u64)>, best_processed_height: u32,
	mut fetch_tx: F,
) -> Result<Vec<(Transaction, u64)>, E>
where
	F: FnMut(Txid) -> Fut,
	Fut: Future<Output = Result<Option<Transaction>, E>>,
{
	// Only keep transactions we may still have to emit, i.e., those that entered the mempool
	// above our best processed height and those a failed call fetched but didn't emit, so we
	// don't keep a full copy of the mempool in memory.
	mempool_txs.retain(|txid, _| {
		mempool_entries
			.get(txid)
			.is_some_and(|cached| cached.entry.height > best_processed_height || !cached.emitted)
	});
	mempool_txs.shrink_to_fit();

	let mut txs_to_emit = Vec::new();
	let mut emitted_txids = Vec::new();
	for CachedMempoolEntry { entry, emitted } in mempool_entries.values() {
		// Avoid emitting transactions that are already emitted if we can guarantee blocks
		// containing ancestors are already emitted. The bitcoind rpc interface provides us with
		// the block height that the tx is introduced to the mempool. If we have already emitted
		// the block of height, we can assume that all ancestor txs have been processed by the
		// receiver.
		let ancestor_within_height = entry.height <= best_processed_height;
		if *emitted && ancestor_within_height {
			continue;
		}

		if let Some((cached_tx, cached_time)) = mempool_txs.get(&entry.txid) {
			txs_to_emit.push((cached_tx.clone(), *cached_time));
			emitted_txids.push(entry.txid);
			continue;
		}

		match fetch_tx(entry.txid).await? {
			Some(tx) => {
				mempool_txs.insert(entry.txid, (tx.clone(), entry.time));
				txs_to_emit.push((tx, entry.time));
				emitted_txids.push(entry.txid);
			},
			None => continue,
		}
	}

	for txid in emitted_txids {
		if let Some(cached) = mempool_entries.get_mut(&txid) {
			cached.emitted = true;
		}
	}
	Ok(txs_to_emit)
}

#[derive(Debug, Clone)]
pub(crate) struct MempoolEntry {
	/// The transaction id
	txid: Txid,
	/// Local time transaction entered pool in seconds since 1 Jan 1970 GMT
	time: u64,
	/// Block height when transaction entered pool
	height: u32,
}

/// A [`MempoolEntry`] in our cache, alongside whether we emitted its transaction already.
#[derive(Debug, Clone)]
pub(crate) struct CachedMempoolEntry {
	entry: MempoolEntry,
	emitted: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum FeeRateEstimationMode {
	Economical,
	Conservative,
}

pub(crate) fn rpc_credentials(rpc_user: String, rpc_password: String) -> String {
	BASE64_STANDARD.encode(format!("{}:{}", rpc_user, rpc_password))
}

pub(crate) fn base_url(host: String, port: u16) -> String {
	format!("http://{}:{}", host, port)
}

#[derive(Debug)]
pub(crate) enum BitcoindClientError {
	Rpc(RpcClientError),
	Rest(HttpClientError),
}

impl fmt::Display for BitcoindClientError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Rpc(e) => write!(f, "bitcoind RPC error: {}", e),
			Self::Rest(e) => write!(f, "bitcoind REST error: {}", e),
		}
	}
}

impl std::error::Error for BitcoindClientError {}

// Builds the fee rate cache from the estimates Bitcoin Core gave us for our confirmation targets.
//
// Targets without an estimate fall back individually, but, just as the Esplora and Electrum
// sources do, we reject the update on mainnet if we didn't get a single usable estimate.
//
// Note we don't count the mempool minimum fee towards that, which we use for
// `MinAllowedAnchorChannelRemoteFee`, as Bitcoin Core reports it even when it has no fee
// estimates at all, e.g., while still syncing.
fn build_fee_rate_cache(
	estimates: &[(ConfirmationTarget, Option<FeeRate>)], network: Network,
) -> Result<(HashMap<ConfirmationTarget, FeeRate>, Vec<ConfirmationTarget>), Error> {
	let mut new_fee_rate_cache = HashMap::with_capacity(estimates.len());
	let mut fell_back_targets = Vec::new();
	for &(target, estimate) in estimates {
		let fee_rate = match estimate {
			// LDK 0.0.118 introduced changes to the `ConfirmationTarget` semantics that
			// require some post-estimation adjustments to the fee rates, which we do here.
			Some(estimate) => apply_post_estimation_adjustments(target, estimate),
			// We have no estimate to adjust, so we fall back.
			None => {
				fell_back_targets.push(target);
				get_fallback_fee_rate_for_network(target, network)
			},
		};

		new_fee_rate_cache.insert(target, fee_rate);
	}

	let mempool_min_fee_target =
		ConfirmationTarget::Lightning(LdkConfirmationTarget::MinAllowedAnchorChannelRemoteFee);
	let received_any_estimate = estimates
		.iter()
		.any(|(target, estimate)| *target != mempool_min_fee_target && estimate.is_some());
	if !received_any_estimate && network == Network::Bitcoin {
		// Ensure we fail if we didn't receive any usable estimates.
		return Err(Error::FeerateEstimationUpdateFailed);
	}

	Ok((new_fee_rate_cache, fell_back_targets))
}

#[cfg(test)]
mod tests {
	use std::collections::{HashMap, HashSet};
	use std::sync::Mutex;
	use std::time::Duration;

	use bitcoin::absolute::LockTime;
	use bitcoin::hashes::Hash;
	use bitcoin::transaction::Version;
	use bitcoin::{FeeRate, Network, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, Txid, Witness};
	use lightning::chain::chaininterface::ConfirmationTarget as LdkConfirmationTarget;
	use lightning_block_sync::http::JsonResponse;
	use proptest::arbitrary::any;
	use proptest::collection::vec;
	use proptest::{prop_assert_eq, prop_compose, proptest};
	use serde_json::json;

	use crate::chain::bitcoind::{
		acquire_initial_wallet_sync_guard, build_fee_rate_cache, emit_new_mempool_txs,
		CachedMempoolEntry, FeeResponse, GetMempoolEntryResponse, GetRawMempoolResponse,
		GetRawTransactionResponse, MempoolEntry, MempoolMinFeeResponse,
	};
	use crate::chain::{WalletSyncGuard, WalletSyncStatus};
	use crate::fee_estimator::{
		get_all_conf_targets, get_fallback_rate_for_target, ConfirmationTarget,
	};
	use crate::Error;

	fn insert_mempool_entry(
		entries: &mut HashMap<Txid, CachedMempoolEntry>, seed: u8, time: u64, height: u32,
	) {
		let txid = Txid::from_byte_array([seed; 32]);
		let entry = MempoolEntry { txid, time, height };
		entries.insert(txid, CachedMempoolEntry { entry, emitted: false });
	}

	// Emits the new mempool transactions, identified by their seeds, fetching all of them
	// successfully except for the one with the `failing` seed.
	async fn emit_mempool_txs(
		entries: &mut HashMap<Txid, CachedMempoolEntry>,
		txs: &mut HashMap<Txid, (Transaction, u64)>, best_processed_height: u32,
		failing: Option<u8>,
	) -> Result<HashSet<u8>, ()> {
		let emitted =
			emit_new_mempool_txs(entries, txs, best_processed_height, |txid| async move {
				let seed = txid.to_byte_array()[0];
				if failing == Some(seed) {
					return Err(());
				}
				Ok(Some(Transaction {
					version: Version::TWO,
					lock_time: LockTime::from_consensus(seed as u32),
					input: Vec::new(),
					output: Vec::new(),
				}))
			})
			.await?;
		Ok(emitted.iter().map(|(tx, _)| tx.lock_time.to_consensus_u32() as u8).collect())
	}

	#[tokio::test]
	async fn mempool_tx_sharing_timestamp_with_emitted_tx_is_emitted() {
		let (mut entries, mut txs) = (HashMap::new(), HashMap::new());
		insert_mempool_entry(&mut entries, 1, 100, 5);

		let emitted = emit_mempool_txs(&mut entries, &mut txs, 5, None).await;
		assert_eq!(emitted, Ok(HashSet::from([1])));

		// Entry times only have second resolution.
		insert_mempool_entry(&mut entries, 2, 100, 5);

		let emitted = emit_mempool_txs(&mut entries, &mut txs, 5, None).await;
		assert_eq!(emitted, Ok(HashSet::from([2])));
	}

	#[tokio::test]
	async fn mempool_txs_with_unprocessed_ancestors_are_emitted_again() {
		let (mut entries, mut txs) = (HashMap::new(), HashMap::new());
		// The tx entered the mempool at a height we haven't processed yet.
		insert_mempool_entry(&mut entries, 1, 100, 6);

		for _ in 0..2 {
			let emitted = emit_mempool_txs(&mut entries, &mut txs, 5, None).await;
			assert_eq!(emitted, Ok(HashSet::from([1])));
		}
		assert_eq!(emit_mempool_txs(&mut entries, &mut txs, 6, None).await, Ok(HashSet::new()));
	}

	#[tokio::test]
	async fn failed_fetch_does_not_mark_mempool_txs_as_emitted() {
		let (mut entries, mut txs) = (HashMap::new(), HashMap::new());
		insert_mempool_entry(&mut entries, 1, 100, 5);
		insert_mempool_entry(&mut entries, 2, 100, 5);

		assert_eq!(emit_mempool_txs(&mut entries, &mut txs, 5, Some(2)).await, Err(()));

		let emitted = emit_mempool_txs(&mut entries, &mut txs, 5, None).await;
		assert_eq!(emitted, Ok(HashSet::from([1, 2])));
		assert_eq!(emit_mempool_txs(&mut entries, &mut txs, 5, None).await, Ok(HashSet::new()));
	}

	#[tokio::test]
	async fn initial_sync_waits_for_in_progress_sync() {
		let status = Mutex::new(WalletSyncStatus::Completed);
		assert!(status.lock().expect("lock").register_or_subscribe_pending_sync().is_none());
		let in_progress_guard = WalletSyncGuard::new(&status, Error::WalletOperationFailed);
		let (_stop_sender, mut stop_receiver) = tokio::sync::watch::channel(());
		let mut acquire_guard =
			Box::pin(acquire_initial_wallet_sync_guard(&status, &mut stop_receiver));

		let early_result =
			tokio::time::timeout(Duration::from_millis(10), acquire_guard.as_mut()).await;
		assert!(early_result.is_err(), "background sync should wait for the active sync");

		in_progress_guard.complete(Ok(()));
		let acquired_guard = tokio::time::timeout(Duration::from_secs(1), acquire_guard)
			.await
			.expect("background sync should resume")
			.expect("background sync should acquire the sync guard");
		assert!(
			matches!(*status.lock().expect("lock"), WalletSyncStatus::InProgress { .. }),
			"background sync should own the next sync"
		);
		acquired_guard.complete(Ok(()));
	}

	prop_compose! {
		fn arbitrary_witness()(
			witness_elements in vec(vec(any::<u8>(), 0..100), 0..20)
		) -> Witness {
			let mut witness = Witness::new();
			for element in witness_elements {
				witness.push(element);
			}
			witness
		}
	}

	prop_compose! {
		fn arbitrary_txin()(
			outpoint_hash in any::<[u8; 32]>(),
			outpoint_vout in any::<u32>(),
			script_bytes in vec(any::<u8>(), 0..100),
			witness in arbitrary_witness(),
			sequence in any::<u32>()
		) -> TxIn {
			TxIn {
				previous_output: OutPoint {
					txid: Txid::from_byte_array(outpoint_hash),
					vout: outpoint_vout,
				},
				script_sig: ScriptBuf::from_bytes(script_bytes),
				sequence: bitcoin::Sequence::from_consensus(sequence),
				witness,
			}
		}
	}

	prop_compose! {
		fn arbitrary_txout()(
			value in 0u64..21_000_000_00_000_000u64,
			script_bytes in vec(any::<u8>(), 0..100)
		) -> TxOut {
			TxOut {
				value: bitcoin::Amount::from_sat(value),
				script_pubkey: ScriptBuf::from_bytes(script_bytes),
			}
		}
	}

	prop_compose! {
		fn arbitrary_transaction()(
			version in any::<i32>(),
			inputs in vec(arbitrary_txin(), 1..20),
			outputs in vec(arbitrary_txout(), 1..20),
			lock_time in any::<u32>()
		) -> Transaction {
			Transaction {
				version: bitcoin::transaction::Version(version),
				input: inputs,
				output: outputs,
				lock_time: bitcoin::absolute::LockTime::from_consensus(lock_time),
			}
		}
	}

	#[test]
	fn failed_estimates_fall_back_per_target() {
		// Bitcoin Core only failed to estimate the urgent target, e.g., as it lacks the data for
		// it, so the remaining targets keep their estimates rather than the update being dropped.
		let urgent = ConfirmationTarget::Lightning(LdkConfirmationTarget::UrgentOnChainSweep);
		let max = ConfirmationTarget::Lightning(LdkConfirmationTarget::MaximumFeeEstimate);
		let estimates = get_all_conf_targets()
			.into_iter()
			.map(|target| {
				let estimate = (target != urgent).then(|| FeeRate::from_sat_per_kwu(500));
				(target, estimate)
			})
			.collect::<Vec<_>>();

		for network in [Network::Bitcoin, Network::Testnet] {
			let (cache, fell_back) = build_fee_rate_cache(&estimates, network).unwrap();
			assert_eq!(cache.len(), get_all_conf_targets().len(), "{}", network);
			assert_eq!(fell_back, vec![urgent], "{}", network);

			// The failed target gets its own default rather than the 1 sat/vb floor.
			assert_eq!(
				cache.get(&urgent).unwrap().to_sat_per_kwu(),
				get_fallback_rate_for_target(urgent) as u64,
				"{}",
				network
			);

			// While the estimates we did get are adjusted as usual, i.e., `x * 1.1 + 2500` here.
			assert_eq!(cache.get(&max).unwrap().to_sat_per_kwu(), 3050, "{}", network);
		}
	}

	#[test]
	fn all_failed_estimates_are_rejected_on_mainnet_only() {
		let estimates =
			get_all_conf_targets().into_iter().map(|target| (target, None)).collect::<Vec<_>>();

		assert!(matches!(
			build_fee_rate_cache(&estimates, Network::Bitcoin),
			Err(Error::FeerateEstimationUpdateFailed)
		));

		// Off mainnet we carry on with every target on its fallback, which on regtest/signet is
		// the adjusted 1 sat/vb stand-in, i.e., 2775 sats/kwu for `MaximumFeeEstimate`.
		for network in [Network::Testnet, Network::Signet, Network::Regtest] {
			let (cache, fell_back) = build_fee_rate_cache(&estimates, network).unwrap();
			assert_eq!(cache.len(), get_all_conf_targets().len(), "{}", network);
			assert_eq!(fell_back.len(), get_all_conf_targets().len(), "{}", network);
		}
		for network in [Network::Signet, Network::Regtest] {
			let (cache, _) = build_fee_rate_cache(&estimates, network).unwrap();
			let max = ConfirmationTarget::Lightning(LdkConfirmationTarget::MaximumFeeEstimate);
			assert_eq!(cache.get(&max).unwrap().to_sat_per_kwu(), 2775, "{}", network);
		}
	}

	#[test]
	fn mempool_min_fee_alone_is_rejected_on_mainnet() {
		// Bitcoin Core reports its mempool minimum fee even if it has no fee estimates at all, so
		// that alone mustn't be enough to carry on with every other target on its default.
		let mempool_min_fee_target =
			ConfirmationTarget::Lightning(LdkConfirmationTarget::MinAllowedAnchorChannelRemoteFee);
		let estimates = get_all_conf_targets()
			.into_iter()
			.map(|target| {
				let estimate =
					(target == mempool_min_fee_target).then(|| FeeRate::from_sat_per_kwu(253));
				(target, estimate)
			})
			.collect::<Vec<_>>();

		assert!(matches!(
			build_fee_rate_cache(&estimates, Network::Bitcoin),
			Err(Error::FeerateEstimationUpdateFailed)
		));
		assert!(build_fee_rate_cache(&estimates, Network::Testnet).is_ok());
	}

	proptest! {
		#![proptest_config(proptest::test_runner::Config::with_cases(20))]

		#[test]
		fn prop_get_raw_mempool_response_roundtrip(txids in vec(any::<[u8;32]>(), 0..10)) {
			let txid_set: HashSet<Txid> = txids.into_iter().map(Txid::from_byte_array).collect();
			let original = GetRawMempoolResponse(txid_set.clone());

			let json_vec: Vec<String> = txid_set.iter().map(|t| t.to_string()).collect();
			let json_val = serde_json::Value::Array(json_vec.iter().map(|s| json!(s)).collect());

			let resp = JsonResponse(json_val);
			let decoded: GetRawMempoolResponse = resp.try_into().unwrap();

			prop_assert_eq!(original.0.len(), decoded.0.len());

			prop_assert_eq!(original.0, decoded.0);
		}

		#[test]
		fn prop_get_mempool_entry_response_roundtrip(
			time in any::<u64>(),
			height in any::<u32>()
		) {
			let json_val = json!({
				"time": time,
				"height": height
			});

			let resp = JsonResponse(json_val);
			let decoded: GetMempoolEntryResponse = resp.try_into().unwrap();

			prop_assert_eq!(decoded.time, time);
			prop_assert_eq!(decoded.height, height);
		}

		#[test]
		fn prop_get_raw_transaction_response_roundtrip(tx in arbitrary_transaction()) {
			let hex = bitcoin::consensus::encode::serialize_hex(&tx);
			let json_val = serde_json::Value::String(hex.clone());

			let resp = JsonResponse(json_val);
			let decoded: GetRawTransactionResponse = resp.try_into().unwrap();

			prop_assert_eq!(decoded.0.compute_txid(), tx.compute_txid());
			prop_assert_eq!(decoded.0.compute_wtxid(), tx.compute_wtxid());

			prop_assert_eq!(decoded.0, tx);
		}

		#[test]
		fn prop_get_raw_transaction_response_json_object_roundtrip(tx in arbitrary_transaction()) {
			let hex = bitcoin::consensus::encode::serialize_hex(&tx);
			let vsize = tx.vsize();
			let json_val = json!({
				"version": tx.version,
				"vsize": vsize,
				"hex": hex,
			});

			let resp = JsonResponse(json_val);
			let decoded: GetRawTransactionResponse = resp.try_into().unwrap();

			prop_assert_eq!(decoded.0.compute_txid(), tx.compute_txid());
			prop_assert_eq!(decoded.0.compute_wtxid(), tx.compute_wtxid());

			prop_assert_eq!(decoded.0, tx);
		}


		#[test]
		fn prop_fee_response_roundtrip(fee_rate in any::<f64>()) {
			let fee_rate = fee_rate.abs();
			let json_val = json!({
				"feerate": fee_rate,
				"errors": serde_json::Value::Null
			});

			let resp = JsonResponse(json_val);
			let decoded: FeeResponse = resp.try_into().unwrap();

			let expected = {
				let fee_rate_sat_per_kwu = (fee_rate * 25_000_000.0).round() as u64;
				FeeRate::from_sat_per_kwu(fee_rate_sat_per_kwu)
			};
			prop_assert_eq!(decoded.0, expected);
		}

		#[test]
		fn prop_mempool_min_fee_response_roundtrip(fee_rate in any::<f64>()) {
			let fee_rate = fee_rate.abs();
			let json_val = json!({
				"mempoolminfee": fee_rate
			});

			let resp = JsonResponse(json_val);
			let decoded: MempoolMinFeeResponse = resp.try_into().unwrap();

			let expected = {
				let fee_rate_sat_per_kwu = (fee_rate * 25_000_000.0).round() as u64;
				FeeRate::from_sat_per_kwu(fee_rate_sat_per_kwu)
			};
			prop_assert_eq!(decoded.0, expected);
		}

	}
}
