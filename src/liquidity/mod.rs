// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Objects related to liquidity management.

pub(crate) mod client;
pub(crate) mod service;

use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Deref;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use bitcoin::secp256k1::PublicKey;
pub use client::lsps1::LSPS1Liquidity;
pub use client::lsps5::{LSPS5Liquidity, LSPS5ListWebhooksResponse, LSPS5SetWebhookResponse};
pub use client::LSPS1OrderStatus;
use lightning::ln::msgs::SocketAddress;
use lightning_liquidity::events::LiquidityEvent;
use lightning_liquidity::lsps0::event::LSPS0ClientEvent;
use lightning_liquidity::lsps1::client::LSPS1ClientConfig as LdkLSPS1ClientConfig;
use lightning_liquidity::lsps2::client::LSPS2ClientConfig as LdkLSPS2ClientConfig;
use lightning_liquidity::lsps2::service::LSPS2ServiceConfig as LdkLSPS2ServiceConfig;
use lightning_liquidity::lsps5::client::LSPS5ClientConfig as LdkLSPS5ClientConfig;
pub use lightning_liquidity::lsps5::service::LSPS5ServiceConfig;
use lightning_liquidity::{LiquidityClientConfig, LiquidityServiceConfig};
pub use service::lsps2::LSPS2ServiceConfig;
pub use service::lsps5::LSPS5ServiceLiquidity;
use tokio::sync::oneshot;

use crate::builder::BuildError;
use crate::connection::ConnectionManager;
use crate::data_store::KeepAllEntries;
use crate::fee_estimator::OnchainFeeEstimator;
use crate::io::utils::read_all_objects;
use crate::io::{
	LSPS2_LEASE_PERSISTENCE_PRIMARY_NAMESPACE, LSPS2_LEASE_PERSISTENCE_SECONDARY_NAMESPACE,
};
use crate::liquidity::client::lsps1::LSPS1Client;
use crate::liquidity::client::lsps2::state::{
	is_lease_usable, now_secs, read_lease_cache_targets, LSPS2LeaseState, LeaseCacheTargetState,
	LeaseCacheTargetStore, PaymentLeaseStore, PendingLeaseRequestState,
};
use crate::liquidity::client::lsps2::LSPS2Client;
use crate::liquidity::client::lsps5::LSPS5Client;
use crate::liquidity::service::lsps2::{LSPS2Service, LSPS2ServiceLiquiditySource};
use crate::liquidity::service::lsps5::LSPS5ServiceLiquiditySource;
use crate::logger::{log_error, log_info, LdkLogger, Logger};
use crate::runtime::Runtime;
use crate::types::{Broadcaster, ChannelManager, DynStore, KeysManager, LiquidityManager, Wallet};
use crate::{Config, Error};

const LIQUIDITY_REQUEST_TIMEOUT_SECS: u64 = 5;
const LSPS_DISCOVERY_WAIT_TIMEOUT_SECS: u64 = 10;
// Keep the proactively refreshed target set bounded. Evicted requirements still fall back to
// on-demand lease negotiation, so this limits durable state without limiting offer validity.
const LSPS2_LEASE_CACHE_TARGET_SIZE: usize = 100;

pub(crate) struct PendingRequest<T> {
	token: Arc<()>,
	pub(crate) sender: oneshot::Sender<T>,
	followers: Vec<oneshot::Sender<T>>,
}

pub(crate) struct PendingRequestGuard<'a, K: Clone + Eq + Hash, T> {
	pending_requests: &'a Mutex<HashMap<K, PendingRequest<T>>>,
	request_key: K,
	token: Arc<()>,
}

impl<'a, K: Clone + Eq + Hash, T> PendingRequestGuard<'a, K, T> {
	pub(crate) fn insert(
		pending_requests: &'a Mutex<HashMap<K, PendingRequest<T>>>,
		pending_requests_lock: &mut HashMap<K, PendingRequest<T>>, request_key: K,
		sender: oneshot::Sender<T>,
	) -> Self {
		let token = Arc::new(());
		pending_requests_lock.insert(
			request_key.clone(),
			PendingRequest { token: Arc::clone(&token), sender, followers: Vec::new() },
		);
		Self { pending_requests, request_key, token }
	}
}

impl<K: Clone + Eq + Hash, T> Drop for PendingRequestGuard<'_, K, T> {
	fn drop(&mut self) {
		let mut pending_requests = self.pending_requests.lock().expect("lock");
		if pending_requests
			.get(&self.request_key)
			.is_some_and(|request| Arc::ptr_eq(&request.token, &self.token))
		{
			pending_requests.remove(&self.request_key);
		}
	}
}

fn select_lsps_for_protocol(
	lsp_nodes: &Arc<RwLock<Vec<LspNode>>>, protocol: u16, override_node_id: Option<&PublicKey>,
) -> Option<LspConfig> {
	lsp_nodes
		.read()
		.expect("lock")
		.iter()
		.find(|lsp_node| {
			if let Some(override_node_id) = override_node_id {
				lsp_node.node_id == *override_node_id
					&& lsp_node.supported_protocols.as_ref().is_some_and(|p| p.contains(&protocol))
			} else {
				lsp_node.supported_protocols.as_ref().is_some_and(|p| p.contains(&protocol))
			}
		})
		.map(|n| LspConfig {
			node_id: n.node_id,
			address: n.address.clone(),
			token: n.token.clone(),
			trust_peer_0conf: n.trust_peer_0conf,
		})
}

fn select_all_lsps_for_protocol(
	lsp_nodes: &Arc<RwLock<Vec<LspNode>>>, protocol: u16,
) -> Vec<LspConfig> {
	lsp_nodes
		.read()
		.expect("lock")
		.iter()
		.filter(|lsp_node| {
			lsp_node.supported_protocols.as_ref().is_some_and(|p| p.contains(&protocol))
		})
		.map(|n| LspConfig {
			node_id: n.node_id,
			address: n.address.clone(),
			token: n.token.clone(),
			trust_peer_0conf: n.trust_peer_0conf,
		})
		.collect()
}

/// A liquidity handler allowing to manage LSP connections and request channels.
///
/// Should be retrieved by calling [`Node::liquidity`].
///
/// [`Node::liquidity`]: crate::Node::liquidity
#[cfg_attr(feature = "uniffi", derive(uniffi::Object))]
pub struct Liquidity {
	runtime: Arc<Runtime>,
	wallet: Arc<Wallet>,
	connection_manager: Arc<ConnectionManager<Arc<Logger>>>,
	liquidity_source: Arc<LiquiditySource<Arc<Logger>>>,
	is_running: Arc<RwLock<bool>>,
	logger: Arc<Logger>,
}

impl Liquidity {
	pub(crate) fn new(
		runtime: Arc<Runtime>, wallet: Arc<Wallet>,
		connection_manager: Arc<ConnectionManager<Arc<Logger>>>,
		liquidity_source: Arc<LiquiditySource<Arc<Logger>>>, is_running: Arc<RwLock<bool>>,
		logger: Arc<Logger>,
	) -> Self {
		Self { runtime, wallet, connection_manager, liquidity_source, is_running, logger }
	}
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl Liquidity {
	/// Adds an LSP as an inbound liquidity source at runtime.
	///
	/// The given `token` will be used by the LSP to authenticate the user.
	/// `trust_peer_0conf` controls whether the node will accept 0-confirmation channels opened by this
	/// LSP. Note this supersedes [`Config::trusted_peers_0conf`] for this peer.
	/// Duplicate `node_id`s are ignored.
	pub fn add_liquidity_source(
		&self, node_id: PublicKey, address: SocketAddress, token: Option<String>,
		trust_peer_0conf: bool,
	) -> Result<(), Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		{
			let mut lsp_nodes = self.liquidity_source.lsp_nodes.write().expect("lock");
			if lsp_nodes.iter().any(|n| n.node_id == node_id) {
				log_info!(self.logger, "LSP node {} already added, skipping.", node_id);
				return Ok(());
			}

			lsp_nodes.push(LspNode {
				node_id,
				address: address.clone(),
				token: token.clone(),
				trust_peer_0conf,
				supported_protocols: None,
			});
		}

		// If anything below fails, drop the half-initialized entry so the user can retry cleanly.
		let lsp_nodes = Arc::clone(&self.liquidity_source.lsp_nodes);
		let cleanup = move || {
			lsp_nodes.write().expect("lock").retain(|n| n.node_id != node_id);
		};

		let con_cm = Arc::clone(&self.connection_manager);
		let connect_addr = address.clone();
		if let Err(e) = self
			.runtime
			.block_on(async move { con_cm.connect_peer_if_necessary(node_id, connect_addr).await })
		{
			cleanup();
			return Err(e);
		}
		log_info!(self.logger, "Connected to LSP {}@{}.", node_id, address);

		if let Err(e) = self
			.runtime
			.block_on(async { self.liquidity_source.discover_lsp_protocols(&node_id).await })
		{
			cleanup();
			return Err(e);
		}

		Ok(())
	}

	/// Returns a liquidity handler allowing to request channels via the [bLIP-51 / LSPS1] protocol.
	///
	/// [bLIP-51 / LSPS1]: https://github.com/lightning/blips/blob/master/blip-0051.md
	pub fn lsps1(&self) -> LSPS1Liquidity {
		LSPS1Liquidity::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.wallet),
			Arc::clone(&self.connection_manager),
			self.liquidity_source.lsps1_client(),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
		)
	}

	/// Returns a liquidity handler for managing webhook registrations via the [bLIP-55 / LSPS5]
	/// protocol.
	///
	/// This allows registering, listing, and removing webhook endpoints with an LSP in order to
	/// receive push notifications for events such as incoming payments while the client is offline.
	///
	/// [bLIP-55 / LSPS5]: https://github.com/lightning/blips/blob/master/blip-0055.md
	pub fn lsps5(&self) -> LSPS5Liquidity {
		LSPS5Liquidity::new(
			Arc::clone(&self.runtime),
			Arc::clone(&self.connection_manager),
			self.liquidity_source.lsps5_client(),
			Arc::clone(&self.is_running),
			Arc::clone(&self.logger),
		)
	}

	/// Returns a liquidity handler for notifying clients via the [bLIP-55 / LSPS5] protocol.
	///
	/// Only usable on nodes configured as an LSPS5 service via `enable_liquidity_provider`.
	///
	/// [bLIP-55 / LSPS5]: https://github.com/lightning/blips/blob/master/blip-0055.md
	pub fn lsps5_service(&self) -> LSPS5ServiceLiquidity {
		LSPS5ServiceLiquidity::new(
			self.liquidity_source.lsps5_service(),
			Arc::clone(&self.is_running),
		)
	}
}

#[derive(Debug, Clone)]
pub(crate) struct LspConfig {
	pub node_id: PublicKey,
	pub address: SocketAddress,
	pub token: Option<String>,
	pub trust_peer_0conf: bool,
}

pub(crate) struct LspNode {
	node_id: PublicKey,
	address: SocketAddress,
	token: Option<String>,
	trust_peer_0conf: bool,
	// Protocol numbers discovered via LSPS0 (e.g., 1 = LSPS1, 2 = LSPS2, 5 = LSPS5).
	supported_protocols: Option<Vec<u16>>,
}

pub(crate) struct LiquiditySourceBuilder<L: Deref>
where
	L::Target: LdkLogger,
{
	lsp_nodes: Vec<LspConfig>,
	lsps2_service: Option<LSPS2Service>,
	lsps5_service: Option<LSPS5ServiceConfig>,
	advertise_service: bool,
	wallet: Arc<Wallet>,
	channel_manager: Arc<ChannelManager>,
	keys_manager: Arc<KeysManager>,
	tx_broadcaster: Arc<Broadcaster>,
	fee_estimator: Arc<OnchainFeeEstimator>,
	kv_store: Arc<DynStore>,
	runtime: Weak<Runtime>,
	config: Arc<Config>,
	logger: L,
}

impl<L: Deref + Clone> LiquiditySourceBuilder<L>
where
	L::Target: LdkLogger,
{
	pub(crate) fn new(
		wallet: Arc<Wallet>, channel_manager: Arc<ChannelManager>, keys_manager: Arc<KeysManager>,
		tx_broadcaster: Arc<Broadcaster>, fee_estimator: Arc<OnchainFeeEstimator>,
		kv_store: Arc<DynStore>, runtime: Weak<Runtime>, config: Arc<Config>, logger: L,
	) -> Self {
		let lsp_nodes = Vec::new();
		let lsps2_service = None;
		let lsps5_service = None;
		let advertise_service = false;
		Self {
			lsp_nodes,
			lsps2_service,
			lsps5_service,
			advertise_service,
			wallet,
			channel_manager,
			keys_manager,
			tx_broadcaster,
			fee_estimator,
			kv_store,
			runtime,
			config,
			logger,
		}
	}

	pub(crate) fn set_lsp_nodes(&mut self, lsp_nodes: Vec<LspConfig>) -> &mut Self {
		self.lsp_nodes = lsp_nodes;
		self
	}

	pub(crate) fn lsps2_service(
		&mut self, promise_secret: [u8; 32], service_config: LSPS2ServiceConfig,
	) -> &mut Self {
		let ldk_service_config = LdkLSPS2ServiceConfig { promise_secret };
		self.lsps2_service = Some(LSPS2Service { service_config, ldk_service_config });
		self
	}

	pub(crate) fn lsps5_service(&mut self, service_config: LSPS5ServiceConfig) -> &mut Self {
		self.lsps5_service = Some(service_config);
		self
	}

	pub(crate) fn set_advertise_service(&mut self, advertise_service: bool) -> &mut Self {
		self.advertise_service = advertise_service;
		self
	}

	pub(crate) async fn build(self) -> Result<LiquiditySource<L>, BuildError> {
		let (leases, cache_targets) = tokio::join!(
			read_all_objects(
				&*self.kv_store,
				LSPS2_LEASE_PERSISTENCE_PRIMARY_NAMESPACE,
				LSPS2_LEASE_PERSISTENCE_SECONDARY_NAMESPACE,
				self.logger.clone(),
			),
			read_lease_cache_targets(&*self.kv_store, self.logger.clone()),
		);
		let leases = leases.map_err(|_| BuildError::ReadFailed)?;
		let cache_targets = cache_targets.map_err(|_| BuildError::ReadFailed)?;
		let lease_store = Arc::new(PaymentLeaseStore::new(
			leases.clone(),
			KeepAllEntries,
			LSPS2_LEASE_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
			LSPS2_LEASE_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
			Arc::clone(&self.kv_store),
			self.logger.clone(),
		));
		for lease in leases.iter().filter(|lease| !is_lease_usable(lease)) {
			lease_store.remove(&lease.id).await.map_err(|_| BuildError::WriteFailed)?;
		}
		let mut lease_state =
			LSPS2LeaseState::from_leases(leases.into_iter().filter(is_lease_usable).collect());
		let (cache_target_state, removed_target_ids) = LeaseCacheTargetState::from_targets(
			cache_targets,
			LSPS2_LEASE_CACHE_TARGET_SIZE,
			now_secs(),
		);
		let cache_target_store = Arc::new(LeaseCacheTargetStore::new(
			cache_target_state,
			Arc::clone(&self.kv_store),
			self.logger.clone(),
		));
		if !removed_target_ids.is_empty() {
			// The runtime prune only sees tracked targets, so leases of targets dropped here would
			// otherwise linger until they expire.
			for lease_id in lease_state.lease_ids_for_targets(&removed_target_ids) {
				lease_store.remove(&lease_id).await.map_err(|_| BuildError::WriteFailed)?;
				lease_state.remove(&lease_id);
			}
			// Persist the shrunk target set last: the removed identifiers are derived from the
			// persisted targets, so a retry after a failure above can still find the leases to drop.
			cache_target_store.persist().await.map_err(|_| BuildError::WriteFailed)?;
		}

		let lsps2_service_config =
			self.lsps2_service.as_ref().map(|s| s.ldk_service_config.clone());
		let lsps5_service_config = self.lsps5_service.clone();

		let liquidity_service_config =
			if lsps2_service_config.is_some() || lsps5_service_config.is_some() {
				Some(LiquidityServiceConfig {
					lsps1_service_config: None,
					lsps2_service_config,
					lsps5_service_config,
					advertise_service: self.advertise_service,
				})
			} else {
				None
			};

		let (discovery_done_tx, discovery_done_rx) = tokio::sync::watch::channel(false);

		// Adding LSPS at runtime is now supported, so we create the client
		// config regardless of whether LSPs exist at build time
		let liquidity_client_config = Some(LiquidityClientConfig {
			lsps1_client_config: Some(LdkLSPS1ClientConfig { max_channel_fees_msat: None }),
			lsps2_client_config: Some(LdkLSPS2ClientConfig {}),
			lsps5_client_config: Some(LdkLSPS5ClientConfig {}),
		});

		let liquidity_manager = Arc::new(
			LiquidityManager::new(
				Arc::clone(&self.keys_manager),
				Arc::clone(&self.keys_manager),
				Arc::clone(&self.channel_manager),
				Arc::clone(&self.kv_store),
				Arc::clone(&self.tx_broadcaster),
				liquidity_service_config,
				liquidity_client_config,
			)
			.await
			.map_err(|_| BuildError::ReadFailed)?,
		);

		let lsp_nodes = Arc::new(RwLock::new(
			self.lsp_nodes
				.into_iter()
				.map(|cfg| LspNode {
					node_id: cfg.node_id,
					address: cfg.address,
					token: cfg.token,
					trust_peer_0conf: cfg.trust_peer_0conf,
					supported_protocols: None,
				})
				.collect(),
		));

		let lsps5_service = Arc::new(LSPS5ServiceLiquiditySource {
			liquidity_manager: Arc::clone(&liquidity_manager),
			channel_manager: self.channel_manager.clone(),
			peer_manager: RwLock::new(None),
			expiry_notified_at: Mutex::new(HashMap::new()),
			runtime: self.runtime.clone(),
			logger: self.logger.clone(),
			pending_intercepts: Mutex::new(HashMap::new()),
		});

		Ok(LiquiditySource {
			lsp_nodes: Arc::clone(&lsp_nodes),
			lsps1_client: Arc::new(LSPS1Client {
				lsp_nodes: Arc::clone(&lsp_nodes),
				pending_opening_params_requests: Mutex::new(HashMap::new()),
				pending_create_order_requests: Mutex::new(HashMap::new()),
				pending_check_order_status_requests: Mutex::new(HashMap::new()),
				discovery_done_rx: discovery_done_rx.clone(),
				liquidity_manager: Arc::clone(&liquidity_manager),
				logger: self.logger.clone(),
			}),
			lsps2_client: Arc::new(LSPS2Client {
				lsp_nodes: Arc::clone(&lsp_nodes),
				pending_lsps2_fee_requests: Mutex::new(HashMap::new()),
				pending_buy_requests: Mutex::new(HashMap::new()),
				lease_store,
				lease_state: Mutex::new(lease_state),
				cache_target_store,
				pending_lease_request_state: Mutex::new(PendingLeaseRequestState::default()),
				channel_manager: self.channel_manager.clone(),
				keys_manager: self.keys_manager.clone(),
				discovery_done_rx: discovery_done_rx.clone(),
				liquidity_manager: Arc::clone(&liquidity_manager),
				runtime: self.runtime.clone(),
				config: self.config.clone(),
				logger: self.logger.clone(),
			}),
			lsps2_service: Arc::new(LSPS2ServiceLiquiditySource {
				lsps2_service: self.lsps2_service,
				wallet: self.wallet,
				fee_estimator: self.fee_estimator,
				channel_manager: self.channel_manager,
				peer_manager: RwLock::new(None),
				keys_manager: self.keys_manager,
				liquidity_manager: Arc::clone(&liquidity_manager),
				lsps5_service: Arc::clone(&lsps5_service),
				config: self.config.clone(),
				logger: self.logger.clone(),
			}),
			lsps5_client: Arc::new(LSPS5Client {
				lsp_nodes: Arc::clone(&lsp_nodes),
				pending_set_webhook_requests: Mutex::new(HashMap::new()),
				pending_list_webhooks_requests: Mutex::new(HashMap::new()),
				pending_remove_webhook_requests: Mutex::new(HashMap::new()),
				discovery_done_rx: discovery_done_rx.clone(),
				liquidity_manager: Arc::clone(&liquidity_manager),
				logger: self.logger.clone(),
			}),
			lsps5_service,
			pending_lsps0_discovery: Mutex::new(HashMap::new()),
			discovery_done_tx,
			liquidity_manager,
			logger: self.logger,
		})
	}
}

pub(crate) struct LiquiditySource<L: Deref>
where
	L::Target: LdkLogger,
{
	lsp_nodes: Arc<RwLock<Vec<LspNode>>>,
	lsps1_client: Arc<LSPS1Client<L>>,
	lsps2_client: Arc<LSPS2Client<L>>,
	lsps2_service: Arc<LSPS2ServiceLiquiditySource<L>>,
	lsps5_client: Arc<LSPS5Client<L>>,
	lsps5_service: Arc<LSPS5ServiceLiquiditySource<L>>,
	pending_lsps0_discovery: Mutex<HashMap<PublicKey, PendingRequest<Vec<u16>>>>,
	discovery_done_tx: tokio::sync::watch::Sender<bool>,
	liquidity_manager: Arc<LiquidityManager>,
	logger: L,
}

impl<L: Deref> LiquiditySource<L>
where
	L::Target: LdkLogger,
{
	pub(crate) fn liquidity_manager(&self) -> Arc<LiquidityManager> {
		Arc::clone(&self.liquidity_manager)
	}

	pub(crate) fn lsps1_client(&self) -> Arc<LSPS1Client<L>> {
		Arc::clone(&self.lsps1_client)
	}

	pub(crate) fn lsps2_client(&self) -> Arc<LSPS2Client<L>> {
		Arc::clone(&self.lsps2_client)
	}

	pub(crate) fn lsps2_service(&self) -> Arc<LSPS2ServiceLiquiditySource<L>> {
		Arc::clone(&self.lsps2_service)
	}

	pub(crate) fn lsps5_client(&self) -> Arc<LSPS5Client<L>> {
		Arc::clone(&self.lsps5_client)
	}

	pub(crate) fn lsps5_service(&self) -> Arc<LSPS5ServiceLiquiditySource<L>> {
		Arc::clone(&self.lsps5_service)
	}

	pub(crate) async fn handle_next_event(&self)
	where
		L: Clone + Send + Sync + 'static,
	{
		match self.liquidity_manager.next_event_async().await {
			LiquidityEvent::LSPS1Client(event) => self.lsps1_client.handle_event(event).await,
			LiquidityEvent::LSPS2Client(event) => self.lsps2_client.handle_event(event).await,
			LiquidityEvent::LSPS2Service(event) => self.lsps2_service.handle_event(event).await,
			LiquidityEvent::LSPS5Client(event) => self.lsps5_client.handle_event(event).await,
			LiquidityEvent::LSPS5Service(event) => self.lsps5_service.handle_event(event).await,

			LiquidityEvent::LSPS0Client(LSPS0ClientEvent::ListProtocolsResponse {
				counterparty_node_id,
				protocols,
			}) => {
				if self.is_lsps_node(&counterparty_node_id) {
					if let Some(request) = self
						.pending_lsps0_discovery
						.lock()
						.expect("lock")
						.remove(&counterparty_node_id)
					{
						let _ = request.sender.send(protocols.clone());
						for sender in request.followers {
							let _ = sender.send(protocols.clone());
						}
					} else {
						log_error!(
							self.logger,
							"Received response from liquidity service for unknown request."
						);
					}
				} else {
					log_error!(
						self.logger,
						"Received LSPS0 ListProtocolsResponse from unexpected counterparty {}.",
						counterparty_node_id
					);
				}
			},
			e => {
				log_error!(self.logger, "Received unexpected liquidity event: {:?}", e);
			},
		}
	}

	pub(crate) fn is_lsps_node(&self, node_id: &PublicKey) -> bool {
		self.lsp_nodes.read().expect("lock").iter().any(|n| n.node_id == *node_id)
	}

	pub(crate) fn get_all_lsp_details(&self) -> Vec<(PublicKey, SocketAddress)> {
		self.lsp_nodes
			.read()
			.expect("lock")
			.iter()
			.map(|n| (n.node_id, n.address.clone()))
			.collect()
	}

	pub(crate) async fn discover_lsp_protocols(
		&self, node_id: &PublicKey,
	) -> Result<Vec<u16>, Error> {
		let lsps0_handler = self.liquidity_manager.lsps0_client_handler();

		let (sender, receiver) = oneshot::channel();
		let _pending_request = {
			let mut pending_discovery = self.pending_lsps0_discovery.lock().expect("lock");
			if let Some(request) = pending_discovery.get_mut(node_id) {
				request.followers.push(sender);
				None
			} else {
				let request_guard = PendingRequestGuard::insert(
					&self.pending_lsps0_discovery,
					&mut pending_discovery,
					*node_id,
					sender,
				);
				lsps0_handler.list_protocols(node_id);
				Some(request_guard)
			}
		};

		// Only the request that issued the discovery holds the guard. If it is abandoned, dropping
		// the pending request also wakes all followers without risking removal of a newer request.
		let protocols =
			tokio::time::timeout(Duration::from_secs(LIQUIDITY_REQUEST_TIMEOUT_SECS), receiver)
				.await
				.map_err(|e| {
					log_error!(
						self.logger,
						"LSPS0 discovery request timed out for {}: {}",
						node_id,
						e
					);
					Error::LiquidityRequestFailed
				})?
				.map_err(|e| {
					log_error!(
						self.logger,
						"Failed to handle LSPS0 discovery response from {}: {}",
						node_id,
						e
					);
					Error::LiquidityRequestFailed
				})?;

		if let Some(lsp_node) =
			self.lsp_nodes.write().expect("lock").iter_mut().find(|n| &n.node_id == node_id)
		{
			lsp_node.supported_protocols = Some(protocols.clone());
		}

		Ok(protocols)
	}

	pub(crate) fn get_undiscovered_lsps(&self) -> Vec<(PublicKey, SocketAddress)> {
		self.lsp_nodes
			.read()
			.expect("lock")
			.iter()
			.filter(|n| n.supported_protocols.is_none())
			.map(|n| (n.node_id, n.address.clone()))
			.collect()
	}

	pub(crate) fn get_lsp_trust_0conf(&self, node_id: &PublicKey) -> Option<bool> {
		self.lsp_nodes
			.read()
			.expect("lock")
			.iter()
			.find(|n| &n.node_id == node_id)
			.map(|n| n.trust_peer_0conf)
	}

	/// Flips the `discovery_done` watch to `true`.
	///
	/// Called once after the *initial* batch of LSPs configured at build time has been
	/// discovered by the background task spawned in `Node::start`.
	pub(crate) fn mark_discovery_done(&self) {
		let _ = self.discovery_done_tx.send(true);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pending_request_guard_removes_abandoned_request() {
		let pending_requests = Mutex::new(HashMap::new());
		let (sender, receiver) = oneshot::channel::<()>();
		let request_guard = {
			let mut pending_requests_lock = pending_requests.lock().expect("lock");
			PendingRequestGuard::insert(
				&pending_requests,
				&mut pending_requests_lock,
				"request".to_owned(),
				sender,
			)
		};
		let (follower_sender, mut follower_receiver) = oneshot::channel();
		pending_requests
			.lock()
			.expect("lock")
			.get_mut("request")
			.expect("request should be pending")
			.followers
			.push(follower_sender);

		drop(receiver);
		drop(request_guard);

		assert!(
			pending_requests.lock().expect("lock").is_empty(),
			"abandoned pending request should be removed"
		);
		assert!(
			matches!(follower_receiver.try_recv(), Err(oneshot::error::TryRecvError::Closed)),
			"abandoned pending request should wake its followers"
		);
	}

	#[test]
	fn pending_request_guard_preserves_replacement() {
		let pending_requests = Mutex::new(HashMap::new());
		let (old_sender, old_receiver) = oneshot::channel::<()>();
		let old_request_guard = {
			let mut pending_requests_lock = pending_requests.lock().expect("lock");
			PendingRequestGuard::insert(
				&pending_requests,
				&mut pending_requests_lock,
				"request".to_owned(),
				old_sender,
			)
		};

		pending_requests.lock().expect("lock").remove("request");
		drop(old_receiver);

		let (replacement_sender, replacement_receiver) = oneshot::channel::<()>();
		let replacement_request_guard = {
			let mut pending_requests_lock = pending_requests.lock().expect("lock");
			PendingRequestGuard::insert(
				&pending_requests,
				&mut pending_requests_lock,
				"request".to_owned(),
				replacement_sender,
			)
		};

		drop(old_request_guard);
		assert_eq!(
			pending_requests.lock().expect("lock").len(),
			1,
			"an older guard should not remove a replacement request"
		);

		drop(replacement_receiver);
		drop(replacement_request_guard);
		assert!(pending_requests.lock().expect("lock").is_empty());
	}
}
