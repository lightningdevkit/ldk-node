// This file is Copyright its original authors, visible in version control
// history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE
// or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>.

//! Router helpers for injecting LSPS2 blinded payment paths.

use std::sync::Arc;

use bitcoin::secp256k1::{self, PublicKey, Secp256k1};
use lightning::blinded_path::payment::{
	BlindedPaymentPath, ForwardTlvs, PaymentConstraints, PaymentContext, PaymentForwardNode,
	PaymentRelay, ReceiveTlvs,
};
use lightning::blinded_path::IntroductionNode;
use lightning::impl_writeable_tlv_based;
use lightning::ln::channel_state::ChannelDetails;
use lightning::ln::channelmanager::PaymentId;
use lightning::routing::gossip::NodeId;
use lightning::routing::router::{InFlightHtlcs, Route, RouteParameters, Router};
use lightning::sign::{EntropySource, ReceiveAuthKey};
use lightning::types::features::BlindedHopFeatures;
use lightning::types::payment::PaymentHash;

use super::LSPS2_MIN_FINAL_CLTV_EXPIRY_DELTA;
use crate::payment::PaymentMetadata;
use crate::types::Graph;

/// Parameters needed to construct an LSPS2 blinded payment path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LSPS2LeaseParameters {
	/// The LSP serving as the blinded path introduction node.
	pub lsp_node_id: PublicKey,
	/// The single-use intercept short channel id negotiated with the LSP.
	pub intercept_scid: u64,
	/// The CLTV delta required by the LSP.
	pub cltv_expiry_delta: u16,
	/// The fixed amount negotiated for this intercept SCID, or `None` for a variable amount.
	pub payment_size_msat: Option<u64>,
}

impl_writeable_tlv_based!(LSPS2LeaseParameters, {
	(1, lsp_node_id, required),
	(3, intercept_scid, required),
	(5, cltv_expiry_delta, required),
	(7, payment_size_msat, option),
});

/// A router wrapper that uses ordinary payment paths when available and LSPS2 JIT paths otherwise.
pub struct LSPS2Router<R: Router, ES: EntropySource> {
	inner_router: R,
	network_graph: Arc<Graph>,
	entropy_source: ES,
}

impl<R: Router, ES: EntropySource> LSPS2Router<R, ES> {
	/// Constructs an LSPS2-aware wrapper around `inner_router`.
	pub fn new(inner_router: R, network_graph: Arc<Graph>, entropy_source: ES) -> Self {
		Self { inner_router, network_graph, entropy_source }
	}

	fn payment_parameters(&self, payment_context: &PaymentContext) -> Option<LSPS2LeaseParameters> {
		match payment_context {
			PaymentContext::Bolt12Offer(_) | PaymentContext::AsyncBolt12Offer(_) => {},
			_ => return None,
		}
		payment_context
			.payment_metadata()
			.and_then(PaymentMetadata::decode_from_bolt12_payment_metadata)
			.and_then(|metadata| metadata.lsps2_lease_parameters)
	}
}

/// Returns `tlvs` without the LSPS2 fee limits that authorize an LSP to withhold an opening fee.
fn without_lsps2_fee_limits(mut tlvs: ReceiveTlvs) -> ReceiveTlvs {
	let payment_metadata = match &mut tlvs.payment_context {
		PaymentContext::Bolt12Offer(context) => context.payment_metadata.as_mut(),
		PaymentContext::AsyncBolt12Offer(context) => context.payment_metadata.as_mut(),
		PaymentContext::Bolt12Refund(context) => context.payment_metadata.as_mut(),
	};
	if let Some(payment_metadata) = payment_metadata {
		PaymentMetadata::strip_lsps2_parameters_from_bolt12_payment_metadata(payment_metadata);
	}
	tlvs
}

impl<R: Router, ES: EntropySource> Router for LSPS2Router<R, ES> {
	fn find_route(
		&self, payer: &PublicKey, route_params: &RouteParameters,
		first_hops: Option<&[&ChannelDetails]>, inflight_htlcs: InFlightHtlcs,
	) -> Result<Route, &'static str> {
		self.inner_router.find_route(payer, route_params, first_hops, inflight_htlcs)
	}

	fn find_route_with_id(
		&self, payer: &PublicKey, route_params: &RouteParameters,
		first_hops: Option<&[&ChannelDetails]>, inflight_htlcs: InFlightHtlcs,
		payment_hash: PaymentHash, payment_id: PaymentId,
	) -> Result<Route, &'static str> {
		self.inner_router.find_route_with_id(
			payer,
			route_params,
			first_hops,
			inflight_htlcs,
			payment_hash,
			payment_id,
		)
	}

	fn create_blinded_payment_paths<T: secp256k1::Signing + secp256k1::Verification>(
		&self, recipient: PublicKey, local_node_receive_key: ReceiveAuthKey,
		first_hops: Vec<ChannelDetails>, tlvs: ReceiveTlvs, amount_msats: Option<u64>,
		secp_ctx: &Secp256k1<T>,
	) -> Result<Vec<BlindedPaymentPath>, ()> {
		let parameters = self.payment_parameters(&tlvs.payment_context);
		let allow_mpp = parameters.map_or(true, |params| params.payment_size_msat.is_some());
		let is_eligible_first_hop = |channel: &&ChannelDetails| {
			channel.is_announced
				&& self
					.network_graph
					.read_only()
					.node(&NodeId::from_pubkey(&channel.counterparty.node_id))
					.is_some()
				&& channel.counterparty.forwarding_info.is_some()
		};
		let direct_path_has_sufficient_liquidity = amount_msats.map_or(true, |amount_msats| {
			if allow_mpp {
				first_hops
					.iter()
					.filter(is_eligible_first_hop)
					.map(|channel| channel.inbound_capacity_msat)
					.fold(0u64, u64::saturating_add)
					>= amount_msats
			} else {
				first_hops.iter().filter(is_eligible_first_hop).any(|channel| {
					channel.inbound_capacity_msat >= amount_msats
						&& channel.inbound_htlc_minimum_msat.unwrap_or(0) <= amount_msats
						&& channel.inbound_htlc_maximum_msat.unwrap_or(u64::MAX) >= amount_msats
				})
			}
		});
		// The payment context returned on claim is that of the path the payer used. Paths over
		// existing channels must not carry the fee limits, as the LSP could otherwise withhold an
		// opening fee without opening a channel.
		let inner_paths = self.inner_router.create_blinded_payment_paths(
			recipient,
			local_node_receive_key,
			first_hops,
			without_lsps2_fee_limits(tlvs.clone()),
			amount_msats,
			secp_ctx,
		);
		let is_direct_recipient_path = matches!(
			&inner_paths,
			Ok(paths) if paths.len() == 1 && matches!(
				paths[0].introduction_node(),
				IntroductionNode::NodeId(node_id) if *node_id == recipient
			)
		);
		// The default router may fall back to a direct path for an announced recipient even when no
		// channel-backed paths have enough inbound liquidity. Only accept that fallback when the
		// public channels advertised by their counterparty can receive the resolved amount: across
		// channels when MPP is allowed, or on one channel, including its HTLC bounds, when MPP is
		// disabled. A direct recipient path provides no hint for payers to discover private channels.
		// Otherwise it would hide the need for a JIT path and leave an invoice that cannot be paid.
		//
		// Always prefer usable ordinary paths. Besides avoiding an unnecessary channel open, this
		// prevents an MPP payer from splitting one payment across regular and JIT paths. The LSP only
		// opens its channel after receiving the complete negotiated amount on the intercept SCID, so a
		// partial JIT shard could otherwise remain stuck indefinitely.
		if matches!(&inner_paths, Ok(paths) if !paths.is_empty())
			&& (!is_direct_recipient_path || direct_path_has_sufficient_liquidity)
		{
			return inner_paths;
		}

		let Some(params) = parameters else {
			// Without a lease we cannot offer a JIT path either. Rather than returning a direct path
			// that cannot receive the amount, fail invoice creation. This intentionally applies to any
			// invoice built with an amount, including refunds and nodes without a configured LSP.
			return if is_direct_recipient_path { Err(()) } else { inner_paths };
		};
		let Some(amount_msats) = amount_msats else {
			// Invoice construction supplies the resolved amount even for a variable-amount offer. Without
			// it, we cannot constrain the JIT path to the full channel-open trigger amount.
			return inner_paths;
		};

		// A fixed lease is valid only for the exact amount negotiated with the LSP. A mismatch means
		// these parameters were selected for a different response and must never be exposed.
		if params.payment_size_msat.is_some_and(|fixed_amount| fixed_amount != amount_msats) {
			return Err(());
		}
		// Both fixed and variable invoices require the entire resolved payment on the JIT path.
		// Fixed invoices may advertise MPP across regular paths, while variable invoices disable
		// MPP at response construction. Both bounds keep the JIT payment indivisible.
		let payment_constraints = PaymentConstraints {
			max_cltv_expiry: tlvs
				.payment_constraints
				.max_cltv_expiry
				.saturating_add(params.cltv_expiry_delta as u32),
			htlc_minimum_msat: amount_msats,
		};
		let forward_node = PaymentForwardNode {
			tlvs: ForwardTlvs {
				short_channel_id: params.intercept_scid,
				payment_relay: PaymentRelay {
					cltv_expiry_delta: params.cltv_expiry_delta,
					fee_proportional_millionths: 0,
					fee_base_msat: 0,
				},
				payment_constraints,
				features: BlindedHopFeatures::empty(),
				next_blinding_override: None,
			},
			node_id: params.lsp_node_id,
			htlc_maximum_msat: amount_msats,
		};
		BlindedPaymentPath::new(
			&[forward_node],
			recipient,
			local_node_receive_key,
			tlvs,
			amount_msats,
			LSPS2_MIN_FINAL_CLTV_EXPIRY_DELTA,
			&self.entropy_source,
			secp_ctx,
		)
		.map(|path| vec![path])
	}
}

#[cfg(test)]
mod tests {
	use core::sync::atomic::{AtomicUsize, Ordering};
	use std::collections::BTreeMap;
	use std::sync::Mutex;

	use bitcoin::secp256k1::SecretKey;
	use bitcoin::Network;
	use lightning::blinded_path::payment::{
		AsyncBolt12OfferContext, Bolt12OfferContext, PaymentConstraints,
	};
	use lightning::ln::channel_state::{
		ChannelCounterparty, ChannelShutdownState, CounterpartyForwardingInfo,
	};
	use lightning::ln::channelmanager::MIN_FINAL_CLTV_EXPIRY_DELTA;
	use lightning::ln::types::ChannelId;
	use lightning::offers::invoice_request::InvoiceRequestFields;
	use lightning::offers::nonce::Nonce;
	use lightning::offers::offer::OfferId;
	use lightning::types::features::{ChannelFeatures, InitFeatures};
	use lightning::types::payment::PaymentSecret;

	use super::*;
	use crate::logger::Logger;
	use crate::payment::store::LSPS2Parameters;

	#[derive(Clone)]
	struct TestEntropy;

	impl EntropySource for TestEntropy {
		fn get_secure_random_bytes(&self) -> [u8; 32] {
			[42; 32]
		}
	}

	struct MockRouter {
		calls: AtomicUsize,
		path_kind: MockPathKind,
		received_tlvs: Mutex<Option<ReceiveTlvs>>,
	}

	impl MockRouter {
		fn new(path_kind: MockPathKind) -> Self {
			Self { calls: AtomicUsize::new(0), path_kind, received_tlvs: Mutex::new(None) }
		}

		fn received_metadata(&self) -> BTreeMap<u64, Vec<u8>> {
			let tlvs = self.received_tlvs.lock().unwrap();
			tlvs.as_ref().unwrap().payment_context.payment_metadata().unwrap().clone()
		}
	}

	#[derive(Clone, Copy)]
	enum MockPathKind {
		None,
		ChannelBacked,
		DirectRecipient,
	}

	impl Router for MockRouter {
		fn find_route(
			&self, _payer: &PublicKey, _route_params: &RouteParameters,
			_first_hops: Option<&[&ChannelDetails]>, _inflight_htlcs: InFlightHtlcs,
		) -> Result<Route, &'static str> {
			Err("mock router")
		}

		fn create_blinded_payment_paths<T: secp256k1::Signing + secp256k1::Verification>(
			&self, recipient: PublicKey, local_node_receive_key: ReceiveAuthKey,
			_first_hops: Vec<ChannelDetails>, tlvs: ReceiveTlvs, _amount_msats: Option<u64>,
			secp_ctx: &Secp256k1<T>,
		) -> Result<Vec<BlindedPaymentPath>, ()> {
			self.calls.fetch_add(1, Ordering::AcqRel);
			*self.received_tlvs.lock().unwrap() = Some(tlvs.clone());
			match self.path_kind {
				MockPathKind::None => Err(()),
				MockPathKind::DirectRecipient => BlindedPaymentPath::one_hop(
					recipient,
					local_node_receive_key,
					tlvs,
					MIN_FINAL_CLTV_EXPIRY_DELTA,
					TestEntropy,
					secp_ctx,
				)
				.map(|path| vec![path]),
				MockPathKind::ChannelBacked => {
					let forward_node = PaymentForwardNode {
						tlvs: ForwardTlvs {
							short_channel_id: 43,
							payment_relay: PaymentRelay {
								cltv_expiry_delta: 18,
								fee_proportional_millionths: 0,
								fee_base_msat: 0,
							},
							payment_constraints: PaymentConstraints {
								max_cltv_expiry: 118,
								htlc_minimum_msat: 0,
							},
							features: BlindedHopFeatures::empty(),
							next_blinding_override: None,
						},
						node_id: pubkey(12),
						htlc_maximum_msat: u64::MAX,
					};
					BlindedPaymentPath::new(
						&[forward_node],
						recipient,
						local_node_receive_key,
						tlvs,
						u64::MAX,
						MIN_FINAL_CLTV_EXPIRY_DELTA,
						TestEntropy,
						secp_ctx,
					)
					.map(|path| vec![path])
				},
			}
		}
	}

	fn pubkey(byte: u8) -> PublicKey {
		PublicKey::from_secret_key(&Secp256k1::new(), &SecretKey::from_slice(&[byte; 32]).unwrap())
	}

	fn first_hop(
		inbound_capacity_msat: u64, inbound_htlc_minimum_msat: Option<u64>,
		inbound_htlc_maximum_msat: Option<u64>,
	) -> ChannelDetails {
		ChannelDetails {
			channel_id: ChannelId::new_zero(),
			counterparty: ChannelCounterparty {
				node_id: pubkey(13),
				features: InitFeatures::empty(),
				unspendable_punishment_reserve: 0,
				forwarding_info: Some(CounterpartyForwardingInfo {
					fee_base_msat: 0,
					fee_proportional_millionths: 0,
					cltv_expiry_delta: 18,
				}),
				outbound_htlc_minimum_msat: None,
				outbound_htlc_maximum_msat: None,
			},
			funding_txo: None,
			channel_type: None,
			short_channel_id: None,
			outbound_scid_alias: None,
			inbound_scid_alias: None,
			channel_value_satoshis: 0,
			unspendable_punishment_reserve: None,
			user_channel_id: 0,
			feerate_sat_per_1000_weight: None,
			outbound_capacity_msat: 0,
			next_outbound_htlc_limit_msat: 0,
			next_outbound_htlc_minimum_msat: 0,
			next_splice_out_maximum_sat: 0,
			inbound_capacity_msat,
			confirmations_required: None,
			confirmations: None,
			force_close_spend_delay: None,
			is_outbound: false,
			is_channel_ready: true,
			channel_shutdown_state: Some(ChannelShutdownState::NotShuttingDown),
			is_usable: true,
			is_announced: true,
			inbound_htlc_minimum_msat,
			inbound_htlc_maximum_msat,
			config: None,
			pending_inbound_htlcs: Vec::new(),
			pending_outbound_htlcs: Vec::new(),
			funding_redeem_script: None,
			current_dust_exposure_msat: None,
			splice_details: None,
		}
	}

	fn empty_graph() -> Arc<Graph> {
		Arc::new(Graph::new(Network::Regtest, Arc::new(Logger::new_log_facade())))
	}

	fn announced_graph(recipient: PublicKey, include_peer: bool) -> Arc<Graph> {
		let graph = empty_graph();
		let counterparty = if include_peer { pubkey(13) } else { pubkey(14) };
		graph
			.add_channel_from_partial_announcement(
				42,
				None,
				0,
				ChannelFeatures::empty(),
				NodeId::from_pubkey(&recipient),
				NodeId::from_pubkey(&counterparty),
			)
			.unwrap();
		graph
	}

	fn payment_tlvs(metadata: BTreeMap<u64, Vec<u8>>) -> ReceiveTlvs {
		ReceiveTlvs {
			payment_secret: PaymentSecret([2; 32]),
			payment_constraints: PaymentConstraints { max_cltv_expiry: 100, htlc_minimum_msat: 1 },
			payment_context: PaymentContext::Bolt12Offer(Bolt12OfferContext {
				offer_id: OfferId([8; 32]),
				invoice_request: InvoiceRequestFields {
					payer_signing_pubkey: pubkey(9),
					quantity: None,
					payer_note_truncated: None,
					human_readable_name: None,
				},
				payment_metadata: Some(metadata),
			}),
		}
	}

	fn payment_metadata(parameters: LSPS2LeaseParameters) -> BTreeMap<u64, Vec<u8>> {
		PaymentMetadata { lsps2_parameters: None, lsps2_lease_parameters: Some(parameters) }
			.encode_as_bolt12_payment_metadata()
	}

	const USER_METADATA_KEY: u64 = 7;

	fn fee_limits() -> LSPS2Parameters {
		LSPS2Parameters {
			max_total_opening_fee_msat: Some(1_000),
			max_proportional_opening_fee_ppm_msat: None,
			min_opening_fee_msat: 0,
		}
	}

	fn lease_parameters() -> LSPS2LeaseParameters {
		LSPS2LeaseParameters {
			lsp_node_id: pubkey(11),
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		}
	}

	fn payment_metadata_with_fee_limits() -> BTreeMap<u64, Vec<u8>> {
		let mut metadata = PaymentMetadata {
			lsps2_parameters: Some(fee_limits()),
			lsps2_lease_parameters: Some(lease_parameters()),
		}
		.encode_as_bolt12_payment_metadata();
		metadata.insert(USER_METADATA_KEY, vec![1, 2, 3]);
		metadata
	}

	fn async_payment_tlvs(metadata: BTreeMap<u64, Vec<u8>>) -> ReceiveTlvs {
		let mut tlvs = payment_tlvs(BTreeMap::new());
		tlvs.payment_context = PaymentContext::AsyncBolt12Offer(AsyncBolt12OfferContext {
			offer_nonce: Nonce::from_entropy_source(TestEntropy),
			payment_metadata: Some(metadata),
		});
		tlvs
	}

	fn assert_fee_limits_withheld(inner_router: &MockRouter) {
		let metadata = inner_router.received_metadata();
		let decoded = PaymentMetadata::decode_from_bolt12_payment_metadata(&metadata).unwrap();
		assert_eq!(
			decoded.lsps2_parameters, None,
			"ordinary payment paths must not carry LSPS2 fee limits"
		);
		assert_eq!(decoded.lsps2_lease_parameters, Some(lease_parameters()));
		assert_eq!(metadata.get(&USER_METADATA_KEY), Some(&vec![1, 2, 3]));
		assert_eq!(metadata.len(), 2);
	}

	#[test]
	fn withholds_fee_limits_from_channel_backed_paths() {
		for tlvs in [
			payment_tlvs(payment_metadata_with_fee_limits()),
			async_payment_tlvs(payment_metadata_with_fee_limits()),
		] {
			let router = LSPS2Router::new(
				MockRouter::new(MockPathKind::ChannelBacked),
				empty_graph(),
				TestEntropy,
			);

			let paths = router
				.create_blinded_payment_paths(
					pubkey(10),
					ReceiveAuthKey([3; 32]),
					Vec::new(),
					tlvs,
					Some(3_000),
					&Secp256k1::new(),
				)
				.unwrap();

			assert_eq!(paths[0].introduction_node(), &IntroductionNode::NodeId(pubkey(12)));
			assert_fee_limits_withheld(&router.inner_router);
		}
	}

	#[test]
	fn withholds_fee_limits_from_direct_recipient_path() {
		let recipient = pubkey(10);
		for tlvs in [
			payment_tlvs(payment_metadata_with_fee_limits()),
			async_payment_tlvs(payment_metadata_with_fee_limits()),
		] {
			let router = LSPS2Router::new(
				MockRouter::new(MockPathKind::DirectRecipient),
				announced_graph(recipient, true),
				TestEntropy,
			);

			let paths = router
				.create_blinded_payment_paths(
					recipient,
					ReceiveAuthKey([3; 32]),
					vec![first_hop(3_000, None, None)],
					tlvs,
					Some(3_000),
					&Secp256k1::new(),
				)
				.unwrap();

			assert_eq!(paths[0].introduction_node(), &IntroductionNode::NodeId(recipient));
			assert_fee_limits_withheld(&router.inner_router);
		}
	}

	#[test]
	fn jit_path_carries_fee_limits() {
		let recipient = pubkey(10);
		let secp_ctx = Secp256k1::new();
		// Blinded payloads cannot be decrypted here, but the test entropy makes path construction
		// deterministic, so the JIT path is compared against one built from known TLVs.
		let jit_path = |tlvs: ReceiveTlvs| {
			let payment_constraints =
				PaymentConstraints { max_cltv_expiry: 148, htlc_minimum_msat: 3_000 };
			let forward_node = PaymentForwardNode {
				tlvs: ForwardTlvs {
					short_channel_id: 42,
					payment_relay: PaymentRelay {
						cltv_expiry_delta: 48,
						fee_proportional_millionths: 0,
						fee_base_msat: 0,
					},
					payment_constraints,
					features: BlindedHopFeatures::empty(),
					next_blinding_override: None,
				},
				node_id: pubkey(11),
				htlc_maximum_msat: 3_000,
			};
			BlindedPaymentPath::new(
				&[forward_node],
				recipient,
				ReceiveAuthKey([3; 32]),
				tlvs,
				3_000,
				LSPS2_MIN_FINAL_CLTV_EXPIRY_DELTA,
				TestEntropy,
				&secp_ctx,
			)
			.unwrap()
		};

		for (tlvs, path_kind) in [
			(payment_tlvs(payment_metadata_with_fee_limits()), MockPathKind::None),
			(payment_tlvs(payment_metadata_with_fee_limits()), MockPathKind::DirectRecipient),
			(async_payment_tlvs(payment_metadata_with_fee_limits()), MockPathKind::None),
		] {
			let router = LSPS2Router::new(MockRouter::new(path_kind), empty_graph(), TestEntropy);

			let paths = router
				.create_blinded_payment_paths(
					recipient,
					ReceiveAuthKey([3; 32]),
					Vec::new(),
					tlvs.clone(),
					Some(3_000),
					&secp_ctx,
				)
				.unwrap();

			assert_eq!(paths, vec![jit_path(tlvs.clone())], "JIT path must carry LSPS2 fee limits");

			let mut withheld_tlvs = tlvs;
			let withheld_metadata = router.inner_router.received_metadata();
			match &mut withheld_tlvs.payment_context {
				PaymentContext::Bolt12Offer(context) => {
					context.payment_metadata = Some(withheld_metadata)
				},
				PaymentContext::AsyncBolt12Offer(context) => {
					context.payment_metadata = Some(withheld_metadata)
				},
				PaymentContext::Bolt12Refund(_) => unreachable!(),
			}
			assert_fee_limits_withheld(&router.inner_router);
			assert_ne!(paths, vec![jit_path(withheld_tlvs)]);
		}
	}

	#[test]
	fn constrains_fixed_jit_path_to_negotiated_amount() {
		let lsp_node_id = pubkey(11);
		let parameters = LSPS2LeaseParameters {
			lsp_node_id,
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};
		let metadata = payment_metadata(parameters);
		let inner_router = MockRouter::new(MockPathKind::None);
		let router = LSPS2Router::new(inner_router, empty_graph(), TestEntropy);

		let paths = router
			.create_blinded_payment_paths(
				pubkey(10),
				ReceiveAuthKey([3; 32]),
				Vec::new(),
				payment_tlvs(metadata),
				Some(3_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(router.inner_router.calls.load(Ordering::Acquire), 1);
		assert_eq!(paths.len(), 1);
		assert_eq!(
			paths[0].introduction_node(),
			&lightning::blinded_path::IntroductionNode::NodeId(lsp_node_id)
		);
		assert_eq!(paths[0].payinfo.htlc_minimum_msat, 3_000);
		assert_eq!(paths[0].payinfo.htlc_maximum_msat, 3_000);
		assert_eq!(paths[0].payinfo.cltv_expiry_delta, 48 + MIN_FINAL_CLTV_EXPIRY_DELTA + 2);
	}

	#[test]
	fn rejects_fixed_jit_path_for_another_amount() {
		let parameters = LSPS2LeaseParameters {
			lsp_node_id: pubkey(11),
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};
		let metadata = payment_metadata(parameters);
		let inner_router = MockRouter::new(MockPathKind::None);
		let router = LSPS2Router::new(inner_router, empty_graph(), TestEntropy);

		assert!(router
			.create_blinded_payment_paths(
				pubkey(10),
				ReceiveAuthKey([3; 32]),
				Vec::new(),
				payment_tlvs(metadata),
				Some(5_000),
				&Secp256k1::new(),
			)
			.is_err());
	}

	#[test]
	fn constrains_variable_jit_path_to_invoice_amount() {
		let parameters = LSPS2LeaseParameters {
			lsp_node_id: pubkey(11),
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: None,
		};
		let metadata = payment_metadata(parameters);
		let inner_router = MockRouter::new(MockPathKind::None);
		let router = LSPS2Router::new(inner_router, empty_graph(), TestEntropy);

		let paths = router
			.create_blinded_payment_paths(
				pubkey(10),
				ReceiveAuthKey([3; 32]),
				Vec::new(),
				payment_tlvs(metadata),
				Some(5_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(paths[0].payinfo.htlc_minimum_msat, 5_000);
		assert_eq!(paths[0].payinfo.htlc_maximum_msat, 5_000);
	}

	#[test]
	fn omits_jit_path_when_regular_paths_are_available() {
		let lsp_node_id = pubkey(11);
		let parameters = LSPS2LeaseParameters {
			lsp_node_id,
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};
		let metadata = payment_metadata(parameters);
		let inner_router = MockRouter::new(MockPathKind::ChannelBacked);
		let router = LSPS2Router::new(inner_router, empty_graph(), TestEntropy);
		let recipient = pubkey(10);

		let paths = router
			.create_blinded_payment_paths(
				recipient,
				ReceiveAuthKey([3; 32]),
				Vec::new(),
				payment_tlvs(metadata),
				Some(3_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(router.inner_router.calls.load(Ordering::Acquire), 1);
		assert_eq!(paths.len(), 1);
		assert_ne!(
			paths[0].introduction_node(),
			&lightning::blinded_path::IntroductionNode::NodeId(lsp_node_id)
		);
	}

	#[test]
	fn rejects_insufficient_direct_recipient_fallback() {
		let recipient = pubkey(10);
		let inner_router = MockRouter::new(MockPathKind::DirectRecipient);
		let router = LSPS2Router::new(inner_router, empty_graph(), TestEntropy);

		assert!(
			router
				.create_blinded_payment_paths(
					recipient,
					ReceiveAuthKey([3; 32]),
					Vec::new(),
					payment_tlvs(BTreeMap::new()),
					Some(3_000),
					&Secp256k1::new(),
				)
				.is_err(),
			"announced-recipient fallback hid missing inbound liquidity"
		);
	}

	#[test]
	fn accepts_sufficient_mpp_direct_recipient_fallback() {
		let recipient = pubkey(10);
		let parameters = LSPS2LeaseParameters {
			lsp_node_id: pubkey(11),
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};
		let inner_router = MockRouter::new(MockPathKind::DirectRecipient);
		let router = LSPS2Router::new(inner_router, announced_graph(recipient, true), TestEntropy);

		let paths = router
			.create_blinded_payment_paths(
				recipient,
				ReceiveAuthKey([3; 32]),
				vec![first_hop(1_500, None, None), first_hop(1_500, None, None)],
				payment_tlvs(payment_metadata(parameters)),
				Some(3_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(paths[0].introduction_node(), &IntroductionNode::NodeId(recipient));
	}

	#[test]
	fn ignores_private_channel_capacity_for_direct_fallback() {
		let recipient = pubkey(10);
		let lsp_node_id = pubkey(11);
		let inner_router = MockRouter::new(MockPathKind::DirectRecipient);
		let router = LSPS2Router::new(inner_router, announced_graph(recipient, true), TestEntropy);

		for payment_size_msat in [Some(3_000), None] {
			let parameters = LSPS2LeaseParameters {
				lsp_node_id,
				intercept_scid: 42,
				cltv_expiry_delta: 48,
				payment_size_msat,
			};
			for is_announced in [false, true] {
				let mut channel = first_hop(3_000, None, None);
				channel.is_announced = is_announced;
				let paths = router
					.create_blinded_payment_paths(
						recipient,
						ReceiveAuthKey([3; 32]),
						vec![first_hop(1_500, None, None), channel],
						payment_tlvs(payment_metadata(parameters)),
						Some(3_000),
						&Secp256k1::new(),
					)
					.unwrap();

				let introduction_node = if is_announced { recipient } else { lsp_node_id };
				assert_eq!(
					paths[0].introduction_node(),
					&IntroductionNode::NodeId(introduction_node),
					"direct fallback must only count public channel capacity"
				);
			}
		}
	}

	#[test]
	fn ignores_capacity_without_forwarding_info() {
		let recipient = pubkey(10);
		let lsp_node_id = pubkey(11);
		let parameters = LSPS2LeaseParameters {
			lsp_node_id,
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};
		let mut missing_forwarding_info = first_hop(3_000, None, None);
		missing_forwarding_info.counterparty.forwarding_info = None;
		let inner_router = MockRouter::new(MockPathKind::DirectRecipient);
		let router = LSPS2Router::new(inner_router, announced_graph(recipient, true), TestEntropy);
		let paths = router
			.create_blinded_payment_paths(
				recipient,
				ReceiveAuthKey([3; 32]),
				vec![missing_forwarding_info],
				payment_tlvs(payment_metadata(parameters)),
				Some(3_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(
			paths[0].introduction_node(),
			&IntroductionNode::NodeId(lsp_node_id),
			"capacity without forwarding parameters hid the JIT path"
		);
	}

	#[test]
	fn counts_capacity_with_large_cltv_delta_for_direct_fallback() {
		let recipient = pubkey(10);
		let parameters = LSPS2LeaseParameters {
			lsp_node_id: pubkey(11),
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};
		// Too large for a blinded hop, but payers route to a direct path over the public graph.
		let mut large_cltv_delta = first_hop(3_000, None, None);
		large_cltv_delta.counterparty.forwarding_info.as_mut().unwrap().cltv_expiry_delta = 288;
		let inner_router = MockRouter::new(MockPathKind::DirectRecipient);
		let router = LSPS2Router::new(inner_router, announced_graph(recipient, true), TestEntropy);
		let paths = router
			.create_blinded_payment_paths(
				recipient,
				ReceiveAuthKey([3; 32]),
				vec![large_cltv_delta],
				payment_tlvs(payment_metadata(parameters)),
				Some(3_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(
			paths[0].introduction_node(),
			&IntroductionNode::NodeId(recipient),
			"a large CLTV expiry delta must not exclude publicly routable capacity"
		);
	}

	#[test]
	fn ignores_capacity_from_unannounced_peer() {
		let recipient = pubkey(10);
		let lsp_node_id = pubkey(11);
		let parameters = LSPS2LeaseParameters {
			lsp_node_id,
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};

		let inner_router = MockRouter::new(MockPathKind::DirectRecipient);
		let router = LSPS2Router::new(inner_router, announced_graph(recipient, false), TestEntropy);
		let paths = router
			.create_blinded_payment_paths(
				recipient,
				ReceiveAuthKey([3; 32]),
				vec![first_hop(3_000, None, None)],
				payment_tlvs(payment_metadata(parameters)),
				Some(3_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(
			paths[0].introduction_node(),
			&IntroductionNode::NodeId(lsp_node_id),
			"capacity through an unannounced peer hid the JIT path"
		);
	}

	#[test]
	fn requires_one_sufficient_non_mpp_channel() {
		let recipient = pubkey(10);
		let lsp_node_id = pubkey(11);
		let parameters = LSPS2LeaseParameters {
			lsp_node_id,
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: None,
		};
		let inner_router = MockRouter::new(MockPathKind::DirectRecipient);
		let router = LSPS2Router::new(inner_router, announced_graph(recipient, true), TestEntropy);

		let paths = router
			.create_blinded_payment_paths(
				recipient,
				ReceiveAuthKey([3; 32]),
				vec![first_hop(2_000, None, None), first_hop(4_000, None, Some(2_500))],
				payment_tlvs(payment_metadata(parameters)),
				Some(3_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(paths[0].introduction_node(), &IntroductionNode::NodeId(lsp_node_id));
	}

	#[test]
	fn replaces_insufficient_direct_fallback_with_jit_path() {
		let recipient = pubkey(10);
		let lsp_node_id = pubkey(11);
		let parameters = LSPS2LeaseParameters {
			lsp_node_id,
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};
		let inner_router = MockRouter::new(MockPathKind::DirectRecipient);
		let router = LSPS2Router::new(inner_router, empty_graph(), TestEntropy);

		let paths = router
			.create_blinded_payment_paths(
				recipient,
				ReceiveAuthKey([3; 32]),
				Vec::new(),
				payment_tlvs(payment_metadata(parameters)),
				Some(3_000),
				&Secp256k1::new(),
			)
			.unwrap();

		assert_eq!(
			paths[0].introduction_node(),
			&lightning::blinded_path::IntroductionNode::NodeId(lsp_node_id),
			"insufficient direct fallback hid the JIT path"
		);
	}
}
