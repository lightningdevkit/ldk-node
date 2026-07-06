// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

// Importing these items ensures they are accessible in the uniffi bindings
// without introducing unused import warnings in lib.rs.
//
// Make sure to add any re-exported items that need to be used in uniffi below.

use std::collections::HashMap;
use std::convert::TryInto;
pub use std::num::NonZeroU64;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use bip39::Mnemonic as Bip39Mnemonic;
pub use bip39::WordCount;
use bitcoin::constants::ChainHash;
use bitcoin::hashes::sha256::Hash as Sha256;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::PublicKey;
pub use bitcoin::{Address, BlockHash, Network, OutPoint, ScriptBuf, Txid};
pub use lightning::chain::channelmonitor::BalanceSource;
pub use lightning::events::{ClosureReason, PaymentFailureReason};
use lightning::ln::channel_state::{
	ChannelShutdownState, CounterpartyForwardingInfo, InboundHTLCDetails, InboundHTLCStateDetails,
	OutboundHTLCDetails, OutboundHTLCStateDetails,
};
use lightning::ln::channelmanager::PaymentId;
use lightning::ln::msgs::DecodeError;
pub use lightning::ln::outbound_payment::Retry;
pub use lightning::ln::types::ChannelId;
use lightning::offers::invoice::Bolt12Invoice as LdkBolt12Invoice;
use lightning::offers::offer::{Amount as LdkAmount, Offer as LdkOffer};
pub use lightning::offers::offer::{OfferId, Quantity};
use lightning::offers::payer_proof::{
	PaidBolt12Invoice as LdkPaidBolt12Invoice, PayerProof as LdkPayerProof,
};
use lightning::offers::refund::Refund as LdkRefund;
use lightning::offers::static_invoice::StaticInvoice as LdkStaticInvoice;
use lightning::onion_message::dns_resolution::HumanReadableName as LdkHumanReadableName;
pub use lightning::routing::gossip::{NodeAlias, NodeId, RoutingFees};
pub use lightning::routing::router::RouteParametersConfig;
use lightning::util::persist::PageToken as LdkPageToken;
use lightning::util::ser::{Readable, Writeable, Writer};
use lightning_invoice::{Bolt11Invoice as LdkBolt11Invoice, Bolt11InvoiceDescriptionRef};
pub use lightning_invoice::{Description, SignedRawBolt11Invoice};
pub use lightning_liquidity::lsps0::ser::LSPSDateTime;
pub use lightning_liquidity::lsps1::msgs::{
	LSPS1ChannelInfo, LSPS1OrderId, LSPS1OrderParams, LSPS1PaymentState,
};
pub use lightning_liquidity::lsps5::service::LSPS5ServiceConfig;
use lightning_types::features::{
	Bolt11InvoiceFeatures as LdkBolt11InvoiceFeatures,
	Bolt12InvoiceFeatures as LdkBolt12InvoiceFeatures, ChannelFeatures as LdkChannelFeatures,
	ChannelTypeFeatures as LdkChannelTypeFeatures, InitFeatures as LdkInitFeatures,
	InvoiceRequestFeatures as LdkInvoiceRequestFeatures, NodeFeatures as LdkNodeFeatures,
	OfferFeatures as LdkOfferFeatures,
};
pub use lightning_types::payment::{PaymentHash, PaymentPreimage, PaymentSecret};
pub use lightning_types::string::UntrustedString;
#[cfg(feature = "storage-vss")]
use vss_client::headers::{
	VssHeaderProvider as VssClientHeaderProvider,
	VssHeaderProviderError as VssClientHeaderProviderError,
};

/// Errors around providing headers for each VSS request.
#[derive(Debug, uniffi::Error)]
pub enum VssHeaderProviderError {
	/// Invalid data was encountered.
	InvalidData {
		/// The error message.
		error: String,
	},
	/// An external request failed.
	RequestError {
		/// The error message.
		error: String,
	},
	/// Authorization was refused.
	AuthorizationError {
		/// The error message.
		error: String,
	},
	/// An application-level error occurred specific to the header provider functionality.
	InternalError {
		/// The error message.
		error: String,
	},
}

impl std::fmt::Display for VssHeaderProviderError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::InvalidData { error } => write!(f, "invalid data: {}", error),
			Self::RequestError { error } => {
				write!(f, "error performing external request: {}", error)
			},
			Self::AuthorizationError { error } => {
				write!(f, "authorization was refused: {}", error)
			},
			Self::InternalError { error } => write!(f, "internal error: {}", error),
		}
	}
}

impl std::error::Error for VssHeaderProviderError {}

#[cfg(feature = "storage-vss")]
impl From<VssHeaderProviderError> for VssClientHeaderProviderError {
	fn from(e: VssHeaderProviderError) -> Self {
		match e {
			VssHeaderProviderError::InvalidData { error } => {
				VssClientHeaderProviderError::InvalidData { error }
			},
			VssHeaderProviderError::RequestError { error } => {
				VssClientHeaderProviderError::RequestError { error }
			},
			VssHeaderProviderError::AuthorizationError { error } => {
				VssClientHeaderProviderError::AuthorizationError { error }
			},
			VssHeaderProviderError::InternalError { error } => {
				VssClientHeaderProviderError::InternalError { error }
			},
		}
	}
}

/// Defines a trait around how headers are provided for each VSS request.
#[async_trait::async_trait]
pub trait VssHeaderProvider: Send + Sync {
	/// Returns the HTTP headers to be used for a VSS request.
	async fn get_headers(
		&self, request: Vec<u8>,
	) -> Result<HashMap<String, String>, VssHeaderProviderError>;
}

/// An adapter that wraps the local [`VssHeaderProvider`] and implements the upstream
/// [`VssClientHeaderProvider`] trait.
#[cfg(feature = "storage-vss")]
pub(crate) struct VssHeaderProviderAdapter {
	inner: Arc<dyn VssHeaderProvider>,
}

#[cfg(feature = "storage-vss")]
impl VssHeaderProviderAdapter {
	pub(crate) fn new(inner: Arc<dyn VssHeaderProvider>) -> Self {
		Self { inner }
	}
}

#[cfg(feature = "storage-vss")]
#[async_trait::async_trait]
impl VssClientHeaderProvider for VssHeaderProviderAdapter {
	async fn get_headers(
		&self, request: &[u8],
	) -> Result<HashMap<String, String>, VssClientHeaderProviderError> {
		self.inner.get_headers(request.to_vec()).await.map_err(Into::into)
	}
}

use crate::builder::sanitize_alias;
pub use crate::config::default_config;
use crate::error::Error;
pub use crate::liquidity::LSPS1OrderStatus;
pub use crate::logger::{LogLevel, LogRecord, LogWriter};
use crate::payment::{ChannelPairForwardingStatsId, ForwardedPaymentId};
pub use crate::probing::ProbingConfig;
use crate::{hex_utils, SocketAddress, UserChannelId};

uniffi::custom_type!(PublicKey, String, {
	remote,
	try_lift: |val| {
		if let Ok(key) = PublicKey::from_str(&val) {
			return Ok(key);
		}

		Err(Error::InvalidPublicKey.into())
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(NodeId, String, {
	remote,
	try_lift: |val| {
		if let Ok(key) = NodeId::from_str(&val) {
			return Ok(key);
		}

		Err(Error::InvalidNodeId.into())
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(Address, String, {
	remote,
	try_lift: |val| {
		if let Ok(addr) = Address::from_str(&val) {
			return Ok(addr.assume_checked());
		}

		Err(Error::InvalidAddress.into())
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(ScriptBuf, String, {
	remote,
	try_lift: |val| {
		if let Ok(key) = ScriptBuf::from_hex(&val) {
			return Ok(key);
		}

		Err(Error::InvalidScriptPubKey.into())
	},
	lower: |obj| {
		obj.to_string()
	},
});

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum OfferAmount {
	Bitcoin { amount_msats: u64 },
	Currency { iso4217_code: String, amount: u64 },
}

impl From<LdkAmount> for OfferAmount {
	fn from(ldk_amount: LdkAmount) -> Self {
		match ldk_amount {
			LdkAmount::Bitcoin { amount_msats } => OfferAmount::Bitcoin { amount_msats },
			LdkAmount::Currency { iso4217_code, amount } => {
				OfferAmount::Currency { iso4217_code: iso4217_code.as_str().to_owned(), amount }
			},
		}
	}
}

uniffi::custom_type!(NonZeroU64, u64, {
	remote,
	try_lift: |val| {
		Ok(NonZeroU64::try_from(val)?)
	},
	lower: |obj| {
		obj.get()
	},
});

/// Quantity of items supported by an offer.
#[uniffi::remote(Enum)]
pub enum Quantity {
	/// Up to this many items, inclusive.
	Bounded(NonZeroU64),
	/// One or more items, without an upper bound.
	Unbounded,
	/// A single item, without an explicit quantity in the invoice request.
	One,
}

/// An `Offer` is a potentially long-lived proposal for payment of a good or service.
///
/// An offer is a precursor to an [`InvoiceRequest`]. A merchant publishes an offer from which a
/// customer may request an [`Bolt12Invoice`] for a specific quantity and using an amount sufficient
/// to cover that quantity (i.e., at least `quantity * amount`). See [`Offer::amount`].
///
/// Offers may be denominated in currency other than bitcoin but are ultimately paid using the
/// latter.
///
/// Through the use of [`BlindedMessagePath`]s, offers provide recipient privacy.
///
/// [`InvoiceRequest`]: lightning::offers::invoice_request::InvoiceRequest
/// [`Bolt12Invoice`]: lightning::offers::invoice::Bolt12Invoice
/// [`Offer`]: lightning::offers::Offer:amount
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Display, Eq)]
pub struct Offer {
	pub(crate) inner: LdkOffer,
}

#[uniffi::export]
impl Offer {
	/// The quantity of items supported by the offer.
	pub fn supported_quantity(&self) -> Quantity {
		self.inner.supported_quantity()
	}

	/// Features pertaining to the offer.
	pub fn offer_features(&self) -> Arc<OfferFeatures> {
		Arc::new(self.inner.offer_features().clone().into())
	}

	#[uniffi::constructor]
	pub fn from_str(offer_str: &str) -> Result<Self, Error> {
		offer_str.parse()
	}

	/// Returns the id of the offer.
	pub fn id(&self) -> OfferId {
		OfferId(self.inner.id().0)
	}

	/// Whether the offer has expired.
	pub fn is_expired(&self) -> bool {
		self.inner.is_expired()
	}

	/// A complete description of the purpose of the payment.
	///
	/// Intended to be displayed to the user but with the caveat that it has not been verified in any way.
	pub fn offer_description(&self) -> Option<String> {
		self.inner.description().map(|printable| printable.to_string())
	}

	/// The issuer of the offer, possibly beginning with `user@domain` or `domain`.
	///
	/// Intended to be displayed to the user but with the caveat that it has not been verified in any way.
	pub fn issuer(&self) -> Option<String> {
		self.inner.issuer().map(|printable| printable.to_string())
	}

	/// The minimum amount required for a successful payment of a single item.
	pub fn amount(&self) -> Option<OfferAmount> {
		self.inner.amount().map(|amount| amount.into())
	}

	/// Returns whether the given quantity is valid for the offer.
	pub fn is_valid_quantity(&self, quantity: u64) -> bool {
		self.inner.is_valid_quantity(quantity)
	}

	/// Returns whether a quantity is expected in an [`InvoiceRequest`] for the offer.
	///
	/// [`InvoiceRequest`]: lightning::offers::invoice_request::InvoiceRequest
	pub fn expects_quantity(&self) -> bool {
		self.inner.expects_quantity()
	}

	/// Returns whether the given network is supported by the offer.
	pub fn supports_network(&self, network: Network) -> bool {
		self.inner.supports_chain(network.chain_hash())
	}

	/// The networks that may be used when paying a requested invoice (e.g., bitcoin mainnet).
	///
	/// Payments must be denominated in units of the minimal lightning-payable unit (e.g., msats)
	/// for the selected network. Unrecognized chain hashes are omitted.
	/// See [`Self::chains`] for all chain hashes.
	pub fn networks(&self) -> Vec<Network> {
		self.inner.chains().into_iter().filter_map(Network::from_chain_hash).collect()
	}

	/// The chains that may be used when paying a requested invoice.
	pub fn chains(&self) -> Vec<ChainHash> {
		self.inner.chains()
	}

	/// Opaque bytes set by the originator.
	///
	/// Useful for authentication and validating fields since it is reflected in `invoice_request`
	/// messages along with all the other fields from the `offer`.
	pub fn metadata(&self) -> Option<Vec<u8>> {
		self.inner.metadata().cloned()
	}

	/// Seconds since the Unix epoch when an invoice should no longer be requested.
	///
	/// If `None`, the offer does not expire.
	pub fn absolute_expiry_seconds(&self) -> Option<u64> {
		self.inner.absolute_expiry().map(|duration| duration.as_secs())
	}

	/// The public key corresponding to the key used by the recipient to sign invoices.
	/// - If [`Offer::paths`] is empty, MUST be `Some` and contain the recipient's node id for
	///   sending an [`InvoiceRequest`].
	/// - If [`Offer::paths`] is not empty, MAY be `Some` and contain a transient id.
	/// - If `None`, the signing pubkey will be the final blinded node id from the
	///   [`BlindedMessagePath`] in [`Offer::paths`] used to send the [`InvoiceRequest`].
	///
	/// See also [`Bolt12Invoice::signing_pubkey`].
	///
	/// [`InvoiceRequest`]: lightning::offers::invoice_request::InvoiceRequest
	/// [`Bolt12Invoice::signing_pubkey`]: lightning::offers::invoice::Bolt12Invoice::signing_pubkey
	pub fn issuer_signing_pubkey(&self) -> Option<PublicKey> {
		self.inner.issuer_signing_pubkey()
	}
}

impl std::str::FromStr for Offer {
	type Err = Error;

	fn from_str(offer_str: &str) -> Result<Self, Self::Err> {
		offer_str
			.parse::<LdkOffer>()
			.map(|offer| Offer { inner: offer })
			.map_err(|_| Error::InvalidOffer)
	}
}

impl From<LdkOffer> for Offer {
	fn from(offer: LdkOffer) -> Self {
		Offer { inner: offer }
	}
}

impl Deref for Offer {
	type Target = LdkOffer;
	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl AsRef<LdkOffer> for Offer {
	fn as_ref(&self) -> &LdkOffer {
		self.deref()
	}
}

impl std::fmt::Display for Offer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.inner)
	}
}

/// A struct containing the two parts of a BIP 353 Human-Readable Name - the user and domain parts.
///
/// The `user` and `domain` parts combined cannot exceed 231 bytes in length;
/// each DNS label within them must be non-empty and no longer than 63 bytes.
///
/// If you intend to handle non-ASCII `user` or `domain` parts, you must handle [Homograph Attacks]
/// and do punycode en-/de-coding yourself. This struct will always handle only plain ASCII `user`
/// and `domain` parts.
///
/// This struct can also be used for LN-Address recipients.
///
/// [Homograph Attacks]: https://en.wikipedia.org/wiki/IDN_homograph_attack
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Display, Eq)]
pub struct HumanReadableName {
	pub(crate) inner: LdkHumanReadableName,
}

#[uniffi::export]
impl HumanReadableName {
	/// Constructs a new [`HumanReadableName`] from the standard encoding - `user`@`domain`.
	///
	/// If `user` includes the standard BIP 353 ₿ prefix it is automatically removed as required by
	/// BIP 353.
	#[uniffi::constructor]
	pub fn from_encoded(encoded: &str) -> Result<Self, Error> {
		let hrn = match LdkHumanReadableName::from_encoded(encoded) {
			Ok(hrn) => Ok(hrn),
			Err(_) => Err(Error::HrnParsingFailed),
		}?;

		Ok(Self { inner: hrn })
	}

	/// Gets the `user` part of this Human-Readable Name
	pub fn user(&self) -> String {
		self.inner.user().to_string()
	}

	/// Gets the `domain` part of this Human-Readable Name
	pub fn domain(&self) -> String {
		self.inner.domain().to_string()
	}
}

impl From<LdkHumanReadableName> for HumanReadableName {
	fn from(ldk_hrn: LdkHumanReadableName) -> Self {
		HumanReadableName { inner: ldk_hrn }
	}
}

impl From<HumanReadableName> for LdkHumanReadableName {
	fn from(wrapper: HumanReadableName) -> Self {
		wrapper.inner
	}
}

impl Deref for HumanReadableName {
	type Target = LdkHumanReadableName;
	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl AsRef<LdkHumanReadableName> for HumanReadableName {
	fn as_ref(&self) -> &LdkHumanReadableName {
		self.deref()
	}
}

impl std::fmt::Display for HumanReadableName {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.inner)
	}
}

/// A `Refund` is a request to send an [`Bolt12Invoice`] without a preceding [`Offer`].
///
/// Typically, after an invoice is paid, the recipient may publish a refund allowing the sender to
/// recoup their funds. A refund may be used more generally as an "offer for money", such as with a
/// bitcoin ATM.
///
/// [`Bolt12Invoice`]: lightning::offers::invoice::Bolt12Invoice
/// [`Offer`]: lightning::offers::offer::Offer
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Display, Eq)]
pub struct Refund {
	pub(crate) inner: LdkRefund,
}

#[uniffi::export]
impl Refund {
	/// Features pertaining to requesting an invoice for the refund.
	pub fn features(&self) -> Arc<InvoiceRequestFeatures> {
		Arc::new(self.inner.features().clone().into())
	}

	#[uniffi::constructor]
	pub fn from_str(refund_str: &str) -> Result<Self, Error> {
		refund_str.parse()
	}

	/// A complete description of the purpose of the refund.
	///
	/// Intended to be displayed to the user but with the caveat that it has not been verified in any way.
	pub fn refund_description(&self) -> String {
		self.inner.description().to_string()
	}

	/// Seconds since the Unix epoch when an invoice should no longer be sent.
	///
	/// If `None`, the refund does not expire.
	pub fn absolute_expiry_seconds(&self) -> Option<u64> {
		self.inner.absolute_expiry().map(|duration| duration.as_secs())
	}

	/// Whether the refund has expired.
	pub fn is_expired(&self) -> bool {
		self.inner.is_expired()
	}

	/// The issuer of the refund, possibly beginning with `user@domain` or `domain`.
	///
	/// Intended to be displayed to the user but with the caveat that it has not been verified in any way.
	pub fn issuer(&self) -> Option<String> {
		self.inner.issuer().map(|printable| printable.to_string())
	}

	/// An unpredictable series of bytes, typically containing information about the derivation of
	/// [`payer_signing_pubkey`].
	///
	/// [`payer_signing_pubkey`]: Self::payer_signing_pubkey
	pub fn payer_metadata(&self) -> Vec<u8> {
		self.inner.payer_metadata().to_vec()
	}

	/// The network that the refund is valid for.
	///
	/// Returns `None` if the chain hash is not recognized. See [`Self::chain`] for its hash.
	pub fn network(&self) -> Option<Network> {
		Network::try_from(self.inner.chain()).ok()
	}

	/// The chain that the refund is valid for.
	pub fn chain(&self) -> ChainHash {
		self.inner.chain()
	}

	/// The amount to refund in msats (i.e., the minimum lightning-payable unit for [`network`]).
	///
	/// [`network`]: Self::network
	pub fn amount_msats(&self) -> u64 {
		self.inner.amount_msats()
	}

	/// The quantity of an item that refund is for.
	pub fn quantity(&self) -> Option<u64> {
		self.inner.quantity()
	}

	/// A public node id to send to in the case where there are no [`paths`].
	///
	/// Otherwise, a possibly transient pubkey.
	///
	/// [`paths`]: lightning::offers::refund::Refund::paths
	pub fn payer_signing_pubkey(&self) -> PublicKey {
		self.inner.payer_signing_pubkey()
	}

	/// Payer provided note to include in the invoice.
	pub fn payer_note(&self) -> Option<String> {
		self.inner.payer_note().map(|printable| printable.to_string())
	}
}

impl std::str::FromStr for Refund {
	type Err = Error;

	fn from_str(refund_str: &str) -> Result<Self, Self::Err> {
		refund_str
			.parse::<LdkRefund>()
			.map(|refund| Refund { inner: refund })
			.map_err(|_| Error::InvalidRefund)
	}
}

impl From<LdkRefund> for Refund {
	fn from(refund: LdkRefund) -> Self {
		Refund { inner: refund }
	}
}

impl Deref for Refund {
	type Target = LdkRefund;
	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl AsRef<LdkRefund> for Refund {
	fn as_ref(&self) -> &LdkRefund {
		self.deref()
	}
}

impl std::fmt::Display for Refund {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.inner)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
pub struct Bolt12Invoice {
	pub(crate) inner: LdkBolt12Invoice,
}

#[uniffi::export]
impl Bolt12Invoice {
	/// Whether the invoice was created in response to an invoice request created from an offer.
	pub fn is_for_offer(&self) -> bool {
		self.inner.is_for_offer()
	}

	/// Whether the invoice was created in response to a refund.
	pub fn is_for_refund(&self) -> bool {
		self.inner.is_for_refund()
	}

	/// The 64-byte Schnorr signature over [`Self::signable_hash`], verified with [`Self::signing_pubkey`].
	pub fn signature(&self) -> Vec<u8> {
		self.inner.signature().as_ref().to_vec()
	}

	/// The quantity supported by the originating offer, or `None` for a refund invoice.
	pub fn supported_quantity(&self) -> Option<Quantity> {
		self.inner.supported_quantity()
	}

	/// Features of the originating offer, or `None` for a refund invoice.
	pub fn offer_features(&self) -> Option<Arc<OfferFeatures>> {
		self.inner.offer_features().map(|features| Arc::new(features.clone().into()))
	}

	/// Features pertaining to the originating invoice request or refund.
	pub fn invoice_request_features(&self) -> Arc<InvoiceRequestFeatures> {
		Arc::new(self.inner.invoice_request_features().clone().into())
	}

	/// Features pertaining to paying the invoice.
	pub fn invoice_features(&self) -> Arc<Bolt12InvoiceFeatures> {
		Arc::new(self.inner.invoice_features().clone().into())
	}

	#[uniffi::constructor]
	pub fn from_str(invoice_str: &str) -> Result<Self, Error> {
		invoice_str.parse()
	}

	/// Returns the originating offer's identifier, or `None` for a refund invoice.
	pub fn offer_id(&self) -> Option<OfferId> {
		self.inner.offer_id()
	}

	/// SHA256 hash of the payment preimage that will be given in return for paying the invoice.
	pub fn payment_hash(&self) -> PaymentHash {
		PaymentHash(self.inner.payment_hash().0)
	}

	/// The minimum amount required for a successful payment of the invoice.
	pub fn amount_msats(&self) -> u64 {
		self.inner.amount_msats()
	}

	/// The minimum amount required for a successful payment of a single item.
	///
	/// From [`Offer::amount`]; `None` if the invoice was created in response to a [`Refund`] or if
	/// the [`Offer`] did not set it.
	///
	/// [`Offer`]: lightning::offers::offer::Offer
	/// [`Offer::amount`]: lightning::offers::offer::Offer::amount
	/// [`Refund`]: lightning::offers::refund::Refund
	pub fn amount(&self) -> Option<OfferAmount> {
		self.inner.amount().map(|amount| amount.into())
	}

	/// A typically transient public key corresponding to the key used to sign the invoice.
	///
	/// If the invoices was created in response to an [`Offer`], then this will be:
	/// - [`Offer::issuer_signing_pubkey`] if it's `Some`, otherwise
	/// - the final blinded node id from a [`BlindedMessagePath`] in [`Offer::paths`] if `None`.
	///
	/// If the invoice was created in response to a [`Refund`], then it is a valid pubkey chosen by
	/// the recipient.
	///
	/// [`Offer`]: lightning::offers::offer::Offer
	/// [`Offer::issuer_signing_pubkey`]: lightning::offers::offer::Offer::issuer_signing_pubkey
	/// [`Offer::paths`]: lightning::offers::offer::Offer::paths
	/// [`Refund`]: lightning::offers::refund::Refund
	pub fn signing_pubkey(&self) -> PublicKey {
		self.inner.signing_pubkey()
	}

	/// Duration since the Unix epoch when the invoice was created.
	pub fn created_at(&self) -> u64 {
		self.inner.created_at().as_secs()
	}

	/// Seconds since the Unix epoch when an invoice should no longer be requested.
	///
	/// From [`Offer::absolute_expiry`] or [`Refund::absolute_expiry`].
	///
	/// [`Offer::absolute_expiry`]: lightning::offers::offer::Offer::absolute_expiry
	pub fn absolute_expiry_seconds(&self) -> Option<u64> {
		self.inner.absolute_expiry().map(|duration| duration.as_secs())
	}

	/// When the invoice has expired and therefore should no longer be paid.
	pub fn relative_expiry(&self) -> u64 {
		self.inner.relative_expiry().as_secs()
	}

	/// Whether the invoice has expired.
	pub fn is_expired(&self) -> bool {
		self.inner.is_expired()
	}

	/// A complete description of the purpose of the originating offer or refund.
	///
	/// From [`Offer::description`] or [`Refund::description`].
	///
	/// [`Offer::description`]: lightning::offers::offer::Offer::description
	/// [`Refund::description`]: lightning::offers::refund::Refund::description
	pub fn invoice_description(&self) -> Option<String> {
		self.inner.description().map(|printable| printable.to_string())
	}

	/// The issuer of the offer or refund.
	///
	/// From [`Offer::issuer`] or [`Refund::issuer`].
	///
	/// [`Offer::issuer`]: lightning::offers::offer::Offer::issuer
	/// [`Refund::issuer`]: lightning::offers::refund::Refund::issuer
	pub fn issuer(&self) -> Option<String> {
		self.inner.issuer().map(|printable| printable.to_string())
	}

	/// A payer-provided note reflected back in the invoice.
	///
	/// From [`InvoiceRequest::payer_note`] or [`Refund::payer_note`].
	///
	/// [`Refund::payer_note`]: lightning::offers::refund::Refund::payer_note
	pub fn payer_note(&self) -> Option<String> {
		self.inner.payer_note().map(|note| note.to_string())
	}

	/// Opaque bytes set by the originating [`Offer`].
	///
	/// From [`Offer::metadata`]; `None` if the invoice was created in response to a [`Refund`] or
	/// if the [`Offer`] did not set it.
	///
	/// [`Offer`]: lightning::offers::offer::Offer
	/// [`Offer::metadata`]: lightning::offers::offer::Offer::metadata
	/// [`Refund`]: lightning::offers::refund::Refund
	pub fn metadata(&self) -> Option<Vec<u8>> {
		self.inner.metadata().cloned()
	}

	/// An unpredictable series of bytes from the payer.
	///
	/// From [`InvoiceRequest::payer_metadata`] or [`Refund::payer_metadata`].
	/// This is distinct from the offer metadata returned by [`Self::metadata`].
	///
	/// [`InvoiceRequest::payer_metadata`]: lightning::offers::invoice_request::InvoiceRequest::payer_metadata
	/// [`Refund::payer_metadata`]: lightning::offers::refund::Refund::payer_metadata
	pub fn payer_metadata(&self) -> Vec<u8> {
		self.inner.payer_metadata().to_vec()
	}

	/// The quantity of items requested or refunded for.
	///
	/// From [`InvoiceRequest::quantity`] or [`Refund::quantity`].
	///
	/// [`Refund::quantity`]: lightning::offers::refund::Refund::quantity
	pub fn quantity(&self) -> Option<u64> {
		self.inner.quantity()
	}

	/// Hash that was used for signing the invoice.
	pub fn signable_hash(&self) -> Vec<u8> {
		self.inner.signable_hash().to_vec()
	}

	/// A possibly transient pubkey used to sign the invoice request or to send an invoice for a
	/// refund in case there are no [`message_paths`].
	///
	/// [`message_paths`]: lightning::offers::invoice::Bolt12Invoice
	pub fn payer_signing_pubkey(&self) -> PublicKey {
		self.inner.payer_signing_pubkey()
	}

	/// The public key used by the recipient to sign invoices.
	///
	/// From [`Offer::issuer_signing_pubkey`] and may be `None`; also `None` if the invoice was
	/// created in response to a [`Refund`].
	///
	/// [`Offer::issuer_signing_pubkey`]: lightning::offers::offer::Offer::issuer_signing_pubkey
	/// [`Refund`]: lightning::offers::refund::Refund
	pub fn issuer_signing_pubkey(&self) -> Option<PublicKey> {
		self.inner.issuer_signing_pubkey()
	}

	/// The chain that must be used when paying the invoice; selected from [`offer_chains`] if the
	/// invoice originated from an offer.
	///
	/// From [`InvoiceRequest::chain`] or [`Refund::chain`].
	///
	/// [`offer_chains`]: lightning::offers::invoice::Bolt12Invoice::offer_chains
	/// [`InvoiceRequest::chain`]: lightning::offers::invoice_request::InvoiceRequest::chain
	/// [`Refund::chain`]: lightning::offers::refund::Refund::chain
	pub fn chain(&self) -> ChainHash {
		self.inner.chain()
	}

	/// Returns the network for which the invoice was issued.
	///
	/// Returns `None` if the chain hash is not recognized. See [`Self::chain`] for its hash.
	pub fn network(&self) -> Option<Network> {
		Network::from_chain_hash(self.inner.chain())
	}

	/// The chains that may be used when paying a requested invoice.
	///
	/// From [`Offer::chains`]; `None` if the invoice was created in response to a [`Refund`].
	///
	/// [`Offer::chains`]: lightning::offers::offer::Offer::chains
	/// [`Refund`]: lightning::offers::refund::Refund
	pub fn offer_chains(&self) -> Option<Vec<ChainHash>> {
		self.inner.offer_chains()
	}

	/// Fallback addresses for paying the invoice on-chain, in order of most-preferred to
	/// least-preferred.
	pub fn fallback_addresses(&self) -> Vec<Address> {
		self.inner.fallbacks()
	}

	/// Writes `self` out to a `Vec<u8>`.
	pub fn encode(&self) -> Vec<u8> {
		self.inner.encode()
	}
}

impl std::str::FromStr for Bolt12Invoice {
	type Err = Error;

	fn from_str(invoice_str: &str) -> Result<Self, Self::Err> {
		if let Some(bytes_vec) = hex_utils::to_vec(invoice_str) {
			if let Ok(invoice) = LdkBolt12Invoice::try_from(bytes_vec) {
				return Ok(Bolt12Invoice { inner: invoice });
			}
		}
		Err(Error::InvalidInvoice)
	}
}

impl From<LdkBolt12Invoice> for Bolt12Invoice {
	fn from(invoice: LdkBolt12Invoice) -> Self {
		Bolt12Invoice { inner: invoice }
	}
}

impl Deref for Bolt12Invoice {
	type Target = LdkBolt12Invoice;
	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl AsRef<LdkBolt12Invoice> for Bolt12Invoice {
	fn as_ref(&self) -> &LdkBolt12Invoice {
		self.deref()
	}
}

/// A static invoice used for async payments.
///
/// Static invoices are a special type of BOLT12 invoice where proof of payment is not possible,
/// as the payment hash is not derived from a preimage known only to the recipient.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
pub struct StaticInvoice {
	pub(crate) inner: LdkStaticInvoice,
}

#[uniffi::export]
impl StaticInvoice {
	/// The 64-byte Schnorr signature of the invoice, verified with [`Self::signing_pubkey`].
	pub fn signature(&self) -> Vec<u8> {
		self.inner.signature().as_ref().to_vec()
	}

	/// The quantity of items supported by the offer.
	pub fn supported_quantity(&self) -> Quantity {
		self.inner.supported_quantity()
	}

	/// Features pertaining to the originating offer.
	pub fn offer_features(&self) -> Arc<OfferFeatures> {
		Arc::new(self.inner.offer_features().clone().into())
	}

	/// Features pertaining to paying the invoice.
	pub fn invoice_features(&self) -> Arc<Bolt12InvoiceFeatures> {
		Arc::new(self.inner.invoice_features().clone().into())
	}

	/// Returns the originating offer's identifier.
	pub fn offer_id(&self) -> OfferId {
		self.inner.offer_id()
	}

	/// A complete description of the purpose of the originating offer.
	///
	/// From [`Offer::description`].
	///
	/// [`Offer::description`]: lightning::offers::offer::Offer::description
	pub fn invoice_description(&self) -> Option<String> {
		self.inner.description().map(|description| description.to_string())
	}

	/// The issuer of the originating offer.
	///
	/// From [`Offer::issuer`].
	///
	/// [`Offer::issuer`]: lightning::offers::offer::Offer::issuer
	pub fn issuer(&self) -> Option<String> {
		self.inner.issuer().map(|issuer| issuer.to_string())
	}

	/// Opaque bytes set by the originating offer.
	///
	/// From [`Offer::metadata`]; `None` if the offer did not set it.
	///
	/// [`Offer::metadata`]: lightning::offers::offer::Offer::metadata
	pub fn metadata(&self) -> Option<Vec<u8>> {
		self.inner.metadata().cloned()
	}

	/// Seconds since the Unix epoch when the invoice was created.
	pub fn created_at(&self) -> u64 {
		self.inner.created_at().as_secs()
	}

	/// Seconds after creation when the invoice expires and should no longer be paid.
	pub fn relative_expiry(&self) -> u64 {
		self.inner.relative_expiry().as_secs()
	}

	/// Whether the invoice has expired.
	pub fn is_expired(&self) -> bool {
		self.inner.is_expired()
	}

	/// Seconds since the Unix epoch when an invoice should no longer be requested.
	///
	/// From [`Offer::absolute_expiry`]. If `None`, the offer does not expire.
	///
	/// [`Offer::absolute_expiry`]: lightning::offers::offer::Offer::absolute_expiry
	pub fn absolute_expiry_seconds(&self) -> Option<u64> {
		self.inner.absolute_expiry().map(|expiry| expiry.as_secs())
	}

	/// Whether the originating offer has expired.
	pub fn is_offer_expired(&self) -> bool {
		self.inner.is_offer_expired()
	}

	/// The chain that must be used when paying the invoice.
	pub fn chain(&self) -> ChainHash {
		self.inner.chain()
	}

	/// Returns the network for which the invoice was issued.
	///
	/// Returns `None` if the chain hash is not recognized. See [`Self::chain`] for its hash.
	pub fn network(&self) -> Option<Network> {
		Network::from_chain_hash(self.inner.chain())
	}

	/// A typically transient public key corresponding to the key used to sign the invoice.
	///
	/// This will be:
	/// - [`Offer::issuer_signing_pubkey`] if it's `Some`, otherwise
	/// - the final blinded node id from a [`BlindedMessagePath`] in [`Offer::paths`] if `None`.
	///
	/// [`Offer::issuer_signing_pubkey`]: lightning::offers::offer::Offer::issuer_signing_pubkey
	/// [`BlindedMessagePath`]: lightning::blinded_path::message::BlindedMessagePath
	/// [`Offer::paths`]: lightning::offers::offer::Offer::paths
	pub fn signing_pubkey(&self) -> PublicKey {
		self.inner.signing_pubkey()
	}

	/// The public key used by the recipient to sign invoices.
	///
	/// From [`Offer::issuer_signing_pubkey`] and may be `None`.
	///
	/// [`Offer::issuer_signing_pubkey`]: lightning::offers::offer::Offer::issuer_signing_pubkey
	pub fn issuer_signing_pubkey(&self) -> Option<PublicKey> {
		self.inner.issuer_signing_pubkey()
	}

	/// Fallback addresses for paying the invoice on-chain, in order of most-preferred to
	/// least-preferred.
	pub fn fallback_addresses(&self) -> Vec<Address> {
		self.inner.fallbacks()
	}

	/// The minimum amount required for a successful payment of a single item.
	///
	/// From [`Offer::amount`]; `None` if the offer did not set it.
	///
	/// [`Offer::amount`]: lightning::offers::offer::Offer::amount
	pub fn amount(&self) -> Option<OfferAmount> {
		self.inner.amount().map(|amount| amount.into())
	}
}

impl From<LdkStaticInvoice> for StaticInvoice {
	fn from(invoice: LdkStaticInvoice) -> Self {
		StaticInvoice { inner: invoice }
	}
}

impl Deref for StaticInvoice {
	type Target = LdkStaticInvoice;
	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl AsRef<LdkStaticInvoice> for StaticInvoice {
	fn as_ref(&self) -> &LdkStaticInvoice {
		self.deref()
	}
}

/// The BOLT12 invoice that was paid, surfaced in [`Event::PaymentSuccessful`].
///
/// [`Event::PaymentSuccessful`]: crate::Event::PaymentSuccessful
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PaidBolt12Invoice {
	/// The BOLT12 invoice, allowing the user to perform proof of payment.
	Bolt12(Arc<Bolt12Invoice>),
	/// The static invoice, used in async payments, where the user cannot perform proof of
	/// payment.
	Static(Arc<StaticInvoice>),
}

impl PaidBolt12Invoice {
	/// Returns the [`Bolt12Invoice`] if the payment was for a standard BOLT 12 invoice, and
	/// `None` for a static invoice, i.e., an async payment, which can't be proven.
	pub fn bolt12_invoice(&self) -> Option<Arc<Bolt12Invoice>> {
		match self {
			PaidBolt12Invoice::Bolt12(invoice) => Some(Arc::clone(invoice)),
			PaidBolt12Invoice::Static(_) => None,
		}
	}
}

impl From<LdkPaidBolt12Invoice> for PaidBolt12Invoice {
	fn from(ldk: LdkPaidBolt12Invoice) -> Self {
		match ldk {
			LdkPaidBolt12Invoice::Bolt12Invoice(invoice) => {
				PaidBolt12Invoice::Bolt12(Arc::new(Bolt12Invoice::from(invoice)))
			},
			LdkPaidBolt12Invoice::StaticInvoice(invoice) => {
				PaidBolt12Invoice::Static(Arc::new(StaticInvoice::from(invoice)))
			},
		}
	}
}

impl From<PaidBolt12Invoice> for LdkPaidBolt12Invoice {
	fn from(wrapper: PaidBolt12Invoice) -> Self {
		match wrapper {
			PaidBolt12Invoice::Bolt12(invoice) => {
				LdkPaidBolt12Invoice::Bolt12Invoice(invoice.inner.clone())
			},
			PaidBolt12Invoice::Static(invoice) => {
				LdkPaidBolt12Invoice::StaticInvoice(invoice.inner.clone())
			},
		}
	}
}

impl Writeable for PaidBolt12Invoice {
	fn write<W: Writer>(&self, w: &mut W) -> Result<(), lightning::io::Error> {
		// TODO: Find way to avoid cloning invoice data.
		let ldk_type: LdkPaidBolt12Invoice = self.clone().into();
		ldk_type.write(w)
	}
}

impl Readable for PaidBolt12Invoice {
	fn read<R: lightning::io::Read>(r: &mut R) -> Result<Self, DecodeError> {
		let ldk_type = LdkPaidBolt12Invoice::read(r)?;
		Ok(ldk_type.into())
	}
}

/// A cryptographic proof that a BOLT12 invoice was paid by this node.
///
/// Hand the encoded form, via [`Self::bytes`] or [`Self::as_string`], to whoever needs to verify
/// it. The remaining accessors expose the fields that were selectively disclosed when the proof
/// was created.
#[derive(Debug, Clone, uniffi::Object)]
#[uniffi::export(Debug, Display)]
pub struct PayerProof {
	pub(crate) inner: LdkPayerProof,
}

#[uniffi::export]
impl PayerProof {
	#[uniffi::constructor]
	pub fn from_bytes(proof_bytes: Vec<u8>) -> Result<Self, Error> {
		let inner = LdkPayerProof::try_from(proof_bytes).map_err(|_| Error::InvalidPayerProof)?;
		Ok(Self { inner })
	}

	/// Parses a payer proof from its bech32-encoded string form, as returned by
	/// [`Self::as_string`].
	#[uniffi::constructor]
	pub fn from_str(proof_str: &str) -> Result<Self, Error> {
		proof_str.parse()
	}

	/// The payment preimage proving the payment completed.
	pub fn payment_preimage(&self) -> PaymentPreimage {
		self.inner.payment_preimage()
	}

	/// The payment hash committed to by the invoice and proven by the preimage.
	pub fn payment_hash(&self) -> PaymentHash {
		self.inner.payment_hash()
	}

	/// The public key of the payer that authorized the payment.
	pub fn payer_signing_pubkey(&self) -> PublicKey {
		self.inner.payer_signing_pubkey()
	}

	/// The issuer signing public key committed to by the invoice.
	pub fn issuer_signing_pubkey(&self) -> PublicKey {
		self.inner.issuer_signing_pubkey()
	}

	/// The invoice signature bytes.
	pub fn invoice_signature(&self) -> Vec<u8> {
		self.inner.invoice_signature().as_ref().to_vec()
	}

	/// The proof signature bytes.
	pub fn proof_signature(&self) -> Vec<u8> {
		self.inner.proof_signature().as_ref().to_vec()
	}

	/// The offer description, if it was disclosed in the proof.
	pub fn offer_description(&self) -> Option<String> {
		self.inner.offer_description().map(|value| value.to_string())
	}

	/// The offer issuer, if it was disclosed in the proof.
	pub fn offer_issuer(&self) -> Option<String> {
		self.inner.offer_issuer().map(|value| value.to_string())
	}

	/// The invoice amount in millisatoshis, if it was disclosed in the proof.
	pub fn invoice_amount_msats(&self) -> Option<u64> {
		self.inner.invoice_amount_msats()
	}

	/// The invoice creation time, in seconds since the UNIX epoch, if it was disclosed in the
	/// proof.
	pub fn invoice_created_at(&self) -> Option<u64> {
		self.inner.invoice_created_at().map(|value| value.as_secs())
	}

	/// The optional note attached to the proof.
	pub fn proof_note(&self) -> Option<String> {
		self.inner.proof_note().map(|value| value.to_string())
	}

	/// The Merkle root committed to by the proof.
	pub fn merkle_root(&self) -> Vec<u8> {
		self.inner.merkle_root().to_byte_array().to_vec()
	}

	/// The raw TLV bytes of the proof.
	pub fn bytes(&self) -> Vec<u8> {
		self.inner.bytes().to_vec()
	}

	/// The bech32-encoded string form of the proof.
	pub fn as_string(&self) -> String {
		self.inner.to_string()
	}
}

impl From<LdkPayerProof> for PayerProof {
	fn from(inner: LdkPayerProof) -> Self {
		Self { inner }
	}
}

impl std::str::FromStr for PayerProof {
	type Err = Error;

	fn from_str(proof_str: &str) -> Result<Self, Self::Err> {
		proof_str
			.parse::<LdkPayerProof>()
			.map(|proof| PayerProof { inner: proof })
			.map_err(|_| Error::InvalidPayerProof)
	}
}

impl Deref for PayerProof {
	type Target = LdkPayerProof;

	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl std::fmt::Display for PayerProof {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.inner)
	}
}

uniffi::custom_type!(OfferId, String, {
	remote,
	try_lift: |val| {
		if let Some(bytes_vec) = hex_utils::to_vec(&val) {
			let bytes_res = bytes_vec.try_into();
			if let Ok(bytes) = bytes_res {
				return Ok(OfferId(bytes));
			}
		}
		Err(Error::InvalidOfferId.into())
	},
	lower: |obj| {
		hex_utils::to_string(&obj.0)
	},
});

uniffi::custom_type!(PaymentId, String, {
	remote,
	try_lift: |val| {
		if let Some(bytes_vec) = hex_utils::to_vec(&val) {
			let bytes_res = bytes_vec.try_into();
			if let Ok(bytes) = bytes_res {
				return Ok(PaymentId(bytes));
			}
		}
		Err(Error::InvalidPaymentId.into())
	},
	lower: |obj| {
		hex_utils::to_string(&obj.0)
	},
});

uniffi::custom_type!(ForwardedPaymentId, String, {
	remote,
	try_lift: |val| {
		Ok(ForwardedPaymentId::from_str(&val)?)
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(ChannelPairForwardingStatsId, String, {
	remote,
	try_lift: |val| {
		Ok(ChannelPairForwardingStatsId::from_str(&val)?)
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(PaymentHash, String, {
	remote,
	try_lift: |val| {
		if let Ok(hash) = Sha256::from_str(&val) {
			Ok(PaymentHash(hash.to_byte_array()))
		} else {
			Err(Error::InvalidPaymentHash.into())
		}
	},
	lower: |obj| {
		Sha256::from_slice(&obj.0)
			.expect("PaymentHash should always contain exactly 32 bytes")
			.to_string()
	},
});

uniffi::custom_type!(PaymentPreimage, String, {
	remote,
	try_lift: |val| {
		if let Some(bytes_vec) = hex_utils::to_vec(&val) {
			let bytes_res = bytes_vec.try_into();
			if let Ok(bytes) = bytes_res {
				return Ok(PaymentPreimage(bytes));
			}
		}
		Err(Error::InvalidPaymentPreimage.into())
	},
	lower: |obj| {
		hex_utils::to_string(&obj.0)
	},
});

uniffi::custom_type!(PaymentSecret, String, {
	remote,
	try_lift: |val| {
		if let Some(bytes_vec) = hex_utils::to_vec(&val) {
			let bytes_res = bytes_vec.try_into();
			if let Ok(bytes) = bytes_res {
				return Ok(PaymentSecret(bytes));
			}
		}
		Err(Error::InvalidPaymentSecret.into())
	},
	lower: |obj| {
		hex_utils::to_string(&obj.0)
	},
});

uniffi::custom_type!(ChannelId, String, {
	remote,
	try_lift: |val| {
		if let Some(hex_vec) = hex_utils::to_vec(&val) {
			if hex_vec.len() == 32 {
				let mut channel_id = [0u8; 32];
				channel_id.copy_from_slice(&hex_vec[..]);
				return Ok(Self(channel_id));
			}
		}
		Err(Error::InvalidChannelId.into())
	},
	lower: |obj| {
		hex_utils::to_string(&obj.0)
	}
});

uniffi::custom_type!(UserChannelId, String, {
	remote,
	try_lift: |val| {
		Ok(UserChannelId(u128::from_str(&val).map_err(|_| Error::InvalidChannelId)?))
	},
	lower: |obj| {
		obj.0.to_string()
	},
});

uniffi::custom_type!(Txid, String, {
	remote,
	try_lift: |val| {
		Ok(Txid::from_str(&val)?)
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(ChainHash, String, {
	remote,
	try_lift: |val| {
		Ok(ChainHash::from_str(&val)?)
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(BlockHash, String, {
	remote,
	try_lift: |val| {
		Ok(BlockHash::from_str(&val)?)
	},
	lower: |obj| {
		obj.to_string()
	},
});

/// A syntactically and semantically valid BIP 39 mnemonic.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Display, Eq)]
pub struct Mnemonic {
	pub(crate) inner: Bip39Mnemonic,
}

#[uniffi::export]
impl Mnemonic {
	/// Constructs a mnemonic from its BIP 39 phrase.
	#[uniffi::constructor]
	pub fn from_str(mnemonic_str: &str) -> Result<Self, Error> {
		mnemonic_str.parse()
	}

	/// Constructs an English mnemonic from 128-256 bits of entropy.
	///
	/// The entropy must be a multiple of 32 bits.
	#[uniffi::constructor]
	pub fn from_entropy(entropy: &[u8]) -> Result<Self, Error> {
		Bip39Mnemonic::from_entropy(entropy).map(Self::from).map_err(|_| Error::InvalidMnemonic)
	}

	/// Generates a random English mnemonic with the specified word count.
	#[uniffi::constructor]
	pub fn generate(word_count: WordCount) -> Result<Self, Error> {
		Bip39Mnemonic::generate(word_count).map(Self::from).map_err(|_| Error::InvalidMnemonic)
	}

	/// Returns the words in the mnemonic.
	pub fn words(&self) -> Vec<String> {
		self.inner.words().map(String::from).collect()
	}

	/// Returns the indices of the mnemonic's words in the English BIP 39 word list.
	pub fn word_indices(&self) -> Vec<u16> {
		self.inner.word_indices().map(|index| index as u16).collect()
	}

	/// Returns the number of words in the mnemonic.
	pub fn word_count(&self) -> u8 {
		self.inner.word_count() as u8
	}

	/// Returns the entropy used to construct the mnemonic.
	pub fn to_entropy(&self) -> Vec<u8> {
		self.inner.to_entropy()
	}

	/// Derives the 64-byte BIP 39 seed using the given passphrase.
	pub fn to_seed(&self, passphrase: &str) -> Vec<u8> {
		self.inner.to_seed(passphrase).to_vec()
	}

	/// Returns the checksum encoded in the mnemonic's last word.
	pub fn checksum(&self) -> u8 {
		self.inner.checksum()
	}
}

impl FromStr for Mnemonic {
	type Err = Error;

	fn from_str(mnemonic_str: &str) -> Result<Self, Self::Err> {
		mnemonic_str
			.parse::<Bip39Mnemonic>()
			.map(|inner| Self { inner })
			.map_err(|_| Error::InvalidMnemonic)
	}
}

impl From<Bip39Mnemonic> for Mnemonic {
	fn from(inner: Bip39Mnemonic) -> Self {
		Self { inner }
	}
}

impl Deref for Mnemonic {
	type Target = Bip39Mnemonic;

	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl AsRef<Bip39Mnemonic> for Mnemonic {
	fn as_ref(&self) -> &Bip39Mnemonic {
		self.deref()
	}
}

impl std::fmt::Display for Mnemonic {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.inner)
	}
}

uniffi::custom_type!(SocketAddress, String, {
	remote,
	try_lift: |val| {
		Ok(SocketAddress::from_str(&val).map_err(|_| Error::InvalidSocketAddress)?)
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(UntrustedString, String, {
	remote,
	try_lift: |val| {
		Ok(UntrustedString(val))
	},
	lower: |obj| {
		obj.to_string()
	},
});

uniffi::custom_type!(NodeAlias, String, {
	remote,
	try_lift: |val| {
		Ok(sanitize_alias(&val).map_err(|_| Error::InvalidNodeAlias)?)
	},
	lower: |obj| {
		obj.to_string()
	},
});

/// Represents the description of an invoice which has to be either a directly included string or
/// a hash of a description provided out of band.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum Bolt11InvoiceDescription {
	/// Contains a full description.
	Direct {
		/// Description of what the invoice is for
		description: String,
	},
	/// Contains a hash.
	Hash {
		/// Hash of the description of what the invoice is for
		hash: String,
	},
}

impl TryFrom<&Bolt11InvoiceDescription> for lightning_invoice::Bolt11InvoiceDescription {
	type Error = Error;

	fn try_from(value: &Bolt11InvoiceDescription) -> Result<Self, Self::Error> {
		match value {
			Bolt11InvoiceDescription::Direct { description } => {
				Description::new(description.clone())
					.map(lightning_invoice::Bolt11InvoiceDescription::Direct)
					.map_err(|_| Error::InvoiceCreationFailed)
			},
			Bolt11InvoiceDescription::Hash { hash } => Sha256::from_str(&hash)
				.map(lightning_invoice::Sha256)
				.map(lightning_invoice::Bolt11InvoiceDescription::Hash)
				.map_err(|_| Error::InvoiceCreationFailed),
		}
	}
}

impl From<lightning_invoice::Bolt11InvoiceDescription> for Bolt11InvoiceDescription {
	fn from(value: lightning_invoice::Bolt11InvoiceDescription) -> Self {
		match value {
			lightning_invoice::Bolt11InvoiceDescription::Direct(description) => {
				Bolt11InvoiceDescription::Direct { description: description.to_string() }
			},
			lightning_invoice::Bolt11InvoiceDescription::Hash(hash) => {
				Bolt11InvoiceDescription::Hash { hash: hex_utils::to_string(hash.0.as_ref()) }
			},
		}
	}
}

impl<'a> From<Bolt11InvoiceDescriptionRef<'a>> for Bolt11InvoiceDescription {
	fn from(value: Bolt11InvoiceDescriptionRef<'a>) -> Self {
		match value {
			lightning_invoice::Bolt11InvoiceDescriptionRef::Direct(description) => {
				Bolt11InvoiceDescription::Direct { description: description.to_string() }
			},
			lightning_invoice::Bolt11InvoiceDescriptionRef::Hash(hash) => {
				Bolt11InvoiceDescription::Hash { hash: hex_utils::to_string(hash.0.as_ref()) }
			},
		}
	}
}

/// Enum representing the crypto currencies (or networks) supported by this library
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Currency {
	/// Bitcoin mainnet
	Bitcoin,

	/// Bitcoin testnet
	BitcoinTestnet,

	/// Bitcoin regtest
	Regtest,

	/// Bitcoin simnet
	Simnet,

	/// Bitcoin signet
	Signet,
}

impl From<lightning_invoice::Currency> for Currency {
	fn from(currency: lightning_invoice::Currency) -> Self {
		match currency {
			lightning_invoice::Currency::Bitcoin => Currency::Bitcoin,
			lightning_invoice::Currency::BitcoinTestnet => Currency::BitcoinTestnet,
			lightning_invoice::Currency::Regtest => Currency::Regtest,
			lightning_invoice::Currency::Simnet => Currency::Simnet,
			lightning_invoice::Currency::Signet => Currency::Signet,
		}
	}
}

/// A channel descriptor for a hop along a payment path.
///
/// While this generally comes from BOLT 11's `r` field, this struct includes more fields than are
/// available in BOLT 11.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RouteHintHop {
	/// The node_id of the non-target end of the route
	pub src_node_id: PublicKey,
	/// The short_channel_id of this channel
	pub short_channel_id: u64,
	/// The fees which must be paid to use this channel
	pub fees: RoutingFees,
	/// The difference in CLTV values between this node and the next node.
	pub cltv_expiry_delta: u16,
	/// The minimum value, in msat, which must be relayed to the next hop.
	pub htlc_minimum_msat: Option<u64>,
	/// The maximum value in msat available for routing with a single HTLC.
	pub htlc_maximum_msat: Option<u64>,
}

impl From<lightning::routing::router::RouteHintHop> for RouteHintHop {
	fn from(hop: lightning::routing::router::RouteHintHop) -> Self {
		Self {
			src_node_id: hop.src_node_id,
			short_channel_id: hop.short_channel_id,
			cltv_expiry_delta: hop.cltv_expiry_delta,
			htlc_minimum_msat: hop.htlc_minimum_msat,
			htlc_maximum_msat: hop.htlc_maximum_msat,
			fees: hop.fees,
		}
	}
}

/// Represents a syntactically and semantically correct lightning BOLT11 invoice.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Display, Eq)]
pub struct Bolt11Invoice {
	pub(crate) inner: LdkBolt11Invoice,
}

#[uniffi::export]
impl Bolt11Invoice {
	/// Invoice features, if included in the invoice.
	pub fn features(&self) -> Option<Arc<Bolt11InvoiceFeatures>> {
		self.inner.features().map(|features| Arc::new(features.clone().into()))
	}

	#[uniffi::constructor]
	pub fn from_str(invoice_str: &str) -> Result<Self, Error> {
		invoice_str.parse()
	}

	/// The hash of the [`RawBolt11Invoice`] that was signed.
	///
	/// [`RawBolt11Invoice`]: lightning_invoice::RawBolt11Invoice
	pub fn signable_hash(&self) -> Vec<u8> {
		self.inner.signable_hash().to_vec()
	}

	/// Returns the hash to which we will receive the preimage on completion of the payment
	pub fn payment_hash(&self) -> PaymentHash {
		self.inner.payment_hash()
	}

	/// Get the payment secret if one was included in the invoice
	pub fn payment_secret(&self) -> PaymentSecret {
		PaymentSecret(self.inner.payment_secret().0)
	}

	/// Returns the payment metadata blob, if one was included in the invoice.
	pub fn payment_metadata(&self) -> Option<Vec<u8>> {
		self.inner.payment_metadata().cloned()
	}

	/// Returns the amount if specified in the invoice as millisatoshis.
	pub fn amount_milli_satoshis(&self) -> Option<u64> {
		self.inner.amount_milli_satoshis()
	}

	/// Returns the invoice's expiry time (in seconds), if present, otherwise [`DEFAULT_EXPIRY_TIME`].
	///
	/// [`DEFAULT_EXPIRY_TIME`]: lightning_invoice::DEFAULT_EXPIRY_TIME
	pub fn expiry_time_seconds(&self) -> u64 {
		self.inner.expiry_time().as_secs()
	}

	/// Returns the `Bolt11Invoice`'s timestamp as seconds since the Unix epoch
	pub fn seconds_since_epoch(&self) -> u64 {
		self.inner.duration_since_epoch().as_secs()
	}

	/// Returns the seconds remaining until the invoice expires.
	pub fn seconds_until_expiry(&self) -> u64 {
		self.inner.duration_until_expiry().as_secs()
	}

	/// Returns whether the invoice has expired.
	pub fn is_expired(&self) -> bool {
		self.inner.is_expired()
	}

	/// Returns whether the expiry time would pass at the given point in time.
	/// `at_time_seconds` is the timestamp as seconds since the Unix epoch.
	pub fn would_expire(&self, at_time_seconds: u64) -> bool {
		self.inner.would_expire(Duration::from_secs(at_time_seconds))
	}

	/// Return the description or a hash of it for longer ones
	pub fn invoice_description(&self) -> Bolt11InvoiceDescription {
		self.inner.description().into()
	}

	/// Returns the invoice's `min_final_cltv_expiry_delta` time, if present, otherwise
	/// [`DEFAULT_MIN_FINAL_CLTV_EXPIRY_DELTA`].
	///
	/// [`DEFAULT_MIN_FINAL_CLTV_EXPIRY_DELTA`]: lightning_invoice::DEFAULT_MIN_FINAL_CLTV_EXPIRY_DELTA
	pub fn min_final_cltv_expiry_delta(&self) -> u64 {
		self.inner.min_final_cltv_expiry_delta()
	}

	/// Returns the network for which the invoice was issued.
	///
	/// BOLT11 uses the same currency for Testnet and Testnet4, so this returns [`Network::Testnet`]
	/// for both. The invoice alone cannot distinguish between these networks.
	pub fn network(&self) -> Network {
		self.inner.network()
	}

	/// Returns the currency for which the invoice was issued
	pub fn currency(&self) -> Currency {
		self.inner.currency().into()
	}

	/// Returns a list of all fallback addresses as [`Address`]es
	pub fn fallback_addresses(&self) -> Vec<Address> {
		self.inner.fallback_addresses()
	}

	/// Returns a list of all routes included in the invoice as the underlying hints
	pub fn route_hints(&self) -> Vec<Vec<RouteHintHop>> {
		self.inner
			.route_hints()
			.iter()
			.map(|route| route.0.iter().map(|hop| RouteHintHop::from(hop.clone())).collect())
			.collect()
	}

	/// Recover the payee's public key (only to be used if none was included in the invoice)
	pub fn recover_payee_pub_key(&self) -> PublicKey {
		self.inner.recover_payee_pub_key()
	}
}

impl std::str::FromStr for Bolt11Invoice {
	type Err = Error;

	fn from_str(invoice_str: &str) -> Result<Self, Self::Err> {
		match invoice_str.parse::<SignedRawBolt11Invoice>() {
			Ok(signed) => match LdkBolt11Invoice::from_signed(signed) {
				Ok(invoice) => Ok(Bolt11Invoice { inner: invoice }),
				Err(_) => Err(Error::InvalidInvoice),
			},
			Err(_) => Err(Error::InvalidInvoice),
		}
	}
}

impl From<LdkBolt11Invoice> for Bolt11Invoice {
	fn from(invoice: LdkBolt11Invoice) -> Self {
		Bolt11Invoice { inner: invoice }
	}
}

impl Deref for Bolt11Invoice {
	type Target = LdkBolt11Invoice;
	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl AsRef<LdkBolt11Invoice> for Bolt11Invoice {
	fn as_ref(&self) -> &LdkBolt11Invoice {
		self.deref()
	}
}

impl std::fmt::Display for Bolt11Invoice {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.inner)
	}
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LSPS1PaymentInfo {
	/// A Lightning payment using BOLT 11.
	pub bolt11: Option<crate::ffi::LSPS1Bolt11PaymentInfo>,
	/// A Lightning payment using BOLT 12.
	pub bolt12: Option<LSPS1Bolt12PaymentInfo>,
	/// An onchain payment.
	pub onchain: Option<LSPS1OnchainPaymentInfo>,
}

#[cfg(feature = "uniffi")]
impl From<lightning_liquidity::lsps1::msgs::LSPS1PaymentInfo> for LSPS1PaymentInfo {
	fn from(value: lightning_liquidity::lsps1::msgs::LSPS1PaymentInfo) -> Self {
		LSPS1PaymentInfo {
			bolt11: value.bolt11.map(|b| b.into()),
			bolt12: value.bolt12.map(|b| b.into()),
			onchain: value.onchain.map(|o| o.into()),
		}
	}
}

/// A Lightning payment using BOLT 12.
#[cfg(feature = "uniffi")]
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LSPS1Bolt12PaymentInfo {
	/// Indicates the current state of the payment.
	pub state: LSPS1PaymentState,
	/// The datetime when the payment option expires.
	pub expires_at: LSPSDateTime,
	/// The total fee the LSP will charge to open this channel in satoshi.
	pub fee_total_sat: u64,
	/// The amount the client needs to pay to have the requested channel opened.
	pub order_total_sat: u64,
	/// A BOLT 12 offer the client can pay to have the channel opened.
	pub offer: Arc<Offer>,
}

#[cfg(feature = "uniffi")]
impl From<lightning_liquidity::lsps1::msgs::LSPS1Bolt12PaymentInfo> for LSPS1Bolt12PaymentInfo {
	fn from(info: lightning_liquidity::lsps1::msgs::LSPS1Bolt12PaymentInfo) -> Self {
		Self {
			state: info.state,
			expires_at: info.expires_at,
			fee_total_sat: info.fee_total_sat,
			order_total_sat: info.order_total_sat,
			offer: Arc::new(info.offer.into()),
		}
	}
}

/// An onchain payment.
#[cfg(feature = "uniffi")]
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LSPS1OnchainPaymentInfo {
	/// Indicates the current state of the payment.
	pub state: lightning_liquidity::lsps1::msgs::LSPS1PaymentState,
	/// The datetime when the payment option expires.
	pub expires_at: LSPSDateTime,
	/// The total fee the LSP will charge to open this channel in satoshi.
	pub fee_total_sat: u64,
	/// The amount the client needs to pay to have the requested channel opened.
	pub order_total_sat: u64,
	/// An on-chain address the client can send [`Self::order_total_sat`] to have the channel
	/// opened.
	pub address: bitcoin::Address,
	/// The minimum number of block confirmations that are required for the on-chain payment to be
	/// considered confirmed.
	pub min_onchain_payment_confirmations: Option<u16>,
	/// The minimum fee rate for the on-chain payment in case the client wants the payment to be
	/// confirmed without a confirmation.
	pub min_fee_for_0conf: Arc<bitcoin::FeeRate>,
	/// The address where the LSP will send the funds if the order fails.
	pub refund_onchain_address: Option<bitcoin::Address>,
}

#[cfg(feature = "uniffi")]
impl From<lightning_liquidity::lsps1::msgs::LSPS1OnchainPaymentInfo> for LSPS1OnchainPaymentInfo {
	fn from(value: lightning_liquidity::lsps1::msgs::LSPS1OnchainPaymentInfo) -> Self {
		Self {
			state: value.state,
			expires_at: value.expires_at,
			fee_total_sat: value.fee_total_sat,
			order_total_sat: value.order_total_sat,
			address: value.address,
			min_onchain_payment_confirmations: value.min_onchain_payment_confirmations,
			min_fee_for_0conf: Arc::new(value.min_fee_for_0conf),
			refund_onchain_address: value.refund_onchain_address,
		}
	}
}
/// A Lightning payment using BOLT 11.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LSPS1Bolt11PaymentInfo {
	/// Indicates the current state of the payment.
	pub state: LSPS1PaymentState,
	/// The datetime when the payment option expires.
	pub expires_at: LSPSDateTime,
	/// The total fee the LSP will charge to open this channel in satoshi.
	pub fee_total_sat: u64,
	/// The amount the client needs to pay to have the requested channel openend.
	pub order_total_sat: u64,
	/// A BOLT11 invoice the client can pay to have to channel opened.
	pub invoice: Arc<Bolt11Invoice>,
}

impl From<lightning_liquidity::lsps1::msgs::LSPS1Bolt11PaymentInfo> for LSPS1Bolt11PaymentInfo {
	fn from(info: lightning_liquidity::lsps1::msgs::LSPS1Bolt11PaymentInfo) -> Self {
		Self {
			state: info.state,
			expires_at: info.expires_at,
			fee_total_sat: info.fee_total_sat,
			order_total_sat: info.order_total_sat,
			invoice: Arc::new(info.invoice.into()),
		}
	}
}

uniffi::custom_type!(LSPS1OrderId, String, {
	remote,
	try_lift: |val| {
		Ok(Self(val))
	},
	lower: |obj| {
		obj.0
	},
});

uniffi::custom_type!(LSPSDateTime, String, {
	remote,
	try_lift: |val| {
		Ok(LSPSDateTime::from_str(&val).map_err(|_| Error::InvalidDateTime)?)
	},
	lower: |obj| {
		obj.to_rfc3339()
	},
});

/// The shutdown state of a channel as returned in [`ChannelDetails::channel_shutdown_state`].
///
/// [`ChannelDetails::channel_shutdown_state`]: crate::ChannelDetails::channel_shutdown_state
#[uniffi::remote(Enum)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelShutdownState {
	/// Channel has not sent or received a shutdown message.
	NotShuttingDown,
	/// Local node has sent a shutdown message for this channel.
	ShutdownInitiated,
	/// Shutdown message exchanges have concluded and the channels are in the midst of
	/// resolving all existing open HTLCs before closing can continue.
	ResolvingHTLCs,
	/// All HTLCs have been resolved, nodes are currently negotiating channel close onchain fee rates.
	NegotiatingClosingFee,
	/// We've successfully negotiated a closing_signed dance. At this point `ChannelManager` is about
	/// to drop the channel.
	ShutdownComplete,
}

/// Exposes the state of pending inbound HTLCs.
///
/// This can be used to inspect what next message an HTLC is waiting for to advance its state.
#[uniffi::remote(Enum)]
#[derive(Clone, Debug, PartialEq)]
pub enum InboundHTLCStateDetails {
	/// We have added this HTLC in our commitment transaction by receiving commitment_signed and
	/// returning revoke_and_ack. We are awaiting the appropriate revoke_and_ack's from the remote
	/// before this HTLC is included on the remote commitment transaction.
	AwaitingRemoteRevokeToAdd,
	/// This HTLC has been included in the commitment_signed and revoke_and_ack messages on both sides
	/// and is included in both commitment transactions.
	///
	/// This HTLC is now safe to either forward or be claimed as a payment by us. The HTLC will
	/// remain in this state until the forwarded upstream HTLC has been resolved and we resolve this
	/// HTLC correspondingly, or until we claim it as a payment. If it is part of a multipart
	/// payment, it will only be claimed together with other required parts.
	Committed,
	/// We have received the preimage for this HTLC and it is being removed by fulfilling it with
	/// update_fulfill_htlc. This HTLC is still on both commitment transactions, but we are awaiting
	/// the appropriate revoke_and_ack's from the remote before this HTLC is removed from the remote
	/// commitment transaction after update_fulfill_htlc.
	AwaitingRemoteRevokeToRemoveFulfill,
	/// The HTLC is being removed by failing it with update_fail_htlc or update_fail_malformed_htlc.
	/// This HTLC is still on both commitment transactions, but we are awaiting the appropriate
	/// revoke_and_ack's from the remote before this HTLC is removed from the remote commitment
	/// transaction.
	AwaitingRemoteRevokeToRemoveFail,
}

/// Exposes details around pending inbound HTLCs.
#[uniffi::remote(Record)]
pub struct InboundHTLCDetails {
	/// The HTLC ID.
	/// The IDs are incremented by 1 starting from 0 for each offered HTLC.
	/// They are unique per channel and inbound/outbound direction, unless an HTLC was only announced
	/// and not part of any commitment transaction.
	pub htlc_id: u64,
	/// The amount in msat.
	pub amount_msat: u64,
	/// The block height at which this HTLC expires.
	pub cltv_expiry: u32,
	/// The payment hash.
	pub payment_hash: PaymentHash,
	/// The state of the HTLC in the state machine.
	///
	/// Determines on which commitment transactions the HTLC is included and what message the HTLC is
	/// waiting for to advance to the next state.
	///
	/// LDK Node will always fill this field in, but when downgrading to prior versions of LDK Node,
	/// new states may result in `None` here.
	pub state: Option<InboundHTLCStateDetails>,
	/// Whether the HTLC has an output below the local dust limit. If so, the output will be trimmed
	/// from the local commitment transaction and added to the commitment transaction fee.
	/// For non-anchor channels, this takes into account the cost of the second-stage HTLC
	/// transactions as well.
	///
	/// When the local commitment transaction is broadcasted as part of a unilateral closure,
	/// the value of this HTLC will therefore not be claimable but instead burned as a transaction
	/// fee.
	///
	/// Note that dust limits are specific to each party. An HTLC can be dust for the local
	/// commitment transaction but not for the counterparty's commitment transaction and vice versa.
	pub is_dust: bool,
}

/// Exposes the state of pending outbound HTLCs.
///
/// This can be used to inspect what next message an HTLC is waiting for to advance its state.
#[uniffi::remote(Enum)]
#[derive(Clone, Debug, PartialEq)]
pub enum OutboundHTLCStateDetails {
	/// We are awaiting the appropriate revoke_and_ack's from the remote before the HTLC is added
	/// on the remote's commitment transaction after update_add_htlc.
	AwaitingRemoteRevokeToAdd,
	/// The HTLC has been added to the remote's commitment transaction by sending commitment_signed
	/// and receiving revoke_and_ack in return.
	///
	/// The HTLC will remain in this state until the remote node resolves the HTLC, or until we
	/// unilaterally close the channel due to a timeout with an uncooperative remote node.
	Committed,
	/// The HTLC has been fulfilled successfully by the remote with a preimage in update_fulfill_htlc,
	/// and we removed the HTLC from our commitment transaction by receiving commitment_signed and
	/// returning revoke_and_ack. We are awaiting the appropriate revoke_and_ack's from the remote
	/// for the removal from its commitment transaction.
	AwaitingRemoteRevokeToRemoveSuccess,
	/// The HTLC has been failed by the remote with update_fail_htlc or update_fail_malformed_htlc,
	/// and we removed the HTLC from our commitment transaction by receiving commitment_signed and
	/// returning revoke_and_ack. We are awaiting the appropriate revoke_and_ack's from the remote
	/// for the removal from its commitment transaction.
	AwaitingRemoteRevokeToRemoveFailure,
}

/// Exposes details around pending outbound HTLCs.
#[uniffi::remote(Record)]
pub struct OutboundHTLCDetails {
	/// The HTLC ID.
	/// The IDs are incremented by 1 starting from 0 for each offered HTLC.
	/// They are unique per channel and inbound/outbound direction, unless an HTLC was only announced
	/// and not part of any commitment transaction.
	///
	/// Not present when we are awaiting a remote revocation and the HTLC is not added yet.
	pub htlc_id: Option<u64>,
	/// The amount in msat.
	pub amount_msat: u64,
	/// The block height at which this HTLC expires.
	pub cltv_expiry: u32,
	/// The payment hash.
	pub payment_hash: PaymentHash,
	/// The state of the HTLC in the state machine.
	///
	/// Determines on which commitment transactions the HTLC is included and what message the HTLC is
	/// waiting for to advance to the next state.
	///
	/// LDK Node will always fill this field in, but when downgrading to prior versions of LDK Node,
	/// new states may result in `None` here.
	pub state: Option<OutboundHTLCStateDetails>,
	/// The extra fee being skimmed off the top of this HTLC.
	pub skimmed_fee_msat: Option<u64>,
	/// Whether the HTLC has an output below the local dust limit. If so, the output will be trimmed
	/// from the local commitment transaction and added to the commitment transaction fee.
	/// For non-anchor channels, this takes into account the cost of the second-stage HTLC
	/// transactions as well.
	///
	/// When the local commitment transaction is broadcasted as part of a unilateral closure,
	/// the value of this HTLC will therefore not be claimable but instead burned as a transaction
	/// fee.
	///
	/// Note that dust limits are specific to each party. An HTLC can be dust for the local
	/// commitment transaction but not for the counterparty's commitment transaction and vice versa.
	pub is_dust: bool,
}

/// Strategies available to retry payment path failures.
///
/// See [`lightning::ln::outbound_payment::Retry`] for more details.
#[uniffi::remote(Enum)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
	/// Max number of attempts to retry payment.
	Attempts(u32),
	/// Time elapsed before abandoning retries for a payment.
	Timeout(Duration),
}

/// The reason the channel was closed. See individual variants for more details.
#[uniffi::remote(Enum)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClosureReason {
	/// Closure generated from receiving a peer error message.
	///
	/// Our counterparty may have broadcasted their latest commitment state, and we have
	/// as well.
	CounterpartyForceClosed {
		/// The error which the peer sent us.
		///
		/// Be careful about printing the peer_msg, a well-crafted message could exploit
		/// a security vulnerability in the terminal emulator or the logging subsystem.
		peer_msg: UntrustedString,
	},
	/// Closure generated from a force close initiated by us.
	HolderForceClosed {
		/// Whether or not the latest transaction was broadcasted when the channel was force
		/// closed.
		///
		/// This will be set to `Some(true)` for any channels closed after their funding
		/// transaction was (or might have been) broadcasted, and `Some(false)` for any channels
		/// closed prior to their funding transaction being broadcasted.
		broadcasted_latest_txn: Option<bool>,
		/// The error message provided when initiating the force close.
		message: String,
	},
	/// The channel was closed after negotiating a cooperative close and we've now broadcasted
	/// the cooperative close transaction. Note the shutdown may have been initiated by us.
	LegacyCooperativeClosure,
	/// The channel was closed after negotiating a cooperative close and we've now broadcasted
	/// the cooperative close transaction. This indicates that the shutdown was initiated by our
	/// counterparty.
	///
	/// In rare cases where we initiated closure immediately prior to shutting down without
	/// persisting, this value may be provided for channels we initiated closure for.
	CounterpartyInitiatedCooperativeClosure,
	/// The channel was closed after negotiating a cooperative close and we've now broadcasted
	/// the cooperative close transaction. This indicates that the shutdown was initiated by us.
	LocallyInitiatedCooperativeClosure,
	/// A commitment transaction was confirmed on chain, closing the channel. Most likely this
	/// commitment transaction came from our counterparty, but it may also have come from
	/// a copy of our own channel monitor.
	CommitmentTxConfirmed,
	/// The funding transaction failed to confirm in a timely manner on an inbound channel or the
	/// counterparty failed to fund the channel in a timely manner.
	FundingTimedOut,
	/// Closure generated from processing an event, likely a HTLC forward/relay/reception.
	ProcessingError {
		/// A developer-readable error message which we generated.
		err: String,
	},
	/// The peer disconnected prior to funding completing. In this case the spec mandates that we
	/// forget the channel entirely - we can attempt again if the peer reconnects.
	DisconnectedPeer,
	/// Closure generated during deserialization if the channel monitor is newer than
	/// the channel manager deserialized.
	OutdatedChannelManager,
	/// The counterparty requested a cooperative close of a channel that had not been funded yet.
	/// The channel has been immediately closed.
	CounterpartyCoopClosedUnfundedChannel,
	/// We requested a cooperative close of a channel that had not been funded yet.
	/// The channel has been immediately closed.
	LocallyCoopClosedUnfundedChannel,
	/// Another channel in the same funding batch closed before the funding transaction
	/// was ready to be broadcast.
	FundingBatchClosure,
	/// One of our HTLCs timed out in a channel, causing us to force close the channel.
	HTLCsTimedOut {
		/// The payment hash of an HTLC that timed out.
		payment_hash: Option<PaymentHash>,
	},
	/// Our peer provided a feerate which violated our required minimum.
	PeerFeerateTooLow {
		/// The feerate on our channel set by our peer.
		peer_feerate_sat_per_kw: u32,
		/// The required feerate we enforce.
		required_feerate_sat_per_kw: u32,
	},
}

/// Protocol features for BOLT11 invoices.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Eq)]
pub struct Bolt11InvoiceFeatures {
	pub(crate) inner: LdkBolt11InvoiceFeatures,
}

#[uniffi::export]
impl Bolt11InvoiceFeatures {
	/// Constructs BOLT11 invoice features from big-endian BOLT 9 encoded bytes.
	#[uniffi::constructor]
	pub fn from_bytes(bytes: &[u8]) -> Self {
		Self { inner: LdkBolt11InvoiceFeatures::from_be_bytes(bytes.to_vec()) }
	}

	/// Returns the BOLT 9 big-endian encoded representation, without a length prefix.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.inner.le_flags().iter().rev().copied().collect()
	}

	/// Whether the invoice advertises support for `var_onion_optin`.
	pub fn supports_variable_length_onion(&self) -> bool {
		self.inner.supports_variable_length_onion()
	}

	/// Whether the invoice requires `var_onion_optin`.
	pub fn requires_variable_length_onion(&self) -> bool {
		self.inner.requires_variable_length_onion()
	}

	/// Whether the invoice advertises support for `payment_secret`.
	pub fn supports_payment_secret(&self) -> bool {
		self.inner.supports_payment_secret()
	}

	/// Whether the invoice requires `payment_secret`.
	pub fn requires_payment_secret(&self) -> bool {
		self.inner.requires_payment_secret()
	}

	/// Whether the invoice advertises support for `basic_mpp`.
	pub fn supports_basic_mpp(&self) -> bool {
		self.inner.supports_basic_mpp()
	}

	/// Whether the invoice requires `basic_mpp`.
	pub fn requires_basic_mpp(&self) -> bool {
		self.inner.requires_basic_mpp()
	}

	/// Whether the invoice advertises support for `payment_metadata`.
	pub fn supports_payment_metadata(&self) -> bool {
		self.inner.supports_payment_metadata()
	}

	/// Whether the invoice requires `payment_metadata`.
	pub fn requires_payment_metadata(&self) -> bool {
		self.inner.requires_payment_metadata()
	}

	/// Whether the invoice advertises support for `option_trampoline`.
	pub fn supports_trampoline_routing(&self) -> bool {
		self.inner.supports_trampoline_routing()
	}

	/// Whether the invoice requires `option_trampoline`.
	pub fn requires_trampoline_routing(&self) -> bool {
		self.inner.requires_trampoline_routing()
	}
}

impl From<LdkBolt11InvoiceFeatures> for Bolt11InvoiceFeatures {
	fn from(features: LdkBolt11InvoiceFeatures) -> Self {
		Self { inner: features }
	}
}

/// Protocol features for BOLT12 invoices.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Eq)]
pub struct Bolt12InvoiceFeatures {
	pub(crate) inner: LdkBolt12InvoiceFeatures,
}

#[uniffi::export]
impl Bolt12InvoiceFeatures {
	/// Constructs BOLT12 invoice features from big-endian BOLT 9 encoded bytes.
	#[uniffi::constructor]
	pub fn from_bytes(bytes: &[u8]) -> Self {
		Self { inner: LdkBolt12InvoiceFeatures::from_be_bytes(bytes.to_vec()) }
	}

	/// Returns the BOLT 9 big-endian encoded representation, without a length prefix.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.inner.le_flags().iter().rev().copied().collect()
	}

	/// Whether the invoice advertises support for `basic_mpp`.
	pub fn supports_basic_mpp(&self) -> bool {
		self.inner.supports_basic_mpp()
	}

	/// Whether the invoice requires `basic_mpp`.
	pub fn requires_basic_mpp(&self) -> bool {
		self.inner.requires_basic_mpp()
	}

	/// Whether the invoice advertises support for `option_trampoline`.
	pub fn supports_trampoline_routing(&self) -> bool {
		self.inner.supports_trampoline_routing()
	}

	/// Whether the invoice requires `option_trampoline`.
	pub fn requires_trampoline_routing(&self) -> bool {
		self.inner.requires_trampoline_routing()
	}
}

impl From<LdkBolt12InvoiceFeatures> for Bolt12InvoiceFeatures {
	fn from(features: LdkBolt12InvoiceFeatures) -> Self {
		Self { inner: features }
	}
}

/// Protocol features for BOLT12 offers.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Eq)]
pub struct OfferFeatures {
	pub(crate) inner: LdkOfferFeatures,
}

#[uniffi::export]
impl OfferFeatures {
	/// Constructs BOLT12 offer features from big-endian BOLT 9 encoded bytes.
	#[uniffi::constructor]
	pub fn from_bytes(bytes: &[u8]) -> Self {
		Self { inner: LdkOfferFeatures::from_be_bytes(bytes.to_vec()) }
	}

	/// Returns the BOLT 9 big-endian encoded representation, without a length prefix.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.inner.le_flags().iter().rev().copied().collect()
	}
}

impl From<LdkOfferFeatures> for OfferFeatures {
	fn from(features: LdkOfferFeatures) -> Self {
		Self { inner: features }
	}
}

/// Protocol features for BOLT12 invoice requests.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Eq)]
pub struct InvoiceRequestFeatures {
	pub(crate) inner: LdkInvoiceRequestFeatures,
}

#[uniffi::export]
impl InvoiceRequestFeatures {
	/// Constructs BOLT12 invoice request features from big-endian BOLT 9 encoded bytes.
	#[uniffi::constructor]
	pub fn from_bytes(bytes: &[u8]) -> Self {
		Self { inner: LdkInvoiceRequestFeatures::from_be_bytes(bytes.to_vec()) }
	}

	/// Returns the BOLT 9 big-endian encoded representation, without a length prefix.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.inner.le_flags().iter().rev().copied().collect()
	}
}

impl From<LdkInvoiceRequestFeatures> for InvoiceRequestFeatures {
	fn from(features: LdkInvoiceRequestFeatures) -> Self {
		Self { inner: features }
	}
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Eq)]
pub struct NodeFeatures {
	pub(crate) inner: LdkNodeFeatures,
}

#[uniffi::export]
impl NodeFeatures {
	/// Constructs node features from big-endian BOLT 9 encoded bytes.
	#[uniffi::constructor]
	pub fn from_bytes(bytes: &[u8]) -> Self {
		Self { inner: LdkNodeFeatures::from_be_bytes(bytes.to_vec()) }
	}

	/// Returns the BOLT 9 big-endian encoded representation of these features.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.inner.le_flags().iter().rev().copied().collect()
	}

	/// Whether this node's `node_announcement` advertises support for `option_data_loss_protect`.
	pub fn supports_data_loss_protect(&self) -> bool {
		self.inner.supports_data_loss_protect()
	}

	/// Whether this node's `node_announcement` requires `option_data_loss_protect`.
	pub fn requires_data_loss_protect(&self) -> bool {
		self.inner.requires_data_loss_protect()
	}

	/// Whether this node's `node_announcement` advertises support for `option_upfront_shutdown_script`.
	pub fn supports_upfront_shutdown_script(&self) -> bool {
		self.inner.supports_upfront_shutdown_script()
	}

	/// Whether this node's `node_announcement` requires `option_upfront_shutdown_script`.
	pub fn requires_upfront_shutdown_script(&self) -> bool {
		self.inner.requires_upfront_shutdown_script()
	}

	/// Whether this node's `node_announcement` advertises support for `gossip_queries`.
	pub fn supports_gossip_queries(&self) -> bool {
		self.inner.supports_gossip_queries()
	}

	/// Whether this node's `node_announcement` requires `gossip_queries`.
	pub fn requires_gossip_queries(&self) -> bool {
		self.inner.requires_gossip_queries()
	}

	/// Whether this node's `node_announcement` advertises support for `var_onion_optin`.
	pub fn supports_variable_length_onion(&self) -> bool {
		self.inner.supports_variable_length_onion()
	}

	/// Whether this node's `node_announcement` requires `var_onion_optin`.
	pub fn requires_variable_length_onion(&self) -> bool {
		self.inner.requires_variable_length_onion()
	}

	/// Whether this node's `node_announcement` advertises support for `option_static_remotekey`.
	pub fn supports_static_remote_key(&self) -> bool {
		self.inner.supports_static_remote_key()
	}

	/// Whether this node's `node_announcement` requires `option_static_remotekey`.
	pub fn requires_static_remote_key(&self) -> bool {
		self.inner.requires_static_remote_key()
	}

	/// Whether this node's `node_announcement` advertises support for `payment_secret`.
	pub fn supports_payment_secret(&self) -> bool {
		self.inner.supports_payment_secret()
	}

	/// Whether this node's `node_announcement` requires `payment_secret`.
	pub fn requires_payment_secret(&self) -> bool {
		self.inner.requires_payment_secret()
	}

	/// Whether this node's `node_announcement` advertises support for `basic_mpp`.
	pub fn supports_basic_mpp(&self) -> bool {
		self.inner.supports_basic_mpp()
	}

	/// Whether this node's `node_announcement` requires `basic_mpp`.
	pub fn requires_basic_mpp(&self) -> bool {
		self.inner.requires_basic_mpp()
	}

	/// Whether this node's `node_announcement` advertises support for `option_support_large_channel`.
	pub fn supports_wumbo(&self) -> bool {
		self.inner.supports_wumbo()
	}

	/// Whether this node's `node_announcement` requires `option_support_large_channel`.
	pub fn requires_wumbo(&self) -> bool {
		self.inner.requires_wumbo()
	}

	/// Whether this node's `node_announcement` advertises support for `option_anchors_nonzero_fee_htlc_tx`.
	pub fn supports_anchors_nonzero_fee_htlc_tx(&self) -> bool {
		self.inner.supports_anchors_nonzero_fee_htlc_tx()
	}

	/// Whether this node's `node_announcement` requires `option_anchors_nonzero_fee_htlc_tx`.
	pub fn requires_anchors_nonzero_fee_htlc_tx(&self) -> bool {
		self.inner.requires_anchors_nonzero_fee_htlc_tx()
	}

	/// Whether this node's `node_announcement` advertises support for `option_anchors_zero_fee_htlc_tx`.
	pub fn supports_anchors_zero_fee_htlc_tx(&self) -> bool {
		self.inner.supports_anchors_zero_fee_htlc_tx()
	}

	/// Whether this node's `node_announcement` requires `option_anchors_zero_fee_htlc_tx`.
	pub fn requires_anchors_zero_fee_htlc_tx(&self) -> bool {
		self.inner.requires_anchors_zero_fee_htlc_tx()
	}

	/// Whether this node's `node_announcement` advertises support for `option_route_blinding`.
	pub fn supports_route_blinding(&self) -> bool {
		self.inner.supports_route_blinding()
	}

	/// Whether this node's `node_announcement` requires `option_route_blinding`.
	pub fn requires_route_blinding(&self) -> bool {
		self.inner.requires_route_blinding()
	}

	/// Whether this node's `node_announcement` advertises support for `opt_shutdown_anysegwit`.
	pub fn supports_shutdown_anysegwit(&self) -> bool {
		self.inner.supports_shutdown_anysegwit()
	}

	/// Whether this node's `node_announcement` requires `opt_shutdown_anysegwit`.
	pub fn requires_shutdown_anysegwit(&self) -> bool {
		self.inner.requires_shutdown_anysegwit()
	}

	/// Whether this node's `node_announcement` advertises support for `option_dual_fund`.
	pub fn supports_dual_fund(&self) -> bool {
		self.inner.supports_dual_fund()
	}

	/// Whether this node's `node_announcement` requires `option_dual_fund`.
	pub fn requires_dual_fund(&self) -> bool {
		self.inner.requires_dual_fund()
	}

	/// Whether this node's `node_announcement` advertises support for `option_taproot`.
	pub fn supports_taproot(&self) -> bool {
		self.inner.supports_taproot()
	}

	/// Whether this node's `node_announcement` requires `option_taproot`.
	pub fn requires_taproot(&self) -> bool {
		self.inner.requires_taproot()
	}

	/// Whether this node's `node_announcement` advertises support for `option_quiesce`.
	pub fn supports_quiescence(&self) -> bool {
		self.inner.supports_quiescence()
	}

	/// Whether this node's `node_announcement` requires `option_quiesce`.
	pub fn requires_quiescence(&self) -> bool {
		self.inner.requires_quiescence()
	}

	/// Whether this node's `node_announcement` advertises support for `option_onion_messages`.
	pub fn supports_onion_messages(&self) -> bool {
		self.inner.supports_onion_messages()
	}

	/// Whether this node's `node_announcement` requires `option_onion_messages`.
	pub fn requires_onion_messages(&self) -> bool {
		self.inner.requires_onion_messages()
	}

	/// Whether this node's `node_announcement` advertises support for `option_provide_storage`.
	pub fn supports_provide_storage(&self) -> bool {
		self.inner.supports_provide_storage()
	}

	/// Whether this node's `node_announcement` requires `option_provide_storage`.
	pub fn requires_provide_storage(&self) -> bool {
		self.inner.requires_provide_storage()
	}

	/// Whether this node's `node_announcement` advertises support for `option_channel_type`.
	pub fn supports_channel_type(&self) -> bool {
		self.inner.supports_channel_type()
	}

	/// Whether this node's `node_announcement` requires `option_channel_type`.
	pub fn requires_channel_type(&self) -> bool {
		self.inner.requires_channel_type()
	}

	/// Whether this node's `node_announcement` advertises support for `option_scid_alias`.
	pub fn supports_scid_privacy(&self) -> bool {
		self.inner.supports_scid_privacy()
	}

	/// Whether this node's `node_announcement` requires `option_scid_alias`.
	pub fn requires_scid_privacy(&self) -> bool {
		self.inner.requires_scid_privacy()
	}

	/// Whether this node's `node_announcement` advertises support for `option_zeroconf`.
	pub fn supports_zero_conf(&self) -> bool {
		self.inner.supports_zero_conf()
	}

	/// Whether this node's `node_announcement` requires `option_zeroconf`.
	pub fn requires_zero_conf(&self) -> bool {
		self.inner.requires_zero_conf()
	}

	/// Whether this node's `node_announcement` advertises support for `keysend`.
	pub fn supports_keysend(&self) -> bool {
		self.inner.supports_keysend()
	}

	/// Whether this node's `node_announcement` requires `keysend`.
	pub fn requires_keysend(&self) -> bool {
		self.inner.requires_keysend()
	}

	/// Whether this node's `node_announcement` advertises support for `option_trampoline`.
	pub fn supports_trampoline_routing(&self) -> bool {
		self.inner.supports_trampoline_routing()
	}

	/// Whether this node's `node_announcement` requires `option_trampoline`.
	pub fn requires_trampoline_routing(&self) -> bool {
		self.inner.requires_trampoline_routing()
	}

	/// Whether this node's `node_announcement` advertises support for `option_simple_close`.
	pub fn supports_simple_close(&self) -> bool {
		self.inner.supports_simple_close()
	}

	/// Whether this node's `node_announcement` requires `option_simple_close`.
	pub fn requires_simple_close(&self) -> bool {
		self.inner.requires_simple_close()
	}

	/// Whether this node's `node_announcement` advertises support for `option_splice`.
	pub fn supports_splicing(&self) -> bool {
		self.inner.supports_splicing()
	}

	/// Whether this node's `node_announcement` requires `option_splice`.
	pub fn requires_splicing(&self) -> bool {
		self.inner.requires_splicing()
	}

	/// Whether this node's `node_announcement` advertises support for `option_zero_fee_commitments`.
	pub fn supports_anchor_zero_fee_commitments(&self) -> bool {
		self.inner.supports_anchor_zero_fee_commitments()
	}

	/// Whether this node's `node_announcement` requires `option_zero_fee_commitments`.
	pub fn requires_anchor_zero_fee_commitments(&self) -> bool {
		self.inner.requires_anchor_zero_fee_commitments()
	}

	/// Whether this node's `node_announcement` advertises support for HTLC hold.
	pub fn supports_htlc_hold(&self) -> bool {
		self.inner.supports_htlc_hold()
	}

	/// Whether this node's `node_announcement` requires HTLC hold.
	pub fn requires_htlc_hold(&self) -> bool {
		self.inner.requires_htlc_hold()
	}

	/// Whether this node's `node_announcement` advertises support for DNS resolution.
	pub fn supports_dns_resolution(&self) -> bool {
		self.inner.supports_dns_resolution()
	}

	/// Whether this node's `node_announcement` requires DNS resolution.
	pub fn requires_dns_resolution(&self) -> bool {
		self.inner.requires_dns_resolution()
	}
}

impl From<LdkNodeFeatures> for NodeFeatures {
	fn from(features: LdkNodeFeatures) -> Self {
		Self { inner: features }
	}
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Eq)]
pub struct ChannelFeatures {
	pub(crate) inner: LdkChannelFeatures,
}

#[uniffi::export]
impl ChannelFeatures {
	/// Constructs channel features from big-endian BOLT 9 encoded bytes.
	#[uniffi::constructor]
	pub fn from_bytes(bytes: &[u8]) -> Self {
		Self { inner: LdkChannelFeatures::from_be_bytes(bytes.to_vec()) }
	}

	/// Returns the BOLT 9 big-endian encoded representation of these features.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.inner.le_flags().iter().rev().copied().collect()
	}
}

impl From<LdkChannelFeatures> for ChannelFeatures {
	fn from(features: LdkChannelFeatures) -> Self {
		Self { inner: features }
	}
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Eq)]
pub struct ChannelTypeFeatures {
	pub(crate) inner: LdkChannelTypeFeatures,
}

#[uniffi::export]
impl ChannelTypeFeatures {
	/// Constructs channel type features from big-endian BOLT 9 encoded bytes.
	#[uniffi::constructor]
	pub fn from_bytes(bytes: &[u8]) -> Self {
		Self { inner: LdkChannelTypeFeatures::from_be_bytes(bytes.to_vec()) }
	}

	/// Returns the BOLT 9 big-endian encoded representation of these features.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.inner.encode()
	}

	/// Whether this channel type advertises support for `option_static_remotekey`.
	pub fn supports_static_remote_key(&self) -> bool {
		self.inner.supports_static_remote_key()
	}

	/// Whether this channel type requires `option_static_remotekey`.
	pub fn requires_static_remote_key(&self) -> bool {
		self.inner.requires_static_remote_key()
	}

	/// Whether this channel type advertises support for `option_anchors_zero_fee_htlc_tx`.
	pub fn supports_anchors_zero_fee_htlc_tx(&self) -> bool {
		self.inner.supports_anchors_zero_fee_htlc_tx()
	}

	/// Whether this channel type requires `option_anchors_zero_fee_htlc_tx`.
	pub fn requires_anchors_zero_fee_htlc_tx(&self) -> bool {
		self.inner.requires_anchors_zero_fee_htlc_tx()
	}

	/// Whether this channel type advertises support for `option_anchors_nonzero_fee_htlc_tx`.
	pub fn supports_anchors_nonzero_fee_htlc_tx(&self) -> bool {
		self.inner.supports_anchors_nonzero_fee_htlc_tx()
	}

	/// Whether this channel type requires `option_anchors_nonzero_fee_htlc_tx`.
	pub fn requires_anchors_nonzero_fee_htlc_tx(&self) -> bool {
		self.inner.requires_anchors_nonzero_fee_htlc_tx()
	}

	/// Whether this channel type advertises support for `option_taproot`.
	pub fn supports_taproot(&self) -> bool {
		self.inner.supports_taproot()
	}

	/// Whether this channel type requires `option_taproot`.
	pub fn requires_taproot(&self) -> bool {
		self.inner.requires_taproot()
	}

	/// Whether this channel type advertises support for `option_scid_alias`.
	pub fn supports_scid_privacy(&self) -> bool {
		self.inner.supports_scid_privacy()
	}

	/// Whether this channel type requires `option_scid_alias`.
	pub fn requires_scid_privacy(&self) -> bool {
		self.inner.requires_scid_privacy()
	}

	/// Whether this channel type advertises support for `option_zeroconf`.
	pub fn supports_zero_conf(&self) -> bool {
		self.inner.supports_zero_conf()
	}

	/// Whether this channel type requires `option_zeroconf`.
	pub fn requires_zero_conf(&self) -> bool {
		self.inner.requires_zero_conf()
	}

	/// Whether this channel type advertises support for `option_zero_fee_commitments`.
	pub fn supports_anchor_zero_fee_commitments(&self) -> bool {
		self.inner.supports_anchor_zero_fee_commitments()
	}

	/// Whether this channel type requires `option_zero_fee_commitments`.
	pub fn requires_anchor_zero_fee_commitments(&self) -> bool {
		self.inner.requires_anchor_zero_fee_commitments()
	}
}

impl From<LdkChannelTypeFeatures> for ChannelTypeFeatures {
	fn from(features: LdkChannelTypeFeatures) -> Self {
		Self { inner: features }
	}
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Eq)]
pub struct InitFeatures {
	pub(crate) inner: LdkInitFeatures,
}

#[uniffi::export]
impl InitFeatures {
	/// Constructs init features from big-endian BOLT 9 encoded bytes.
	#[uniffi::constructor]
	pub fn from_bytes(bytes: &[u8]) -> Self {
		Self { inner: LdkInitFeatures::from_be_bytes(bytes.to_vec()).into() }
	}

	/// Returns the BOLT 9 big-endian encoded representation of these features.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.inner.le_flags().iter().rev().copied().collect()
	}

	/// Whether the peer's `init` message advertises support for `option_static_remotekey`.
	pub fn supports_static_remote_key(&self) -> bool {
		self.inner.supports_static_remote_key()
	}

	/// Whether the peer's `init` message requires `option_static_remotekey`.
	pub fn requires_static_remote_key(&self) -> bool {
		self.inner.requires_static_remote_key()
	}

	/// Whether the peer's `init` message advertises support for `option_anchors_zero_fee_htlc_tx`.
	pub fn supports_anchors_zero_fee_htlc_tx(&self) -> bool {
		self.inner.supports_anchors_zero_fee_htlc_tx()
	}

	/// Whether the peer's `init` message requires `option_anchors_zero_fee_htlc_tx`.
	pub fn requires_anchors_zero_fee_htlc_tx(&self) -> bool {
		self.inner.requires_anchors_zero_fee_htlc_tx()
	}

	/// Whether the peer's `init` message advertises support for `option_anchors_nonzero_fee_htlc_tx`.
	pub fn supports_anchors_nonzero_fee_htlc_tx(&self) -> bool {
		self.inner.supports_anchors_nonzero_fee_htlc_tx()
	}

	/// Whether the peer's `init` message requires `option_anchors_nonzero_fee_htlc_tx`.
	pub fn requires_anchors_nonzero_fee_htlc_tx(&self) -> bool {
		self.inner.requires_anchors_nonzero_fee_htlc_tx()
	}

	/// Whether the peer's `init` message advertises support for `option_support_large_channel`.
	pub fn supports_wumbo(&self) -> bool {
		self.inner.supports_wumbo()
	}

	/// Whether the peer's `init` message requires `option_support_large_channel`.
	pub fn requires_wumbo(&self) -> bool {
		self.inner.requires_wumbo()
	}

	/// Whether the peer's `init` message advertises support for `option_route_blinding`.
	pub fn supports_route_blinding(&self) -> bool {
		self.inner.supports_route_blinding()
	}

	/// Whether the peer's `init` message requires `option_route_blinding`.
	pub fn requires_route_blinding(&self) -> bool {
		self.inner.requires_route_blinding()
	}

	/// Whether the peer's `init` message advertises support for `option_onion_messages`.
	pub fn supports_onion_messages(&self) -> bool {
		self.inner.supports_onion_messages()
	}

	/// Whether the peer's `init` message requires `option_onion_messages`.
	pub fn requires_onion_messages(&self) -> bool {
		self.inner.requires_onion_messages()
	}

	/// Whether the peer's `init` message advertises support for `option_scid_alias`.
	pub fn supports_scid_privacy(&self) -> bool {
		self.inner.supports_scid_privacy()
	}

	/// Whether the peer's `init` message requires `option_scid_alias`.
	pub fn requires_scid_privacy(&self) -> bool {
		self.inner.requires_scid_privacy()
	}

	/// Whether the peer's `init` message advertises support for `option_zeroconf`.
	pub fn supports_zero_conf(&self) -> bool {
		self.inner.supports_zero_conf()
	}

	/// Whether the peer's `init` message requires `option_zeroconf`.
	pub fn requires_zero_conf(&self) -> bool {
		self.inner.requires_zero_conf()
	}

	/// Whether the peer's `init` message advertises support for `option_dual_fund`.
	pub fn supports_dual_fund(&self) -> bool {
		self.inner.supports_dual_fund()
	}

	/// Whether the peer's `init` message requires `option_dual_fund`.
	pub fn requires_dual_fund(&self) -> bool {
		self.inner.requires_dual_fund()
	}

	/// Whether the peer's `init` message advertises support for `option_quiesce`.
	pub fn supports_quiescence(&self) -> bool {
		self.inner.supports_quiescence()
	}

	/// Whether the peer's `init` message requires `option_quiesce`.
	pub fn requires_quiescence(&self) -> bool {
		self.inner.requires_quiescence()
	}

	/// Whether the peer's `init` message advertises support for `option_data_loss_protect`.
	pub fn supports_data_loss_protect(&self) -> bool {
		self.inner.supports_data_loss_protect()
	}

	/// Whether the peer's `init` message requires `option_data_loss_protect`.
	pub fn requires_data_loss_protect(&self) -> bool {
		self.inner.requires_data_loss_protect()
	}

	/// Whether the peer's `init` message advertises support for `option_upfront_shutdown_script`.
	pub fn supports_upfront_shutdown_script(&self) -> bool {
		self.inner.supports_upfront_shutdown_script()
	}

	/// Whether the peer's `init` message requires `option_upfront_shutdown_script`.
	pub fn requires_upfront_shutdown_script(&self) -> bool {
		self.inner.requires_upfront_shutdown_script()
	}

	/// Whether the peer's `init` message advertises support for `gossip_queries`.
	pub fn supports_gossip_queries(&self) -> bool {
		self.inner.supports_gossip_queries()
	}

	/// Whether the peer's `init` message requires `gossip_queries`.
	pub fn requires_gossip_queries(&self) -> bool {
		self.inner.requires_gossip_queries()
	}

	/// Whether the peer's `init` message advertises support for `var_onion_optin`.
	pub fn supports_variable_length_onion(&self) -> bool {
		self.inner.supports_variable_length_onion()
	}

	/// Whether the peer's `init` message requires `var_onion_optin`.
	pub fn requires_variable_length_onion(&self) -> bool {
		self.inner.requires_variable_length_onion()
	}

	/// Whether the peer's `init` message advertises support for `payment_secret`.
	pub fn supports_payment_secret(&self) -> bool {
		self.inner.supports_payment_secret()
	}

	/// Whether the peer's `init` message requires `payment_secret`.
	pub fn requires_payment_secret(&self) -> bool {
		self.inner.requires_payment_secret()
	}

	/// Whether the peer's `init` message advertises support for `basic_mpp`.
	pub fn supports_basic_mpp(&self) -> bool {
		self.inner.supports_basic_mpp()
	}

	/// Whether the peer's `init` message requires `basic_mpp`.
	pub fn requires_basic_mpp(&self) -> bool {
		self.inner.requires_basic_mpp()
	}

	/// Whether the peer's `init` message advertises support for `opt_shutdown_anysegwit`.
	pub fn supports_shutdown_anysegwit(&self) -> bool {
		self.inner.supports_shutdown_anysegwit()
	}

	/// Whether the peer's `init` message requires `opt_shutdown_anysegwit`.
	pub fn requires_shutdown_anysegwit(&self) -> bool {
		self.inner.requires_shutdown_anysegwit()
	}

	/// Whether the peer's `init` message advertises support for `option_channel_type`.
	pub fn supports_channel_type(&self) -> bool {
		self.inner.supports_channel_type()
	}

	/// Whether the peer's `init` message requires `option_channel_type`.
	pub fn requires_channel_type(&self) -> bool {
		self.inner.requires_channel_type()
	}

	/// Whether the peer's `init` message advertises support for `option_trampoline`.
	pub fn supports_trampoline_routing(&self) -> bool {
		self.inner.supports_trampoline_routing()
	}

	/// Whether the peer's `init` message requires `option_trampoline`.
	pub fn requires_trampoline_routing(&self) -> bool {
		self.inner.requires_trampoline_routing()
	}

	/// Whether the peer's `init` message advertises support for `option_simple_close`.
	pub fn supports_simple_close(&self) -> bool {
		self.inner.supports_simple_close()
	}

	/// Whether the peer's `init` message requires `option_simple_close`.
	pub fn requires_simple_close(&self) -> bool {
		self.inner.requires_simple_close()
	}

	/// Whether the peer's `init` message advertises support for `option_splice`.
	pub fn supports_splicing(&self) -> bool {
		self.inner.supports_splicing()
	}

	/// Whether the peer's `init` message requires `option_splice`.
	pub fn requires_splicing(&self) -> bool {
		self.inner.requires_splicing()
	}

	/// Whether the peer's `init` message advertises support for `option_provide_storage`.
	pub fn supports_provide_storage(&self) -> bool {
		self.inner.supports_provide_storage()
	}

	/// Whether the peer's `init` message requires `option_provide_storage`.
	pub fn requires_provide_storage(&self) -> bool {
		self.inner.requires_provide_storage()
	}

	/// Whether the peer's `init` message set `initial_routing_sync`.
	pub fn initial_routing_sync(&self) -> bool {
		self.inner.initial_routing_sync()
	}

	/// Whether the peer's `init` message advertises support for `option_taproot`.
	pub fn supports_taproot(&self) -> bool {
		self.inner.supports_taproot()
	}

	/// Whether the peer's `init` message requires `option_taproot`.
	pub fn requires_taproot(&self) -> bool {
		self.inner.requires_taproot()
	}

	/// Whether the peer's `init` message advertises support for `option_zero_fee_commitments`.
	pub fn supports_anchor_zero_fee_commitments(&self) -> bool {
		self.inner.supports_anchor_zero_fee_commitments()
	}

	/// Whether the peer's `init` message requires `option_zero_fee_commitments`.
	pub fn requires_anchor_zero_fee_commitments(&self) -> bool {
		self.inner.requires_anchor_zero_fee_commitments()
	}

	/// Whether the peer's `init` message advertises support for HTLC hold.
	pub fn supports_htlc_hold(&self) -> bool {
		self.inner.supports_htlc_hold()
	}

	/// Whether the peer's `init` message requires HTLC hold.
	pub fn requires_htlc_hold(&self) -> bool {
		self.inner.requires_htlc_hold()
	}
}

impl From<LdkInitFeatures> for InitFeatures {
	fn from(ldk_init: LdkInitFeatures) -> Self {
		Self { inner: ldk_init }
	}
}
/// Information needed for constructing an invoice route hint for this channel.
#[uniffi::remote(Record)]
pub struct CounterpartyForwardingInfo {
	/// Base routing fee in millisatoshis.
	pub fee_base_msat: u32,
	/// Amount in millionths of a satoshi the channel will charge per transferred satoshi.
	pub fee_proportional_millionths: u32,
	/// The minimum difference in cltv_expiry between an ingoing HTLC and its outgoing counterpart,
	/// such that the outgoing HTLC is forwardable to this counterparty.
	pub cltv_expiry_delta: u16,
}

/// Server-side configuration options for [bLIP-55 / LSPS5] webhook registration.
///
/// [bLIP-55 / LSPS5]: https://github.com/lightning/blips/blob/master/blip-0055.md
#[uniffi::remote(Record)]
pub struct LSPS5ServiceConfig {
	/// Maximum number of webhooks allowed per client.
	pub max_webhooks_per_client: u32,
}

#[cfg(test)]
mod tests {
	use std::time::{SystemTime, UNIX_EPOCH};

	use lightning::offers::offer::{OfferBuilder, Quantity as LdkQuantity};
	use lightning::offers::refund::RefundBuilder;

	use super::*;

	#[test]
	fn test_feature_bytes_roundtrip() {
		for bytes in [vec![], vec![2], vec![0x80, 0, 0, 0, 0, 0, 0], vec![1; 126]] {
			let node_features = NodeFeatures::from_bytes(&bytes);
			assert_eq!(node_features.to_bytes(), bytes);
			assert_eq!(NodeFeatures::from_bytes(&node_features.to_bytes()), node_features);

			let init_features = InitFeatures::from_bytes(&bytes);
			assert_eq!(init_features.to_bytes(), bytes);
			assert_eq!(InitFeatures::from_bytes(&init_features.to_bytes()), init_features);

			let features = Bolt11InvoiceFeatures::from_bytes(&bytes);
			assert_eq!(features.to_bytes(), bytes);
			assert_eq!(Bolt11InvoiceFeatures::from_bytes(&features.to_bytes()), features);

			let features = Bolt12InvoiceFeatures::from_bytes(&bytes);
			assert_eq!(features.to_bytes(), bytes);
			assert_eq!(Bolt12InvoiceFeatures::from_bytes(&features.to_bytes()), features);

			let features = OfferFeatures::from_bytes(&bytes);
			assert_eq!(features.to_bytes(), bytes);
			assert_eq!(OfferFeatures::from_bytes(&features.to_bytes()), features);

			let features = InvoiceRequestFeatures::from_bytes(&bytes);
			assert_eq!(features.to_bytes(), bytes);
			assert_eq!(InvoiceRequestFeatures::from_bytes(&features.to_bytes()), features);
		}
	}

	#[test]
	fn test_invoice_feature_accessors() {
		// Bolt11InvoiceFeatures: variable_length_onion, optional bit 9 and required bit 8.
		let optional = Bolt11InvoiceFeatures::from_bytes(&[2, 0]);
		let required = Bolt11InvoiceFeatures::from_bytes(&[1, 0]);
		assert!(optional.supports_variable_length_onion());
		assert!(!optional.requires_variable_length_onion());
		assert!(required.supports_variable_length_onion());
		assert!(required.requires_variable_length_onion());

		// Bolt11InvoiceFeatures: payment_secret, optional bit 15 and required bit 14.
		let optional = Bolt11InvoiceFeatures::from_bytes(&[128, 0]);
		let required = Bolt11InvoiceFeatures::from_bytes(&[64, 0]);
		assert!(optional.supports_payment_secret());
		assert!(!optional.requires_payment_secret());
		assert!(required.supports_payment_secret());
		assert!(required.requires_payment_secret());

		// Bolt11InvoiceFeatures: basic_mpp, optional bit 17 and required bit 16.
		let optional = Bolt11InvoiceFeatures::from_bytes(&[2, 0, 0]);
		let required = Bolt11InvoiceFeatures::from_bytes(&[1, 0, 0]);
		assert!(optional.supports_basic_mpp());
		assert!(!optional.requires_basic_mpp());
		assert!(required.supports_basic_mpp());
		assert!(required.requires_basic_mpp());

		// Bolt11InvoiceFeatures: payment_metadata, optional bit 49 and required bit 48.
		let optional = Bolt11InvoiceFeatures::from_bytes(&[2, 0, 0, 0, 0, 0, 0]);
		let required = Bolt11InvoiceFeatures::from_bytes(&[1, 0, 0, 0, 0, 0, 0]);
		assert!(optional.supports_payment_metadata());
		assert!(!optional.requires_payment_metadata());
		assert!(required.supports_payment_metadata());
		assert!(required.requires_payment_metadata());

		// Bolt11InvoiceFeatures: trampoline_routing, optional bit 57 and required bit 56.
		let optional = Bolt11InvoiceFeatures::from_bytes(&[2, 0, 0, 0, 0, 0, 0, 0]);
		let required = Bolt11InvoiceFeatures::from_bytes(&[1, 0, 0, 0, 0, 0, 0, 0]);
		assert!(optional.supports_trampoline_routing());
		assert!(!optional.requires_trampoline_routing());
		assert!(required.supports_trampoline_routing());
		assert!(required.requires_trampoline_routing());

		// Bolt12InvoiceFeatures: basic_mpp, optional bit 17 and required bit 16.
		let optional = Bolt12InvoiceFeatures::from_bytes(&[2, 0, 0]);
		let required = Bolt12InvoiceFeatures::from_bytes(&[1, 0, 0]);
		assert!(optional.supports_basic_mpp());
		assert!(!optional.requires_basic_mpp());
		assert!(required.supports_basic_mpp());
		assert!(required.requires_basic_mpp());

		// Bolt12InvoiceFeatures: trampoline_routing, optional bit 57 and required bit 56.
		let optional = Bolt12InvoiceFeatures::from_bytes(&[2, 0, 0, 0, 0, 0, 0, 0]);
		let required = Bolt12InvoiceFeatures::from_bytes(&[1, 0, 0, 0, 0, 0, 0, 0]);
		assert!(optional.supports_trampoline_routing());
		assert!(!optional.requires_trampoline_routing());
		assert!(required.supports_trampoline_routing());
		assert!(required.requires_trampoline_routing());
	}

	fn create_test_bolt11_invoice() -> (LdkBolt11Invoice, Bolt11Invoice) {
		let invoice_string = "lnbc1pn8g249pp5f6ytj32ty90jhvw69enf30hwfgdhyymjewywcmfjevflg6s4z86qdqqcqzzgxqyz5vqrzjqwnvuc0u4txn35cafc7w94gxvq5p3cu9dd95f7hlrh0fvs46wpvhdfjjzh2j9f7ye5qqqqryqqqqthqqpysp5mm832athgcal3m7h35sc29j63lmgzvwc5smfjh2es65elc2ns7dq9qrsgqu2xcje2gsnjp0wn97aknyd3h58an7sjj6nhcrm40846jxphv47958c6th76whmec8ttr2wmg6sxwchvxmsc00kqrzqcga6lvsf9jtqgqy5yexa";
		let ldk_invoice: LdkBolt11Invoice = invoice_string.parse().unwrap();
		let wrapped_invoice = Bolt11Invoice::from(ldk_invoice.clone());
		(ldk_invoice, wrapped_invoice)
	}

	fn create_test_offer() -> (LdkOffer, Offer) {
		let pubkey = bitcoin::secp256k1::PublicKey::from_str(
			"02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619",
		)
		.unwrap();

		let expiry =
			(SystemTime::now() + Duration::from_secs(3600)).duration_since(UNIX_EPOCH).unwrap();

		let quantity = NonZeroU64::new(10_000).unwrap();

		let builder = OfferBuilder::new(pubkey)
			.description("Test offer description".to_string())
			.amount_msats(100_000)
			.issuer("Offer issuer".to_string())
			.absolute_expiry(expiry)
			.chain(Network::Bitcoin)
			.supported_quantity(LdkQuantity::Bounded(quantity))
			.metadata(vec![
				0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 0xba, 0xbe, 0x12, 0x34, 0x56, 0x78, 0x90, 0xab,
				0xcd, 0xef,
			])
			.unwrap();

		let ldk_offer = builder.build().unwrap();
		let wrapped_offer = Offer::from(ldk_offer.clone());

		(ldk_offer, wrapped_offer)
	}

	fn create_test_refund() -> (LdkRefund, Refund) {
		let payer_key = bitcoin::secp256k1::PublicKey::from_str(
			"02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619",
		)
		.unwrap();

		let expiry =
			(SystemTime::now() + Duration::from_secs(3600)).duration_since(UNIX_EPOCH).unwrap();

		let builder = RefundBuilder::new("Test refund".to_string().into(), payer_key, 100_000)
			.unwrap()
			.description("Test refund description".to_string())
			.absolute_expiry(expiry)
			.quantity(3)
			.issuer("test_issuer".to_string());

		let ldk_refund = builder.build().unwrap();
		let wrapped_refund = Refund::from(ldk_refund.clone());

		(ldk_refund, wrapped_refund)
	}

	fn create_test_bolt12_invoice() -> (LdkBolt12Invoice, Bolt12Invoice) {
		let invoice_hex = "0020a5b7104b95f17442d6638143ded62b02c2fda98cdf35841713fd0f44b59286560a000e04682cb028502006226e46111a0b59caaf126043eb5bbf28c34f3a5e332a1fc7b2b73cf188910f520227105601015821034b4f0765a115caeff6787a8fb2d976c02467a36aea32901539d76473817937c65904546573745a9c00000068000001000003e75203dee4b3e5d48650caf1faadda53ac6e0dc3f509cc5e9c46defb8aeeec14010348e84fab39b226b1e0696cb6fb40bdb293952c184cf02007fa6e983cd311d189004e7bd75ff9ef069642f2abfa5916099e5a16144e1a6d9b4f246624d3b57d2895d5d2e46fe8661e49717d1663ad2c07b023738370a3e44a960f683040b1862fe36e22347c2dbe429c51af377bdbe01ca0e103f295d1678c68b628957a53a820afcc25763cc67b38aca82067bdf52dc68c061a02575d91c01beca64cc09735c395e91d034841d3e61b58948da631192ce556b85b01028e2284ead4ce184981f4d0f387f8d47295d4fa1dab6a6ae3a417550ac1c8b1aa007b38c926212fbf23154c6ff707621d6eedafc4298b133111d90934bb9d5a2103f0c8e4a3f3daa992334aad300677f23b4285db2ee5caf0a0ecc39c6596c3c4e42318040bec46add3626501f6e422be9c791adc81ea5c83ff0bfa91b7d42bcac0ed128a640fe970da584cff80fd5c12a8ea9b546a2d63515343a933daa21c0000000000000000001800000000000000011d24b2dfac5200000000a404682ca218a820a4a878fb352e63673c05eb07e53563fc8022ff039ad4c66e65848a7cde7ee780aa022710ae03020000b02103800fd75bf6b1e7c5f3fab33a372f6599730e0fae7a30fa4e5c8fbc69c3a87981f0403c9a40e6c9d08e12b0a155101d23a170b4f5b38051b0a0a09a794ce49e820f65d50c8fad7518200d3a28331aa5c668a8f7d70206aaf8bea2e8f05f0904b6e033";

		let invoice_bytes = hex_utils::to_vec(invoice_hex).expect("Valid hex string");

		let ldk_invoice =
			LdkBolt12Invoice::try_from(invoice_bytes).expect("Valid Bolt12Invoice bytes");

		let wrapped_invoice = Bolt12Invoice { inner: ldk_invoice.clone() };

		(ldk_invoice, wrapped_invoice)
	}

	fn create_test_static_invoice(with_details: bool) -> (LdkStaticInvoice, StaticInvoice) {
		use bitcoin::secp256k1::{Secp256k1, SecretKey};
		use lightning::blinded_path::message::BlindedMessagePath;
		use lightning::blinded_path::BlindedHop;
		use lightning::ln::inbound_payment::ExpandedKey;
		use lightning::offers::nonce::Nonce;
		use lightning::offers::static_invoice::StaticInvoiceBuilder;

		let secp_ctx = Secp256k1::new();
		let node_id =
			PublicKey::from_secret_key(&secp_ctx, &SecretKey::from_slice(&[42; 32]).unwrap());
		let key = ExpandedKey::new([43; 32]);
		let nonce = Nonce::try_from(&[44; 16][..]).unwrap();
		let path = BlindedMessagePath::from_blinded_path(
			node_id,
			node_id,
			vec![BlindedHop { blinded_node_id: node_id, encrypted_payload: vec![0; 32] }],
		);
		let mut offer_builder =
			OfferBuilder::deriving_signing_pubkey(node_id, &key, nonce, &secp_ctx)
				.path(path.clone());
		if with_details {
			offer_builder = offer_builder
				.description("Static invoice description".to_string())
				.issuer("Static invoice issuer".to_string())
				.amount_msats(1000)
				.supported_quantity(LdkQuantity::Bounded(NonZeroU64::new(10).unwrap()))
				.chain(Network::Regtest)
				.absolute_expiry(
					(SystemTime::now() + Duration::from_secs(3600))
						.duration_since(UNIX_EPOCH)
						.unwrap(),
				);
		}
		let offer = offer_builder.build().unwrap();
		let (fixture, _) = create_test_bolt12_invoice();
		let mut builder = StaticInvoiceBuilder::for_offer_using_derived_keys(
			&offer,
			fixture.payment_paths().to_vec(),
			vec![path],
			Duration::from_secs(1),
			&key,
			nonce,
			&secp_ctx,
		)
		.unwrap();
		if with_details {
			builder = builder
				.relative_expiry(42)
				.fallback_v0_p2wpkh(&bitcoin::PublicKey::new(node_id).wpubkey_hash().unwrap());
		}
		let invoice = builder.build_and_sign(&secp_ctx).unwrap();
		assert_eq!(invoice.offer_id(), offer.id());
		let wrapped = StaticInvoice::from(invoice.clone());
		(invoice, wrapped)
	}

	#[test]
	fn test_static_invoice_properties() {
		use bitcoin::secp256k1::schnorr::Signature;

		for with_details in [false, true] {
			let (invoice, wrapped) = create_test_static_invoice(with_details);
			assert_eq!(Signature::from_slice(&wrapped.signature()).unwrap(), invoice.signature());
			assert_eq!(wrapped.offer_features().inner, *invoice.offer_features());
			assert_eq!(wrapped.invoice_features().inner, *invoice.invoice_features());
			assert_eq!(wrapped.offer_id(), invoice.offer_id());
			assert_eq!(wrapped.supported_quantity(), invoice.supported_quantity());
			assert_eq!(wrapped.invoice_description(), invoice.description().map(|v| v.to_string()));
			assert_eq!(wrapped.issuer(), invoice.issuer().map(|v| v.to_string()));
			assert_eq!(wrapped.amount(), invoice.amount().map(OfferAmount::from));
			assert_eq!(wrapped.metadata(), invoice.metadata().cloned());
			assert_eq!(wrapped.created_at(), 1);
			assert_eq!(wrapped.relative_expiry(), invoice.relative_expiry().as_secs());
			assert!(wrapped.is_expired());
			assert_eq!(
				wrapped.absolute_expiry_seconds(),
				invoice.absolute_expiry().map(|v| v.as_secs())
			);
			assert!(!wrapped.is_offer_expired());
			assert_eq!(wrapped.chain(), invoice.chain());
			assert_eq!(wrapped.network(), Network::from_chain_hash(invoice.chain()));
			assert_eq!(wrapped.signing_pubkey(), invoice.signing_pubkey());
			assert_eq!(wrapped.issuer_signing_pubkey(), invoice.issuer_signing_pubkey());
			assert_eq!(wrapped.fallback_addresses(), invoice.fallbacks());
			assert_eq!(wrapped.fallback_addresses().len(), usize::from(with_details));
		}
	}

	#[test]
	fn all_networks_roundtrip_through_ffi() {
		use uniffi::{Lift, Lower};

		for network in [
			Network::Bitcoin,
			Network::Testnet,
			Network::Testnet4,
			Network::Signet,
			Network::Regtest,
		] {
			let lowered = <Network as Lower<crate::UniFfiTag>>::lower(network);
			let lifted = <Network as Lift<crate::UniFfiTag>>::try_lift(lowered).unwrap();
			assert_eq!(lifted, network);
		}
	}

	#[test]
	fn test_channel_type_feature_accessors() {
		let mut optional = LdkChannelTypeFeatures::empty();
		optional.set_scid_privacy_optional();
		optional.set_zero_conf_optional();
		let optional = ChannelTypeFeatures::from(optional);
		assert!(optional.supports_scid_privacy());
		assert!(!optional.requires_scid_privacy());
		assert!(optional.supports_zero_conf());
		assert!(!optional.requires_zero_conf());

		let mut required = LdkChannelTypeFeatures::empty();
		required.set_scid_privacy_required();
		required.set_zero_conf_required();
		let required = ChannelTypeFeatures::from(required);
		assert!(required.supports_scid_privacy());
		assert!(required.requires_scid_privacy());
		assert!(required.supports_zero_conf());
		assert!(required.requires_zero_conf());
	}

	#[test]
	fn test_invoice_description_conversion() {
		let hash = "09d08d4865e8af9266f6cc7c0ae23a1d6bf868207cf8f7c5979b9f6ed850dfb0".to_string();
		let description = Bolt11InvoiceDescription::Hash { hash };
		let converted_description =
			lightning_invoice::Bolt11InvoiceDescription::try_from(&description).unwrap();
		let reconverted_description: Bolt11InvoiceDescription = converted_description.into();
		assert_eq!(description, reconverted_description);
	}

	#[test]
	fn test_bolt11_invoice_basic_properties() {
		let (ldk_invoice, wrapped_invoice) = create_test_bolt11_invoice();
		assert_eq!(
			wrapped_invoice.features().map(|f| f.inner.clone()),
			ldk_invoice.features().cloned()
		);

		assert_eq!(
			ldk_invoice.payment_hash().to_string(),
			wrapped_invoice.payment_hash().to_string()
		);
		assert_eq!(ldk_invoice.amount_milli_satoshis(), wrapped_invoice.amount_milli_satoshis());

		assert_eq!(
			ldk_invoice.min_final_cltv_expiry_delta(),
			wrapped_invoice.min_final_cltv_expiry_delta()
		);
		assert_eq!(
			ldk_invoice.payment_secret().0.to_vec(),
			wrapped_invoice.payment_secret().0.to_vec()
		);

		assert_eq!(ldk_invoice.network(), wrapped_invoice.network());
		assert_eq!(
			format!("{:?}", ldk_invoice.currency()),
			format!("{:?}", wrapped_invoice.currency())
		);
	}

	#[test]
	fn test_bolt11_invoice_time_related_fields() {
		let (ldk_invoice, wrapped_invoice) = create_test_bolt11_invoice();

		assert_eq!(ldk_invoice.expiry_time().as_secs(), wrapped_invoice.expiry_time_seconds());
		assert_eq!(
			ldk_invoice.duration_until_expiry().as_secs(),
			wrapped_invoice.seconds_until_expiry()
		);
		assert_eq!(
			ldk_invoice.duration_since_epoch().as_secs(),
			wrapped_invoice.seconds_since_epoch()
		);

		let future_time = Duration::from_secs(wrapped_invoice.seconds_since_epoch() + 10000);
		assert!(!ldk_invoice.would_expire(future_time));
		assert!(!wrapped_invoice.would_expire(future_time.as_secs()));
	}

	#[test]
	fn test_bolt11_invoice_payment_metadata() {
		use bitcoin::secp256k1::{Secp256k1, SecretKey};
		use lightning_invoice::{Currency, InvoiceBuilder};

		let secp_ctx = Secp256k1::new();
		let key = SecretKey::from_slice(&[42; 32]).unwrap();
		for metadata in [None, Some(vec![]), Some(vec![0, 0x80, 0xff])] {
			let builder = InvoiceBuilder::new(Currency::Regtest)
				.description("Test invoice".to_string())
				.payment_hash(PaymentHash([2; 32]))
				.payment_secret(PaymentSecret([3; 32]))
				.duration_since_epoch(Duration::from_secs(1))
				.min_final_cltv_expiry_delta(18);
			let sign = |message: &bitcoin::secp256k1::Message| {
				secp_ctx.sign_ecdsa_recoverable(message, &key)
			};
			let invoice = if let Some(bytes) = metadata.clone() {
				builder.payment_metadata(bytes).build_signed(sign).unwrap()
			} else {
				builder.build_signed(sign).unwrap()
			};
			let wrapped = Bolt11Invoice::from_str(&invoice.to_string()).unwrap();
			assert_eq!(wrapped.payment_metadata(), metadata);
		}
	}

	#[test]
	fn test_bolt11_invoice_description() {
		let (ldk_invoice, wrapped_invoice) = create_test_bolt11_invoice();

		let ldk_description = ldk_invoice.description();
		let wrapped_description = wrapped_invoice.invoice_description();

		match (ldk_description, &wrapped_description) {
			(
				lightning_invoice::Bolt11InvoiceDescriptionRef::Direct(ldk_description),
				Bolt11InvoiceDescription::Direct { description },
			) => {
				assert_eq!(ldk_description.to_string(), *description)
			},
			(
				lightning_invoice::Bolt11InvoiceDescriptionRef::Hash(ldk_hash),
				Bolt11InvoiceDescription::Hash { hash },
			) => {
				assert_eq!(hex_utils::to_string(ldk_hash.0.as_ref()), *hash)
			},
			_ => panic!("Description types don't match"),
		}
	}

	#[test]
	fn test_bolt11_invoice_route_hints() {
		let (ldk_invoice, wrapped_invoice) = create_test_bolt11_invoice();

		let wrapped_route_hints = wrapped_invoice.route_hints();
		let ldk_route_hints = ldk_invoice.route_hints();
		assert_eq!(ldk_route_hints.len(), wrapped_route_hints.len());

		let ldk_hop = &ldk_route_hints[0].0[0];
		let wrapped_hop = &wrapped_route_hints[0][0];
		assert_eq!(ldk_hop.src_node_id, wrapped_hop.src_node_id);
		assert_eq!(ldk_hop.short_channel_id, wrapped_hop.short_channel_id);
		assert_eq!(ldk_hop.cltv_expiry_delta, wrapped_hop.cltv_expiry_delta);
		assert_eq!(ldk_hop.htlc_minimum_msat, wrapped_hop.htlc_minimum_msat);
		assert_eq!(ldk_hop.htlc_maximum_msat, wrapped_hop.htlc_maximum_msat);
		assert_eq!(ldk_hop.fees.base_msat, wrapped_hop.fees.base_msat);
		assert_eq!(ldk_hop.fees.proportional_millionths, wrapped_hop.fees.proportional_millionths);
	}

	#[test]
	fn test_bolt11_invoice_roundtrip() {
		let (ldk_invoice, wrapped_invoice) = create_test_bolt11_invoice();

		let invoice_str = wrapped_invoice.to_string();
		let parsed_invoice: LdkBolt11Invoice = invoice_str.parse().unwrap();
		assert_eq!(ldk_invoice.payment_hash(), parsed_invoice.payment_hash(),);
	}

	#[test]
	fn test_offer_quantities() {
		use uniffi::{Lift, Lower};

		let (fixture, _) = create_test_offer();
		assert!(<NonZeroU64 as Lift<crate::UniFfiTag>>::try_lift(0).is_err());
		for quantity in [
			LdkQuantity::One,
			LdkQuantity::Unbounded,
			LdkQuantity::Bounded(NonZeroU64::MIN),
			LdkQuantity::Bounded(NonZeroU64::MAX),
		] {
			let offer = OfferBuilder::new(fixture.issuer_signing_pubkey().unwrap())
				.supported_quantity(quantity)
				.build()
				.unwrap();
			let wrapped = Offer::from_str(&offer.to_string()).unwrap();
			let actual = wrapped.supported_quantity();
			assert_eq!(actual, quantity);
			assert_eq!(wrapped.expects_quantity(), quantity != LdkQuantity::One);
			let lowered = <LdkQuantity as Lower<crate::UniFfiTag>>::lower(actual);
			let lifted = <LdkQuantity as Lift<crate::UniFfiTag>>::try_lift(lowered).unwrap();
			assert_eq!(lifted, quantity);
		}
	}

	#[test]
	fn test_offer() {
		let (ldk_offer, wrapped_offer) = create_test_offer();
		assert_eq!(wrapped_offer.offer_features().inner, *ldk_offer.offer_features());
		match (ldk_offer.description(), wrapped_offer.offer_description()) {
			(Some(ldk_desc), Some(wrapped_desc)) => {
				assert_eq!(ldk_desc.to_string(), wrapped_desc);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK offer had a description but wrapped offer did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped offer had a description but LDK offer did not!");
			},
		}

		match (ldk_offer.amount(), wrapped_offer.amount()) {
			(Some(ldk_amount), Some(wrapped_amount)) => {
				let ldk_amount: OfferAmount = ldk_amount.into();
				assert_eq!(ldk_amount, wrapped_amount);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK offer had an amount but wrapped offer did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped offer had an amount but LDK offer did not!");
			},
		}

		match (ldk_offer.issuer(), wrapped_offer.issuer()) {
			(Some(ldk_issuer), Some(wrapped_issuer)) => {
				assert_eq!(ldk_issuer.to_string(), wrapped_issuer);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK offer had an issuer but wrapped offer did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped offer had an issuer but LDK offer did not!");
			},
		}

		assert_eq!(ldk_offer.is_expired(), wrapped_offer.is_expired());
		assert_eq!(ldk_offer.id(), wrapped_offer.id());
		assert_eq!(ldk_offer.is_valid_quantity(10_000), wrapped_offer.is_valid_quantity(10_000));
		assert_eq!(ldk_offer.expects_quantity(), wrapped_offer.expects_quantity());
		assert_eq!(
			ldk_offer.supports_chain(Network::Bitcoin.chain_hash()),
			wrapped_offer.supports_network(Network::Bitcoin)
		);
		assert_eq!(
			ldk_offer.chains(),
			wrapped_offer.networks().iter().map(|c| c.chain_hash()).collect::<Vec<_>>()
		);
		assert_eq!(wrapped_offer.chains(), ldk_offer.chains());
		match (ldk_offer.metadata(), wrapped_offer.metadata()) {
			(Some(ldk_metadata), Some(wrapped_metadata)) => {
				assert_eq!(ldk_metadata.clone(), wrapped_metadata);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK offer had metadata but wrapped offer did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped offer had metadata but LDK offer did not!");
			},
		}

		match (ldk_offer.absolute_expiry(), wrapped_offer.absolute_expiry_seconds()) {
			(Some(ldk_expiry), Some(wrapped_expiry)) => {
				assert_eq!(ldk_expiry.as_secs(), wrapped_expiry);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK offer had an absolute expiry but wrapped offer did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped offer had an absolute expiry but LDK offer did not!");
			},
		}

		match (ldk_offer.issuer_signing_pubkey(), wrapped_offer.issuer_signing_pubkey()) {
			(Some(ldk_expiry_signing_pubkey), Some(wrapped_issuer_signing_pubkey)) => {
				assert_eq!(ldk_expiry_signing_pubkey, wrapped_issuer_signing_pubkey);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK offer had an issuer signing pubkey but wrapped offer did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped offer had an issuer signing pubkey but LDK offer did not!");
			},
		}
	}

	#[test]
	fn chain_hash_roundtrips_as_wire_order_hex() {
		use uniffi::{Lift, Lower};

		let bitcoin_hex = "6fe28c0ab6f1b372c1a6a246ae63f74f931e8365e15a089c68d6190000000000";
		let lowered = <ChainHash as Lower<crate::UniFfiTag>>::lower(ChainHash::BITCOIN);
		assert_eq!(<String as Lift<crate::UniFfiTag>>::try_lift(lowered).unwrap(), bitcoin_hex);

		let encoded = <String as Lower<crate::UniFfiTag>>::lower(bitcoin_hex.to_owned());
		assert_eq!(
			<ChainHash as Lift<crate::UniFfiTag>>::try_lift(encoded).unwrap(),
			ChainHash::BITCOIN
		);

		let short_hash = <String as Lower<crate::UniFfiTag>>::lower("00".to_owned());
		assert!(<ChainHash as Lift<crate::UniFfiTag>>::try_lift(short_hash).is_err());
	}

	#[test]
	fn test_unrecognized_offer_and_refund_chains() {
		// The offer lists Bitcoin followed by an unknown chain; the refund uses the unknown chain.
		let offer = Offer::from_str("lno1qfqxlc5vp2m0rvmjcxn2y34wv0m5lyc7sdj7zksgn35dvxgqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqtzzq6muh550qsfva9fdes0ruph7ctk2s8aqq06r4jxj3msc448wzwy9s").unwrap();
		assert_eq!(offer.networks(), vec![Network::Bitcoin]);
		assert_eq!(offer.chains(), vec![ChainHash::BITCOIN, ChainHash::from([0; 32])]);

		let refund = Refund::from_str("lnr1qqqszzsq2qsqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqzjqgp7skppqdd7t628sgykwj5kuc837qmlv9m9gr7sq8ap6erfgacv26nhp8zzc").unwrap();
		assert_eq!(refund.network(), None);
		assert_eq!(refund.chain(), ChainHash::from([0; 32]));
	}

	#[test]
	fn test_refund_roundtrip() {
		let (ldk_refund, _) = create_test_refund();

		let refund_str = ldk_refund.to_string();

		let parsed_refund = Refund::from_str(&refund_str);
		assert!(parsed_refund.is_ok(), "Failed to parse refund from string!");

		let invalid_result = Refund::from_str("invalid_refund_string");
		assert!(invalid_result.is_err());
		assert!(matches!(invalid_result.err().unwrap(), Error::InvalidRefund));
	}

	#[test]
	fn test_refund_properties() {
		let (ldk_refund, wrapped_refund) = create_test_refund();
		assert_eq!(wrapped_refund.features().inner, *ldk_refund.features());

		assert_eq!(ldk_refund.description().to_string(), wrapped_refund.refund_description());
		assert_eq!(ldk_refund.amount_msats(), wrapped_refund.amount_msats());
		assert_eq!(ldk_refund.is_expired(), wrapped_refund.is_expired());

		match (ldk_refund.absolute_expiry(), wrapped_refund.absolute_expiry_seconds()) {
			(Some(ldk_expiry), Some(wrapped_expiry)) => {
				assert_eq!(ldk_expiry.as_secs(), wrapped_expiry);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK refund had an expiry but wrapped refund did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped refund had an expiry but LDK refund did not!");
			},
		}

		match (ldk_refund.quantity(), wrapped_refund.quantity()) {
			(Some(ldk_expiry), Some(wrapped_expiry)) => {
				assert_eq!(ldk_expiry, wrapped_expiry);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK refund had an quantity but wrapped refund did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped refund had an quantity but LDK refund did not!");
			},
		}

		match (ldk_refund.issuer(), wrapped_refund.issuer()) {
			(Some(ldk_issuer), Some(wrapped_issuer)) => {
				assert_eq!(ldk_issuer.to_string(), wrapped_issuer);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK refund had an issuer but wrapped refund did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped refund had an issuer but LDK refund did not!");
			},
		}

		assert_eq!(ldk_refund.payer_metadata().to_vec(), wrapped_refund.payer_metadata());
		assert_eq!(ldk_refund.payer_signing_pubkey(), wrapped_refund.payer_signing_pubkey());
		assert_eq!(wrapped_refund.chain(), ldk_refund.chain());

		if let Ok(network) = Network::try_from(ldk_refund.chain()) {
			assert_eq!(wrapped_refund.network(), Some(network));
		}

		assert_eq!(ldk_refund.payer_note().map(|p| p.to_string()), wrapped_refund.payer_note());
	}

	fn check_bolt12_invoice_signature(invoice: &Bolt12Invoice) {
		use bitcoin::secp256k1::schnorr::Signature;
		use bitcoin::secp256k1::{Message, Secp256k1};

		let signature = Signature::from_slice(&invoice.signature()).unwrap();
		let message = Message::from_digest(invoice.signable_hash().try_into().unwrap());
		let (pubkey, _) = invoice.signing_pubkey().x_only_public_key();
		Secp256k1::verification_only().verify_schnorr(&signature, &message, &pubkey).unwrap();
	}

	#[test]
	fn test_bolt12_invoice_properties() {
		let (ldk_invoice, wrapped_invoice) = create_test_bolt12_invoice();
		assert!(wrapped_invoice.offer_features().is_none());
		assert_eq!(
			wrapped_invoice.invoice_request_features().inner,
			*ldk_invoice.invoice_request_features()
		);
		assert_eq!(wrapped_invoice.invoice_features().inner, *ldk_invoice.invoice_features());

		assert!(ldk_invoice.is_for_refund());
		assert!(wrapped_invoice.is_for_refund());
		assert!(!wrapped_invoice.is_for_offer());
		check_bolt12_invoice_signature(&wrapped_invoice);
		assert_eq!(wrapped_invoice.offer_id(), None);
		assert_eq!(wrapped_invoice.supported_quantity(), None);
		assert_eq!(wrapped_invoice.payer_metadata(), ldk_invoice.payer_metadata());

		assert_eq!(
			ldk_invoice.payment_hash().0.to_vec(),
			wrapped_invoice.payment_hash().0.to_vec()
		);
		assert_eq!(ldk_invoice.amount_msats(), wrapped_invoice.amount_msats());
		assert_eq!(ldk_invoice.is_expired(), wrapped_invoice.is_expired());

		assert_eq!(ldk_invoice.signing_pubkey(), wrapped_invoice.signing_pubkey());

		assert_eq!(ldk_invoice.created_at().as_secs(), wrapped_invoice.created_at());

		match (ldk_invoice.absolute_expiry(), wrapped_invoice.absolute_expiry_seconds()) {
			(Some(ldk_expiry), Some(wrapped_expiry)) => {
				assert_eq!(ldk_expiry.as_secs(), wrapped_expiry);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK invoice had an absolute expiry but wrapped invoice did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped invoice had an absolute expiry but LDK invoice did not!");
			},
		}

		assert_eq!(ldk_invoice.relative_expiry().as_secs(), wrapped_invoice.relative_expiry());

		match (ldk_invoice.description(), wrapped_invoice.invoice_description()) {
			(Some(ldk_desc), Some(wrapped_desc)) => {
				assert_eq!(ldk_desc.to_string(), wrapped_desc);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK invoice had a description but wrapped invoice did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped invoice had a description but LDK invoice did not!");
			},
		}

		match (ldk_invoice.issuer(), wrapped_invoice.issuer()) {
			(Some(ldk_issuer), Some(wrapped_issuer)) => {
				assert_eq!(ldk_issuer.to_string(), wrapped_issuer);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK invoice had an issuer but wrapped invoice did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped invoice had an issuer but LDK invoice did not!");
			},
		}

		match (ldk_invoice.payer_note(), wrapped_invoice.payer_note()) {
			(Some(ldk_note), Some(wrapped_note)) => {
				assert_eq!(ldk_note.to_string(), wrapped_note);
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK invoice had a payer note but wrapped invoice did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped invoice had a payer note but LDK invoice did not!");
			},
		}

		match (ldk_invoice.metadata(), wrapped_invoice.metadata()) {
			(Some(ldk_metadata), Some(wrapped_metadata)) => {
				assert_eq!(ldk_metadata.as_slice(), wrapped_metadata.as_slice());
			},
			(None, None) => {
				// Both fields are missing which is expected behaviour when converting
			},
			(Some(_), None) => {
				panic!("LDK invoice had metadata but wrapped invoice did not!");
			},
			(None, Some(_)) => {
				panic!("Wrapped invoice had metadata but LDK invoice did not!");
			},
		}

		assert_eq!(ldk_invoice.quantity(), wrapped_invoice.quantity());

		assert_eq!(ldk_invoice.chain(), wrapped_invoice.chain());
		assert_eq!(Network::from_chain_hash(ldk_invoice.chain()), wrapped_invoice.network());

		assert_eq!(wrapped_invoice.offer_chains(), ldk_invoice.offer_chains());

		let ldk_fallbacks = ldk_invoice.fallbacks();
		let wrapped_fallbacks = wrapped_invoice.fallback_addresses();
		assert_eq!(ldk_fallbacks.len(), wrapped_fallbacks.len());
		for (i, ldk_fallback) in ldk_fallbacks.iter().enumerate() {
			assert_eq!(*ldk_fallback, wrapped_fallbacks[i]);
		}

		assert_eq!(ldk_invoice.encode(), wrapped_invoice.encode());

		assert_eq!(ldk_invoice.signable_hash().to_vec(), wrapped_invoice.signable_hash());
	}

	#[test]
	fn test_bolt12_invoice_offer_id_and_metadata() {
		use bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};
		use lightning::ln::inbound_payment::ExpandedKey;
		use lightning::offers::invoice::UnsignedBolt12Invoice;
		use lightning::offers::nonce::Nonce;

		let secp_ctx = Secp256k1::new();
		let keys = Keypair::from_secret_key(&secp_ctx, &SecretKey::from_slice(&[42; 32]).unwrap());
		let offer = OfferBuilder::new(PublicKey::from(keys))
			.amount_msats(1000)
			.metadata(vec![0, 0x80, 0xff])
			.unwrap()
			.build()
			.unwrap();
		let request = offer
			.request_invoice(
				&ExpandedKey::new([43; 32]),
				Nonce::try_from(&[44; 16][..]).unwrap(),
				&secp_ctx,
				PaymentId([45; 32]),
			)
			.unwrap()
			.build_and_sign()
			.unwrap();
		let (fixture, _) = create_test_bolt12_invoice();
		let invoice = request
			.respond_with_no_std(
				fixture.payment_paths().to_vec(),
				PaymentHash([46; 32]),
				Duration::from_secs(1),
			)
			.unwrap()
			.build()
			.unwrap()
			.sign(|invoice: &UnsignedBolt12Invoice| {
				Ok(secp_ctx.sign_schnorr_no_aux_rand(invoice.tagged_hash().as_digest(), &keys))
			})
			.unwrap();
		let wrapped = Bolt12Invoice::from_str(&hex_utils::to_string(&invoice.encode())).unwrap();
		assert_eq!(wrapped.offer_chains(), Some(vec![ChainHash::BITCOIN]));
		assert_eq!(wrapped.offer_id(), Some(offer.id()));
		assert!(wrapped.is_for_offer());
		assert!(!wrapped.is_for_refund());
		check_bolt12_invoice_signature(&wrapped);
		assert_eq!(wrapped.supported_quantity(), Some(LdkQuantity::One));
		assert_eq!(wrapped.offer_features().unwrap().inner, *offer.offer_features());
		assert_eq!(wrapped.invoice_request_features().inner, *request.invoice_request_features());
		assert_eq!(wrapped.invoice_features().inner, *invoice.invoice_features());
		assert_eq!(wrapped.payer_metadata(), request.payer_metadata());
		assert_eq!(wrapped.metadata(), Some(vec![0, 0x80, 0xff]));
		assert_ne!(wrapped.payer_metadata(), wrapped.metadata().unwrap());
	}

	#[test]
	fn test_hrn_traits() {
		let encoded = "alice@lightning.space";
		let hrn1 = HumanReadableName::from_encoded(encoded).unwrap();
		let hrn2 = HumanReadableName::from_encoded(encoded).unwrap();

		assert_eq!(hrn1.to_string(), "₿alice@lightning.space");

		assert_eq!(hrn1, hrn2);

		let debug_output = format!("{:?}", hrn1);
		assert!(debug_output.contains("HumanReadableName"));

		let hrn3 = hrn1;
		assert_eq!(hrn1, hrn3);
	}

	#[test]
	fn test_mnemonic_traits() {
		let mnemonic_str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
		let mnemonic = Mnemonic::from_str(mnemonic_str).unwrap();
		let bip39_mnemonic = Bip39Mnemonic::from_str(mnemonic_str).unwrap();

		assert_eq!(mnemonic.as_ref(), &bip39_mnemonic);
		assert_eq!(mnemonic.to_string(), mnemonic_str);
		assert_eq!(mnemonic, Mnemonic::from(bip39_mnemonic));
		assert!(format!("{:?}", mnemonic).contains("Mnemonic"));

		let invalid_mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon";
		assert_eq!(Mnemonic::from_str(invalid_mnemonic), Err(Error::InvalidMnemonic));
	}

	#[test]
	fn test_mnemonic_functionality() {
		let entropy = [0; 16];
		let mnemonic = Mnemonic::from_entropy(&entropy).unwrap();

		assert_eq!(
			mnemonic.words(),
			[vec!["abandon".to_string(); 11], vec!["about".to_string()]].concat()
		);
		assert_eq!(mnemonic.word_indices(), [vec![0; 11], vec![3]].concat());
		assert_eq!(mnemonic.word_count(), 12);
		assert_eq!(mnemonic.to_entropy(), entropy);
		assert_eq!(mnemonic.checksum(), 3);
		assert_eq!(mnemonic.to_seed("TREZOR").len(), 64);
		assert_eq!(Mnemonic::generate(WordCount::Words12).unwrap().word_count(), 12);
		assert_eq!(Mnemonic::from_entropy(&[0; 15]), Err(Error::InvalidMnemonic));
	}
}

/// An opaque token used to continue a paginated listing.
///
/// Obtain one from the page returned by a listing call and pass it back to retrieve the next page.
/// The value returned by `to_string` may be persisted and handed to the constructor later, so that
/// pagination can be resumed after a restart.
///
/// The representation is defined by the storage backend and must be treated as opaque. A token is
/// only meaningful to the backend that issued it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Object)]
#[uniffi::export(Debug, Display, Eq)]
pub struct PageToken {
	pub(crate) inner: LdkPageToken,
}

#[uniffi::export]
impl PageToken {
	/// Constructs a token from the representation previously obtained via `to_string`.
	#[uniffi::constructor]
	pub fn new(token: String) -> Self {
		Self { inner: LdkPageToken::new(token) }
	}
}

impl From<LdkPageToken> for PageToken {
	fn from(inner: LdkPageToken) -> Self {
		Self { inner }
	}
}

impl From<PageToken> for LdkPageToken {
	fn from(wrapper: PageToken) -> Self {
		wrapper.inner
	}
}

impl AsRef<LdkPageToken> for PageToken {
	fn as_ref(&self) -> &LdkPageToken {
		&self.inner
	}
}

impl std::fmt::Display for PageToken {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.inner)
	}
}
