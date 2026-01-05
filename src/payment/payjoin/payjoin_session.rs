// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bitcoin::{Transaction, Txid};
use lightning::ln::channelmanager::PaymentId;
use lightning::{impl_writeable_tlv_based, impl_writeable_tlv_based_enum};

use crate::data_store::{StorableObject, StorableObjectUpdate, UpdatableObject};
use crate::payment::payjoin::{PayjoinSessionDetails, PayjoinSessionStatus};

/// Represents a payjoin session with persisted events
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayjoinSession {
	/// Session identifier (uses PaymentId from PaymentDetails)
	pub session_id: PaymentId,

	/// The kind of session.
	pub kind: PayjoinSessionKind,

	/// The transaction to broadcast if the payjoin session fails or is aborted.
	pub fallback_tx: Option<Transaction>,

	/// The txid of the payjoin proposal we sent, without the sender's signatures, once sent.
	pub payjoin_txid: Option<Txid>,

	/// The BIP 21 URI handed out for this session, once it was created.
	pub uri: Option<String>,

	/// The amount the session asks for, once it was created.
	pub amount_sats: Option<u64>,

	/// The transaction that settled the session, once known: the payjoin, the fallback, or another
	/// spend of the sender's inputs.
	pub resolution_txid: Option<Txid>,

	/// Whether the user asked to cancel the session. The resume task applies the request, so it
	/// alone writes the session's event log.
	///
	/// Only ever set through [`DataStore::mutate`], and left out of [`PayjoinSessionUpdate`], so a
	/// write of a copy read before the request can't undo it.
	///
	/// [`DataStore::mutate`]: crate::data_store::DataStore::mutate
	pub cancel_requested: bool,

	/// The timestamp, in seconds since start of the UNIX epoch, when this session was created.
	pub created_at: u64,

	/// Serialized session events
	pub events: Vec<SerializedSessionEvent>,

	/// Current status of the session
	pub status: PayjoinStatus,

	/// Unix timestamp of session completion (if completed)
	pub completed_at: Option<u64>,

	/// The timestamp, in seconds since start of the UNIX epoch, when this entry was last updated.
	pub latest_update_timestamp: u64,
}

impl PayjoinSession {
	pub fn new(session_id: PaymentId, kind: PayjoinSessionKind) -> Self {
		let latest_update_timestamp = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or(Duration::from_secs(0))
			.as_secs();
		Self {
			session_id,
			kind,
			fallback_tx: None,
			payjoin_txid: None,
			uri: None,
			amount_sats: None,
			resolution_txid: None,
			cancel_requested: false,
			created_at: latest_update_timestamp,
			events: Vec::new(),
			status: PayjoinStatus::Active,
			completed_at: None,
			latest_update_timestamp,
		}
	}

	/// The session as reported to the user, or `None` if its creation never completed, so its URI
	/// was never handed out.
	pub(crate) fn details(&self) -> Option<PayjoinSessionDetails> {
		Some(PayjoinSessionDetails {
			session_id: self.session_id,
			kind: self.kind.clone(),
			uri: self.uri.clone()?,
			amount_sats: self.amount_sats?,
			status: self.user_status(),
			created_at: self.created_at,
		})
	}

	/// The session's status as reported to the user.
	pub(crate) fn user_status(&self) -> PayjoinSessionStatus {
		let fallback_txid = self.fallback_tx().map(|tx| tx.compute_txid());
		match self.status {
			PayjoinStatus::Active => PayjoinSessionStatus::Active,
			PayjoinStatus::Completed => {
				PayjoinSessionStatus::Completed { txid: self.resolution_txid }
			},
			PayjoinStatus::FallbackPending | PayjoinStatus::Failed if self.cancel_requested => {
				PayjoinSessionStatus::Cancelled { fallback_txid }
			},
			// A session only becomes pending a fallback it has.
			PayjoinStatus::FallbackPending => match fallback_txid {
				Some(fallback_txid) => PayjoinSessionStatus::FallbackPending { fallback_txid },
				None => PayjoinSessionStatus::Failed { txid: None },
			},
			PayjoinStatus::Failed => PayjoinSessionStatus::Failed { txid: self.resolution_txid },
		}
	}

	/// Returns the fallback transaction to broadcast if the payjoin doesn't complete, if known.
	pub(crate) fn fallback_tx(&self) -> Option<&Transaction> {
		self.fallback_tx.as_ref()
	}

	/// Records the fallback transaction to broadcast if the payjoin doesn't complete.
	pub(crate) fn set_fallback_tx(&mut self, tx: Transaction) {
		self.fallback_tx = Some(tx);
	}

	/// Whether `tx` is the payjoin proposal we sent, as the sender signed and broadcast it.
	///
	/// Compared without `script_sig`s, as [`ReceiveSession::classify_tx`] does: the sender's
	/// signatures of non-SegWit inputs change the txid. Lets a session be settled once payjoin's
	/// own session is gone, as it is once the session expired.
	///
	/// [`ReceiveSession::classify_tx`]: payjoin::receive::v2::ReceiveSession::classify_tx
	pub(crate) fn is_payjoin_tx(&self, tx: &Transaction) -> bool {
		let Some(payjoin_txid) = self.payjoin_txid else {
			return false;
		};
		let mut unsigned_tx = tx.clone();
		for txin in &mut unsigned_tx.input {
			txin.script_sig = bitcoin::ScriptBuf::new();
		}
		unsigned_tx.compute_txid() == payjoin_txid
	}
}

impl_writeable_tlv_based!(PayjoinSession, {
	(0, session_id, required),
	(2, kind, required),
	(4, fallback_tx, option),
	(6, events, required_vec),
	(8, status, required),
	(10, completed_at, option),
	(12, latest_update_timestamp, (default_value, 0u64)),
	(14, payjoin_txid, option),
	(16, uri, option),
	(18, amount_sats, option),
	(20, resolution_txid, option),
	(22, cancel_requested, (default_value, false)),
	(24, created_at, (default_value, 0u64)),
});

/// Whether a payjoin session receives or sends a payment.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum PayjoinSessionKind {
	/// We are receiving a payjoin.
	Receive,
}

impl_writeable_tlv_based_enum!(PayjoinSessionKind,
	(0, Receive) => {}
);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PayjoinStatus {
	/// The session is active
	Active,
	/// The session has completed successfully
	Completed,
	/// The session has failed
	Failed,
	/// The payjoin didn't complete and the sender's fallback transaction is rebroadcast until it,
	/// or a transaction double-spending it, confirms
	FallbackPending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerializedSessionEvent {
	/// Serialized event bytes.
	pub event_bytes: Vec<u8>,
	/// Unix timestamp of when the event occurred
	pub created_at: u64,
}

impl_writeable_tlv_based!(SerializedSessionEvent, {
	(0, event_bytes, required),
	(2, created_at, required),
});

impl_writeable_tlv_based_enum!(PayjoinStatus,
	(0, Active) => {},
	(2, Completed) => {},
	(4, Failed) => {},
	(6, FallbackPending) => {}
);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PayjoinSessionUpdate {
	pub session_id: PaymentId,
	pub fallback_tx: Option<Option<Transaction>>,
	pub payjoin_txid: Option<Option<Txid>>,
	pub uri: Option<Option<String>>,
	pub amount_sats: Option<Option<u64>>,
	pub resolution_txid: Option<Option<Txid>>,
	pub events: Option<Vec<SerializedSessionEvent>>,
	pub status: Option<PayjoinStatus>,
	pub completed_at: Option<Option<u64>>,
}

impl From<&PayjoinSession> for PayjoinSessionUpdate {
	fn from(value: &PayjoinSession) -> Self {
		Self {
			session_id: value.session_id,
			fallback_tx: Some(value.fallback_tx.clone()),
			payjoin_txid: Some(value.payjoin_txid),
			uri: Some(value.uri.clone()),
			amount_sats: Some(value.amount_sats),
			resolution_txid: Some(value.resolution_txid),
			events: Some(value.events.clone()),
			status: Some(value.status),
			completed_at: Some(value.completed_at),
		}
	}
}

impl StorableObject for PayjoinSession {
	type Id = PaymentId;

	fn id(&self) -> Self::Id {
		self.session_id
	}
}

impl UpdatableObject for PayjoinSession {
	type Update = PayjoinSessionUpdate;

	fn update(&mut self, update: Self::Update) -> bool {
		debug_assert_eq!(
			self.session_id, update.session_id,
			"We should only ever override data for the same id"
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

		if let Some(fallback_tx_opt) = update.fallback_tx {
			update_if_necessary!(self.fallback_tx, fallback_tx_opt);
		}
		if let Some(payjoin_txid_opt) = update.payjoin_txid {
			update_if_necessary!(self.payjoin_txid, payjoin_txid_opt);
		}
		if let Some(uri_opt) = update.uri {
			update_if_necessary!(self.uri, uri_opt);
		}
		if let Some(amount_sats_opt) = update.amount_sats {
			update_if_necessary!(self.amount_sats, amount_sats_opt);
		}
		if let Some(resolution_txid_opt) = update.resolution_txid {
			update_if_necessary!(self.resolution_txid, resolution_txid_opt);
		}
		if let Some(events_opt) = &update.events {
			update_if_necessary!(self.events, events_opt.clone());
		}
		if let Some(status_opt) = update.status {
			update_if_necessary!(self.status, status_opt);
		}
		if let Some(completed_at_opt) = update.completed_at {
			update_if_necessary!(self.completed_at, completed_at_opt);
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

impl StorableObjectUpdate<PayjoinSession> for PayjoinSessionUpdate {
	fn id(&self) -> <PayjoinSession as StorableObject>::Id {
		self.session_id
	}
}

#[cfg(test)]
mod tests {
	use bitcoin::absolute::LockTime;
	use bitcoin::hashes::Hash;
	use bitcoin::transaction::Version;
	use bitcoin::{Amount, ScriptBuf, TxIn, TxOut};
	use lightning::util::ser::{Readable, Writeable};

	use super::*;

	fn dummy_tx() -> Transaction {
		Transaction {
			version: Version::TWO,
			lock_time: LockTime::ZERO,
			input: vec![TxIn::default()],
			output: vec![TxOut {
				value: Amount::from_sat(10_000),
				script_pubkey: ScriptBuf::new(),
			}],
		}
	}

	#[test]
	fn receive_session_round_trips() {
		let mut session = PayjoinSession::new(PaymentId([7; 32]), PayjoinSessionKind::Receive);
		assert_eq!(session.fallback_tx(), None);

		session.set_fallback_tx(dummy_tx());
		session.events.push(SerializedSessionEvent { event_bytes: vec![1, 2, 3], created_at: 42 });
		session.status = PayjoinStatus::Completed;
		session.completed_at = Some(43);

		let decoded = PayjoinSession::read(&mut &session.encode()[..]).unwrap();
		assert_eq!(decoded, session);
		assert_eq!(decoded.fallback_tx(), Some(&dummy_tx()));
	}

	#[test]
	fn fallback_pending_session_round_trips() {
		let mut session = PayjoinSession::new(PaymentId([8; 32]), PayjoinSessionKind::Receive);
		session.set_fallback_tx(dummy_tx());
		session.payjoin_txid = Some(dummy_tx().compute_txid());
		session.status = PayjoinStatus::FallbackPending;
		session.completed_at = Some(44);

		let decoded = PayjoinSession::read(&mut &session.encode()[..]).unwrap();
		assert_eq!(decoded, session);
		assert_eq!(decoded.status, PayjoinStatus::FallbackPending);
		assert_eq!(decoded.fallback_tx(), Some(&dummy_tx()));
	}

	#[test]
	fn session_details_round_trip() {
		let mut session = PayjoinSession::new(PaymentId([10; 32]), PayjoinSessionKind::Receive);
		session.uri = Some("bitcoin:bc1q?amount=0.001&pj=https://example.com".to_string());
		session.amount_sats = Some(100_000);
		session.resolution_txid = Some(dummy_tx().compute_txid());
		session.cancel_requested = true;

		let decoded = PayjoinSession::read(&mut &session.encode()[..]).unwrap();
		assert_eq!(decoded, session);
	}

	#[test]
	fn session_without_its_uri_is_not_listed() {
		let mut session = PayjoinSession::new(PaymentId([11; 32]), PayjoinSessionKind::Receive);
		session.amount_sats = Some(100_000);
		assert_eq!(session.details(), None);

		session.uri = Some("bitcoin:bc1q".to_string());
		let details = session.details().unwrap();
		assert_eq!(details.session_id, PaymentId([11; 32]));
		assert_eq!(details.kind, PayjoinSessionKind::Receive);
		assert_eq!(details.amount_sats, 100_000);
		assert_eq!(details.status, PayjoinSessionStatus::Active);
		assert_eq!(details.created_at, session.created_at);
	}

	#[test]
	fn user_status_reflects_the_session() {
		let mut session = PayjoinSession::new(PaymentId([12; 32]), PayjoinSessionKind::Receive);
		let fallback_txid = dummy_tx().compute_txid();
		let other_txid = Txid::from_byte_array([13; 32]);
		assert_eq!(session.user_status(), PayjoinSessionStatus::Active);

		// Requested but not yet applied.
		session.cancel_requested = true;
		assert_eq!(session.user_status(), PayjoinSessionStatus::Active);
		session.cancel_requested = false;

		session.status = PayjoinStatus::Completed;
		session.resolution_txid = Some(other_txid);
		assert_eq!(
			session.user_status(),
			PayjoinSessionStatus::Completed { txid: Some(other_txid) }
		);

		session.set_fallback_tx(dummy_tx());
		session.status = PayjoinStatus::FallbackPending;
		assert_eq!(session.user_status(), PayjoinSessionStatus::FallbackPending { fallback_txid });

		session.status = PayjoinStatus::Failed;
		session.resolution_txid = Some(fallback_txid);
		assert_eq!(
			session.user_status(),
			PayjoinSessionStatus::Failed { txid: Some(fallback_txid) }
		);

		// A cancelled session reports as such whether its fallback is still pending or settled.
		session.cancel_requested = true;
		assert_eq!(
			session.user_status(),
			PayjoinSessionStatus::Cancelled { fallback_txid: Some(fallback_txid) }
		);
		session.status = PayjoinStatus::FallbackPending;
		assert_eq!(
			session.user_status(),
			PayjoinSessionStatus::Cancelled { fallback_txid: Some(fallback_txid) }
		);

		// A payjoin that confirmed anyway completed the session.
		session.status = PayjoinStatus::Completed;
		session.resolution_txid = Some(other_txid);
		assert_eq!(
			session.user_status(),
			PayjoinSessionStatus::Completed { txid: Some(other_txid) }
		);
	}

	#[test]
	fn stale_write_does_not_undo_a_cancellation() {
		let stale = PayjoinSession::new(PaymentId([14; 32]), PayjoinSessionKind::Receive);
		let mut stored = stale.clone();
		stored.cancel_requested = true;

		let mut stale_with_progress = stale;
		stale_with_progress.status = PayjoinStatus::Failed;
		stored.update(stale_with_progress.to_update());
		assert!(stored.cancel_requested);
		assert_eq!(stored.status, PayjoinStatus::Failed);
	}

	#[test]
	fn payjoin_tx_is_recognized_whatever_its_script_sigs() {
		let mut session = PayjoinSession::new(PaymentId([9; 32]), PayjoinSessionKind::Receive);
		let proposal = dummy_tx();
		assert!(!session.is_payjoin_tx(&proposal));

		session.payjoin_txid = Some(proposal.compute_txid());
		assert!(session.is_payjoin_tx(&proposal));

		// A non-SegWit sender signs in the script_sig, which changes the broadcast txid.
		let mut signed = proposal.clone();
		signed.input[0].script_sig = ScriptBuf::from_bytes(vec![0x51]);
		assert_ne!(signed.compute_txid(), proposal.compute_txid());
		assert!(session.is_payjoin_tx(&signed));

		// Any other change is a different transaction.
		let mut other = proposal;
		other.output[0].value = Amount::from_sat(9_000);
		assert!(!session.is_payjoin_tx(&other));
	}
}
