// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Objects for different types of payments.

pub(crate) mod asynchronous;
mod bolt11;
mod bolt12;
mod forwarding;
pub(crate) mod forwarding_store;
#[cfg(feature = "unified-payments")]
mod hrn;
mod metadata;
mod onchain;
pub(crate) mod payjoin;
mod spontaneous;
pub(crate) mod store;
#[cfg(feature = "unified-payments")]
mod unified;

pub use bolt11::Bolt11Payment;
pub(crate) use bolt12::NodeOffersMessageHandler;
pub use bolt12::{Bolt12Payment, PayerProofOptions};
pub use forwarding::{
	ChannelForwardingStats, ChannelForwardingStatsPage, ChannelPairForwardingStats,
	ChannelPairForwardingStatsId, ChannelPairForwardingStatsPage, ForwardedPaymentDetails,
	ForwardedPaymentDetailsPage, ForwardedPaymentId, ForwardingAnalytics,
};
#[cfg(feature = "unified-payments")]
pub(crate) use hrn::HRNResolver;
pub(crate) use metadata::PaymentMetadata;
pub use onchain::OnchainPayment;
pub use payjoin::{
	PayjoinPayment, PayjoinReceiveSession, PayjoinSessionDetails, PayjoinSessionKind,
	PayjoinSessionStatus,
};
pub use spontaneous::SpontaneousPayment;
pub use store::{
	Channel, ConfirmationStatus, LSPS2Parameters, PageToken, PaymentDetails, PaymentDetailsPage,
	PaymentDirection, PaymentKind, PaymentStatus, TransactionType,
};
#[cfg(feature = "unified-payments")]
pub use unified::{UnifiedPayment, UnifiedPaymentResult};
