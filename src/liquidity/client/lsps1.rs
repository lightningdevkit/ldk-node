// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use bitcoin::secp256k1::PublicKey;
use lightning::log_debug;
use lightning_liquidity::lsps0::ser::LSPSRequestId;
use lightning_liquidity::lsps1::event::LSPS1ClientEvent;
use lightning_liquidity::lsps1::msgs::{
	LSPS1ChannelInfo, LSPS1Options, LSPS1OrderId, LSPS1OrderParams,
};
use tokio::sync::oneshot;

use crate::connection::ConnectionManager;
use crate::liquidity::{
	select_lsps_for_protocol, LspConfig, LspNode, PendingRequest, PendingRequestGuard,
	LIQUIDITY_REQUEST_TIMEOUT_SECS, LSPS_DISCOVERY_WAIT_TIMEOUT_SECS,
};
use crate::logger::{log_error, log_info, LdkLogger, Logger};
use crate::runtime::Runtime;
use crate::types::{LiquidityManager, Wallet};
use crate::Error;

pub(crate) struct LSPS1Client<L: Deref>
where
	L::Target: LdkLogger,
{
	pub(crate) lsp_nodes: Arc<RwLock<Vec<LspNode>>>,
	pub(crate) pending_opening_params_requests:
		Mutex<HashMap<LSPSRequestId, PendingRequest<LSPS1OpeningParamsResponse>>>,
	pub(crate) pending_create_order_requests:
		Mutex<HashMap<LSPSRequestId, PendingRequest<LSPS1OrderStatus>>>,
	pub(crate) pending_check_order_status_requests:
		Mutex<HashMap<LSPSRequestId, PendingRequest<LSPS1OrderStatus>>>,
	pub(crate) discovery_done_rx: tokio::sync::watch::Receiver<bool>,
	pub(crate) liquidity_manager: Arc<LiquidityManager>,
	pub(crate) logger: L,
}

impl<L: Deref> LSPS1Client<L>
where
	L::Target: LdkLogger,
{
	pub(crate) async fn lsps1_request_opening_params(
		&self, node_id: &PublicKey,
	) -> Result<LSPS1OpeningParamsResponse, Error> {
		let lsps1_node = select_lsps_for_protocol(&self.lsp_nodes, 1, Some(node_id))
			.ok_or(Error::LiquiditySourceUnavailable)?;

		let client_handler = self.liquidity_manager.lsps1_client_handler().ok_or_else(|| {
			log_error!(self.logger, "LSPS1 liquidity client was not configured.",);
			Error::LiquiditySourceUnavailable
		})?;

		let (request_sender, request_receiver) = oneshot::channel();
		let _pending_request = {
			let mut pending_opening_params_requests_lock =
				self.pending_opening_params_requests.lock().expect("lock");
			let request_id = client_handler.request_supported_options(lsps1_node.node_id);
			PendingRequestGuard::insert(
				&self.pending_opening_params_requests,
				&mut pending_opening_params_requests_lock,
				request_id,
				request_sender,
			)
		};

		tokio::time::timeout(Duration::from_secs(LIQUIDITY_REQUEST_TIMEOUT_SECS), request_receiver)
			.await
			.map_err(|e| {
				log_error!(self.logger, "Liquidity request timed out: {}", e);
				Error::LiquidityRequestFailed
			})?
			.map_err(|e| {
				log_error!(self.logger, "Failed to handle response from liquidity service: {}", e);
				Error::LiquidityRequestFailed
			})
	}

	pub(crate) async fn lsps1_request_channel(
		&self, lsp_balance_sat: u64, client_balance_sat: u64, channel_expiry_blocks: u32,
		announce_channel: bool, refund_address: bitcoin::Address, node_id: &PublicKey,
	) -> Result<LSPS1OrderStatus, Error> {
		let lsps1_node = select_lsps_for_protocol(&self.lsp_nodes, 1, Some(node_id))
			.ok_or(Error::LiquiditySourceUnavailable)?;

		let client_handler = self.liquidity_manager.lsps1_client_handler().ok_or_else(|| {
			log_error!(self.logger, "LSPS1 liquidity client was not configured.",);
			Error::LiquiditySourceUnavailable
		})?;

		let lsp_limits = self.lsps1_request_opening_params(node_id).await?.supported_options;
		let channel_size_sat = lsp_balance_sat.saturating_add(client_balance_sat);

		if channel_size_sat < lsp_limits.min_channel_balance_sat
			|| channel_size_sat > lsp_limits.max_channel_balance_sat
		{
			log_error!(
				self.logger,
				"Requested channel size of {}sat doesn't meet the LSP-provided limits (min: {}sat, max: {}sat).",
				channel_size_sat,
				lsp_limits.min_channel_balance_sat,
				lsp_limits.max_channel_balance_sat
			);
			return Err(Error::LiquidityRequestFailed);
		}

		if lsp_balance_sat < lsp_limits.min_initial_lsp_balance_sat
			|| lsp_balance_sat > lsp_limits.max_initial_lsp_balance_sat
		{
			log_error!(
				self.logger,
				"Requested LSP-side balance of {}sat doesn't meet the LSP-provided limits (min: {}sat, max: {}sat).",
				lsp_balance_sat,
				lsp_limits.min_initial_lsp_balance_sat,
				lsp_limits.max_initial_lsp_balance_sat
			);
			return Err(Error::LiquidityRequestFailed);
		}

		if client_balance_sat < lsp_limits.min_initial_client_balance_sat
			|| client_balance_sat > lsp_limits.max_initial_client_balance_sat
		{
			log_error!(
				self.logger,
				"Requested client-side balance of {}sat doesn't meet the LSP-provided limits (min: {}sat, max: {}sat).",
				client_balance_sat,
				lsp_limits.min_initial_client_balance_sat,
				lsp_limits.max_initial_client_balance_sat
			);
			return Err(Error::LiquidityRequestFailed);
		}

		let order_params = LSPS1OrderParams {
			lsp_balance_sat,
			client_balance_sat,
			required_channel_confirmations: lsp_limits.min_required_channel_confirmations,
			funding_confirms_within_blocks: lsp_limits.min_funding_confirms_within_blocks,
			channel_expiry_blocks,
			token: lsps1_node.token.clone(),
			announce_channel,
		};

		let (request_sender, request_receiver) = oneshot::channel();
		let request_id;
		let _pending_request = {
			let mut pending_create_order_requests_lock =
				self.pending_create_order_requests.lock().expect("lock");
			request_id = client_handler.create_order(
				&lsps1_node.node_id,
				order_params.clone(),
				Some(refund_address.clone()),
			);
			PendingRequestGuard::insert(
				&self.pending_create_order_requests,
				&mut pending_create_order_requests_lock,
				request_id.clone(),
				request_sender,
			)
		};

		let response = tokio::time::timeout(
			Duration::from_secs(LIQUIDITY_REQUEST_TIMEOUT_SECS),
			request_receiver,
		)
		.await
		.map_err(|e| {
			log_error!(self.logger, "Liquidity request with ID {:?} timed out: {}", request_id, e);
			Error::LiquidityRequestFailed
		})?
		.map_err(|e| {
			log_error!(self.logger, "Failed to handle response from liquidity service: {}", e);
			Error::LiquidityRequestFailed
		})?;

		if response.order_params != order_params {
			log_error!(
				self.logger,
				"Aborting LSPS1 request as LSP-provided parameters don't match our order. Expected: {:?}, Received: {:?}", order_params, response.order_params
			);
			return Err(Error::LiquidityRequestFailed);
		}

		if let Some(received_refund_address) = response
			.payment_options
			.onchain
			.as_ref()
			.and_then(|o| o.refund_onchain_address.as_ref())
			.filter(|addr| addr.script_pubkey() != refund_address.script_pubkey())
		{
			log_error!(
				self.logger,
				"Aborting LSPS1 request as LSP-provided refund address doesn't match our order. Expected: {}, Received: {}", refund_address, received_refund_address
			);
			return Err(Error::LiquidityRequestFailed);
		}

		Ok(response)
	}

	pub(crate) async fn lsps1_check_order_status(
		&self, order_id: LSPS1OrderId, lsp_node_id: PublicKey,
	) -> Result<LSPS1OrderStatus, Error> {
		let client_handler = self.liquidity_manager.lsps1_client_handler().ok_or_else(|| {
			log_error!(self.logger, "LSPS1 liquidity client was not configured.",);
			Error::LiquiditySourceUnavailable
		})?;

		let (request_sender, request_receiver) = oneshot::channel();
		let _pending_request = {
			let mut pending_check_order_status_requests_lock =
				self.pending_check_order_status_requests.lock().expect("lock");
			let request_id = client_handler.check_order_status(&lsp_node_id, order_id);
			PendingRequestGuard::insert(
				&self.pending_check_order_status_requests,
				&mut pending_check_order_status_requests_lock,
				request_id,
				request_sender,
			)
		};

		let response = tokio::time::timeout(
			Duration::from_secs(LIQUIDITY_REQUEST_TIMEOUT_SECS),
			request_receiver,
		)
		.await
		.map_err(|e| {
			log_error!(self.logger, "Liquidity request timed out: {}", e);
			Error::LiquidityRequestFailed
		})?
		.map_err(|e| {
			log_error!(self.logger, "Failed to handle response from liquidity service: {}", e);
			Error::LiquidityRequestFailed
		})?;

		Ok(response)
	}

	pub(crate) async fn handle_event(&self, event: LSPS1ClientEvent) {
		match event {
			LSPS1ClientEvent::SupportedOptionsReady {
				request_id,
				counterparty_node_id,
				supported_options,
			} => {
				if self
					.lsp_nodes
					.read()
					.expect("lock")
					.iter()
					.any(|n| n.node_id == counterparty_node_id)
				{
					if let Some(request) = self
						.pending_opening_params_requests
						.lock()
						.expect("lock")
						.remove(&request_id)
					{
						let response = LSPS1OpeningParamsResponse { supported_options };

						match request.sender.send(response) {
							Ok(()) => (),
							Err(_) => {
								log_error!(
									self.logger,
									"Failed to handle response for request {:?} from liquidity service",
									request_id
								);
							},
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
						"Received unexpected LSPS1Client::SupportedOptionsReady event!"
					);
				}
			},
			LSPS1ClientEvent::OrderCreated {
				request_id,
				counterparty_node_id,
				order_id,
				order,
				payment,
				channel,
			} => {
				if self
					.lsp_nodes
					.read()
					.expect("lock")
					.iter()
					.any(|n| n.node_id == counterparty_node_id)
				{
					if let Some(request) =
						self.pending_create_order_requests.lock().expect("lock").remove(&request_id)
					{
						let response = LSPS1OrderStatus {
							order_id,
							order_params: order,
							payment_options: payment.into(),
							channel_state: channel,
							counterparty_node_id,
						};

						match request.sender.send(response) {
							Ok(()) => (),
							Err(_) => {
								log_error!(
									self.logger,
									"Failed to handle response for request {:?} from liquidity service",
									request_id
								);
							},
						}
					} else {
						log_error!(
							self.logger,
							"Received response from liquidity service for unknown request."
						);
					}
				} else {
					log_error!(self.logger, "Received unexpected LSPS1Client::OrderCreated event!");
				}
			},
			LSPS1ClientEvent::OrderStatus {
				request_id,
				counterparty_node_id,
				order_id,
				order,
				payment,
				channel,
			} => {
				if self
					.lsp_nodes
					.read()
					.expect("lock")
					.iter()
					.any(|n| n.node_id == counterparty_node_id)
				{
					if let Some(request) = self
						.pending_check_order_status_requests
						.lock()
						.expect("lock")
						.remove(&request_id)
					{
						let response = LSPS1OrderStatus {
							order_id,
							order_params: order,
							payment_options: payment.into(),
							channel_state: channel,
							counterparty_node_id,
						};

						match request.sender.send(response) {
							Ok(()) => (),
							Err(_) => {
								log_error!(
									self.logger,
									"Failed to handle response for request {:?} from liquidity service",
									request_id
								);
							},
						}
					} else {
						log_error!(
							self.logger,
							"Received response from liquidity service for unknown request."
						);
					}
				} else {
					log_error!(self.logger, "Received unexpected LSPS1Client::OrderStatus event!");
				}
			},
			LSPS1ClientEvent::SupportedOptionsRequestFailed {
				request_id,
				counterparty_node_id,
				error,
			} => {
				if self
					.lsp_nodes
					.read()
					.expect("lock")
					.iter()
					.any(|n| n.node_id == counterparty_node_id)
				{
					log_error!(
						self.logger,
						"Liquidity request {:?} was refused by the LSP ({}): {}",
						request_id,
						error.code,
						error.message
					);
					// Dropping the oneshot sender completes the waiting caller with LiquidityRequestFailed.
					if self
						.pending_opening_params_requests
						.lock()
						.expect("lock")
						.remove(&request_id)
						.is_none()
					{
						log_error!(
							self.logger,
							"Received response from liquidity service for unknown request."
						);
					}
				} else {
					log_error!(
						self.logger,
						"Received unexpected LSPS1Client::SupportedOptionsRequestFailed event!"
					);
				}
			},
			LSPS1ClientEvent::OrderRequestFailed { request_id, counterparty_node_id, error } => {
				if self
					.lsp_nodes
					.read()
					.expect("lock")
					.iter()
					.any(|n| n.node_id == counterparty_node_id)
				{
					log_error!(
						self.logger,
						"Liquidity request {:?} was refused by the LSP ({}): {}",
						request_id,
						error.code,
						error.message
					);
					// Dropping the oneshot sender completes the waiting caller with LiquidityRequestFailed.
					let mut removed = self
						.pending_create_order_requests
						.lock()
						.expect("lock")
						.remove(&request_id)
						.is_some();
					if !removed {
						removed = self
							.pending_check_order_status_requests
							.lock()
							.expect("lock")
							.remove(&request_id)
							.is_some();
					}
					if !removed {
						log_error!(
							self.logger,
							"Received response from liquidity service for unknown request."
						);
					}
				} else {
					log_error!(
						self.logger,
						"Received unexpected LSPS1Client::OrderRequestFailed event!"
					);
				}
			},
		}
	}

	async fn get_lsps1_node(
		&self, override_node_id: Option<&PublicKey>,
	) -> Result<LspConfig, Error> {
		if let Some(node) = select_lsps_for_protocol(&self.lsp_nodes, 1, override_node_id) {
			return Ok(node);
		}

		let has_undiscovered_protocol =
			self.lsp_nodes.read().expect("lock").iter().any(|n| n.supported_protocols.is_none());

		// LSP protocol discovery may still be in flight, we wait briefly for it to finish, then re-check.
		if has_undiscovered_protocol && !*self.discovery_done_rx.borrow() {
			log_debug!(
				self.logger,
				"No LSPS1 node available yet, waiting for protocol discovery to complete."
			);
			let mut rx = self.discovery_done_rx.clone();
			let _ = tokio::time::timeout(
				Duration::from_secs(LSPS_DISCOVERY_WAIT_TIMEOUT_SECS),
				rx.wait_for(|done| *done),
			)
			.await;
		}

		select_lsps_for_protocol(&self.lsp_nodes, 1, override_node_id)
			.ok_or(Error::LiquiditySourceUnavailable)
	}
}

#[derive(Debug, Clone)]
pub(crate) struct LSPS1OpeningParamsResponse {
	supported_options: LSPS1Options,
}

/// Represents the status of an LSPS1 channel request.
#[derive(Debug, Clone)]
pub struct LSPS1OrderStatus {
	/// The id of the channel order.
	pub order_id: LSPS1OrderId,
	/// The parameters of channel order.
	pub order_params: LSPS1OrderParams,
	/// Contains details about how to pay for the order.
	pub payment_options: LSPS1PaymentInfo,
	/// Contains information about the channel state.
	pub channel_state: Option<LSPS1ChannelInfo>,
	/// The node id of the LSP.
	pub counterparty_node_id: PublicKey,
}

#[cfg(not(feature = "uniffi"))]
type LSPS1PaymentInfo = lightning_liquidity::lsps1::msgs::LSPS1PaymentInfo;

#[cfg(feature = "uniffi")]
type LSPS1PaymentInfo = crate::ffi::LSPS1PaymentInfo;

/// A liquidity handler allowing to request channels via the [bLIP-51 / LSPS1] protocol.
///
/// Should be retrieved by calling [`Node::liquidity`].
///
/// To open [bLIP-52 / LSPS2] JIT channels, please refer to
/// [`Bolt11Payment::receive_via_jit_channel`].
///
/// [bLIP-51 / LSPS1]: https://github.com/lightning/blips/blob/master/blip-0051.md
/// [bLIP-52 / LSPS2]: https://github.com/lightning/blips/blob/master/blip-0052.md
/// [`Node::liquidity`]: crate::Node::liquidity
/// [`Bolt11Payment::receive_via_jit_channel`]: crate::payment::Bolt11Payment::receive_via_jit_channel
#[derive(Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Object))]
pub struct LSPS1Liquidity {
	runtime: Arc<Runtime>,
	wallet: Arc<Wallet>,
	connection_manager: Arc<ConnectionManager<Arc<Logger>>>,
	liquidity_source: Arc<LSPS1Client<Arc<Logger>>>,
	is_running: Arc<RwLock<bool>>,
	logger: Arc<Logger>,
}

impl LSPS1Liquidity {
	pub(crate) fn new(
		runtime: Arc<Runtime>, wallet: Arc<Wallet>,
		connection_manager: Arc<ConnectionManager<Arc<Logger>>>,
		liquidity_source: Arc<LSPS1Client<Arc<Logger>>>, is_running: Arc<RwLock<bool>>,
		logger: Arc<Logger>,
	) -> Self {
		Self { runtime, wallet, connection_manager, liquidity_source, is_running, logger }
	}
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl LSPS1Liquidity {
	/// Connects to the configured LSP and places an order for an inbound channel.
	///
	/// The channel will be opened after one of the returned payment options has successfully been
	/// paid.
	///
	/// If `node_id` is `None` and multiple LSPs support LSPS1, the first one registered
	/// via [`crate::Builder::add_liquidity_source`] or [`crate::Liquidity::add_liquidity_source`] is used.
	pub fn request_channel(
		&self, lsp_balance_sat: u64, client_balance_sat: u64, channel_expiry_blocks: u32,
		announce_channel: bool, node_id: Option<PublicKey>,
	) -> Result<LSPS1OrderStatus, Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let lsps1_node = self
			.runtime
			.block_on(async { self.liquidity_source.get_lsps1_node(node_id.as_ref()).await })?;

		let con_node_id = lsps1_node.node_id;
		let con_addr = lsps1_node.address.clone();
		let con_cm = Arc::clone(&self.connection_manager);

		// We need to use our main runtime here as a local runtime might not be around to poll
		// connection futures going forward.
		self.runtime.block_on(async move {
			con_cm.connect_peer_if_necessary(con_node_id, con_addr).await
		})?;

		log_info!(self.logger, "Connected to LSP {}@{}. ", lsps1_node.node_id, lsps1_node.address);

		let refund_address = self.runtime.block_on(self.wallet.get_new_address())?;

		let liquidity_source = Arc::clone(&self.liquidity_source);
		let response = self.runtime.block_on(async move {
			liquidity_source
				.lsps1_request_channel(
					lsp_balance_sat,
					client_balance_sat,
					channel_expiry_blocks,
					announce_channel,
					refund_address,
					&con_node_id,
				)
				.await
		})?;

		Ok(response)
	}

	/// Connects to the configured LSP and checks for the status of a previously-placed order with the given node ID.
	pub fn check_order_status(
		&self, order_id: LSPS1OrderId, lsp_node_id: PublicKey,
	) -> Result<LSPS1OrderStatus, Error> {
		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let lsps1_node = self
			.runtime
			.block_on(async { self.liquidity_source.get_lsps1_node(Some(&lsp_node_id)).await })?;

		let con_node_id = lsps1_node.node_id;
		let con_addr = lsps1_node.address.clone();
		let con_cm = Arc::clone(&self.connection_manager);

		// We need to use our main runtime here as a local runtime might not be around to poll
		// connection futures going forward.
		self.runtime.block_on(async move {
			con_cm.connect_peer_if_necessary(con_node_id, con_addr).await
		})?;

		let liquidity_source = Arc::clone(&self.liquidity_source);
		let response = self.runtime.block_on(async move {
			liquidity_source.lsps1_check_order_status(order_id, lsp_node_id).await
		})?;
		Ok(response)
	}
}

#[cfg(test)]
mod tests {
	use std::future::{poll_fn, Future};
	use std::str::FromStr;
	use std::task::Poll;

	use lightning_liquidity::lsps0::ser::LSPSResponseError;

	use super::*;
	use crate::builder::NodeBuilder;
	use crate::entropy::NodeEntropy;
	use crate::io::test_utils::InMemoryStore;

	fn rejection_test_node() -> (crate::Node, PublicKey) {
		let node_id =
			"0276607124ebe6a6c9338517b6f485825b27c2dcc0b9fc2aa6a4c0df91194e5993".parse().unwrap();
		let mut builder = NodeBuilder::new();
		builder.set_log_facade_logger();
		// An unsupported address makes connection attempts fail without network I/O.
		builder.add_liquidity_source(
			node_id,
			lightning::ln::msgs::SocketAddress::OnionV2([0; 12]),
			None,
			false,
		);
		#[cfg(not(feature = "uniffi"))]
		let entropy = NodeEntropy::from_seed_bytes([42; 64]);
		#[cfg(feature = "uniffi")]
		let entropy = NodeEntropy::from_seed_bytes(vec![42; 64]).unwrap();
		let node = builder.build_with_store(entropy, InMemoryStore::new()).unwrap();
		let client = node.liquidity_source.lsps1_client();
		client.lsp_nodes.write().unwrap()[0].supported_protocols = Some(vec![1]);
		(node, node_id)
	}

	fn rejected_error() -> LSPSResponseError {
		LSPSResponseError { code: 1, message: "request rejected".into(), data: None }
	}

	fn accepting_options() -> LSPS1Options {
		LSPS1Options {
			min_required_channel_confirmations: 1,
			min_funding_confirms_within_blocks: 6,
			supports_zero_channel_reserve: true,
			max_channel_expiry_blocks: 1_000,
			min_initial_client_balance_sat: 1_000,
			max_initial_client_balance_sat: 1_000_000,
			min_initial_lsp_balance_sat: 1_000,
			max_initial_lsp_balance_sat: 1_000_000,
			min_channel_balance_sat: 20_000,
			max_channel_balance_sat: 2_000_000,
		}
	}

	fn refund_address(network: bitcoin::Network) -> bitcoin::Address {
		bitcoin::Address::from_str("bc1qwe94y974pjl9kg5afg8tmsc0nz4hct04u78hdhukxvnnphgu48hs9lx3k5")
			.unwrap()
			.require_network(network)
			.unwrap()
	}

	#[test]
	fn lsps1_opening_params_refusal_completes_request() {
		let (node, node_id) = rejection_test_node();
		let client = node.liquidity_source.lsps1_client();
		node.runtime.block_on(async {
			let request = client.lsps1_request_opening_params(&node_id);
			tokio::pin!(request);
			poll_fn(|cx| {
				assert!(request.as_mut().poll(cx).is_pending());
				Poll::Ready(())
			})
			.await;
			let request_id = client
				.pending_opening_params_requests
				.lock()
				.unwrap()
				.keys()
				.next()
				.unwrap()
				.clone();
			client
				.handle_event(LSPS1ClientEvent::SupportedOptionsRequestFailed {
					request_id,
					counterparty_node_id: node_id,
					error: rejected_error(),
				})
				.await;
			let result = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
			let Poll::Ready(Err(error)) = result else {
				panic!("rejection must complete the request immediately: {result:?}");
			};
			assert_eq!(error, Error::LiquidityRequestFailed);
			assert!(client.pending_opening_params_requests.lock().unwrap().is_empty());
		});
	}

	#[test]
	fn lsps1_check_order_status_refusal_completes_request() {
		let (node, node_id) = rejection_test_node();
		let client = node.liquidity_source.lsps1_client();
		node.runtime.block_on(async {
			let request =
				client.lsps1_check_order_status(LSPS1OrderId("order-1".to_string()), node_id);
			tokio::pin!(request);
			poll_fn(|cx| {
				assert!(request.as_mut().poll(cx).is_pending());
				Poll::Ready(())
			})
			.await;
			let request_id = client
				.pending_check_order_status_requests
				.lock()
				.unwrap()
				.keys()
				.next()
				.unwrap()
				.clone();
			client
				.handle_event(LSPS1ClientEvent::OrderRequestFailed {
					request_id,
					counterparty_node_id: node_id,
					error: rejected_error(),
				})
				.await;
			let result = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
			let Poll::Ready(Err(error)) = result else {
				panic!("rejection must complete the request immediately: {result:?}");
			};
			assert_eq!(error, Error::LiquidityRequestFailed);
			assert!(client.pending_check_order_status_requests.lock().unwrap().is_empty());
		});
	}

	#[test]
	fn lsps1_request_channel_refusal_completes_request() {
		let (node, node_id) = rejection_test_node();
		let client = node.liquidity_source.lsps1_client();
		let refund_address = refund_address(node.config.network);
		node.runtime.block_on(async {
			let request =
				client.lsps1_request_channel(100_000, 50_000, 144, false, refund_address, &node_id);
			tokio::pin!(request);
			poll_fn(|cx| {
				assert!(request.as_mut().poll(cx).is_pending());
				Poll::Ready(())
			})
			.await;
			let request_id = client
				.pending_opening_params_requests
				.lock()
				.unwrap()
				.keys()
				.next()
				.unwrap()
				.clone();
			client
				.handle_event(LSPS1ClientEvent::SupportedOptionsReady {
					request_id,
					counterparty_node_id: node_id,
					supported_options: accepting_options(),
				})
				.await;
			let after_options = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
			assert!(
				after_options.is_pending(),
				"accepted opening params must move the request on to create_order: {after_options:?}"
			);
			let request_id =
				client.pending_create_order_requests.lock().unwrap().keys().next().unwrap().clone();
			client
				.handle_event(LSPS1ClientEvent::OrderRequestFailed {
					request_id,
					counterparty_node_id: node_id,
					error: rejected_error(),
				})
				.await;
			let result = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
			let Poll::Ready(Err(error)) = result else {
				panic!("rejection must complete the request immediately: {result:?}");
			};
			assert_eq!(error, Error::LiquidityRequestFailed);
			assert!(client.pending_create_order_requests.lock().unwrap().is_empty());
		});
	}

	#[test]
	fn lsps1_refusal_from_unconfigured_peer_leaves_request_pending() {
		let (node, node_id) = rejection_test_node();
		let client = node.liquidity_source.lsps1_client();
		let other_node_id: PublicKey =
			"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798".parse().unwrap();
		node.runtime.block_on(async {
			let request = client.lsps1_request_opening_params(&node_id);
			tokio::pin!(request);
			poll_fn(|cx| {
				assert!(request.as_mut().poll(cx).is_pending());
				Poll::Ready(())
			})
			.await;
			let request_id = client
				.pending_opening_params_requests
				.lock()
				.unwrap()
				.keys()
				.next()
				.unwrap()
				.clone();
			client
				.handle_event(LSPS1ClientEvent::SupportedOptionsRequestFailed {
					request_id,
					counterparty_node_id: other_node_id,
					error: rejected_error(),
				})
				.await;
			let result = poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
			assert!(
				result.is_pending(),
				"a refusal from a peer that is not a configured LSP must leave the request pending: {result:?}"
			);
			assert_eq!(client.pending_opening_params_requests.lock().unwrap().len(), 1);
		});
	}
}
