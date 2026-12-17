// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Holds a payment handler for sending and receiving Payjoin payments.

pub(crate) mod manager;
pub(crate) mod payjoin_session;
pub(crate) mod persist;
pub(crate) mod seen_inputs;

use std::sync::{Arc, RwLock};

use bitcoin::Txid;
use lightning::ln::channelmanager::PaymentId;
pub use manager::PayjoinReceiveSession;
pub use payjoin_session::PayjoinSessionKind;

use crate::runtime::Runtime;
use crate::{error::Error, payment::payjoin::manager::PayjoinManager};

#[cfg(not(feature = "uniffi"))]
type FeeRate = bitcoin::FeeRate;
#[cfg(feature = "uniffi")]
type FeeRate = Arc<bitcoin::FeeRate>;

macro_rules! maybe_map_fee_rate_opt {
	($fee_rate_opt:expr) => {{
		#[cfg(not(feature = "uniffi"))]
		{
			$fee_rate_opt
		}
		#[cfg(feature = "uniffi")]
		{
			$fee_rate_opt.map(|f| *f)
		}
	}};
}

/// A payment handler allowing to receive [Payjoin] payments.
///
/// Should be retrieved by calling [`Node::payjoin_payment`].
///
/// [Payjoin]: https://payjoin.org
/// [`Node::payjoin_payment`]: crate::Node::payjoin_payment
#[cfg_attr(feature = "uniffi", derive(uniffi::Object))]
pub struct PayjoinPayment {
	/// `None` if no [`PayjoinConfig`] was set, in which case all methods fail.
	///
	/// [`PayjoinConfig`]: crate::config::PayjoinConfig
	manager: Option<Arc<PayjoinManager>>,
	runtime: Arc<Runtime>,
	is_running: Arc<RwLock<bool>>,
}

impl PayjoinPayment {
	pub(crate) fn new(
		manager: Option<Arc<PayjoinManager>>, runtime: Arc<Runtime>, is_running: Arc<RwLock<bool>>,
	) -> Self {
		Self { manager, runtime, is_running }
	}
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl PayjoinPayment {
	/// Opens a Payjoin receive session, returning the BIP 21 URI to share with the sender and
	/// the identifier of the session.
	///
	/// `fee_rate` caps what we are willing to pay for the input we contribute. It defaults to
	/// the current on-chain fee estimate. The cap is fixed when the URI is created and the
	/// session may last up to 24 hours, so if fees rise above it before the sender responds,
	/// the payjoin is declined and the sender's original transaction pays instead.
	///
	/// Returns [`Error::PayjoinNotConfigured`] if no [`PayjoinConfig`] was set.
	///
	/// [`PayjoinConfig`]: crate::config::PayjoinConfig
	pub async fn receive(
		&self, amount_sats: u64, fee_rate: Option<FeeRate>,
	) -> Result<PayjoinReceiveSession, Error> {
		let manager = self.manager.as_ref().ok_or(Error::PayjoinNotConfigured)?;

		if !*self.is_running.read().expect("lock") {
			return Err(Error::NotRunning);
		}

		let fee_rate_opt = maybe_map_fee_rate_opt!(fee_rate);
		manager.receive_payjoin(amount_sats, fee_rate_opt).await
	}

	/// Retrieves the details of the session with the given id, as returned by [`Self::receive`].
	///
	/// Returns `Ok(None)` for an unknown session. A session that completed, failed or was
	/// cancelled is forgotten a day after it ended, while the payment it settled into stays in
	/// the payment store, found through the txid in its [`PayjoinSessionStatus`].
	///
	/// Returns [`Error::PayjoinNotConfigured`] if no [`PayjoinConfig`] was set.
	///
	/// [`PayjoinConfig`]: crate::config::PayjoinConfig
	pub fn payjoin_session(
		&self, session_id: PaymentId,
	) -> Result<Option<PayjoinSessionDetails>, Error> {
		let manager = self.manager.as_ref().ok_or(Error::PayjoinNotConfigured)?;
		self.runtime.block_on(manager.session(session_id))
	}

	/// Retrieves the details of all known sessions.
	///
	/// This lists the sessions in progress, and those that ended within the last day. The
	/// payments sessions settled into are listed by [`Node::list_payments`].
	///
	/// Returns [`Error::PayjoinNotConfigured`] if no [`PayjoinConfig`] was set.
	///
	/// [`PayjoinConfig`]: crate::config::PayjoinConfig
	/// [`Node::list_payments`]: crate::Node::list_payments
	pub fn list_payjoin_sessions(&self) -> Result<Vec<PayjoinSessionDetails>, Error> {
		let manager = self.manager.as_ref().ok_or(Error::PayjoinNotConfigured)?;
		Ok(self.runtime.block_on(manager.list_sessions()))
	}

	/// Cancels the session with the given id, as returned by [`Self::receive`].
	///
	/// The cancellation is applied in the background, so the session is reported as
	/// [`PayjoinSessionStatus::Active`] until it is, and as [`PayjoinSessionStatus::Cancelled`]
	/// afterwards. If the session already received the sender's original transaction, that
	/// transaction is broadcast so that we still get paid. Cancelling a session again has no
	/// further effect.
	///
	/// Returns [`Error::InvalidPaymentId`] for an unknown session, and
	/// [`Error::PayjoinSessionNotCancellable`] if the session already ended, or if a transaction
	/// spending the sender's inputs was already seen, so that cancelling can't change how it
	/// settles.
	///
	/// Returns [`Error::PayjoinNotConfigured`] if no [`PayjoinConfig`] was set.
	///
	/// [`PayjoinConfig`]: crate::config::PayjoinConfig
	pub fn cancel_payjoin_session(&self, session_id: PaymentId) -> Result<(), Error> {
		let manager = self.manager.as_ref().ok_or(Error::PayjoinNotConfigured)?;
		self.runtime.block_on(manager.cancel_session(session_id))
	}
}

/// The details of a Payjoin session, as returned by [`PayjoinPayment::payjoin_session`] and
/// [`PayjoinPayment::list_payjoin_sessions`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct PayjoinSessionDetails {
	/// The identifier of the session, as returned when it was created.
	pub session_id: PaymentId,
	/// Whether the session receives or sends a payment.
	pub kind: PayjoinSessionKind,
	/// The BIP 21 URI of the session.
	pub uri: String,
	/// The amount the session asks for.
	pub amount_sats: u64,
	/// Where the session stands.
	pub status: PayjoinSessionStatus,
	/// The timestamp, in seconds since start of the UNIX epoch, when the session was created.
	pub created_at: u64,
}

/// The status of a Payjoin session, as reported in [`PayjoinSessionDetails`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum PayjoinSessionStatus {
	/// The session is waiting on the sender, or on a transaction spending the sender's inputs to
	/// confirm. A session whose cancellation was requested stays active until it is applied.
	Active,
	/// The payjoin transaction confirmed and the session completed.
	Completed {
		/// The payjoin transaction, if known. It is only unknown for a session closed by an
		/// outcome that doesn't name the transaction, which this node doesn't record.
		txid: Option<Txid>,
	},
	/// The payjoin didn't complete, so the sender's fallback transaction pays instead. It is
	/// rebroadcast until it, or another spend of the sender's inputs, confirms.
	FallbackPending {
		/// The sender's fallback transaction.
		fallback_txid: Txid,
	},
	/// The payjoin didn't complete.
	Failed {
		/// The transaction that settled the session: the sender's fallback, or another spend of
		/// the sender's inputs. `None` if none was seen, e.g. because the session ended before
		/// the sender sent its original transaction, or the fallback was given up on.
		txid: Option<Txid>,
	},
	/// The session was cancelled through [`PayjoinPayment::cancel_payjoin_session`] and didn't complete.
	Cancelled {
		/// The sender's fallback transaction, if the session had received it. It is then
		/// broadcast and rebroadcast until it, or another spend of the sender's inputs, confirms.
		fallback_txid: Option<Txid>,
	},
}
