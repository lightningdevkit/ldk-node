// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bitcoin::{psbt::Input, Amount, BlockHash, FeeRate, Transaction, TxIn, Txid};

use lightning::chain::channelmonitor::ANTI_REORG_DELAY;
use lightning::ln::channelmanager::PaymentId;
use lightning::log_warn;

use payjoin::io::fetch_ohttp_keys;
use payjoin::persist::{OptionalTransitionOutcome, PersistedError};
use payjoin::receive::v2::{
	replay_event_log_async as replay_receiver_event_log_async, CreateRequestError,
	HasReplyableError, Initialized, MaybeInputsOwned, MaybeInputsSeen, OutputsUnknown,
	PayjoinProposal, ProvisionalProposal, ReceiveSession, Receiver, ReceiverBuilder, ResolvedBy,
	SessionOutcome as ReceiverSessionOutcome, UncheckedOriginalPayload, WantsFeeRange, WantsInputs,
	WantsOutputs,
};
use payjoin::receive::InputPair;

use crate::chain::ChainSource;
use crate::config::{
	Config, PayjoinConfig, PAYJOIN_FALLBACK_REBROADCAST_TIMEOUT_SECS, PAYJOIN_MAX_RESPONSE_BYTES,
	PAYJOIN_RELAY_TIMEOUT_SECS, PAYJOIN_RETRY_DELAY, PAYJOIN_SEEN_INPUT_RETENTION_SECS,
	PAYJOIN_SESSION_CLEANUP_AGE_SECS,
};
use crate::fee_estimator::{ConfirmationTarget, FeeEstimator, OnchainFeeEstimator};
use crate::logger::{log_debug, log_error, log_info, LdkLogger, Logger};
use crate::payment::payjoin::payjoin_session::{PayjoinSession, PayjoinSessionKind, PayjoinStatus};
use crate::payment::payjoin::persist::KVStorePayjoinReceiverPersister;
use crate::payment::payjoin::seen_inputs::{
	check_and_record_seen_input, forget_seen_inputs, prune_seen_inputs,
};
use crate::payment::payjoin::PayjoinSessionDetails;

use crate::types::{Broadcaster, PayjoinSeenInputsStore, PayjoinSessionStore};
use crate::wallet::{PayjoinFallbackStatus, Wallet};
use crate::Error;

/// The result of opening a Payjoin receive session.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct PayjoinReceiveSession {
	/// The BIP 21 URI to share with the sender.
	pub uri: String,
	/// The identifier of this session, to be passed to [`PayjoinPayment::payjoin_session`] and
	/// [`PayjoinPayment::cancel_payjoin_session`].
	///
	/// This is not the [`PaymentId`] of the resulting on-chain payment, which is derived from the
	/// txid of the transaction that settles the session.
	///
	/// [`PayjoinPayment::payjoin_session`]: crate::payment::PayjoinPayment::payjoin_session
	/// [`PayjoinPayment::cancel_payjoin_session`]: crate::payment::PayjoinPayment::cancel_payjoin_session
	pub session_id: PaymentId,
}

#[derive(Clone)]
pub(crate) struct PayjoinManager {
	payjoin_session_store: Arc<PayjoinSessionStore>,
	payjoin_seen_inputs_store: Arc<PayjoinSeenInputsStore>,
	logger: Arc<Logger>,
	config: Arc<Config>,
	wallet: Arc<Wallet>,
	fee_estimator: Arc<OnchainFeeEstimator>,
	chain_source: Arc<ChainSource>,
	broadcaster: Arc<Broadcaster>,
	session_retry_at: Arc<Mutex<HashMap<PaymentId, Instant>>>,
	/// The wallet's chain tip when pending fallbacks were last rebroadcast. `None` until the
	/// first pass after startup, which rebroadcasts what a restart dropped from the queue.
	fallback_rebroadcast_tip: Arc<Mutex<Option<BlockHash>>>,
}

impl PayjoinManager {
	pub(crate) fn new(
		payjoin_session_store: Arc<PayjoinSessionStore>,
		payjoin_seen_inputs_store: Arc<PayjoinSeenInputsStore>, logger: Arc<Logger>,
		config: Arc<Config>, wallet: Arc<Wallet>, fee_estimator: Arc<OnchainFeeEstimator>,
		chain_source: Arc<ChainSource>, broadcaster: Arc<Broadcaster>,
	) -> Self {
		Self {
			payjoin_session_store,
			payjoin_seen_inputs_store,
			logger,
			config,
			wallet,
			fee_estimator,
			chain_source,
			broadcaster,
			session_retry_at: Arc::new(Mutex::new(HashMap::new())),
			fallback_rebroadcast_tip: Arc::new(Mutex::new(None)),
		}
	}

	pub(crate) async fn receive_payjoin(
		&self, amount_sats: u64, fee_rate: Option<FeeRate>,
	) -> Result<PayjoinReceiveSession, Error> {
		let payjoin_config =
			self.config.payjoin_config.as_ref().ok_or(Error::PayjoinNotConfigured)?;

		// Generate a new session ID
		let mut random_bytes = [0u8; 32];
		getrandom::fill(&mut random_bytes).map_err(|e| {
			log_error!(self.logger, "Failed to generate random session ID: {}", e);
			Error::PayjoinSessionCreationFailed
		})?;
		let session_id = PaymentId(random_bytes);

		let confirmation_target = ConfirmationTarget::OnchainPayment;
		let fee_rate =
			fee_rate.unwrap_or_else(|| self.fee_estimator.estimate_fee_rate(confirmation_target));

		let ohttp_keys = {
			let mut result = Err(Error::ConnectionFailed);
			for relay in self.relay_order(payjoin_config)? {
				match fetch_ohttp_keys(relay, payjoin_config.payjoin_directory.as_str()).await {
					Ok(keys) => {
						result = Ok(keys);
						break;
					},
					Err(e) => {
						log_error!(
							self.logger,
							"Failed to fetch OHTTP keys via {}: {}. Trying next relay.",
							relay,
							e
						);
					},
				}
			}
			result
		}?;
		log_debug!(self.logger, "Fetched OHTTP keys: {:?}", ohttp_keys);

		let address = self.wallet.get_new_address().await?;

		let amount = Amount::from_sat(amount_sats);

		// Create a new persister for this session
		let persister = KVStorePayjoinReceiverPersister::new(
			session_id,
			Arc::clone(&self.payjoin_session_store),
		);

		let session =
			ReceiverBuilder::new(address, payjoin_config.payjoin_directory.as_str(), ohttp_keys)
				.map_err(|e| {
					log_error!(self.logger, "Failed to create receiver builder: {}", e);
					Error::PayjoinSessionCreationFailed
				})?
				.with_amount(amount)
				.with_max_fee_rate(fee_rate)
				.build()
				.save_async(&persister)
				.await
				.map_err(|e| {
					log_error!(self.logger, "Failed to persist the new payjoin session: {:?}", e);
					Error::PersistenceFailed
				})?;

		log_info!(self.logger, "Receive session established");
		let uri = session.pj_uri().to_string();

		// Without its URI the session isn't listed, which suits one whose URI the caller never got.
		let mut payjoin_session = persister.get_session().await?;
		payjoin_session.uri = Some(uri.clone());
		payjoin_session.amount_sats = Some(amount_sats);
		self.payjoin_session_store.insert_or_update(payjoin_session).await?;

		Ok(PayjoinReceiveSession { uri, session_id })
	}

	fn relay_order<'a>(&self, payjoin_config: &'a PayjoinConfig) -> Result<Vec<&'a str>, Error> {
		let count = payjoin_config.ohttp_relays.len();
		let start = if count > 0 {
			let mut bytes = [0u8; 8];
			getrandom::fill(&mut bytes).map_err(|e| {
				log_error!(self.logger, "Failed to generate random relay index: {}", e);
				Error::PayjoinSessionFailed
			})?;
			u64::from_ne_bytes(bytes) as usize % count
		} else {
			0
		};
		Ok((0..count).map(|i| payjoin_config.ohttp_relays[(start + i) % count].as_str()).collect())
	}

	async fn process_receiver_session(
		&self, session: ReceiveSession, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<(), Error> {
		let Some(mut session) = self.settle_session(session, persister).await? else {
			return Ok(());
		};
		if persister.get_session().await?.cancel_requested {
			let Some(next) = self.apply_cancel(session, persister).await? else {
				return Ok(());
			};
			session = next;
		}
		loop {
			session = match session {
				ReceiveSession::Initialized(proposal) => {
					match self.read_from_directory(proposal, persister).await? {
						// No sender yet. Yield so the resume task can service other sessions;
						// the next tick re-enters this session where it left off.
						ReceiveSession::Initialized(_) => return Ok(()),
						next => next,
					}
				},
				ReceiveSession::UncheckedOriginalPayload(proposal) => {
					self.check_original_payload(proposal, persister).await?
				},
				ReceiveSession::MaybeInputsOwned(proposal) => {
					self.check_inputs_not_owned(proposal, persister).await?
				},
				ReceiveSession::MaybeInputsSeen(proposal) => {
					self.check_no_inputs_seen_before(proposal, persister).await?
				},
				ReceiveSession::OutputsUnknown(proposal) => {
					self.identify_receiver_outputs(proposal, persister).await?
				},
				ReceiveSession::WantsOutputs(proposal) => {
					self.commit_outputs(proposal, persister).await?
				},
				ReceiveSession::WantsInputs(proposal) => {
					self.contribute_inputs(proposal, persister).await?
				},
				ReceiveSession::WantsFeeRange(proposal) => {
					self.apply_fee_range(proposal, persister).await?
				},
				ReceiveSession::ProvisionalProposal(proposal) => {
					self.finalize_proposal(proposal, persister).await?
				},
				ReceiveSession::PayjoinProposal(proposal) => {
					match self.send_payjoin_proposal(proposal, persister).await? {
						// Retry on the next tick instead of hammering the directory
						// when a transient failure occurs.
						ReceiveSession::PayjoinProposal(_) => return Ok(()),
						next => next,
					}
				},
				ReceiveSession::HasReplyableError(error) => {
					match self.handle_error(error, persister).await? {
						// Retry on the next tick instead of hammering the relay
						// when a transient failure occurs.
						ReceiveSession::HasReplyableError(_) => return Ok(()),
						next => next,
					}
				},
				ReceiveSession::Monitor(_) => {
					// `settle_session` closes the session once wallet sync sees a transaction
					// spending the sender's inputs, so there is nothing to do until then.
					log_debug!(
						self.logger,
						"Payjoin session {} is waiting for the sender to broadcast.",
						persister.session_id()
					);
					return Ok(());
				},
				ReceiveSession::PendingFallback(pending) => {
					let fallback_tx = pending.fallback_tx().clone();
					let mut payjoin_session = persister.get_session().await?;
					self.close_session_with_fallback(&mut payjoin_session, Some(&fallback_tx))
						.await;

					pending.close().save_async(persister).await?;
					return Ok(());
				},
				ReceiveSession::Closed(outcome) => {
					return self.handle_closed_session(outcome, persister).await;
				},
			}
		}
	}

	/// Applies a cancellation requested through [`Self::cancel_session`].
	///
	/// Runs after [`Self::settle_session`], so only for a session nothing spends the sender's
	/// inputs of yet. Returns the session to keep processing: [`ReceiveSession::PendingFallback`]
	/// if the session had the sender's fallback, so it is broadcast like that of a failed payjoin,
	/// or the session unchanged if it is ending already. Returns `None` if the session closed.
	async fn apply_cancel(
		&self, session: ReceiveSession, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<Option<ReceiveSession>, Error> {
		let pending = match session {
			ReceiveSession::Initialized(r) => {
				self.close_cancelled_session(persister).await?;
				r.cancel().save_async(persister).await?;
				return Ok(None);
			},
			ReceiveSession::UncheckedOriginalPayload(r) => {
				self.close_cancelled_session(persister).await?;
				r.cancel().save_async(persister).await?;
				return Ok(None);
			},
			// Whether there's a fallback to broadcast is only known from the transition.
			ReceiveSession::HasReplyableError(r) => match r.cancel().save_async(persister).await? {
				Some(pending) => pending,
				None => {
					self.close_cancelled_session(persister).await?;
					return Ok(None);
				},
			},
			ReceiveSession::MaybeInputsOwned(r) => r.cancel().save_async(persister).await?,
			ReceiveSession::MaybeInputsSeen(r) => r.cancel().save_async(persister).await?,
			ReceiveSession::OutputsUnknown(r) => r.cancel().save_async(persister).await?,
			ReceiveSession::WantsOutputs(r) => r.cancel().save_async(persister).await?,
			ReceiveSession::WantsInputs(r) => r.cancel().save_async(persister).await?,
			ReceiveSession::WantsFeeRange(r) => r.cancel().save_async(persister).await?,
			ReceiveSession::ProvisionalProposal(r) => r.cancel().save_async(persister).await?,
			ReceiveSession::PayjoinProposal(r) => r.cancel().save_async(persister).await?,
			ReceiveSession::Monitor(r) => r.cancel().save_async(persister).await?,
			session @ (ReceiveSession::PendingFallback(_) | ReceiveSession::Closed(_)) => {
				return Ok(Some(session));
			},
		};
		log_info!(
			self.logger,
			"Cancelled payjoin session {}. Broadcasting the sender's fallback transaction.",
			persister.session_id()
		);
		Ok(Some(ReceiveSession::PendingFallback(pending)))
	}

	/// Marks a cancelled session that has no fallback to broadcast as [`PayjoinStatus::Failed`].
	///
	/// Our record goes first, as in [`Self::settle_session`]: a session that isn't active is never
	/// replayed, so it doesn't matter if persisting the close event fails afterwards.
	async fn close_cancelled_session(
		&self, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<(), Error> {
		let mut session = persister.get_session().await?;
		session.status = PayjoinStatus::Failed;
		session.completed_at.get_or_insert_with(|| {
			SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::from_secs(0)).as_secs()
		});
		self.payjoin_session_store.insert_or_update(session).await?;
		log_info!(self.logger, "Cancelled payjoin session {}.", persister.session_id());
		Ok(())
	}

	/// Returns the details of the session `session_id`, or `None` if there is no such session.
	///
	/// See [`PayjoinPayment::payjoin_session`].
	///
	/// [`PayjoinPayment::payjoin_session`]: crate::payment::PayjoinPayment::payjoin_session
	pub(crate) async fn session(
		&self, session_id: PaymentId,
	) -> Result<Option<PayjoinSessionDetails>, Error> {
		Ok(self.payjoin_session_store.get(&session_id).await?.and_then(|s| s.details()))
	}

	/// Returns the details of all known sessions.
	///
	/// See [`PayjoinPayment::list_payjoin_sessions`].
	///
	/// [`PayjoinPayment::list_payjoin_sessions`]: crate::payment::PayjoinPayment::list_payjoin_sessions
	pub(crate) async fn list_sessions(&self) -> Vec<PayjoinSessionDetails> {
		self.payjoin_session_store
			.list_filter(|_| true)
			.await
			.iter()
			.filter_map(|session| session.details())
			.collect()
	}

	/// Requests the cancellation of the session `session_id`, which the resume task applies.
	///
	/// See [`PayjoinPayment::cancel_payjoin_session`].
	///
	/// [`PayjoinPayment::cancel_payjoin_session`]: crate::payment::PayjoinPayment::cancel_payjoin_session
	pub(crate) async fn cancel_session(&self, session_id: PaymentId) -> Result<(), Error> {
		let session =
			self.payjoin_session_store.get(&session_id).await?.ok_or(Error::InvalidPaymentId)?;
		if session.cancel_requested {
			return Ok(());
		}
		if session.status != PayjoinStatus::Active {
			return Err(Error::PayjoinSessionNotCancellable);
		}
		// Once something spends the sender's inputs, the session settles on that, so cancelling
		// would change nothing.
		if let Some(fallback_tx) = session.fallback_tx() {
			let inputs = fallback_tx.input.iter().map(|txin| txin.previous_output);
			if !self.wallet.spends_of_outpoints(inputs).is_empty() {
				return Err(Error::PayjoinSessionNotCancellable);
			}
		}

		// Set atomically, so a session ending meanwhile isn't flagged.
		let mut outcome = Err(Error::InvalidPaymentId);
		self.payjoin_session_store
			.mutate(&session_id, |existing| {
				let existing = existing?;
				if existing.cancel_requested {
					outcome = Ok(());
					return None;
				}
				if existing.status != PayjoinStatus::Active {
					outcome = Err(Error::PayjoinSessionNotCancellable);
					return None;
				}
				outcome = Ok(());
				let mut session = existing.clone();
				session.cancel_requested = true;
				Some(session)
			})
			.await?;
		outcome?;

		// Apply it on the next resume rather than after a backoff.
		self.session_retry_at.lock().expect("lock").remove(&session_id);
		log_info!(self.logger, "Requested the cancellation of payjoin session {}.", session_id);
		Ok(())
	}

	/// Settles a session against the transactions wallet sync has seen spending the sender's
	/// inputs.
	///
	/// [`ReceiveSession::classify_tx`] tells whether such a spend is the payjoin, the sender's
	/// fallback, or neither. The payment of the spend is classified to match as soon as it is
	/// seen. The session closes once the spend is confirmed through [`ANTI_REORG_DELAY`], and
	/// until then the protocol isn't advanced any further, as a proposal could no longer confirm.
	///
	/// Returns the session if nothing spends the sender's inputs yet, so the protocol should
	/// continue, or `None` if something does.
	async fn settle_session(
		&self, session: ReceiveSession, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<Option<ReceiveSession>, Error> {
		// Recorded once the sender's original transaction passed the broadcast suitability check,
		// which is the first state `classify_tx` supports.
		let Some(fallback_tx) = persister.get_session().await?.fallback_tx().cloned() else {
			return Ok(Some(session));
		};

		let spends = self
			.wallet
			.spends_of_outpoints(fallback_tx.input.iter().map(|txin| txin.previous_output));
		// Spends come most confirmed first, which is the one `classify_tx` asks to classify.
		let Some((tx, confirmations, resolution)) = spends.into_iter().find_map(|(tx, confs)| {
			session.classify_tx(&tx).map(|resolution| (tx, confs, resolution))
		}) else {
			return Ok(Some(session));
		};

		let session_id = persister.session_id();
		let txid = tx.compute_txid();
		let resolved_by = resolution.resolved_by();
		// Wallet sync keeps the payjoin and a spend that replaces it, or that it replaces, as one
		// payment, which moves to whichever transaction won. Keep its classification in step with
		// that transaction, as a reorg may swap the winner.
		if resolved_by == ResolvedBy::Payjoin {
			self.wallet.classify_payjoin(txid, Some(&tx)).await?;
		} else {
			self.wallet.unclassify_payjoin(txid).await?;
		}

		if confirmations < ANTI_REORG_DELAY {
			log_debug!(
				self.logger,
				"Payjoin session {} was resolved by {:?} transaction {} with {} confirmations. Closing it at {}.",
				session_id,
				resolved_by,
				txid,
				confirmations,
				ANTI_REORG_DELAY
			);
			return Ok(None);
		}

		self.forget_spent_sender_inputs(&tx, &fallback_tx).await;

		// Our record goes first: resumption only picks up active sessions, so if persisting the
		// close event fails afterwards, the session is still never replayed.
		let mut payjoin_session = persister.get_session().await?;
		payjoin_session.status = match resolved_by {
			ResolvedBy::Payjoin => {
				log_info!(
					self.logger,
					"Payjoin session {} completed: payjoin transaction {} confirmed.",
					session_id,
					txid
				);
				PayjoinStatus::Completed
			},
			ResolvedBy::Fallback => {
				log_info!(
					self.logger,
					"Payjoin session {} failed: the sender's fallback transaction {} confirmed.",
					session_id,
					txid
				);
				PayjoinStatus::Failed
			},
			_ => {
				log_warn!(
					self.logger,
					"Payjoin session {} failed: the sender's inputs were spent by unrecognized transaction {}.",
					session_id,
					txid
				);
				PayjoinStatus::Failed
			},
		};
		payjoin_session.resolution_txid = Some(txid);
		payjoin_session.completed_at.get_or_insert_with(|| {
			SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::from_secs(0)).as_secs()
		});
		self.payjoin_session_store.insert_or_update(payjoin_session).await?;

		if let Err(e) = session.close(resolution).save_async(persister).await {
			log_error!(
				self.logger,
				"Failed to record the close of payjoin session {}: {:?}",
				session_id,
				e
			);
		}
		Ok(None)
	}

	async fn read_from_directory(
		&self, session: Receiver<Initialized>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let Some((ohttp_response, context)) =
			self.post_via_relay(|relay| session.create_poll_request(relay)).await?
		else {
			log_info!(self.logger, "Payjoin session {} expired.", persister.session_id());
			return Ok(ReceiveSession::Closed(ReceiverSessionOutcome::Aborted));
		};

		let state_transition = session
			.process_response(ohttp_response.as_bytes(), context)
			.save_async(persister)
			.await;

		match state_transition {
			Ok(OptionalTransitionOutcome::Progress(next_state)) => {
				log_info!(
					self.logger,
					"Got a request from the sender. Responding with a Payjoin proposal."
				);
				Ok(ReceiveSession::UncheckedOriginalPayload(next_state))
			},
			Ok(OptionalTransitionOutcome::Stasis(current_state)) => {
				Ok(ReceiveSession::Initialized(current_state))
			},
			Err(e) if e.is_transient() => {
				log_debug!(self.logger, "Transient error polling for request, retrying: {e:?}");
				let session = e.transient_state().expect("transient error carries current state");
				Ok(ReceiveSession::Initialized(session))
			},
			// The directory's response was fatal, so payjoin closed the session's log.
			Err(e) if e.is_fatal() => {
				log_error!(self.logger, "Payjoin directory rejected the session: {:?}", e);
				Ok(ReceiveSession::Closed(ReceiverSessionOutcome::Aborted))
			},
			Err(e) => Err(self.step_error("process the sender's directory response", &e)),
		}
	}

	async fn post_request(&self, req: payjoin::Request) -> Result<bitreq::Response, Error> {
		let response = bitreq::post(req.url)
			.with_header("Content-Type", req.content_type)
			.with_body(req.body)
			.with_timeout(PAYJOIN_RELAY_TIMEOUT_SECS)
			.with_max_body_size(PAYJOIN_MAX_RESPONSE_BYTES)
			.send_async()
			.await
			.map_err(|e| {
				log_error!(self.logger, "HTTP request failed: {}", e);
				Error::ConnectionFailed
			})?;

		if !(200..300).contains(&response.status_code) {
			log_error!(
				self.logger,
				"Relay returned status {} for payjoin request.",
				response.status_code
			);
			return Err(Error::ConnectionFailed);
		}

		Ok(response)
	}

	/// Handles a validation step whose transition failed. A rejection of the sender's proposal
	/// was saved as [`ReceiveSession::HasReplyableError`], so the session goes on from there to
	/// tell the sender. Any other failure is returned as [`Self::step_error`] maps it.
	fn validation_failed<ApiErr: std::error::Error, CurrentState: fmt::Debug>(
		&self, step: &str,
		e: PersistedError<ApiErr, Error, Receiver<HasReplyableError>, CurrentState>,
	) -> Result<ReceiveSession, Error> {
		if e.storage_error_ref().is_some() || !e.is_fatal() {
			return Err(self.step_error(step, &e));
		}
		if let Some(api_error) = e.api_error_ref() {
			log_info!(
				self.logger,
				"Rejected the sender's proposal. Failed to {}: {}",
				step,
				api_error
			);
		}
		e.fatal_state().map(ReceiveSession::HasReplyableError).ok_or(Error::PayjoinSessionFailed)
	}

	/// The error to return for a step whose transition failed: the persister's error if saving
	/// it failed, or [`Error::PayjoinSessionFailed`] if payjoin rejected it.
	fn step_error<ApiErr: std::error::Error, ErrorState: fmt::Debug, CurrentState: fmt::Debug>(
		&self, step: &str, e: &PersistedError<ApiErr, Error, ErrorState, CurrentState>,
	) -> Error {
		log_error!(self.logger, "Failed to {}: {:?}", step, e);
		match e.storage_error_ref() {
			Some(storage_error) => *storage_error,
			None => Error::PayjoinSessionFailed,
		}
	}

	async fn check_original_payload(
		&self, proposal: Receiver<UncheckedOriginalPayload>,
		persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let transaction = proposal.extract_tx_to_check_broadcast_suitability();
		let is_broadcast_suitable =
			self.chain_source.can_broadcast_transaction(&transaction).await.map_err(|e| {
				log_error!(
					self.logger,
					"Failed to check broadcast suitability of the sender's original transaction: {:?}",
					e
				);
				Error::PayjoinSessionFailed
			})?;

		let proposal = match proposal
			.apply_broadcast_suitability(None, is_broadcast_suitable)
			.save_async(persister)
			.await
		{
			Ok(proposal) => proposal,
			Err(e) => {
				return self.validation_failed(
					"check the sender's original transaction for broadcast suitability",
					e,
				)
			},
		};

		// The sender's original transaction is the fallback: if the payjoin fails or times out,
		// broadcast it to ensure the receiver still gets paid. Its inputs are also what
		// `settle_session` looks for spends of.
		let mut session = persister.get_session().await?;

		session.set_fallback_tx(transaction);
		self.payjoin_session_store.insert_or_update(session).await?;

		log_info!(
			self.logger,
			"Fallback transaction received. This will be broadcast if the Payjoin fails"
		);

		Ok(ReceiveSession::MaybeInputsOwned(proposal))
	}

	async fn check_inputs_not_owned(
		&self, proposal: Receiver<MaybeInputsOwned>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let mut marked_checklist = Vec::new();
		for item in proposal.inputs_owned_checklist() {
			let owned = self.wallet.is_my_outpoint(item.value()).map_err(|e| {
				log_error!(self.logger, "Failed to check whether a sender input is ours: {}", e);
				e
			})?;
			marked_checklist.push(item.mark(owned));
		}

		let proposal = match proposal
			.apply_inputs_owned_checklist(marked_checklist)
			.save_async(persister)
			.await
		{
			Ok(proposal) => proposal,
			Err(e) => {
				return self.validation_failed("check whether the sender's inputs belong to us", e)
			},
		};

		Ok(ReceiveSession::MaybeInputsSeen(proposal))
	}

	async fn check_no_inputs_seen_before(
		&self, proposal: Receiver<MaybeInputsSeen>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let session_id = persister.session_id();

		let now = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or(Duration::from_secs(0))
			.as_secs();

		let mut marked_checklist = Vec::new();
		for item in proposal.inputs_seen_checklist() {
			let seen = check_and_record_seen_input(
				&self.payjoin_seen_inputs_store,
				*item.value(),
				session_id,
				now,
			)
			.await?;
			marked_checklist.push(item.mark(seen));
		}

		let transition = proposal.apply_inputs_seen_checklist(marked_checklist);
		let proposal = match transition.save_async(persister).await {
			Ok(proposal) => proposal,
			Err(e) => return self.validation_failed("check the sender's inputs for reuse", e),
		};

		Ok(ReceiveSession::OutputsUnknown(proposal))
	}

	async fn identify_receiver_outputs(
		&self, proposal: Receiver<OutputsUnknown>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let mut marked_checklist = Vec::new();
		for item in proposal.outputs_owned_checklist() {
			let owned = self.wallet.is_mine(item.value().clone()).map_err(|e| {
				log_error!(self.logger, "Failed to check whether a proposal output is ours: {}", e);
				e
			})?;
			marked_checklist.push(item.mark(owned));
		}

		let proposal = match proposal
			.apply_outputs_owned_checklist(marked_checklist)
			.save_async(persister)
			.await
		{
			Ok(proposal) => proposal,
			Err(e) => {
				return self.validation_failed("identify our outputs in the sender's proposal", e)
			},
		};
		Ok(ReceiveSession::WantsOutputs(proposal))
	}

	async fn commit_outputs(
		&self, proposal: Receiver<WantsOutputs>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let proposal = proposal.commit_outputs().save_async(persister).await.map_err(|e| {
			log_error!(self.logger, "Failed to commit the payjoin outputs: {:?}", e);
			Error::PersistenceFailed
		})?;
		Ok(ReceiveSession::WantsInputs(proposal))
	}

	async fn contribute_inputs(
		&self, proposal: Receiver<WantsInputs>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let candidate_inputs = self.list_input_pairs()?;

		if candidate_inputs.is_empty() {
			log_error!(
				self.logger,
				"No spendable UTXOs available in wallet. Cannot contribute inputs to payjoin."
			);
			return Err(Error::InsufficientFunds);
		}

		let selected_input = proposal.try_preserving_privacy(candidate_inputs).map_err(|e| {
			log_error!(self.logger, "Failed to select input for payjoin contribution: {}", e);
			Error::PayjoinSessionFailed
		})?;
		let proposal = proposal
			.contribute_inputs(vec![selected_input])
			.map_err(|e| {
				log_error!(self.logger, "Failed to contribute inputs to payjoin: {}", e);
				Error::PayjoinSessionFailed
			})?
			.commit_inputs()
			.save_async(persister)
			.await
			.map_err(|e| {
				log_error!(self.logger, "Failed to commit our contributed payjoin inputs: {:?}", e);
				Error::PersistenceFailed
			})?;
		Ok(ReceiveSession::WantsFeeRange(proposal))
	}

	fn list_input_pairs(&self) -> Result<Vec<InputPair>, Error> {
		let unspent = self.wallet.list_unspent_confirmed_utxos()?;

		let mut input_pairs = Vec::with_capacity(unspent.len());

		for u in unspent {
			let txin = TxIn { previous_output: u.outpoint, ..Default::default() };
			let psbtin = Input { witness_utxo: Some(u.output.clone()), ..Default::default() };

			let input_pair = InputPair::new(txin, psbtin, None).map_err(|e| {
				log_error!(self.logger, "Failed to create InputPair: {}", e);
				Error::PayjoinSessionFailed
			})?;

			input_pairs.push(input_pair);
		}

		Ok(input_pairs)
	}

	async fn apply_fee_range(
		&self, proposal: Receiver<WantsFeeRange>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let proposal = proposal
			.apply_fee_range(None, None)
			.save_async(persister)
			.await
			.map_err(|e| self.step_error("apply the payjoin fee range", &e))?;

		Ok(ReceiveSession::ProvisionalProposal(proposal))
	}

	async fn finalize_proposal(
		&self, proposal: Receiver<ProvisionalProposal>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let signed_psbt = self.wallet.process_psbt(proposal.psbt_to_sign())?;

		let proposal = proposal
			.finalize_signed_proposal(&signed_psbt)
			.save_async(persister)
			.await
			.map_err(|e| self.step_error("finalize the payjoin proposal", &e))?;
		Ok(ReceiveSession::PayjoinProposal(proposal))
	}

	async fn send_payjoin_proposal(
		&self, proposal: Receiver<PayjoinProposal>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		// Recorded before the proposal can reach the sender, so a session that expires before
		// `settle_session` closes it can still recognize the payjoin once it confirms. That a
		// proposal never sent is recorded does no harm, as nothing can confirm with its txid.
		let payjoin_txid = proposal.psbt().unsigned_tx.compute_txid();
		let mut session = persister.get_session().await?;
		if session.payjoin_txid != Some(payjoin_txid) {
			session.payjoin_txid = Some(payjoin_txid);
			self.payjoin_session_store.insert_or_update(session).await?;
		}

		let Some((ohttp_response, context)) =
			self.post_via_relay(|relay| proposal.create_post_request(relay)).await?
		else {
			log_info!(self.logger, "Payjoin session {} expired.", persister.session_id());
			return Ok(ReceiveSession::Closed(ReceiverSessionOutcome::Aborted));
		};

		let payjoin_psbt = proposal.psbt().clone();

		match proposal
			.process_response(ohttp_response.as_bytes(), context)
			.save_async(persister)
			.await
		{
			Ok(session) => {
				// At this point we will persist the fee and txid to the session store
				let payjoin_tx = payjoin_psbt.extract_tx_unchecked_fee_rate();
				let txid = payjoin_tx.compute_txid();

				log_info!(
					self.logger,
					"Payjoin proposal sent. Waiting for the sender to broadcast it. TXID, unless the sender's signatures change it: {}",
					txid
				);
				Ok(ReceiveSession::Monitor(session))
			},
			Err(e) if e.is_transient() => {
				log_debug!(
					self.logger,
					"Transient error sending payjoin proposal, retrying: {e:?}"
				);
				let proposal = e.transient_state().expect("transient error carries current state");
				Ok(ReceiveSession::PayjoinProposal(proposal))
			},
			// The directory's response was fatal, so payjoin saved the session as pending its
			// fallback, which goes out now.
			Err(e) if e.is_fatal() => {
				log_error!(self.logger, "Payjoin directory rejected our proposal: {:?}", e);
				e.fatal_state()
					.map(ReceiveSession::PendingFallback)
					.ok_or(Error::PayjoinSessionFailed)
			},
			Err(e) => Err(self.step_error("process the directory's response to our proposal", &e)),
		}
	}

	async fn post_via_relay<F>(
		&self, mut build: F,
	) -> Result<Option<(bitreq::Response, payjoin::OhttpResponse)>, Error>
	where
		F: FnMut(&str) -> Result<(payjoin::Request, payjoin::OhttpResponse), CreateRequestError>,
	{
		let payjoin_config =
			self.config.payjoin_config.as_ref().ok_or(Error::PayjoinNotConfigured)?;

		for relay in self.relay_order(payjoin_config)? {
			let (req, ctx) = match build(relay) {
				Ok(r) => r,
				Err(e) if e.is_expired() => return Ok(None),
				Err(e) => {
					// Building the request doesn't depend on the relay, so this would fail
					// the same way for every remaining relay.
					log_error!(self.logger, "Failed to build payjoin request: {}", e);
					return Err(Error::PayjoinSessionFailed);
				},
			};

			match self.post_request(req).await {
				Ok(resp) => return Ok(Some((resp, ctx))),
				Err(e) => {
					log_debug!(
						self.logger,
						"Request via relay {} failed, trying next: {:?}",
						relay,
						e
					);
				},
			}
		}

		log_error!(self.logger, "All configured OHTTP relays failed.");
		Err(Error::ConnectionFailed)
	}

	async fn handle_error(
		&self, session: Receiver<HasReplyableError>, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<ReceiveSession, Error> {
		let Some((err_response, err_ctx)) =
			self.post_via_relay(|relay| session.create_error_request(relay)).await?
		else {
			log_info!(self.logger, "Payjoin session {} expired.", persister.session_id());
			return Ok(ReceiveSession::Closed(ReceiverSessionOutcome::Aborted));
		};

		let err_bytes = err_response.as_bytes();

		match session.process_error_response(err_bytes, err_ctx).save_async(persister).await {
			Ok(Some(pending)) => {
				log_info!(
					self.logger,
					"Session delivered error reply. Broadcast the fallback transaction."
				);
				Ok(ReceiveSession::PendingFallback(pending))
			},
			Ok(None) => Ok(ReceiveSession::Closed(ReceiverSessionOutcome::Aborted)),
			Err(e) if e.is_transient() => {
				log_debug!(self.logger, "Transient error posting error response, retrying: {e:?}");
				let session = e.transient_state().expect("transient error carries current state");
				Ok(ReceiveSession::HasReplyableError(session))
			},
			Err(e) => {
				if let Some(api_err) = e.api_error_ref() {
					log_warn!(self.logger, "Failed to confirm error response delivery: {api_err}");
				}
				match e.fatal_state() {
					Some(pending) => {
						log_error!(self.logger, "Session failed to deliver error reply. Broadcast the fallback transaction");
						Ok(ReceiveSession::PendingFallback(pending))
					},
					None => Err(Error::PayjoinSessionFailed),
				}
			},
		}
	}

	async fn handle_closed_session(
		&self, outcome: ReceiverSessionOutcome, persister: &KVStorePayjoinReceiverPersister,
	) -> Result<(), Error> {
		let session_id = persister.session_id();
		let mut session = persister.get_session().await?;
		session.completed_at.get_or_insert_with(|| {
			SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::from_secs(0)).as_secs()
		});

		// `settle_session` updates our record before it closes a session, which then isn't replayed,
		// so its closes don't come through here. `Success` and `FallbackBroadcasted` are only
		// recorded by the deprecated `check_for_transaction`, which we don't call.
		match outcome {
			ReceiverSessionOutcome::Success(txid) => {
				log_info!(self.logger, "Payjoin session completed with transaction {}.", txid);
				// Wallet sync fills in the payment's amount and fee.
				self.wallet.classify_payjoin(txid, None).await?;

				session.status = PayjoinStatus::Completed;
				session.resolution_txid = Some(txid);

				self.payjoin_session_store.insert_or_update(session).await?;
			},
			ReceiverSessionOutcome::PayjoinProposalSent => {
				log_info!(self.logger, "Payjoin session closed after its proposal was sent.");
				session.status = PayjoinStatus::Completed;

				self.payjoin_session_store.insert_or_update(session).await?;
			},
			ReceiverSessionOutcome::FallbackBroadcasted => {
				log_info!(self.logger, "Payjoin failed. Fallback transaction was broadcasted.");
				session.status = PayjoinStatus::Failed;
				session.resolution_txid = session.fallback_tx().map(|tx| tx.compute_txid());

				self.payjoin_session_store.insert_or_update(session).await?;
			},
			ReceiverSessionOutcome::Aborted => {
				log_info!(self.logger, "Payjoin session was aborted.");
				self.close_session_with_fallback(&mut session, None).await;
			},
			ReceiverSessionOutcome::Unrecognized(txid) => {
				log_error!(
					self.logger,
					"Payjoin session {} was settled by an unrecognized transaction {}.",
					session_id,
					txid
				);
				session.status = PayjoinStatus::Failed;
				session.resolution_txid = Some(txid);

				self.payjoin_session_store.insert_or_update(session).await?;
			},
		}
		Ok(())
	}

	pub(crate) async fn resume_payjoin_sessions(
		&self, mut stop_receiver: tokio::sync::watch::Receiver<()>,
	) -> Result<(), Error> {
		let now = Instant::now();
		let backing_off: HashSet<PaymentId> = {
			let retry_at = self.session_retry_at.lock().expect("lock");
			retry_at.iter().filter(|(_, at)| now < **at).map(|(id, _)| *id).collect()
		};

		let recv_session_ids = self
			.payjoin_session_store
			.list_filter(|p| {
				matches!(p.kind, PayjoinSessionKind::Receive)
					&& p.status == PayjoinStatus::Active
					&& !backing_off.contains(&p.session_id)
			})
			.await
			.into_iter()
			.map(|s| s.session_id)
			.collect::<Vec<PaymentId>>();

		if recv_session_ids.is_empty() {
			log_debug!(self.logger, "No sessions to resume.");
			return Ok(());
		}

		let mut join_set: tokio::task::JoinSet<Result<(), Error>> = tokio::task::JoinSet::new();

		// Process receiver sessions
		for session_id in recv_session_ids {
			let self_clone = self.clone();
			// Create a persister for this session
			let recv_persister = match KVStorePayjoinReceiverPersister::from_session(
				session_id,
				Arc::clone(&self.payjoin_session_store),
			)
			.await
			{
				Ok(p) => p,
				Err(e) => {
					log_error!(
						self.logger,
						"Failed to create persister for session {:?}: {:?}",
						session_id,
						e
					);
					self.session_retry_at
						.lock()
						.expect("lock")
						.insert(session_id, Instant::now() + PAYJOIN_RETRY_DELAY);
					continue;
				},
			};

			match replay_receiver_event_log_async(&recv_persister).await {
				Ok((receiver_state, _)) => {
					join_set.spawn(async move {
						let res = self_clone
							.process_receiver_session(receiver_state, &recv_persister)
							.await;
						{
							let mut retry_at = self_clone.session_retry_at.lock().expect("lock");
							if res.is_err() {
								retry_at.insert(session_id, Instant::now() + PAYJOIN_RETRY_DELAY);
							} else {
								retry_at.remove(&session_id);
							}
						}
						res
					});
				},
				Err(e) if e.is_expired() => match recv_persister.get_session().await {
					Ok(mut session) => {
						self.close_session_with_fallback(&mut session, e.expiry_fallback_tx()).await
					},
					Err(err) => {
						log_error!(
							self.logger,
							"Failed to close expired receiver session {session_id}: {err:?}"
						);
					},
				},
				Err(e) => {
					log_error!(
						self.logger,
						"An error {:?} occurred while replaying receiver session",
						e
					);
					match self.payjoin_session_store.get(&session_id).await {
						Ok(Some(mut session)) => {
							self.close_session_with_fallback(&mut session, None).await;
						},
						Ok(None) => {
							log_error!(
								self.logger,
								"Payjoin session {} disappeared before it could be closed.",
								session_id
							);
						},
						Err(e) => {
							log_error!(
								self.logger,
								"Failed to read payjoin session {} while closing it: {:?}",
								session_id,
								e
							);
						},
					}
				},
			}
		}

		tokio::select! {
			_ = async {
				while let Some(result) = join_set.join_next().await {
					match result {
						Ok(Ok(())) => {
							log_debug!(self.logger, "A payjoin session task finished.");
						},
						Ok(Err(e)) => {
							log_error!(self.logger, "A payjoin session failed: {:?}", e);
						},
						Err(e) => {
							log_error!(self.logger, "A payjoin session task panicked: {:?}", e);
						},
					}
				}
			} => {
				log_debug!(self.logger, "All payjoin resumed sessions completed.");
			}
			_ = stop_receiver.changed() => {
				join_set.abort_all();
				log_info!(self.logger, "Resumed payjoin sessions were interrupted.");
			}
		}
		Ok(())
	}

	/// Closes a session whose payjoin didn't complete and broadcasts its fallback transaction.
	///
	/// The broadcast queue doesn't survive a restart, so the session is persisted as
	/// [`PayjoinStatus::FallbackPending`] with its fallback before the fallback is queued, and
	/// [`Self::rebroadcast_pending_fallbacks`] keeps broadcasting it until it resolves.
	async fn close_session_with_fallback(
		&self, session: &mut PayjoinSession, fallback_tx: Option<&Transaction>,
	) {
		// Keep an earlier timestamp if payjoin's `close()` already ran
		session.completed_at.get_or_insert_with(|| {
			SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::from_secs(0)).as_secs()
		});

		let fallback_tx = fallback_tx.cloned().or_else(|| session.fallback_tx().cloned());

		if let Some(fallback_tx) = &fallback_tx {
			session.set_fallback_tx(fallback_tx.clone());
			session.status = PayjoinStatus::FallbackPending;
		} else {
			log_warn!(
				self.logger,
				"Payjoin session {} missing fallback transaction; closing as Failed without broadcast.",
				session.session_id
			);
			session.status = PayjoinStatus::Failed;
		}

		if let Err(close_err) = self.payjoin_session_store.insert_or_update(session.clone()).await {
			log_error!(
				self.logger,
				"Failed to close receiver session {}: {:?}",
				session.session_id,
				close_err
			);
		} else {
			log_info!(self.logger, "Closed failed receiver session: {}", session.session_id);
		}

		// Broadcast even if persisting failed: a broadcast that may not be retried beats none.
		if let Some(fallback_tx) = fallback_tx {
			self.broadcaster.broadcast(fallback_tx);
		}
	}

	/// Rebroadcasts the fallback transaction of every [`PayjoinStatus::FallbackPending`] session
	/// once per chain tip, and resolves a session once the wallet sees its fallback, or a
	/// transaction double-spending it, confirmed through [`ANTI_REORG_DELAY`].
	///
	/// Like the wallet's handling of its own unconfirmed transactions, this runs on chain tip
	/// changes, and its first pass after startup rebroadcasts what a restart dropped from the
	/// broadcast queue.
	pub(crate) async fn rebroadcast_pending_fallbacks(&self) {
		// Compared by hash, so a reorg replacing the tip at the same height counts as a change.
		let tip = self.wallet.best_block_hash();
		{
			let mut last_tip = self.fallback_rebroadcast_tip.lock().expect("lock");
			if *last_tip == Some(tip) {
				return;
			}
			*last_tip = Some(tip);
		}

		let pending_sessions = self
			.payjoin_session_store
			.list_filter(|s| s.status == PayjoinStatus::FallbackPending)
			.await;

		let now = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or(Duration::from_secs(0))
			.as_secs();

		for session in pending_sessions {
			let session_id = session.session_id;
			let Some(fallback_tx) = session.fallback_tx() else {
				log_warn!(
					self.logger,
					"Payjoin session {} is pending a fallback it doesn't have; marking it Failed.",
					session_id
				);
				self.resolve_pending_fallback(session_id, PayjoinStatus::Failed, None).await;
				continue;
			};
			let fallback_txid = fallback_tx.compute_txid();

			match self.wallet.payjoin_fallback_status(fallback_tx) {
				PayjoinFallbackStatus::Confirmed => {
					log_info!(
						self.logger,
						"Fallback transaction {} of payjoin session {} confirmed.",
						fallback_txid,
						session_id
					);
					self.forget_spent_sender_inputs(fallback_tx, fallback_tx).await;
					// A payjoin seen before the session expired was tagged on the payment, which
					// wallet sync then moved to the fallback that replaced it.
					if let Err(e) = self.wallet.unclassify_payjoin(fallback_txid).await {
						log_error!(
							self.logger,
							"Failed to clear the payjoin classification of fallback transaction {}: {:?}. Will retry on the next chain tip.",
							fallback_txid,
							e
						);
						continue;
					}
					self.resolve_pending_fallback(
						session_id,
						PayjoinStatus::Failed,
						Some(fallback_txid),
					)
					.await;
				},
				// The session expired before `settle_session` could close it, but the payjoin
				// confirmed anyway.
				PayjoinFallbackStatus::Conflicted(winner) if session.is_payjoin_tx(&winner) => {
					let winner_txid = winner.compute_txid();
					log_info!(
						self.logger,
						"Payjoin session {} completed: payjoin transaction {} confirmed after the session expired.",
						session_id,
						winner_txid
					);
					self.forget_spent_sender_inputs(&winner, fallback_tx).await;
					// `settle_session` only tags a payjoin it saw before the session expired.
					if let Err(e) = self.wallet.classify_payjoin(winner_txid, Some(&winner)).await {
						log_error!(
							self.logger,
							"Failed to classify payjoin transaction {}: {:?}. Will retry on the next chain tip.",
							winner_txid,
							e
						);
						continue;
					}
					self.resolve_pending_fallback(
						session_id,
						PayjoinStatus::Completed,
						Some(winner_txid),
					)
					.await;
				},
				PayjoinFallbackStatus::Conflicted(winner) => {
					log_info!(
						self.logger,
						"Fallback transaction {} of payjoin session {} was double-spent by {}.",
						fallback_txid,
						session_id,
						winner.compute_txid()
					);
					self.forget_spent_sender_inputs(&winner, fallback_tx).await;
					self.resolve_pending_fallback(
						session_id,
						PayjoinStatus::Failed,
						Some(winner.compute_txid()),
					)
					.await;
				},
				PayjoinFallbackStatus::Unresolved => {
					let closed_at = session.completed_at.unwrap_or(session.latest_update_timestamp);
					if now.saturating_sub(closed_at) > PAYJOIN_FALLBACK_REBROADCAST_TIMEOUT_SECS {
						log_warn!(
							self.logger,
							"Giving up on fallback transaction {} of payjoin session {}: not confirmed after {}s.",
							fallback_txid,
							session_id,
							PAYJOIN_FALLBACK_REBROADCAST_TIMEOUT_SECS
						);
						self.resolve_pending_fallback(session_id, PayjoinStatus::Failed, None)
							.await;
					} else {
						log_debug!(
							self.logger,
							"Rebroadcasting fallback transaction {} of payjoin session {}.",
							fallback_txid,
							session_id
						);
						self.broadcaster.broadcast(fallback_tx.clone());
					}
				},
			}
		}
	}

	/// Forgets the seen sender inputs, which `fallback_tx` spends, that `winner` spends, now that
	/// it's confirmed through [`ANTI_REORG_DELAY`]. An unrecognized `winner` may spend only some of
	/// them, and the rest can still be reused to probe us.
	///
	/// Best effort: [`Self::cleanup_old_sessions`] forgets what this misses after
	/// [`PAYJOIN_SEEN_INPUT_RETENTION_SECS`].
	async fn forget_spent_sender_inputs(&self, winner: &Transaction, fallback_tx: &Transaction) {
		let spent = fallback_tx
			.input
			.iter()
			.map(|txin| txin.previous_output)
			.filter(|sender| winner.input.iter().any(|txin| txin.previous_output == *sender))
			.collect::<Vec<_>>();
		if let Err(e) = forget_seen_inputs(&self.payjoin_seen_inputs_store, spent).await {
			log_warn!(
				self.logger,
				"Failed to forget the payjoin sender inputs spent by {}: {:?}",
				winner.compute_txid(),
				e
			);
		}
	}

	/// Moves a [`PayjoinStatus::FallbackPending`] session to `status`, ending the rebroadcast of
	/// its fallback, and records `resolution_txid` as what settled it.
	async fn resolve_pending_fallback(
		&self, session_id: PaymentId, status: PayjoinStatus, resolution_txid: Option<Txid>,
	) {
		let res = self
			.payjoin_session_store
			.mutate(&session_id, |existing| {
				let mut session = existing?.clone();
				(session.status == PayjoinStatus::FallbackPending).then(|| {
					session.status = status;
					session.resolution_txid = resolution_txid;
					session
				})
			})
			.await;
		if let Err(e) = res {
			log_error!(
				self.logger,
				"Failed to mark payjoin session {} as {:?}: {:?}. Will retry on the next chain tip.",
				session_id,
				status,
				e
			);
		}
	}

	/// Cleans up old payjoin sessions that are completed or failed.
	/// Sessions older than `PAYJOIN_SESSION_CLEANUP_AGE_SECS` will be removed.
	pub(crate) async fn cleanup_old_sessions(&self) -> Result<(), Error> {
		let now = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap_or(std::time::Duration::from_secs(0))
			.as_secs();

		match prune_seen_inputs(
			&self.payjoin_seen_inputs_store,
			now,
			PAYJOIN_SEEN_INPUT_RETENTION_SECS,
		)
		.await
		{
			Ok(0) => {},
			Ok(pruned) => {
				log_info!(self.logger, "Forgot {} old payjoin sender inputs", pruned);
			},
			Err(e) => {
				log_error!(self.logger, "Failed to forget old payjoin sender inputs: {:?}", e);
			},
		}

		let sessions_to_remove: Vec<PaymentId> = self
			.payjoin_session_store
			.list_filter(|s| {
				let is_terminal =
					s.status == PayjoinStatus::Completed || s.status == PayjoinStatus::Failed;
				let completed_at = s.completed_at.unwrap_or(s.latest_update_timestamp);
				is_terminal && now.saturating_sub(completed_at) > PAYJOIN_SESSION_CLEANUP_AGE_SECS
			})
			.await
			.into_iter()
			.map(|s| s.session_id)
			.collect();

		if sessions_to_remove.is_empty() {
			return Ok(());
		}

		log_info!(self.logger, "Cleaning up {} old payjoin sessions", sessions_to_remove.len());

		for session_id in sessions_to_remove {
			if let Err(e) = self.payjoin_session_store.remove(&session_id).await {
				log_error!(
					self.logger,
					"Failed to remove old payjoin session {:?}: {:?}",
					session_id,
					e
				);
			}
			self.session_retry_at.lock().expect("lock").remove(&session_id);
		}

		Ok(())
	}
}

#[cfg(all(test, feature = "chain-esplora"))]
mod tests {
	use std::sync::atomic::{AtomicU8, Ordering};

	use bitcoin::absolute::LockTime;
	use bitcoin::hashes::Hash;
	use bitcoin::transaction::Version;
	use bitcoin::{
		Address, Network, OutPoint, Psbt, ScriptBuf, Sequence, TxOut, WPubkeyHash, Witness,
	};
	use payjoin::persist::AsyncSessionPersister;
	use payjoin::receive::v2::SessionEvent;
	use serde_json::json;

	use super::*;
	use crate::config::EsploraSyncConfig;
	use crate::data_store::KeepAllEntries;
	use crate::io::test_utils::InMemoryStore;
	use crate::payment::payjoin::PayjoinSessionStatus;
	use crate::payment::store::TransactionType;
	use crate::types::{DynStore, DynStoreWrapper};
	use crate::wallet::tests::{
		insert_confirmed_tx, insert_unconfirmed_tx, new_test_wallet, observe_confirmed,
		observe_unconfirmed, onchain_txid, record_of, set_chain_tip, tx_spending, tx_type_of,
	};
	use crate::{NodeMetrics, PersistedNodeMetrics};

	// Keys of a payjoin receiver session, from rust-payjoin's fuzzing seeds. Nothing in these tests
	// encrypts with them.
	const OHTTP_KEYS: [u8; 74] = [
		1, 0, 22, 4, 49, 201, 65, 129, 251, 247, 128, 36, 159, 34, 170, 43, 131, 131, 10, 85, 25,
		245, 236, 35, 252, 37, 128, 98, 22, 235, 48, 68, 122, 8, 134, 133, 12, 23, 164, 215, 191,
		143, 99, 200, 11, 214, 16, 10, 31, 15, 91, 223, 101, 248, 218, 98, 90, 235, 190, 123, 14,
		75, 237, 98, 32, 13, 77, 94, 0, 4, 0, 1, 0, 3,
	];
	const RECEIVER_SECRET_KEY: [u8; 32] = [
		55, 181, 82, 181, 118, 112, 72, 22, 165, 165, 27, 49, 174, 138, 173, 154, 94, 222, 82, 73,
		223, 101, 59, 62, 77, 184, 180, 205, 246, 246, 71, 92,
	];
	const RECEIVER_PUBLIC_KEY: [u8; 65] = [
		4, 169, 112, 179, 223, 102, 152, 248, 70, 179, 203, 202, 47, 218, 92, 121, 173, 239, 35,
		126, 66, 223, 96, 202, 36, 252, 93, 204, 223, 174, 107, 245, 243, 121, 135, 94, 243, 11,
		133, 76, 46, 112, 47, 231, 239, 225, 227, 244, 123, 81, 171, 166, 150, 132, 192, 70, 169,
		147, 114, 34, 202, 177, 177, 11, 236,
	];
	const SENDER_REPLY_KEY: [u8; 65] = [
		4, 194, 221, 118, 65, 156, 207, 82, 35, 217, 201, 43, 116, 24, 169, 42, 61, 39, 244, 255,
		112, 83, 209, 162, 36, 150, 230, 77, 40, 133, 173, 247, 186, 16, 202, 172, 58, 122, 210,
		166, 77, 90, 183, 98, 94, 37, 82, 127, 92, 242, 127, 14, 208, 130, 137, 57, 186, 17, 229,
		87, 40, 223, 13, 196, 243,
	];

	/// An expiration far enough out that sessions never expire mid-test (2100-01-01).
	const NEVER_EXPIRES: u64 = 4_102_444_800;

	/// What the sender pays us, out of each 200 000 sat input of theirs.
	const PAYMENT_SATS: u64 = 100_000;
	const SENDER_INPUT_SATS: u64 = 200_000;

	struct Harness {
		manager: PayjoinManager,
		wallet: Arc<Wallet>,
		broadcaster: Arc<Broadcaster>,
		session_store: Arc<PayjoinSessionStore>,
	}

	/// A manager over a test wallet holding one confirmed UTXO, at chain tip 10, to contribute.
	async fn harness() -> Harness {
		let store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
		let wallet = new_test_wallet(Arc::clone(&store), false).await;
		let funding = tx_spending(&wallet, outpoint(0xf0, 0));
		insert_confirmed_tx(&wallet, funding, 1);
		set_chain_tip(&wallet, 10);

		let logger = Arc::new(Logger::new_log_facade());
		let mut config = Config::default();
		config.network = Network::Regtest;
		// Nothing listens on the relay, so a session that gets to posting fails to.
		config.payjoin_config = Some(PayjoinConfig {
			payjoin_directory: "https://example.com".to_string(),
			ohttp_relays: vec!["http://127.0.0.1:1".to_string()],
		});
		let config = Arc::new(config);
		let fee_estimator = Arc::new(OnchainFeeEstimator::new());
		let broadcaster = Arc::new(Broadcaster::new(Arc::clone(&logger)));
		// Only consulted for the broadcast suitability check, which these tests record directly.
		let (chain_source, _) = ChainSource::new_esplora(
			"http://localhost:1".to_string(),
			HashMap::new(),
			EsploraSyncConfig::default(),
			Arc::clone(&fee_estimator),
			Arc::clone(&broadcaster),
			Arc::clone(&store),
			Arc::clone(&config),
			Arc::clone(&logger),
			Arc::new(PersistedNodeMetrics::new(NodeMetrics::default())),
		)
		.unwrap();
		let session_store = Arc::new(PayjoinSessionStore::new(
			Vec::new(),
			KeepAllEntries,
			"payjoin_sessions".to_string(),
			String::new(),
			Arc::clone(&store),
			Arc::clone(&logger),
		));
		let seen_inputs_store = Arc::new(PayjoinSeenInputsStore::new(
			Vec::new(),
			KeepAllEntries,
			"payjoin_seen_inputs".to_string(),
			String::new(),
			Arc::clone(&store),
			Arc::clone(&logger),
		));
		let manager = PayjoinManager::new(
			Arc::clone(&session_store),
			seen_inputs_store,
			logger,
			config,
			Arc::clone(&wallet),
			fee_estimator,
			Arc::new(chain_source),
			Arc::clone(&broadcaster),
		);
		Harness { manager, wallet, broadcaster, session_store }
	}

	fn outpoint(byte: u8, vout: u32) -> OutPoint {
		OutPoint { txid: Txid::from_byte_array([byte; 32]), vout }
	}

	fn sender_script() -> ScriptBuf {
		ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([7; 20]))
	}

	fn now_secs() -> u64 {
		SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
	}

	/// The sender's original transaction, paying us [`PAYMENT_SATS`] from `sender_inputs`, as a
	/// finalized PSBT. Its signatures are placeholders: the receiver doesn't verify them.
	fn original_psbt(address: &Address, sender_inputs: &[OutPoint]) -> Psbt {
		let input_sats = SENDER_INPUT_SATS * sender_inputs.len() as u64;
		let fee_sats = 1_000 * sender_inputs.len() as u64;
		let tx = Transaction {
			version: Version::TWO,
			lock_time: LockTime::ZERO,
			input: sender_inputs
				.iter()
				.map(|previous_output| TxIn {
					previous_output: *previous_output,
					sequence: Sequence::ENABLE_LOCKTIME_NO_RBF,
					..Default::default()
				})
				.collect(),
			output: vec![
				TxOut {
					value: Amount::from_sat(PAYMENT_SATS),
					script_pubkey: address.script_pubkey(),
				},
				TxOut {
					value: Amount::from_sat(input_sats - PAYMENT_SATS - fee_sats),
					script_pubkey: sender_script(),
				},
			],
		};
		let mut psbt = Psbt::from_unsigned_tx(tx).unwrap();
		for input in psbt.inputs.iter_mut() {
			input.witness_utxo = Some(TxOut {
				value: Amount::from_sat(SENDER_INPUT_SATS),
				script_pubkey: sender_script(),
			});
			input.final_script_witness = Some(Witness::from_slice(&[vec![0x30; 72], vec![2; 33]]));
		}
		psbt
	}

	/// `tx` without its witnesses, as the wallet test helpers that let the wallet see a
	/// transaction in the mempool take it: they sign its spends of the wallet's outputs anew,
	/// which leaves its txid unchanged.
	fn without_witnesses(tx: &Transaction) -> Transaction {
		let mut tx = tx.clone();
		for txin in &mut tx.input {
			txin.witness = Witness::new();
		}
		tx
	}

	fn event(value: serde_json::Value) -> SessionEvent {
		serde_json::from_value(value).unwrap()
	}

	/// An event without data, e.g. `CheckedBroadcastSuitability()`.
	fn unit_event(name: &str) -> SessionEvent {
		serde_json::from_str(&format!("{{\"{}\":[]}}", name)).unwrap()
	}

	fn created_event(address: &Address, expiration: u64) -> SessionEvent {
		event(json!({ "Created": {
			"address": address.to_string(),
			"directory": "https://example.com/",
			"ohttp_keys": OHTTP_KEYS.to_vec(),
			"expiration": expiration,
			"amount": null,
			"receiver_key": [RECEIVER_SECRET_KEY.to_vec(), RECEIVER_PUBLIC_KEY.to_vec()],
			"reply_key": null,
			// 100 sat/vB, so the fee for the input we contribute is never capped.
			"max_fee_rate": 25_000,
		}}))
	}

	fn retrieved_original_event(original: &Psbt) -> SessionEvent {
		event(json!({ "RetrievedOriginalPayload": {
			"original": {
				"psbt": original,
				"params": {
					"v": 2,
					"output_substitution": "Enabled",
					"additional_fee_contribution": null,
					"min_fee_rate": 250,
				},
			},
			"reply_key": SENDER_REPLY_KEY.to_vec(),
		}}))
	}

	/// A receive session the sender sent its original transaction to.
	struct TestSession {
		session_id: PaymentId,
		persister: KVStorePayjoinReceiverPersister,
		fallback: Transaction,
	}

	fn new_session_id() -> PaymentId {
		static NEXT: AtomicU8 = AtomicU8::new(1);
		PaymentId([NEXT.fetch_add(1, Ordering::Relaxed); 32])
	}

	/// Creates a session paying to `address`, with the URI and amount
	/// [`PayjoinManager::receive_payjoin`] records, which a session needs to be listed.
	async fn created_session(
		h: &Harness, address: &Address, expiration: u64,
	) -> (PaymentId, KVStorePayjoinReceiverPersister) {
		let session_id = new_session_id();
		let persister =
			KVStorePayjoinReceiverPersister::new(session_id, Arc::clone(&h.session_store));
		persister.save_event(created_event(address, expiration)).await.unwrap();
		let mut session = persister.get_session().await.unwrap();
		session.uri = Some(format!("bitcoin:{}?amount=0.001", address));
		session.amount_sats = Some(PAYMENT_SATS);
		h.session_store.insert_or_update(session).await.unwrap();
		(session_id, persister)
	}

	/// A session still waiting for the sender.
	async fn initialized_session(h: &Harness) -> (PaymentId, KVStorePayjoinReceiverPersister) {
		let address = h.wallet.get_new_address().await.unwrap();
		created_session(h, &address, NEVER_EXPIRES).await
	}

	/// A session that received an original spending `sender_inputs` and passed the broadcast
	/// suitability check, so it's in [`ReceiveSession::MaybeInputsOwned`], with its fallback
	/// recorded as [`PayjoinManager::check_original_payload`] does.
	async fn session_with_original(
		h: &Harness, sender_inputs: &[OutPoint], expiration: u64,
	) -> TestSession {
		let address = h.wallet.get_new_address().await.unwrap();
		let (session_id, persister) = created_session(h, &address, expiration).await;
		let original = original_psbt(&address, sender_inputs);
		for event in
			[retrieved_original_event(&original), unit_event("CheckedBroadcastSuitability")]
		{
			persister.save_event(event).await.unwrap();
		}
		let fallback = original.extract_tx_unchecked_fee_rate();
		let mut session = persister.get_session().await.unwrap();
		session.set_fallback_tx(fallback.clone());
		h.session_store.insert_or_update(session).await.unwrap();
		TestSession { session_id, persister, fallback }
	}

	async fn replay(persister: &KVStorePayjoinReceiverPersister) -> ReceiveSession {
		replay_receiver_event_log_async(persister).await.unwrap().0
	}

	/// Takes a session from [`ReceiveSession::MaybeInputsOwned`] through the manager's steps to
	/// the proposal, then records it as posted, with its txid as
	/// [`PayjoinManager::send_payjoin_proposal`] records it, so it's in [`ReceiveSession::Monitor`].
	/// Returns the payjoin transaction as the sender would broadcast it.
	async fn propose(h: &Harness, session: &TestSession) -> Transaction {
		let persister = &session.persister;
		let mut state = replay(persister).await;
		assert!(matches!(state, ReceiveSession::MaybeInputsOwned(_)));
		let payjoin_psbt = loop {
			state = match state {
				ReceiveSession::MaybeInputsOwned(p) => {
					h.manager.check_inputs_not_owned(p, persister).await.unwrap()
				},
				ReceiveSession::MaybeInputsSeen(p) => {
					h.manager.check_no_inputs_seen_before(p, persister).await.unwrap()
				},
				ReceiveSession::OutputsUnknown(p) => {
					h.manager.identify_receiver_outputs(p, persister).await.unwrap()
				},
				ReceiveSession::WantsOutputs(p) => {
					h.manager.commit_outputs(p, persister).await.unwrap()
				},
				ReceiveSession::WantsInputs(p) => {
					h.manager.contribute_inputs(p, persister).await.unwrap()
				},
				ReceiveSession::WantsFeeRange(p) => {
					h.manager.apply_fee_range(p, persister).await.unwrap()
				},
				ReceiveSession::ProvisionalProposal(p) => {
					h.manager.finalize_proposal(p, persister).await.unwrap()
				},
				ReceiveSession::PayjoinProposal(p) => break p.psbt().clone(),
				other => panic!("unexpected state {:?}", other),
			};
		};
		let mut recorded = persister.get_session().await.unwrap();
		recorded.payjoin_txid = Some(payjoin_psbt.unsigned_tx.compute_txid());
		h.session_store.insert_or_update(recorded).await.unwrap();
		persister.save_event(unit_event("PostedPayjoinProposal")).await.unwrap();
		assert!(matches!(replay(persister).await, ReceiveSession::Monitor(_)));
		payjoin_psbt.extract_tx_unchecked_fee_rate()
	}

	/// The status the session is listed with.
	async fn status(h: &Harness, session_id: PaymentId) -> PayjoinSessionStatus {
		h.manager.session(session_id).await.unwrap().expect("listed").status
	}

	/// Resumes the session as the resume task does.
	async fn resume(h: &Harness, persister: &KVStorePayjoinReceiverPersister) -> Result<(), Error> {
		let state = replay(persister).await;
		h.manager.process_receiver_session(state, persister).await
	}

	/// The transactions queued for broadcast.
	async fn broadcast_txs(h: &Harness) -> Vec<Transaction> {
		let mut txs = Vec::new();
		while let Ok(package) =
			tokio::time::timeout(Duration::from_millis(10), h.broadcaster.next_package()).await
		{
			txs.extend(package.into_sorted_transactions().into_inner());
		}
		txs
	}

	async fn is_seen(h: &Harness, input: OutPoint) -> bool {
		h.manager.payjoin_seen_inputs_store.get(&input).await.unwrap().is_some()
	}

	fn payment_id(txid: Txid) -> PaymentId {
		PaymentId(txid.to_byte_array())
	}

	#[tokio::test]
	async fn payjoin_settles_once_buried() {
		let h = harness().await;
		let session = session_with_original(&h, &[outpoint(1, 0)], NEVER_EXPIRES).await;
		let payjoin = propose(&h, &session).await;
		let payjoin_txid = payjoin.compute_txid();
		// We contributed an input of ours.
		assert_eq!(payjoin.input.len(), 2);

		// Confirmed but not yet buried: tagged, but the session stays open.
		insert_confirmed_tx(&h.wallet, payjoin, 11);
		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 2);
		resume(&h, &session.persister).await.unwrap();
		assert_eq!(status(&h, session.session_id).await, PayjoinSessionStatus::Active);
		let payment = record_of(&h.wallet, &payment_id(payjoin_txid)).await.unwrap();
		assert_eq!(tx_type_of(&payment), Some(TransactionType::Payjoin));

		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 1);
		resume(&h, &session.persister).await.unwrap();
		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::Completed { txid: Some(payjoin_txid) }
		);
		assert!(matches!(
			replay(&session.persister).await,
			ReceiveSession::Closed(ReceiverSessionOutcome::PayjoinProposalSent)
		));
		// The sender's input is spent past the reorg bar, so it's forgotten.
		assert!(!is_seen(&h, outpoint(1, 0)).await);
		assert!(broadcast_txs(&h).await.is_empty());
	}

	#[tokio::test]
	async fn proposal_that_cant_be_posted_is_kept_with_its_txid() {
		let h = harness().await;
		let session = session_with_original(&h, &[outpoint(1, 0)], NEVER_EXPIRES).await;

		// The relay is unreachable, so the session fails at posting the proposal it got to.
		assert!(resume(&h, &session.persister).await.is_err());
		let ReceiveSession::PayjoinProposal(proposal) = replay(&session.persister).await else {
			panic!("expected the proposal to be kept for a retry");
		};
		assert_eq!(status(&h, session.session_id).await, PayjoinSessionStatus::Active);
		assert!(is_seen(&h, outpoint(1, 0)).await);
		// Recorded before posting, in case the session expires before it settles.
		let recorded = h.session_store.get(&session.session_id).await.unwrap().unwrap();
		assert_eq!(recorded.payjoin_txid, Some(proposal.psbt().unsigned_tx.compute_txid()));
	}

	#[tokio::test]
	async fn session_pauses_while_the_senders_inputs_are_spent_shallowly() {
		let h = harness().await;
		let session = session_with_original(&h, &[outpoint(1, 0)], NEVER_EXPIRES).await;
		// The sender gave up on the payjoin and broadcast its original.
		insert_unconfirmed_tx(&h.wallet, without_witnesses(&session.fallback));

		resume(&h, &session.persister).await.unwrap();
		// Nothing advanced: a proposal could no longer confirm.
		assert!(matches!(replay(&session.persister).await, ReceiveSession::MaybeInputsOwned(_)));
		assert_eq!(status(&h, session.session_id).await, PayjoinSessionStatus::Active);
	}

	#[tokio::test]
	async fn buried_fallback_fails_the_session() {
		let h = harness().await;
		let session = session_with_original(&h, &[outpoint(1, 0)], NEVER_EXPIRES).await;
		propose(&h, &session).await;
		let fallback_txid = session.fallback.compute_txid();

		insert_confirmed_tx(&h.wallet, session.fallback.clone(), 11);
		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 1);
		resume(&h, &session.persister).await.unwrap();

		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::Failed { txid: Some(fallback_txid) }
		);
		assert!(matches!(replay(&session.persister).await, ReceiveSession::Closed(_)));
		let payment = record_of(&h.wallet, &payment_id(fallback_txid)).await;
		assert!(payment.map_or(true, |payment| tx_type_of(&payment).is_none()));
		assert!(!is_seen(&h, outpoint(1, 0)).await);
		assert!(broadcast_txs(&h).await.is_empty());
	}

	#[tokio::test]
	async fn unrecognized_spend_forgets_only_the_inputs_it_spends() {
		let h = harness().await;
		let (spent, unspent) = (outpoint(1, 0), outpoint(2, 0));
		let session = session_with_original(&h, &[spent, unspent], NEVER_EXPIRES).await;
		propose(&h, &session).await;

		// The sender double-spent one of its inputs to us in some other transaction.
		let double_spend = tx_spending(&h.wallet, spent);
		insert_confirmed_tx(&h.wallet, double_spend.clone(), 11);
		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 1);
		resume(&h, &session.persister).await.unwrap();

		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::Failed { txid: Some(double_spend.compute_txid()) }
		);
		assert!(!is_seen(&h, spent).await);
		assert!(is_seen(&h, unspent).await);
	}

	/// The payjoin was seen and tagged, but the fallback confirmed in its place, e.g. after a
	/// reorg. Wallet sync moves the payjoin's record to the fallback, and settling removes the
	/// tag, so the payment is recorded once, untagged.
	#[tokio::test]
	async fn fallback_replacing_the_payjoin_takes_over_its_payment_untagged() {
		let h = harness().await;
		let session = session_with_original(&h, &[outpoint(1, 0)], NEVER_EXPIRES).await;
		let payjoin = propose(&h, &session).await;
		let payjoin_id = payment_id(payjoin.compute_txid());
		let fallback_txid = session.fallback.compute_txid();

		observe_unconfirmed(&h.wallet, &without_witnesses(&payjoin)).await;
		resume(&h, &session.persister).await.unwrap();
		let payment = record_of(&h.wallet, &payjoin_id).await.unwrap();
		assert_eq!(tx_type_of(&payment), Some(TransactionType::Payjoin));

		observe_confirmed(&h.wallet, &session.fallback, 11, Some(&payjoin)).await;
		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 1);
		resume(&h, &session.persister).await.unwrap();

		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::Failed { txid: Some(fallback_txid) }
		);
		let payment = record_of(&h.wallet, &payjoin_id).await.unwrap();
		assert_eq!(onchain_txid(&payment), fallback_txid);
		assert_eq!(tx_type_of(&payment), None);
		assert!(record_of(&h.wallet, &payment_id(fallback_txid)).await.is_none());
	}

	#[tokio::test]
	async fn cancelled_session_without_original_closes_without_broadcast() {
		let h = harness().await;
		let (session_id, persister) = initialized_session(&h).await;

		h.manager.cancel_session(session_id).await.unwrap();
		// Applied by the resume task, not by the request.
		assert_eq!(status(&h, session_id).await, PayjoinSessionStatus::Active);

		resume(&h, &persister).await.unwrap();
		assert_eq!(
			status(&h, session_id).await,
			PayjoinSessionStatus::Cancelled { fallback_txid: None }
		);
		assert!(matches!(
			replay(&persister).await,
			ReceiveSession::Closed(ReceiverSessionOutcome::Aborted)
		));
		assert!(broadcast_txs(&h).await.is_empty());
	}

	#[tokio::test]
	async fn cancelled_session_after_proposal_broadcasts_the_fallback() {
		let h = harness().await;
		let session = session_with_original(&h, &[outpoint(1, 0)], NEVER_EXPIRES).await;
		propose(&h, &session).await;

		h.manager.cancel_session(session.session_id).await.unwrap();
		// Cancelling again is a no-op.
		h.manager.cancel_session(session.session_id).await.unwrap();
		resume(&h, &session.persister).await.unwrap();

		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::Cancelled {
				fallback_txid: Some(session.fallback.compute_txid())
			}
		);
		assert_eq!(broadcast_txs(&h).await, vec![session.fallback.clone()]);
		assert!(matches!(replay(&session.persister).await, ReceiveSession::Closed(_)));
	}

	#[tokio::test]
	async fn cancel_is_refused_once_it_cant_change_the_outcome() {
		let h = harness().await;
		assert!(matches!(
			h.manager.cancel_session(new_session_id()).await,
			Err(Error::InvalidPaymentId)
		));

		// A spend of the sender's inputs was seen.
		let session = session_with_original(&h, &[outpoint(1, 0)], NEVER_EXPIRES).await;
		insert_unconfirmed_tx(&h.wallet, without_witnesses(&session.fallback));
		assert!(matches!(
			h.manager.cancel_session(session.session_id).await,
			Err(Error::PayjoinSessionNotCancellable)
		));

		// The session ended.
		let session = session_with_original(&h, &[outpoint(2, 0)], NEVER_EXPIRES).await;
		let payjoin = propose(&h, &session).await;
		insert_confirmed_tx(&h.wallet, payjoin, 11);
		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 1);
		resume(&h, &session.persister).await.unwrap();
		assert!(matches!(
			h.manager.cancel_session(session.session_id).await,
			Err(Error::PayjoinSessionNotCancellable)
		));
	}

	#[tokio::test]
	async fn expired_session_rebroadcasts_its_fallback_until_buried() {
		let h = harness().await;
		// Expired in 2020.
		let session = session_with_original(&h, &[outpoint(1, 0)], 1_600_000_000).await;
		let fallback_txid = session.fallback.compute_txid();

		let (_stop_sender, stop_receiver) = tokio::sync::watch::channel(());
		h.manager.resume_payjoin_sessions(stop_receiver).await.unwrap();
		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::FallbackPending { fallback_txid }
		);
		assert_eq!(broadcast_txs(&h).await, vec![session.fallback.clone()]);

		// The first pass after startup rebroadcasts, and then once per chain tip.
		h.manager.rebroadcast_pending_fallbacks().await;
		assert_eq!(broadcast_txs(&h).await, vec![session.fallback.clone()]);
		h.manager.rebroadcast_pending_fallbacks().await;
		assert!(broadcast_txs(&h).await.is_empty());

		insert_confirmed_tx(&h.wallet, session.fallback.clone(), 11);
		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 1);
		h.manager.rebroadcast_pending_fallbacks().await;
		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::Failed { txid: Some(fallback_txid) }
		);
		assert!(!is_seen(&h, outpoint(1, 0)).await);
		assert!(broadcast_txs(&h).await.is_empty());
	}

	/// The session expired after the proposal was posted but before the sender broadcast the
	/// payjoin, which then confirmed. `settle_session` never saw it, so recognizing it by the
	/// txid recorded at posting is what completes the session and tags the payment.
	#[tokio::test]
	async fn expired_session_whose_payjoin_confirms_completes() {
		let h = harness().await;
		let expiration = now_secs() + 2;
		let session = session_with_original(&h, &[outpoint(1, 0)], expiration).await;
		let payjoin = propose(&h, &session).await;
		let payjoin_txid = payjoin.compute_txid();
		while now_secs() <= expiration {
			tokio::time::sleep(Duration::from_millis(200)).await;
		}

		let (_stop_sender, stop_receiver) = tokio::sync::watch::channel(());
		h.manager.resume_payjoin_sessions(stop_receiver).await.unwrap();
		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::FallbackPending {
				fallback_txid: session.fallback.compute_txid()
			}
		);
		assert_eq!(broadcast_txs(&h).await, vec![session.fallback.clone()]);

		observe_confirmed(&h.wallet, &payjoin, 11, None).await;
		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 1);
		h.manager.rebroadcast_pending_fallbacks().await;

		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::Completed { txid: Some(payjoin_txid) }
		);
		let payment = record_of(&h.wallet, &payment_id(payjoin_txid)).await.unwrap();
		assert_eq!(tx_type_of(&payment), Some(TransactionType::Payjoin));
		assert!(!is_seen(&h, outpoint(1, 0)).await);
		assert!(broadcast_txs(&h).await.is_empty());
	}

	/// Cancelled after the proposal was posted, so we broadcast the fallback, but the sender
	/// broadcast the payjoin it had, which confirmed. Wallet sync moves the fallback's record to
	/// the payjoin, which is tagged there, and the session completes despite the cancellation.
	#[tokio::test]
	async fn payjoin_beating_a_cancelled_sessions_fallback_completes_it() {
		let h = harness().await;
		let session = session_with_original(&h, &[outpoint(1, 0)], NEVER_EXPIRES).await;
		let payjoin = propose(&h, &session).await;
		let payjoin_txid = payjoin.compute_txid();
		let fallback_id = payment_id(session.fallback.compute_txid());

		h.manager.cancel_session(session.session_id).await.unwrap();
		resume(&h, &session.persister).await.unwrap();
		assert_eq!(broadcast_txs(&h).await, vec![session.fallback.clone()]);
		observe_unconfirmed(&h.wallet, &without_witnesses(&session.fallback)).await;

		observe_confirmed(&h.wallet, &payjoin, 11, Some(&session.fallback)).await;
		set_chain_tip(&h.wallet, 11 + ANTI_REORG_DELAY - 1);
		h.manager.rebroadcast_pending_fallbacks().await;

		assert_eq!(
			status(&h, session.session_id).await,
			PayjoinSessionStatus::Completed { txid: Some(payjoin_txid) }
		);
		let payment = record_of(&h.wallet, &fallback_id).await.unwrap();
		assert_eq!(onchain_txid(&payment), payjoin_txid);
		assert_eq!(tx_type_of(&payment), Some(TransactionType::Payjoin));
		assert!(record_of(&h.wallet, &payment_id(payjoin_txid)).await.is_none());
		assert!(!is_seen(&h, outpoint(1, 0)).await);
	}

	#[tokio::test]
	async fn cleanup_forgets_seen_inputs_past_retention() {
		let h = harness().await;
		let (old, recent) = (outpoint(1, 0), outpoint(2, 0));
		let now = now_secs();
		let store = &h.manager.payjoin_seen_inputs_store;
		let first_seen = now - PAYJOIN_SEEN_INPUT_RETENTION_SECS - 1;
		check_and_record_seen_input(store, old, new_session_id(), first_seen).await.unwrap();
		check_and_record_seen_input(store, recent, new_session_id(), now).await.unwrap();

		h.manager.cleanup_old_sessions().await.unwrap();
		assert!(!is_seen(&h, old).await);
		assert!(is_seen(&h, recent).await);
	}
}
