// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bitcoin::secp256k1::PublicKey;
use bitcoin::{BlockHash, Txid};
use lightning::ln::channelmanager::PaymentId;
use lightning::ln::msgs::DecodeError;
use lightning::ln::types::ChannelId;
use lightning::offers::offer::OfferId;
use lightning::util::ser::{Readable, Writeable};
use lightning::{
	_init_and_read_len_prefixed_tlv_fields, impl_writeable_tlv_based,
	impl_writeable_tlv_based_enum, impl_writeable_tlv_based_enum_upgradable, write_tlv_fields,
};
use lightning_types::payment::{PaymentHash, PaymentPreimage, PaymentSecret};
use lightning_types::string::UntrustedString;

use crate::data_store::{StorableObject, StorableObjectId, StorableObjectUpdate, UpdatableObject};
use crate::hex_utils;

/// An opaque token used to continue a paginated listing.
///
/// See [`Node::list_payments`] for how to use it.
///
/// [`Node::list_payments`]: crate::Node::list_payments
#[cfg(not(feature = "uniffi"))]
pub type PageToken = lightning::util::persist::PageToken;
/// An opaque token used to continue a paginated listing.
///
/// See [`Node::list_payments`] for how to use it.
///
/// [`Node::list_payments`]: crate::Node::list_payments
#[cfg(feature = "uniffi")]
pub type PageToken = std::sync::Arc<crate::ffi::PageToken>;

/// A page of payments, as returned by [`Node::list_payments`].
///
/// [`Node::list_payments`]: crate::Node::list_payments
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct PaymentDetailsPage {
	/// The payments in this page, ordered from most recently created to least recently created.
	///
	/// Note this may hold fewer payments than the storage backend's page size even when further
	/// pages remain, so iterate until `next_page_token` is `None` rather than until a short page.
	pub payments: Vec<PaymentDetails>,
	/// The token to pass to the next [`Node::list_payments`] call, or `None` if this was the last
	/// page.
	///
	/// [`Node::list_payments`]: crate::Node::list_payments
	pub next_page_token: Option<PageToken>,
}

/// Represents a payment.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct PaymentDetails {
	/// The identifier of this payment.
	pub id: PaymentId,
	/// The kind of the payment.
	pub kind: PaymentKind,
	/// The amount transferred.
	///
	/// For inbound Lightning payments, this excludes any fee withheld by our channel
	/// counterparty once the payment is observed.
	///
	/// Pending invoices created with v0.7 or earlier can retain the requested amount, minus
	/// any recorded counterparty fee, until another payment event updates them.
	///
	/// Will be `None` for variable-amount payments until we receive them.
	pub amount_msat: Option<u64>,
	/// The fees that were paid for this payment.
	///
	/// For Lightning payments, this will only be updated for outbound payments once they
	/// succeeded.
	///
	/// Will be `None` for Lightning payments made with LDK Node v0.4.x and earlier.
	pub fee_paid_msat: Option<u64>,
	/// The direction of the payment.
	pub direction: PaymentDirection,
	/// The status of the payment.
	pub status: PaymentStatus,
	/// The timestamp, in seconds since start of the UNIX epoch, when this entry was last updated.
	pub latest_update_timestamp: u64,
}

impl PaymentDetails {
	pub(crate) fn new(
		id: PaymentId, kind: PaymentKind, amount_msat: Option<u64>, fee_paid_msat: Option<u64>,
		direction: PaymentDirection, status: PaymentStatus,
	) -> Self {
		let latest_update_timestamp = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or(Duration::from_secs(0))
			.as_secs();
		Self { id, kind, amount_msat, fee_paid_msat, direction, status, latest_update_timestamp }
	}
}

impl Writeable for PaymentDetails {
	fn write<W: lightning::util::ser::Writer>(
		&self, writer: &mut W,
	) -> Result<(), lightning::io::Error> {
		// Pending BOLT11 amounts have historically been gross on disk. Keep that encoding
		// so reads can always subtract the fee exactly once, including after a restart.
		let mut amount_msat = self.amount_msat;
		if self.direction == PaymentDirection::Inbound && self.status == PaymentStatus::Pending {
			if let (
				Some(amount),
				PaymentKind::Bolt11 { counterparty_skimmed_fee_msat: Some(fee), .. },
			) = (amount_msat, &self.kind)
			{
				amount_msat = Some(amount.saturating_add(*fee));
			}
		}
		write_tlv_fields!(writer, {
			(0, self.id, required), // Used to be `hash` for v0.2.1 and prior
			// 2 used to be `preimage` before it was moved to `kind` in v0.3.0
			(2, None::<Option<PaymentPreimage>>, required),
			(3, self.kind, required),
			// 4 used to be `secret` before it was moved to `kind` in v0.3.0
			(4, None::<Option<PaymentSecret>>, required),
			(5, self.latest_update_timestamp, required),
			(6, amount_msat, required),
			(7, self.fee_paid_msat, option),
			(8, self.direction, required),
			(10, self.status, required)
		});
		Ok(())
	}
}

impl Readable for PaymentDetails {
	fn read<R: lightning::io::Read>(reader: &mut R) -> Result<PaymentDetails, DecodeError> {
		let unix_time_secs = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or(Duration::from_secs(0))
			.as_secs();
		_init_and_read_len_prefixed_tlv_fields!(reader, {
			(0, id, required), // Used to be `hash`
			(2, preimage, required),
			(3, kind_opt, option),
			(4, secret, required),
			(5, latest_update_timestamp, (default_value, unix_time_secs)),
			(6, amount_msat, required),
			(7, fee_paid_msat, option),
			(8, direction, required),
			(10, status, required)
		});

		let id: PaymentId = id.0.ok_or(DecodeError::InvalidValue)?;
		let preimage: Option<PaymentPreimage> = preimage.0.ok_or(DecodeError::InvalidValue)?;
		let secret: Option<PaymentSecret> = secret.0.ok_or(DecodeError::InvalidValue)?;
		let latest_update_timestamp: u64 =
			latest_update_timestamp.0.ok_or(DecodeError::InvalidValue)?;
		let mut amount_msat: Option<u64> = amount_msat.0.ok_or(DecodeError::InvalidValue)?;
		let direction: PaymentDirection = direction.0.ok_or(DecodeError::InvalidValue)?;
		let status: PaymentStatus = status.0.ok_or(DecodeError::InvalidValue)?;

		let kind = if let Some(kind) = kind_opt {
			// If we serialized the payment kind, use it.
			// This will always be the case for any version after v0.2.1.
			kind
		} else {
			// Otherwise we persisted with v0.2.1 or before, and puzzle together the kind from the
			// provided fields.

			// We used to track everything by hash, but switched to track everything by id
			// post-v0.2.1. As both are serialized identically, we just switched the `0`-type field above
			// from `PaymentHash` to `PaymentId` and serialize a separate `PaymentHash` in
			// `PaymentKind` when needed. Here, for backwards compat, we can just re-create the
			// `PaymentHash` from the id, as 'back then' `payment_hash == payment_id` was always
			// true.
			let hash = PaymentHash(id.0);

			if secret.is_some() {
				PaymentKind::Bolt11 { hash, preimage, secret, counterparty_skimmed_fee_msat: None }
			} else {
				PaymentKind::Spontaneous { hash, preimage }
			}
		};

		// Only pending inbound BOLT11 records use the historical gross encoding.
		// Completed amounts already exclude the fee and must not be adjusted again.
		if direction == PaymentDirection::Inbound && status == PaymentStatus::Pending {
			if let (
				Some(amount),
				PaymentKind::Bolt11 { counterparty_skimmed_fee_msat: Some(fee), .. },
			) = (amount_msat, &kind)
			{
				amount_msat = Some(amount.saturating_sub(*fee));
			}
		}

		Ok(PaymentDetails {
			id,
			kind,
			amount_msat,
			fee_paid_msat,
			direction,
			status,
			latest_update_timestamp,
		})
	}
}

impl StorableObjectId for PaymentId {
	fn encode_to_hex_str(&self) -> String {
		hex_utils::to_string(&self.0)
	}

	fn decode_from_hex_str(s: &str) -> Option<Self> {
		hex_utils::to_vec(s)?.try_into().ok().map(PaymentId)
	}
}
impl StorableObject for PaymentDetails {
	type Id = PaymentId;

	fn id(&self) -> Self::Id {
		self.id
	}
}

impl UpdatableObject for PaymentDetails {
	type Update = PaymentDetailsUpdate;

	fn update(&mut self, update: Self::Update) -> bool {
		debug_assert_eq!(
			self.id, update.id,
			"We should only ever override payment data for the same payment id"
		);

		let mut updated = false;

		macro_rules! update_if_necessary {
			($val:expr, $update:expr) => {
				if $val != $update {
					$val = $update;
					updated = true;
				}
			};
		}

		if let Some(hash_opt) = update.hash {
			match self.kind {
				PaymentKind::Bolt12Offer { ref mut hash, .. } => {
					debug_assert!(
						hash.is_none() || *hash == hash_opt,
						"We should never change a payment hash after being initially set"
					);
					update_if_necessary!(*hash, hash_opt);
				},
				PaymentKind::Bolt12Refund { ref mut hash, .. } => {
					debug_assert!(
						hash.is_none() || *hash == hash_opt,
						"We should never change a payment hash after being initially set"
					);
					update_if_necessary!(*hash, hash_opt);
				},
				_ => {
					// We can omit updating the hash for BOLT11 payments as the payment hash
					// will always be known from the beginning.
				},
			}
		}
		if let Some(preimage_opt) = update.preimage {
			match self.kind {
				PaymentKind::Bolt11 { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				PaymentKind::Bolt12Offer { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				PaymentKind::Bolt12Refund { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				PaymentKind::Spontaneous { ref mut preimage, .. } => {
					update_if_necessary!(*preimage, preimage_opt)
				},
				_ => {},
			}
		}

		if let Some(secret_opt) = update.secret {
			match self.kind {
				PaymentKind::Bolt11 { ref mut secret, .. } => {
					update_if_necessary!(*secret, secret_opt)
				},
				PaymentKind::Bolt12Offer { ref mut secret, .. } => {
					update_if_necessary!(*secret, secret_opt)
				},
				PaymentKind::Bolt12Refund { ref mut secret, .. } => {
					update_if_necessary!(*secret, secret_opt)
				},
				_ => {},
			}
		}

		if let Some(amount_opt) = update.amount_msat {
			update_if_necessary!(self.amount_msat, amount_opt);
		}

		if let Some(fee_paid_msat_opt) = update.fee_paid_msat {
			update_if_necessary!(self.fee_paid_msat, fee_paid_msat_opt);
		}

		if let Some(skimmed_fee_msat) = update.counterparty_skimmed_fee_msat {
			match self.kind {
				PaymentKind::Bolt11 { ref mut counterparty_skimmed_fee_msat, .. }
				| PaymentKind::Bolt12Offer { ref mut counterparty_skimmed_fee_msat, .. } => {
					update_if_necessary!(*counterparty_skimmed_fee_msat, skimmed_fee_msat);
				},
				_ => debug_assert!(
					false,
					"We should only override counterparty_skimmed_fee_msat for invoice payments"
				),
			}
		}

		if let Some(status) = update.status {
			update_if_necessary!(self.status, status);
		}

		if let Some(confirmation_status) = update.confirmation_status {
			match self.kind {
				PaymentKind::Onchain { ref mut status, .. } => {
					update_if_necessary!(*status, confirmation_status);
				},
				_ => {},
			}
		}

		if let Some(tx_id) = update.txid {
			match self.kind {
				PaymentKind::Onchain { ref mut txid, .. } => {
					update_if_necessary!(*txid, tx_id);
				},
				_ => {},
			}
		}

		if let Some(tx_type_update) = update.tx_type {
			match self.kind {
				PaymentKind::Onchain { ref mut tx_type, .. } => {
					if tx_type.is_none() || tx_type_update.is_some() {
						update_if_necessary!(*tx_type, tx_type_update);
					}
				},
				_ => {},
			}
		}

		if updated {
			self.latest_update_timestamp = SystemTime::now()
				.duration_since(UNIX_EPOCH)
				.unwrap_or(Duration::from_secs(0))
				.as_secs();
		}

		updated
	}

	fn to_update(&self) -> Self::Update {
		self.into()
	}
}

/// Represents the direction of a payment.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum PaymentDirection {
	/// The payment is inbound.
	Inbound,
	/// The payment is outbound.
	Outbound,
}

impl_writeable_tlv_based_enum!(PaymentDirection,
	(0, Inbound) => {},
	(1, Outbound) => {}
);

/// Represents the current status of a payment.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum PaymentStatus {
	/// The payment is still pending.
	Pending,
	/// The payment succeeded.
	Succeeded,
	/// The payment failed.
	Failed,
}

impl_writeable_tlv_based_enum!(PaymentStatus,
	(0, Pending) => {},
	(2, Succeeded) => {},
	(4, Failed) => {}
);

/// A channel referenced by a [`TransactionType`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct Channel {
	/// The `node_id` of the channel counterparty.
	pub counterparty_node_id: PublicKey,
	/// The ID of the channel.
	pub channel_id: ChannelId,
}

impl_writeable_tlv_based!(Channel, {
	(0, counterparty_node_id, required),
	(2, channel_id, required),
});

/// The classification of a [`PaymentKind::Onchain`] transaction: what the channels of this node
/// that took part in it make the transaction out to be.
///
/// Lists the channels involved; a transaction's amount and fee are tracked on the
/// [`PaymentDetails`] itself.
///
/// The classification is written onto the payment when the transaction is observed, and what it
/// is derived from is kept only for a bounded time after the channels that produced the
/// transaction have resolved. The node therefore stops being able to classify transactions of
/// channels it settled long ago: such a transaction, met for the first time after that point, is
/// reported as [`PaymentKind::Onchain`] with no `tx_type` at all. A payment already classified
/// keeps its classification — expiry never takes a label back, it only leaves a later one
/// unwritten.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum TransactionType {
	/// A funding transaction establishing one or more new channels.
	Funding {
		/// The channels being funded.
		channels: Vec<Channel>,
	},
	/// A transaction cooperatively closing a channel.
	CooperativeClose {
		/// The `node_id` of the channel counterparty.
		counterparty_node_id: PublicKey,
		/// The ID of the channel being closed.
		channel_id: ChannelId,
	},
	/// A transaction force-closing a channel.
	UnilateralClose {
		/// The `node_id` of the channel counterparty.
		counterparty_node_id: PublicKey,
		/// The ID of the channel being force-closed.
		channel_id: ChannelId,
	},
	/// An anchor transaction CPFP fee-bumping a closing transaction.
	AnchorBump {
		/// The `node_id` of the channel counterparty.
		counterparty_node_id: PublicKey,
		/// The ID of the channel whose closing transaction is being fee-bumped.
		channel_id: ChannelId,
	},
	/// A transaction resolving an output spendable by both us and our counterparty.
	Claim {
		/// The `node_id` of the channel counterparty.
		counterparty_node_id: PublicKey,
		/// The ID of the channel from which outputs are being claimed.
		channel_id: ChannelId,
	},
	/// A transaction sweeping spendable outputs to the on-chain wallet.
	Sweep {
		/// The channels from which outputs are being swept, if known.
		channels: Vec<Channel>,
	},
	/// An interactively-negotiated funding transaction: a splice, or (once supported) a V2
	/// dual-funded channel open.
	InteractiveFunding {
		/// The channels participating in the negotiation.
		channels: Vec<Channel>,
	},
	/// A transaction settling a payjoin, i.e., one to which both we and our counterparty
	/// contributed inputs.
	Payjoin,
}

impl_writeable_tlv_based_enum_upgradable!(TransactionType,
	(0, Funding) => {
		(0, channels, optional_vec),
	},
	(2, CooperativeClose) => {
		(0, counterparty_node_id, required),
		(2, channel_id, required),
	},
	(4, UnilateralClose) => {
		(0, counterparty_node_id, required),
		(2, channel_id, required),
	},
	(6, AnchorBump) => {
		(0, counterparty_node_id, required),
		(2, channel_id, required),
	},
	(8, Claim) => {
		(0, counterparty_node_id, required),
		(2, channel_id, required),
	},
	(10, Sweep) => {
		(0, channels, optional_vec),
	},
	(12, InteractiveFunding) => {
		(0, channels, optional_vec),
	},
	(14, Payjoin) => {}
);

/// Represents the kind of a payment.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum PaymentKind {
	/// An on-chain payment.
	///
	/// Payments of this kind will be considered pending until the respective transaction has
	/// reached [`ANTI_REORG_DELAY`] confirmations on-chain.
	///
	/// [`ANTI_REORG_DELAY`]: lightning::chain::channelmonitor::ANTI_REORG_DELAY
	Onchain {
		/// The transaction identifier of this payment.
		txid: Txid,
		/// The confirmation status of this payment.
		status: ConfirmationStatus,
		/// The classification of this transaction, if known.
		///
		/// `None` for plain on-chain sends, for records written by versions of LDK Node that
		/// predate on-chain transaction classification, for transactions of channels opened
		/// before this node began recording what its channels' transactions are, for a
		/// transaction whose channel's report of it could not be recorded, for a transaction of a
		/// channel that resolved long enough ago for what would classify it to have expired, and
		/// for a transaction classified by a newer version of LDK Node using a type this version
		/// doesn't recognize; see [`TransactionType`].
		tx_type: Option<TransactionType>,
	},
	/// A [BOLT 11] payment.
	///
	/// [BOLT 11]: https://github.com/lightning/bolts/blob/master/11-payment-encoding.md
	Bolt11 {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: PaymentHash,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
		/// The secret used by the payment.
		secret: Option<PaymentSecret>,
		/// The value, in thousandths of a satoshi, that was deducted from this payment as an extra
		/// fee taken by our channel counterparty.
		///
		/// Will only ever be `Some` for inbound payments received via an [bLIP-52 / LSPS 2]
		/// just-in-time channel, and only after the payment is observed; `None` otherwise.
		///
		/// [bLIP-52 / LSPS 2]: https://github.com/lightning/blips/blob/master/blip-0052.md
		counterparty_skimmed_fee_msat: Option<u64>,
	},
	/// A [BOLT 12] 'offer' payment, i.e., a payment for an [`Offer`].
	///
	/// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
	/// [`Offer`]: crate::lightning::offers::offer::Offer
	Bolt12Offer {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: Option<PaymentHash>,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
		/// The secret used by the payment.
		secret: Option<PaymentSecret>,
		/// The value, in thousandths of a satoshi, that was deducted from this payment as an extra
		/// fee taken by our channel counterparty.
		///
		/// Will only ever be `Some` for inbound payments received via an [bLIP-52 / LSPS 2]
		/// just-in-time channel, and only after the payment is observed; `None` otherwise.
		///
		/// This will always be `None` for payments serialized by versions that did not record
		/// BOLT12 LSPS2 fees.
		///
		/// [bLIP-52 / LSPS 2]: https://github.com/lightning/blips/blob/master/blip-0052.md
		counterparty_skimmed_fee_msat: Option<u64>,
		/// The ID of the offer this payment is for.
		offer_id: OfferId,
		/// The payer note for the payment.
		///
		/// Truncated to [`PAYER_NOTE_LIMIT`] characters.
		///
		/// This will always be `None` for payments serialized with version `v0.3.0`.
		///
		/// [`PAYER_NOTE_LIMIT`]: lightning::offers::invoice_request::PAYER_NOTE_LIMIT
		payer_note: Option<UntrustedString>,
		/// The quantity of an item requested in the offer.
		///
		/// This will always be `None` for payments serialized with version `v0.3.0`.
		quantity: Option<u64>,
	},
	/// A [BOLT 12] 'refund' payment, i.e., a payment for a [`Refund`].
	///
	/// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
	/// [`Refund`]: lightning::offers::refund::Refund
	// TODO: Start setting `payer_note` and `quantity` for inbound refund payments again once
	// LDK v0.4 exposes refund context via `PaymentClaimable`.
	// See https://github.com/lightningdevkit/ldk-node/issues/1023.
	Bolt12Refund {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: Option<PaymentHash>,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
		/// The secret used by the payment.
		secret: Option<PaymentSecret>,
		/// The payer note for the refund payment.
		///
		/// Currently only set for outbound refund payments.
		///
		/// This will always be `None` for payments serialized with version `v0.3.0`.
		payer_note: Option<UntrustedString>,
		/// The quantity of an item that the refund is for.
		///
		/// Currently only set for outbound refund payments.
		///
		/// This will always be `None` for payments serialized with version `v0.3.0`.
		quantity: Option<u64>,
	},
	/// A spontaneous ("keysend") payment.
	Spontaneous {
		/// The payment hash, i.e., the hash of the `preimage`.
		hash: PaymentHash,
		/// The pre-image used by the payment.
		preimage: Option<PaymentPreimage>,
	},
}

impl PaymentKind {
	pub(crate) fn is_lightning_payment(&self) -> bool {
		match self {
			Self::Onchain { .. } => false,
			Self::Bolt11 { .. }
			| Self::Bolt12Offer { .. }
			| Self::Bolt12Refund { .. }
			| Self::Spontaneous { .. } => true,
		}
	}
}

impl_writeable_tlv_based_enum!(PaymentKind,
	(0, Onchain) => {
		(0, txid, required),
		(1, tx_type, upgradable_option),
		(2, status, required),
	},
	(2, Bolt11) => {
		(0, hash, required),
		(1, counterparty_skimmed_fee_msat, option),
		(2, preimage, option),
		(4, secret, option),
	},
	(4, Bolt11) => {
		(0, hash, required),
		(1, counterparty_skimmed_fee_msat, option),
		(2, preimage, option),
		(4, secret, option),
		(6, _legacy_lsps2_parameters, (legacy, LSPS2Parameters,
			|_| Ok(()),
			|_: &PaymentKind| None::<Option<LSPS2Parameters>>
		)),
	},
	(6, Bolt12Offer) => {
		(0, hash, option),
		(1, payer_note, option),
		(2, preimage, option),
		(3, quantity, option),
		(4, secret, option),
		(5, counterparty_skimmed_fee_msat, option),
		(6, offer_id, required),
	},
	(8, Spontaneous) => {
		(0, hash, required),
		(2, preimage, option),
	},
	(10, Bolt12Refund) => {
		(0, hash, option),
		(1, payer_note, option),
		(2, preimage, option),
		(3, quantity, option),
		(4, secret, option),
	}
);

/// Represents the confirmation status of a transaction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum ConfirmationStatus {
	/// The transaction is confirmed in the best chain.
	Confirmed {
		/// The hash of the block in which the transaction was confirmed.
		block_hash: BlockHash,
		/// The height under which the block was confirmed.
		height: u32,
		/// The timestamp, in seconds since start of the UNIX epoch, when this entry was last updated.
		timestamp: u64,
	},
	/// The transaction is unconfirmed.
	Unconfirmed,
}

impl_writeable_tlv_based_enum!(ConfirmationStatus,
	(0, Confirmed) => {
		(0, block_hash, required),
		(2, height, required),
		(4, timestamp, required),
	},
	(2, Unconfirmed) => {},
);

/// Limits applying to how much fee we allow an LSP to deduct from the payment amount.
///
/// See [`LdkChannelConfig::accept_underpaying_htlcs`] for more information.
///
/// [`LdkChannelConfig::accept_underpaying_htlcs`]: lightning::util::config::ChannelConfig::accept_underpaying_htlcs
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct LSPS2Parameters {
	/// The maximal total amount we allow any configured LSP withhold from us when forwarding the
	/// payment.
	pub max_total_opening_fee_msat: Option<u64>,
	/// The maximal proportional fee, in parts-per-million millisatoshi, we allow any configured
	/// LSP withhold from us when forwarding the payment.
	pub max_proportional_opening_fee_ppm_msat: Option<u64>,
	/// The minimum opening fee, in millisatoshi, from the selected LSP offer. For variable-amount
	/// payments, the allowed fee is the greater of this minimum and the proportional fee.
	pub min_opening_fee_msat: u64,
}

impl_writeable_tlv_based!(LSPS2Parameters, {
	(0, max_total_opening_fee_msat, option),
	(2, max_proportional_opening_fee_ppm_msat, option),
	(3, min_opening_fee_msat, (default_value, 0)),
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaymentDetailsUpdate {
	pub id: PaymentId,
	pub hash: Option<Option<PaymentHash>>,
	pub preimage: Option<Option<PaymentPreimage>>,
	pub secret: Option<Option<PaymentSecret>>,
	pub amount_msat: Option<Option<u64>>,
	pub fee_paid_msat: Option<Option<u64>>,
	pub counterparty_skimmed_fee_msat: Option<Option<u64>>,
	pub direction: Option<PaymentDirection>,
	pub status: Option<PaymentStatus>,
	pub confirmation_status: Option<ConfirmationStatus>,
	pub txid: Option<Txid>,
	pub tx_type: Option<Option<TransactionType>>,
}

impl PaymentDetailsUpdate {
	pub fn new(id: PaymentId) -> Self {
		Self {
			id,
			hash: None,
			preimage: None,
			secret: None,
			amount_msat: None,
			fee_paid_msat: None,
			counterparty_skimmed_fee_msat: None,
			direction: None,
			status: None,
			confirmation_status: None,
			txid: None,
			tx_type: None,
		}
	}
}

impl From<&PaymentDetails> for PaymentDetailsUpdate {
	fn from(value: &PaymentDetails) -> Self {
		let (hash, preimage, secret) = match value.kind {
			PaymentKind::Bolt11 { hash, preimage, secret, .. } => (Some(hash), preimage, secret),
			PaymentKind::Bolt12Offer { hash, preimage, secret, .. } => (hash, preimage, secret),
			PaymentKind::Bolt12Refund { hash, preimage, secret, .. } => (hash, preimage, secret),
			PaymentKind::Spontaneous { hash, preimage, .. } => (Some(hash), preimage, None),
			_ => (None, None, None),
		};

		let (confirmation_status, txid, tx_type) = match &value.kind {
			PaymentKind::Onchain { status, txid, tx_type } => {
				(Some(*status), Some(*txid), Some(tx_type.clone()))
			},
			_ => (None, None, None),
		};

		let counterparty_skimmed_fee_msat = match value.kind {
			PaymentKind::Bolt11 { counterparty_skimmed_fee_msat, .. }
			| PaymentKind::Bolt12Offer { counterparty_skimmed_fee_msat, .. } => {
				Some(counterparty_skimmed_fee_msat)
			},
			_ => None,
		};

		Self {
			id: value.id,
			hash: Some(hash),
			preimage: Some(preimage),
			secret: Some(secret),
			amount_msat: Some(value.amount_msat),
			fee_paid_msat: Some(value.fee_paid_msat),
			counterparty_skimmed_fee_msat,
			direction: Some(value.direction),
			status: Some(value.status),
			confirmation_status,
			txid,
			tx_type,
		}
	}
}

impl StorableObjectUpdate<PaymentDetails> for PaymentDetailsUpdate {
	fn id(&self) -> <PaymentDetails as StorableObject>::Id {
		self.id
	}
}

#[cfg(test)]
mod tests {
	use lightning::util::ser::{Readable, Writeable};

	use super::*;

	#[test]
	fn v0_7_pending_bolt11_amounts_roundtrip_as_net() {
		use ldk_node_070::lightning::util::ser::Writeable as OldWriteable;
		use ldk_node_070::payment::{
			LSPFeeLimits as OldFeeLimits, PaymentDetails as OldDetails,
			PaymentDirection as OldDirection, PaymentKind as OldKind, PaymentStatus as OldStatus,
		};

		for (status, amount, fee, expected, persisted) in [
			(OldStatus::Pending, Some(100_000), Some(1_000), Some(99_000), Some(100_000)),
			(OldStatus::Pending, Some(100_000), Some(100_000), Some(0), Some(100_000)),
			(OldStatus::Pending, Some(100_000), Some(150_000), Some(0), Some(150_000)),
			(OldStatus::Pending, Some(100_000), None, Some(100_000), Some(100_000)),
			(OldStatus::Pending, None, Some(1_000), None, None),
			(OldStatus::Succeeded, Some(99_000), Some(1_000), Some(99_000), Some(99_000)),
			(OldStatus::Failed, Some(100_000), Some(1_000), Some(100_000), Some(100_000)),
		] {
			let old = OldDetails {
				id: ldk_node_070::lightning::ln::channelmanager::PaymentId([42; 32]),
				kind: OldKind::Bolt11Jit {
					hash: ldk_node_070::lightning_types::payment::PaymentHash([42; 32]),
					preimage: None,
					secret: None,
					counterparty_skimmed_fee_msat: fee,
					lsp_fee_limits: OldFeeLimits {
						max_total_opening_fee_msat: Some(fee.unwrap_or(1_000)),
						max_proportional_opening_fee_ppm_msat: None,
					},
				},
				amount_msat: amount,
				fee_paid_msat: None,
				direction: OldDirection::Inbound,
				status,
				latest_update_timestamp: 1,
			};
			let mut payment = PaymentDetails::read(&mut OldWriteable::encode(&old).as_slice())
				.expect("legacy payments with excessive fees must remain readable");
			assert_eq!(
				payment.amount_msat, expected,
				"v0.7 pending JIT amounts must exclude the fee"
			);
			for _ in 0..3 {
				let encoded = payment.encode();
				let raw = <OldDetails as ldk_node_070::lightning::util::ser::Readable>::read(
					&mut encoded.as_slice(),
				)
				.unwrap();
				assert_eq!(
					raw.amount_msat, persisted,
					"the persisted amount must retain its historical meaning"
				);
				let decoded = PaymentDetails::read(&mut encoded.as_slice()).unwrap();
				assert_eq!(decoded, payment, "restarting must not deduct the fee again");
				payment = decoded;
			}
		}
	}

	#[test]
	fn pending_bolt11_amount_overflow_remains_writable() {
		let mut payment = PaymentDetails::new(
			PaymentId([42; 32]),
			PaymentKind::Bolt11 {
				hash: PaymentHash([42; 32]),
				preimage: None,
				secret: None,
				counterparty_skimmed_fee_msat: Some(u64::MAX - 50),
			},
			Some(100),
			None,
			PaymentDirection::Inbound,
			PaymentStatus::Pending,
		);
		let mut encoded = Vec::new();
		assert!(payment.write(&mut encoded).is_ok(), "excessive fees must not prevent persistence");
		let decoded = PaymentDetails::read(&mut encoded.as_slice()).unwrap();
		payment.amount_msat = Some(50);
		assert_eq!(decoded, payment);
		assert_eq!(PaymentDetails::read(&mut decoded.encode().as_slice()).unwrap(), decoded);
	}

	/// We refactored `PaymentDetails` to hold a payment id and moved some required fields into
	/// `PaymentKind`. Here, we keep the old layout available in order test de/ser compatibility.
	#[derive(Clone, Debug, PartialEq, Eq)]
	struct OldPaymentDetails {
		pub hash: PaymentHash,
		pub preimage: Option<PaymentPreimage>,
		pub secret: Option<PaymentSecret>,
		pub amount_msat: Option<u64>,
		pub direction: PaymentDirection,
		pub status: PaymentStatus,
	}

	impl_writeable_tlv_based!(OldPaymentDetails, {
		(0, hash, required),
		(2, preimage, required),
		(4, secret, required),
		(6, amount_msat, required),
		(8, direction, required),
		(10, status, required)
	});

	#[test]
	fn old_payment_details_deser_compat() {
		// We refactored `PaymentDetails` to hold a payment id and moved some required fields into
		// `PaymentKind`. Here, we test compatibility with the old layout.
		let hash = PaymentHash([42u8; 32]);
		let preimage = Some(PaymentPreimage([43u8; 32]));
		let secret = Some(PaymentSecret([44u8; 32]));
		let amount_msat = Some(45_000_000);

		// Test `Bolt11` de/ser
		{
			let old_bolt11_payment = OldPaymentDetails {
				hash,
				preimage,
				secret,
				amount_msat,
				direction: PaymentDirection::Inbound,
				status: PaymentStatus::Pending,
			};

			let old_bolt11_encoded = old_bolt11_payment.encode();
			assert_eq!(
				old_bolt11_payment,
				OldPaymentDetails::read(&mut &*old_bolt11_encoded.clone()).unwrap()
			);

			let bolt11_decoded = PaymentDetails::read(&mut &*old_bolt11_encoded).unwrap();
			let bolt11_reencoded = bolt11_decoded.encode();
			assert_eq!(bolt11_decoded, PaymentDetails::read(&mut &*bolt11_reencoded).unwrap());

			match bolt11_decoded.kind {
				PaymentKind::Bolt11 {
					hash: h,
					preimage: p,
					secret: s,
					counterparty_skimmed_fee_msat: c,
				} => {
					assert_eq!(hash, h);
					assert_eq!(preimage, p);
					assert_eq!(secret, s);
					assert_eq!(None, c);
				},
				_ => {
					panic!("Unexpected kind!");
				},
			}
		}

		// Test `Spontaneous` de/ser
		{
			let old_spontaneous_payment = OldPaymentDetails {
				hash,
				preimage,
				secret: None,
				amount_msat,
				direction: PaymentDirection::Inbound,
				status: PaymentStatus::Pending,
			};

			let old_spontaneous_encoded = old_spontaneous_payment.encode();
			assert_eq!(
				old_spontaneous_payment,
				OldPaymentDetails::read(&mut &*old_spontaneous_encoded.clone()).unwrap()
			);

			let spontaneous_decoded = PaymentDetails::read(&mut &*old_spontaneous_encoded).unwrap();
			let spontaneous_reencoded = spontaneous_decoded.encode();
			assert_eq!(
				spontaneous_decoded,
				PaymentDetails::read(&mut &*spontaneous_reencoded).unwrap()
			);

			match spontaneous_decoded.kind {
				PaymentKind::Spontaneous { hash: h, preimage: p } => {
					assert_eq!(hash, h);
					assert_eq!(preimage, p);
				},
				_ => {
					panic!("Unexpected kind!");
				},
			}
		}
	}

	#[derive(Clone, Debug, PartialEq, Eq)]
	struct OldOnchainKind {
		txid: Txid,
		status: ConfirmationStatus,
	}

	impl_writeable_tlv_based!(OldOnchainKind, {
		(0, txid, required),
		(2, status, required),
	});

	#[test]
	fn onchain_tx_type_deser_compat() {
		use std::str::FromStr;

		use bitcoin::hashes::Hash;

		let txid = Txid::from_byte_array([7u8; 32]);
		let status = ConfirmationStatus::Unconfirmed;

		// An `Onchain` record written before `tx_type` existed (only txid + status) must read back
		// with `tx_type: None`.
		let old = OldOnchainKind { txid, status };
		let mut on_disk = Vec::new();
		0u8.write(&mut on_disk).unwrap(); // the `Onchain` enum discriminant
		on_disk.extend_from_slice(&old.encode());
		match PaymentKind::read(&mut &*on_disk).unwrap() {
			PaymentKind::Onchain { txid: t, status: s, tx_type } => {
				assert_eq!(t, txid);
				assert_eq!(s, status);
				assert_eq!(tx_type, None);
			},
			other => panic!("Unexpected kind: {:?}", other),
		}

		// A populated `tx_type` round-trips.
		let kind = PaymentKind::Onchain {
			txid,
			status,
			tx_type: Some(TransactionType::InteractiveFunding {
				channels: vec![Channel {
					counterparty_node_id: PublicKey::from_str(
						"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
					)
					.unwrap(),
					channel_id: ChannelId([3u8; 32]),
				}],
			}),
		};
		assert_eq!(kind, PaymentKind::read(&mut &*kind.encode()).unwrap());
	}

	#[test]
	fn known_onchain_tx_type_survives_unknown_update() {
		use std::str::FromStr;

		use bitcoin::hashes::Hash;

		let txid = Txid::from_byte_array([8u8; 32]);
		let payment_id = PaymentId(txid.to_byte_array());
		let pubkey = PublicKey::from_str(
			"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
		)
		.unwrap();
		let tx_type = TransactionType::CooperativeClose {
			counterparty_node_id: pubkey,
			channel_id: ChannelId([4u8; 32]),
		};
		let mut classified = PaymentDetails::new(
			payment_id,
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Unconfirmed,
				tx_type: Some(tx_type.clone()),
			},
			Some(1_000),
			Some(100),
			PaymentDirection::Inbound,
			PaymentStatus::Pending,
		);
		let wallet_sync_update = PaymentDetails::new(
			payment_id,
			PaymentKind::Onchain {
				txid,
				status: ConfirmationStatus::Confirmed {
					block_hash: BlockHash::from_byte_array([9u8; 32]),
					height: 42,
					timestamp: 123,
				},
				tx_type: None,
			},
			Some(1_000),
			Some(100),
			PaymentDirection::Inbound,
			PaymentStatus::Pending,
		);

		assert!(classified.update(PaymentDetailsUpdate::from(&wallet_sync_update)));
		match classified.kind {
			PaymentKind::Onchain { status, tx_type: Some(updated_tx_type), .. } => {
				assert!(matches!(status, ConfirmationStatus::Confirmed { height: 42, .. }));
				assert_eq!(updated_tx_type, tx_type);
			},
			other => panic!("Unexpected payment kind: {:?}", other),
		}
	}

	#[test]
	fn inbound_bolt12_offer_payments_can_be_failed() {
		let payment_id = PaymentId([41; 32]);
		let hash = PaymentHash([42; 32]);
		let mut payment = PaymentDetails::new(
			payment_id,
			PaymentKind::Bolt12Offer {
				hash: Some(hash),
				preimage: None,
				secret: None,
				counterparty_skimmed_fee_msat: None,
				offer_id: OfferId([43; 32]),
				payer_note: None,
				quantity: None,
			},
			Some(100_000),
			None,
			PaymentDirection::Inbound,
			PaymentStatus::Pending,
		);

		payment.update(PaymentDetailsUpdate {
			hash: Some(Some(hash)),
			status: Some(PaymentStatus::Failed),
			..PaymentDetailsUpdate::new(payment_id)
		});

		assert_eq!(payment.status, PaymentStatus::Failed);
	}

	#[test]
	fn inbound_bolt12_refunds_can_be_failed() {
		let payment_id = PaymentId([41; 32]);
		let hash = PaymentHash([42; 32]);
		let mut payment = PaymentDetails::new(
			payment_id,
			PaymentKind::Bolt12Refund {
				hash: Some(hash),
				preimage: None,
				secret: None,
				payer_note: None,
				quantity: None,
			},
			Some(100_000),
			None,
			PaymentDirection::Inbound,
			PaymentStatus::Pending,
		);

		payment.update(PaymentDetailsUpdate {
			hash: Some(Some(hash)),
			status: Some(PaymentStatus::Failed),
			..PaymentDetailsUpdate::new(payment_id)
		});

		assert_eq!(payment.status, PaymentStatus::Failed);
	}

	#[test]
	fn bolt12_offer_records_counterparty_skimmed_fee() {
		let payment_id = PaymentId([41; 32]);
		let mut payment = PaymentDetails::new(
			payment_id,
			PaymentKind::Bolt12Offer {
				hash: Some(PaymentHash([42; 32])),
				preimage: None,
				secret: None,
				counterparty_skimmed_fee_msat: None,
				offer_id: OfferId([43; 32]),
				payer_note: None,
				quantity: None,
			},
			Some(100_000),
			None,
			PaymentDirection::Inbound,
			PaymentStatus::Pending,
		);

		assert!(payment.update(PaymentDetailsUpdate {
			counterparty_skimmed_fee_msat: Some(Some(1_000)),
			..PaymentDetailsUpdate::new(payment_id)
		}));
		assert!(matches!(
			payment.kind,
			PaymentKind::Bolt12Offer { counterparty_skimmed_fee_msat: Some(1_000), .. }
		));
		let encoded = payment.encode();
		assert_eq!(payment, PaymentDetails::read(&mut &*encoded).unwrap());
	}

	#[derive(Clone, Debug, PartialEq, Eq)]
	struct LegacyLSPS2Parameters {
		max_total_opening_fee_msat: Option<u64>,
		max_proportional_opening_fee_ppm_msat: Option<u64>,
	}

	impl_writeable_tlv_based!(LegacyLSPS2Parameters, {
		(0, max_total_opening_fee_msat, option),
		(2, max_proportional_opening_fee_ppm_msat, option),
	});

	#[derive(Clone, Debug, PartialEq, Eq)]
	struct LegacyBolt11JitKind {
		hash: PaymentHash,
		counterparty_skimmed_fee_msat: Option<u64>,
		preimage: Option<PaymentPreimage>,
		secret: Option<PaymentSecret>,
		lsp_fee_limits: LegacyLSPS2Parameters,
	}

	impl_writeable_tlv_based!(LegacyBolt11JitKind, {
		(0, hash, required),
		(1, counterparty_skimmed_fee_msat, option),
		(2, preimage, option),
		(4, secret, option),
		(6, lsp_fee_limits, required),
	});

	#[test]
	fn legacy_bolt11_jit_kind_decodes_as_bolt11() {
		let hash = PaymentHash([42u8; 32]);
		let preimage = Some(PaymentPreimage([43u8; 32]));
		let secret = Some(PaymentSecret([44u8; 32]));
		let counterparty_skimmed_fee_msat = Some(7_777u64);
		let lsp_fee_limits = LegacyLSPS2Parameters {
			max_total_opening_fee_msat: Some(46_000),
			max_proportional_opening_fee_ppm_msat: Some(47_000),
		};

		let legacy = LegacyBolt11JitKind {
			hash,
			counterparty_skimmed_fee_msat,
			preimage,
			secret,
			lsp_fee_limits,
		};
		let legacy_encoded = legacy.encode();
		assert_eq!(legacy, LegacyBolt11JitKind::read(&mut &*legacy_encoded.clone()).unwrap());

		let mut on_disk = Vec::with_capacity(legacy_encoded.len() + 1);
		4u8.write(&mut on_disk).unwrap();
		on_disk.extend_from_slice(&legacy_encoded);

		let decoded = PaymentKind::read(&mut &*on_disk).unwrap();

		match decoded {
			PaymentKind::Bolt11 {
				hash: h,
				preimage: p,
				secret: s,
				counterparty_skimmed_fee_msat: c,
			} => {
				assert_eq!(hash, h);
				assert_eq!(preimage, p);
				assert_eq!(secret, s);
				assert_eq!(counterparty_skimmed_fee_msat, c);
			},
			other => panic!("Expected Bolt11, got {:?}", other),
		}

		let reencoded = decoded.encode();
		assert_eq!(reencoded[0], 2);
		assert_eq!(decoded, PaymentKind::read(&mut &*reencoded).unwrap());
	}
}

#[cfg(test)]
mod bounded_cache_tests {
	use std::num::NonZeroUsize;
	use std::sync::Arc;

	use lightning::util::test_utils::TestLogger;

	use super::*;
	use crate::config::PAYMENT_CACHE_CAPACITY;
	use crate::data_store::{DataStore, DataStoreUpdateResult, KeepLeastRecentlyUsed};
	use crate::io::test_utils::InMemoryStore;
	use crate::io::{
		PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE, PAYMENT_INFO_PERSISTENCE_SECONDARY_NAMESPACE,
	};
	use crate::types::{DynStore, DynStoreWrapper};

	type BoundedPaymentStore = DataStore<PaymentDetails, Arc<TestLogger>, KeepLeastRecentlyUsed>;

	fn new_bounded_payment_store(capacity: usize) -> BoundedPaymentStore {
		let kv_store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		DataStore::new(
			Vec::new(),
			KeepLeastRecentlyUsed::new(NonZeroUsize::new(capacity).unwrap()),
			PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
			PAYMENT_INFO_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
			kv_store,
			Arc::new(TestLogger::new()),
		)
	}

	fn bolt11_payment(seed: u8) -> PaymentDetails {
		PaymentDetails::new(
			PaymentId([seed; 32]),
			PaymentKind::Bolt11 {
				hash: PaymentHash([seed; 32]),
				preimage: Some(PaymentPreimage([seed.wrapping_add(1); 32])),
				secret: Some(PaymentSecret([seed.wrapping_add(2); 32])),
				counterparty_skimmed_fee_msat: Some(seed as u64 * 7),
			},
			Some(seed as u64 * 1_000),
			Some(seed as u64 * 3),
			PaymentDirection::Outbound,
			PaymentStatus::Succeeded,
		)
	}

	#[tokio::test]
	async fn evicted_payments_survive_a_round_trip_through_the_store() {
		// A bounded store hands back objects it deserialized rather than ones it kept, so every
		// field a payment carries has to survive being written out and read back.
		let data_store = new_bounded_payment_store(2);

		let payments: Vec<PaymentDetails> = (1..=10u8).map(bolt11_payment).collect();
		for payment in &payments {
			data_store.insert(payment.clone()).await.unwrap();
		}
		assert_eq!(2, data_store.cached_len());

		for payment in &payments {
			assert_eq!(Some(payment.clone()), data_store.get(&payment.id).await.unwrap());
		}
	}

	#[tokio::test]
	async fn updating_an_evicted_payment_preserves_the_fields_it_omits() {
		// This is the failure mode a bounded cache invites: the wallet builds a partial
		// `PaymentDetails` from a transaction and merges it in, and a payment that happens to have
		// been evicted must not lose the fields only the merge target knows about.
		let data_store = new_bounded_payment_store(1);

		let mut stored = bolt11_payment(1);
		stored.fee_paid_msat = Some(4_242);
		data_store.insert(stored.clone()).await.unwrap();

		// Push it out of the cache.
		data_store.insert(bolt11_payment(2)).await.unwrap();

		let mut update = PaymentDetailsUpdate::new(stored.id);
		update.status = Some(PaymentStatus::Failed);
		assert_eq!(Ok(DataStoreUpdateResult::Updated), data_store.update(update).await);

		let updated = data_store.get(&stored.id).await.unwrap().unwrap();
		assert_eq!(PaymentStatus::Failed, updated.status);
		assert_eq!(Some(4_242), updated.fee_paid_msat);
		assert_eq!(stored.kind, updated.kind);
		assert_eq!(stored.amount_msat, updated.amount_msat);
	}

	#[tokio::test]
	async fn listing_covers_payments_the_cache_cannot_hold() {
		let data_store = new_bounded_payment_store(3);

		let payments: Vec<PaymentDetails> = (1..=60u8).map(bolt11_payment).collect();
		for payment in &payments {
			data_store.insert(payment.clone()).await.unwrap();
		}
		assert_eq!(3, data_store.cached_len());

		let mut listed = Vec::new();
		let mut page_token = None;
		loop {
			let page = data_store.list_page(page_token).await.unwrap();
			listed.extend(page.objects);
			match page.next_page_token {
				Some(token) => page_token = Some(token),
				None => break,
			}
		}

		let mut expected = payments;
		expected.reverse();
		assert_eq!(expected, listed);
		// Listing the whole history must not have displaced the cache.
		assert_eq!(3, data_store.cached_len());
	}

	#[tokio::test]
	async fn the_cache_stays_within_its_capacity() {
		let capacity = 16;
		let data_store = new_bounded_payment_store(capacity);

		for seed in 1..=200u8 {
			data_store.insert(bolt11_payment(seed)).await.unwrap();
			assert!(data_store.cached_len() <= capacity);
		}
		assert_eq!(capacity, data_store.cached_len());
	}

	#[test]
	fn payment_cache_capacity_is_sane() {
		// Small enough to bound memory at well under a megabyte, large enough to cover the recent
		// payments a node actually works with.
		assert!(PAYMENT_CACHE_CAPACITY.get() >= 100);
		assert!(PAYMENT_CACHE_CAPACITY.get() <= 10_000);
	}
}
