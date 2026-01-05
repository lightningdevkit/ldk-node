// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Objects for configuring the node.

use std::fmt;
use std::num::NonZeroUsize;
use std::str::FromStr;
use std::time::Duration;

use bitcoin::secp256k1::PublicKey;
use bitcoin::Network;
use lightning::ln::msgs::SocketAddress;
use lightning::ln::outbound_payment::Retry;
use lightning::routing::gossip::NodeAlias;
use lightning::routing::router::{RouteParameters, RouteParametersConfig};
use lightning::util::config::{
	ChannelConfig as LdkChannelConfig, MaxDustHTLCExposure as LdkMaxDustHTLCExposure, UserConfig,
};

use crate::logger::LogLevel;

// Config defaults
const DEFAULT_NETWORK: Network = Network::Bitcoin;
const DEFAULT_BDK_WALLET_SYNC_INTERVAL_SECS: u64 = 80;
const DEFAULT_LDK_WALLET_SYNC_INTERVAL_SECS: u64 = 30;
const DEFAULT_FEE_RATE_CACHE_UPDATE_INTERVAL_SECS: u64 = 60 * 10;
const DEFAULT_PROBING_LIQUIDITY_LIMIT_MULTIPLIER: u64 = 3;
pub(crate) const DEFAULT_PROBING_INTERVAL_SECS: u64 = 10;
pub(crate) const MIN_PROBING_INTERVAL: Duration = Duration::from_millis(100);
pub(crate) const DEFAULT_PROBED_NODE_COOLDOWN_SECS: u64 = 60 * 60; // 1 hour
pub(crate) const DEFAULT_MAX_PROBE_LOCKED_MSAT: u64 = 100_000_000; // 100k sats
pub(crate) const DEFAULT_MIN_PROBE_AMOUNT_MSAT: u64 = 1_000_000; // 1k sats
pub(crate) const DEFAULT_MAX_PROBE_AMOUNT_MSAT: u64 = 10_000_000; // 10k sats
const DEFAULT_ANCHOR_PER_CHANNEL_RESERVE_SATS: u64 = 25_000;
const DEFAULT_PAYMENT_RETRY_TIMEOUT_SECS: u64 = 10;

// The default timeout after which we abort a wallet syncing operation.
const DEFAULT_BDK_WALLET_SYNC_TIMEOUT_SECS: u64 = 60;

// The default timeout after which we abort a wallet syncing operation.
const DEFAULT_LDK_WALLET_SYNC_TIMEOUT_SECS: u64 = 30;

// The default timeout after which we abort a fee rate cache update operation.
pub(crate) const DEFAULT_FEE_RATE_CACHE_UPDATE_TIMEOUT_SECS: u64 = 10;

// The default timeout after which we abort a transaction broadcast operation.
pub(crate) const DEFAULT_TX_BROADCAST_TIMEOUT_SECS: u64 = 10;

// The number of payments we keep in memory.
//
// The payment history grows for the lifetime of a node, so we cache only the most recently used
// payments and read the rest back from the store as they are needed. At roughly 400 to 500 bytes
// per cached payment, this bounds the payment store's share of memory at well under a megabyte,
// while still covering the recent payments a node actually works with.
pub(crate) const PAYMENT_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(1000).unwrap();

// The number of payments we read into the cache when starting up.
//
// This matches the built-in storage backends' page size, so warming the cache costs a single page
// listing and one batch of reads. Immediately after startup, a first-page `Node::list_payments`
// call reads only its keys from storage; the payment bodies come from the cache. Later activity
// may displace those entries.
pub(crate) const PAYMENT_CACHE_WARMUP_COUNT: NonZeroUsize = NonZeroUsize::new(50).unwrap();

// The number of channel transaction provenance records we keep in memory.
//
// A record is written when a channel produces a transaction and read back when the wallet meets
// that transaction, so the working set is a node's recent channel activity rather than its whole
// history. Records are small — a handful of outpoints, each with a role and a channel reference
// — so this bounds the store's share of memory well below the payment store's while still
// covering the channels a node is busy with.
pub(crate) const CHANNEL_TX_FACTS_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(1000).unwrap();

// The number of channel transaction provenance records we read into the cache when starting up.
//
// This matches the built-in storage backends' page size, so warming the cache costs a single page
// listing and one batch of reads. Later activity may displace those entries, which are then read
// back individually as they are needed.
pub(crate) const CHANNEL_TX_FACTS_CACHE_WARMUP_COUNT: NonZeroUsize = NonZeroUsize::new(50).unwrap();

// The number of blocks a channel transaction provenance record outlives the last thing the node
// learned about its transaction.
//
// Roughly a year at ten minutes a block. It is an absolute backstop rather than the usual reason
// a record goes: a record is dropped only once the channels it lists are gone from the node's
// channel manager, chain monitor and output sweeper, and the funding it records has been spent
// and settled. Those checks are blind to a transaction of a channel that never reached them, so
// without the cap such a record would be kept forever.
pub(crate) const CHANNEL_TX_FACTS_RETENTION_BLOCKS: u32 = 52_560;

// The number of bytes one channel transaction provenance record may take up.
//
// A record is written whole and contains one entry per channel-controlled output of its
// transaction, so a counterparty loading a commitment transaction with HTLCs grows a record this
// node is obliged to keep. The limit is comfortably above a commitment transaction carrying the
// most HTLCs LDK allows, and bounds what any single transaction can cost.
pub(crate) const CHANNEL_TX_FACTS_MAX_RECORD_BYTES: usize = 128 * 1024;

// The number of channel transaction provenance records the node keeps.
//
// Records are dropped only once the channels they belong to have resolved, so between prunes a
// counterparty opening and closing channels, or replacing a negotiated funding again and again,
// drives the store's growth. Past this many records the store is full and the transactions
// it would have described go unclassified, which is bounded loss of detail rather than
// unbounded storage. An interactive funding round this node is about to sign, and the funding
// transaction it builds for a channel it opens, are admitted beside them: how many of those there
// are is this node's own decision, and refusing one would cost a figure that is never corrected
// rather than a detail.
pub(crate) const CHANNEL_TX_FACTS_MAX_RECORDS: usize = 100_000;

// The number of pages of channel transaction provenance records one chain tip change examines.
//
// Pruning shares the pass that graduates payments, so it has to leave promptly; it resumes where
// it left off on the next tip and so walks the whole store over consecutive blocks. At the
// built-in backends' page size this is a couple of hundred records a block: a store whose records
// fit the cache is walked in a single tip and costs the backend nothing beyond listing its keys,
// while one at the limit above takes a few hundred blocks — which is also how stale the record
// count that walk maintains can get.
pub(crate) const CHANNEL_TX_FACTS_PRUNE_PAGES_PER_TIP: usize = 4;

// The default {Esplora,Electrum} client timeout we're using.
const DEFAULT_PER_REQUEST_TIMEOUT_SECS: u8 = 10;

/// The default log level.
pub const DEFAULT_LOG_LEVEL: LogLevel = LogLevel::Debug;

/// The default log file name.
pub const DEFAULT_LOG_FILENAME: &'static str = "ldk_node.log";

/// The default storage directory.
pub const DEFAULT_STORAGE_DIR_PATH: &str = "/tmp/ldk_node";

// The default Esplora server we're using. It supports `submitpackage`, check using POST on the
// `/txs/package` endpoint.
pub(crate) const DEFAULT_ESPLORA_SERVER_URL: &str = "https://blockstream.info/api";

/// The default stop gap used for BDK full scans of the on-chain wallet.
///
/// The current default is 20.
pub const DEFAULT_FULL_SCAN_STOP_GAP: u32 = 20;

/// The minimum allowed stop gap used for BDK full scans of the on-chain wallet.
///
/// Values below 1 are clamped to 1 when a full scan runs.
pub const MIN_FULL_SCAN_STOP_GAP: u32 = 1;

/// The maximum allowed stop gap used for BDK full scans of the on-chain wallet.
///
/// Values above 1000 are clamped to 1000 when a full scan runs.
pub const MAX_FULL_SCAN_STOP_GAP: u32 = 1000;

/// The number of addresses the node keeps revealed and persisted ahead of use, from which it
/// serves fresh-address requests and channel destination and shutdown scripts.
///
/// Pooled addresses are revealed-but-unused wallet scripts. Addresses are handed out oldest
/// first, which keeps the pool beyond the handed-out addresses, where it cannot hide funds
/// from a full scan's stop gap (e.g. [`EsploraSyncConfig::full_scan_stop_gap`]). A handout
/// that fails while a concurrent one proceeds can briefly leave a pooled address below a
/// handed-out one; such inversions are bounded by the pool size and consumed by the next
/// handouts.
///
/// After a restore from seed, the pool refills from the keychain's first indices before the
/// initial full scan runs, so it can serve addresses a previous installation of the wallet
/// already handed out — possibly even used ones. The cost is address reuse, not fund
/// visibility: the reveals keep the scripts watched and the scan discovers any prior use.
pub const ADDRESS_POOL_SIZE: u32 = 16;

// The number of concurrent requests made against the API provider.
pub(crate) const BDK_CLIENT_CONCURRENCY: usize = 4;

// The time in-between peer reconnection attempts.
pub(crate) const PEER_RECONNECTION_INTERVAL: Duration = Duration::from_secs(60);

// The time in-between RGS sync attempts.
pub(crate) const RGS_SYNC_INTERVAL: Duration = Duration::from_secs(60 * 60);

// The time in-between external scores sync attempts.
pub(crate) const EXTERNAL_PATHFINDING_SCORES_SYNC_INTERVAL: Duration = Duration::from_secs(60 * 60);

// The time in-between node announcement broadcast attempts.
pub(crate) const NODE_ANN_BCAST_INTERVAL: Duration = Duration::from_secs(60 * 60);

// The lower limit which we apply to any configured wallet sync intervals.
pub(crate) const WALLET_SYNC_INTERVAL_MINIMUM_SECS: u64 = 10;

// The timeout after which we give up waiting on LDK's event handler to exit on shutdown.
pub(crate) const LDK_EVENT_HANDLER_SHUTDOWN_TIMEOUT_SECS: u64 = 30;

// The timeout after which we give up waiting on a background task to exit on shutdown.
pub(crate) const BACKGROUND_TASK_SHUTDOWN_TIMEOUT_SECS: u64 = 5;

// The maximum encoded size of an RGS snapshot we'll accept.
// In practice the maximum we see is around 4MiB.
pub(crate) const RGS_SNAPSHOT_MAX_SIZE: usize = 15 * 1024 * 1024;

// The timeout after which we abort a RGS sync operation.
pub(crate) const RGS_SYNC_TIMEOUT_SECS: u64 = 5;

/// The length in bytes of our wallets' keys seed.
pub const WALLET_KEYS_SEED_LEN: usize = 64;

// The maximum encoded size of external scores we'll accept.
// In practice we see scores files in the 5MiB range.
pub(crate) const EXTERNAL_PATHFINDING_SCORES_MAX_SIZE: usize = 20 * 1024 * 1024;

// The timeout after which we abort a external scores sync operation.
pub(crate) const EXTERNAL_PATHFINDING_SCORES_SYNC_TIMEOUT_SECS: u64 = 5;

// The timeout after which we abort a parsing/looking up an HRN resolution.
pub(crate) const HRN_RESOLUTION_TIMEOUT_SECS: u64 = 5;

// The timeout after which we abort an LNURL-auth operation.
pub(crate) const LNURL_AUTH_TIMEOUT_SECS: u64 = 15;

// The initial delay before retrying a failed liquidity protocol discovery operation.
pub(crate) const LIQUIDITY_DISCOVERY_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(5);

// The maximum delay the discovery-retry backoff ramps up to, and the interval it keeps retrying at
// thereafter until every configured LSP has been discovered.
pub(crate) const LIQUIDITY_DISCOVERY_RETRY_MAX_DELAY: Duration = Duration::from_secs(60 * 60);

// The time interval at which we resume persisted payjoin sessions.
pub(crate) const PAYJOIN_RESUME_INTERVAL: Duration = Duration::from_secs(15);

// How long we hold back a payjoin session that failed to advance.
pub(crate) const PAYJOIN_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);

// The duration after which completed or failed payjoin sessions are cleaned up (24 hours).
pub(crate) const PAYJOIN_SESSION_CLEANUP_AGE_SECS: u64 = 24 * 60 * 60;

// How long we remember a payjoin sender's input whose spend we never saw buried (30 days). Until
// then, a sender reusing it to probe our UTXOs is declined.
pub(crate) const PAYJOIN_SEEN_INPUT_RETENTION_SECS: u64 = 30 * 24 * 60 * 60;

// How long we keep rebroadcasting a payjoin fallback transaction that neither confirms nor is seen
// double-spent (1 week). The sender may have double-spent it to someone else, which the wallet
// never sees.
pub(crate) const PAYJOIN_FALLBACK_REBROADCAST_TIMEOUT_SECS: u64 = 7 * 24 * 60 * 60;

// The interval at which we check for old payjoin sessions to clean up (1 hour).
pub(crate) const PAYJOIN_SESSION_CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);

// Payjoin directory responses are OHTTP-encapsulated and small.
pub(crate) const PAYJOIN_MAX_RESPONSE_BYTES: usize = 64 * 1024;

// The timeout after which we abort a payjoin relay operation.
pub(crate) const PAYJOIN_RELAY_TIMEOUT_SECS: u64 = 60;

// The default timeout after which we abort a transaction lookup operation.
#[cfg(feature = "chain-bitcoind")]
pub(crate) const DEFAULT_TX_LOOKUP_TIMEOUT_SECS: u64 = 10;

/// The mode used for tracking forwarded payments.
///
/// In either mode, a forward is tracked only when it has exactly one incoming HTLC and one outgoing
/// HTLC, and LDK reports both the outbound amount and total fee.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum ForwardedPaymentTrackingMode {
	/// Track eligible new forwarded payments only as per-channel aggregate statistics.
	///
	/// Any detailed records left by a previous configuration are aggregated and removed after their
	/// current one-hour bucket closes.
	Stats,
	/// Store eligible individual forwarded payments for the current and previous one-hour buckets.
	///
	/// Payments from older buckets are aggregated into channel-pair statistics and removed.
	Detailed,
}

impl Default for ForwardedPaymentTrackingMode {
	fn default() -> Self {
		Self::Stats
	}
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
/// Represents the configuration of an [`Node`] instance.
///
/// ### Defaults
///
/// | Parameter                              | Value                                |
/// |----------------------------------------|--------------------------------------|
/// | `storage_dir_path`                     | /tmp/ldk_node/                       |
/// | `network`                              | Bitcoin                              |
/// | `listening_addresses`                  | None                                 |
/// | `disable_lightning_connections`        | false                                |
/// | `announcement_addresses`               | None                                 |
/// | `node_alias`                           | None                                 |
/// | `trusted_peers_0conf`                  | []                                   |
/// | `probing_liquidity_limit_multiplier`   | 3                                    |
/// | `lsps2_max_total_lsp_fee_limit_msat`   | None                                 |
/// | `anchor_channels_config`               | AnchorChannelsConfig::default()      |
/// | `payment_retry_strategy`               | Timeout(10s)                         |
/// | `route_parameters`                     | None                                 |
/// | `tor_config`                           | None                                 |
#[cfg_attr(
	feature = "unified-payments",
	doc = "| `hrn_config`                           | HumanReadableNamesConfig::default()  |"
)]
/// | `manually_handle_unknown_bolt11_payments` | false                             |
/// | `forwarded_payment_tracking_mode`      | Stats                               |
/// | `payjoin_config`                       | None                                 |
///
/// See [`AnchorChannelsConfig`], [`RouteParametersConfig`], and
/// [`ForwardedPaymentTrackingMode`] for more information regarding their respective default values.
///
/// [`Node`]: crate::Node
pub struct Config {
	/// The path where the underlying LDK and BDK persist their data.
	pub storage_dir_path: String,
	/// The used Bitcoin network.
	pub network: Network,
	/// The addresses on which the node will listen for incoming connections.
	///
	/// **Note**: We will only allow opening and accepting public channels if the `node_alias` and the
	/// `listening_addresses` are set. When both are set, we also accept payment forwards over
	/// unannounced channels.
	pub listening_addresses: Option<Vec<SocketAddress>>,
	/// Whether to disable all Lightning peer-to-peer (P2P) connections.
	///
	/// If `true`, automatic reconnections and explicit outbound connection attempts are disabled.
	/// [`Config::listening_addresses`] must also be `None` or an empty list; otherwise building
	/// fails with [`BuildError::InvalidListeningAddresses`]. Chain synchronization and other
	/// non-peer networking are unaffected.
	///
	/// [`BuildError::InvalidListeningAddresses`]: crate::BuildError::InvalidListeningAddresses
	pub disable_lightning_connections: bool,
	/// The addresses which the node will announce to the gossip network that it accepts connections on.
	///
	/// **Note**: If unset, the [`listening_addresses`] will be used as the list of addresses to announce.
	///
	/// [`listening_addresses`]: Config::listening_addresses
	pub announcement_addresses: Option<Vec<SocketAddress>>,
	/// The node alias that will be used when broadcasting announcements to the gossip network.
	///
	/// The provided alias must be a valid UTF-8 string and no longer than 32 bytes in total.
	///
	/// **Note**: We will only allow opening and accepting public channels if the `node_alias` and the
	/// `listening_addresses` are set. When both are set, we also accept payment forwards over
	/// unannounced channels.
	pub node_alias: Option<NodeAlias>,
	/// A list of peers that we allow to establish zero confirmation channels to us.
	///
	/// **Note:** Allowing payments via zero-confirmation channels is potentially insecure if the
	/// funding transaction ends up never being confirmed on-chain. Zero-confirmation channels
	/// should therefore only be accepted from trusted peers.
	pub trusted_peers_0conf: Vec<PublicKey>,
	/// The liquidity factor by which we filter the outgoing channels used for sending probes.
	///
	/// Channels with available liquidity less than the required amount times this value won't be
	/// used to send pre-flight probes.
	pub probing_liquidity_limit_multiplier: u64,
	/// The maximum total fee in millisatoshis that an LSPS2 liquidity provider may charge for a
	/// just-in-time channel.
	///
	/// This limit applies to all configured LSPS2 liquidity sources in addition to the fee negotiated
	/// for a payment. Once the payment amount is known, fees exceeding it are never accepted, whether
	/// or not this limit is set. If unset, payments whose amount is chosen by the payer use the
	/// negotiated proportional fee as their limit.
	pub lsps2_max_total_lsp_fee_limit_msat: Option<u64>,
	/// Configuration options pertaining to Anchor channels, i.e., channels for which the
	/// `option_zero_fee_commitments` or `option_anchors_zero_fee_htlc_tx` channel type is
	/// negotiated.
	///
	/// Please refer to [`AnchorChannelsConfig`] for further information on Anchor channels.
	pub anchor_channels_config: AnchorChannelsConfig,
	/// The strategy used when retrying failed payments.
	///
	/// When a payment fails to route, LDK will automatically retry according to this strategy.
	///
	/// See [`Retry`] for available options.
	pub payment_retry_strategy: Retry,
	/// Configuration options for payment routing and pathfinding.
	///
	/// Setting the [`RouteParametersConfig`] provides flexibility to customize how payments are routed,
	/// including setting limits on routing fees, CLTV expiry, and channel utilization.
	///
	/// **Note:** If unset, default parameters will be used, and you will be able to override the
	/// parameters on a per-payment basis in the corresponding method calls.
	pub route_parameters: Option<RouteParametersConfig>,
	/// Configuration options for enabling peer connections via the Tor network.
	///
	/// Setting [`TorConfig`] enables connecting to peers with OnionV3 addresses. No other connections
	/// are routed via Tor. Please refer to [`TorConfig`] for further information.
	///
	/// **Note**: If unset, connecting to peer OnionV3 addresses will fail.
	pub tor_config: Option<TorConfig>,
	/// Configuration options for Human-Readable Names ([BIP 353]).
	///
	/// [BIP 353]: https://github.com/bitcoin/bips/blob/master/bip-0353.mediawiki
	#[cfg(feature = "unified-payments")]
	pub hrn_config: HumanReadableNamesConfig,
	/// Whether to emit [`Event::PaymentClaimable`] for unknown BOLT 11 payments that were created
	/// with a user-provided payment hash and therefore need to be manually claimed.
	///
	/// If disabled, such payments are failed back without being added to the payment store.
	///
	/// **Warning:** Enabling this may let any holder of a valid invoice generated by this node tie
	/// up inbound HTLC slots and grow the persisted event queue until the payment is claimed,
	/// failed, or times out.
	///
	/// [`Event::PaymentClaimable`]: crate::Event::PaymentClaimable
	pub manually_handle_unknown_bolt11_payments: bool,
	/// The mode used for tracking forwarded payments.
	pub forwarded_payment_tracking_mode: ForwardedPaymentTrackingMode,
	/// Configuration options for Payjoin payments.
	pub payjoin_config: Option<PayjoinConfig>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			storage_dir_path: DEFAULT_STORAGE_DIR_PATH.to_string(),
			network: DEFAULT_NETWORK,
			listening_addresses: None,
			disable_lightning_connections: false,
			announcement_addresses: None,
			trusted_peers_0conf: Vec::new(),
			probing_liquidity_limit_multiplier: DEFAULT_PROBING_LIQUIDITY_LIMIT_MULTIPLIER,
			lsps2_max_total_lsp_fee_limit_msat: None,
			anchor_channels_config: AnchorChannelsConfig::default(),
			payment_retry_strategy: Retry::Timeout(Duration::from_secs(
				DEFAULT_PAYMENT_RETRY_TIMEOUT_SECS,
			)),
			tor_config: None,
			route_parameters: None,
			node_alias: None,
			#[cfg(feature = "unified-payments")]
			hrn_config: HumanReadableNamesConfig::default(),
			manually_handle_unknown_bolt11_payments: false,
			forwarded_payment_tracking_mode: ForwardedPaymentTrackingMode::default(),
			payjoin_config: None,
		}
	}
}

/// Configuration options for how our node resolves Human-Readable Names (BIP 353).
///
/// [BIP 353]: https://github.com/bitcoin/bips/blob/master/bip-0353.mediawiki
#[derive(Debug, Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum HRNResolverConfig {
	/// Use [bLIP-32] to ask other nodes to resolve names for us.
	///
	/// [bLIP-32]: https://github.com/lightning/blips/blob/master/blip-0032.md
	Blip32,
	/// Resolve names locally using a specific DNS server.
	Dns {
		/// The IP and port of the DNS server.
		///
		/// **Default:** `8.8.8.8:53` (Google Public DNS)
		dns_server_address: SocketAddress,
		/// If set to true, this allows others to use our node for HRN resolutions.
		///
		/// **Default:** `false`
		///
		/// **Note:** Enabling `enable_hrn_resolution_service` allows your node to act
		/// as a resolver for the rest of the network. For this to work, your node must
		/// be announceable (publicly visible in the network graph) so that other nodes
		/// can route resolution requests to you via Onion Messages. This does not affect
		/// your node's ability to resolve names for its own outgoing payments.
		enable_hrn_resolution_service: bool,
	},
}

/// Configuration options for Human-Readable Names ([BIP 353]).
///
/// [BIP 353]: https://github.com/bitcoin/bips/blob/master/bip-0353.mediawiki
#[derive(Debug, Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct HumanReadableNamesConfig {
	/// This sets how our node resolves names when we want to send a payment.
	///
	/// By default, this uses the `Dns` variant with the following settings:
	/// * **DNS Server**: `8.8.8.8:53` (Google Public DNS)
	/// * **Resolution Service**: Disabled (`false`)
	pub resolution_config: HRNResolverConfig,
}

impl Default for HumanReadableNamesConfig {
	fn default() -> Self {
		HumanReadableNamesConfig {
			resolution_config: HRNResolverConfig::Dns {
				dns_server_address: SocketAddress::from_str("8.8.8.8:53")
					.expect("Socket address conversion failed."),
				enable_hrn_resolution_service: false,
			},
		}
	}
}

/// Configuration options pertaining to 'Anchor' channels, i.e., channels for which the
/// `option_zero_fee_commitments` or `option_anchors_zero_fee_htlc_tx` channel type is negotiated.
///
/// Prior to the introduction of Anchor channels, the on-chain fees paying for the transactions
/// issued on channel closure were pre-determined and locked-in at the time of the channel
/// opening. This required to estimate what fee rate would be sufficient to still have the
/// closing transactions be spendable on-chain (i.e., not be considered dust). This legacy
/// design of pre-anchor channels proved inadequate in the unpredictable, often turbulent, fee
/// markets we experience today.
///
/// In contrast, Anchor channels allow to determine an adequate fee rate *at the time of channel
/// closure*, making them much more robust in the face of fee spikes. In turn, they require to
/// maintain a reserve of on-chain funds to have the channel closure transactions confirmed
/// on-chain, at least if the channel counterparty can't be trusted to do this for us.
///
/// See [BOLT 3] for more technical details on Anchor channels.
///
///
/// ### Defaults
///
/// | Parameter                     | Value  |
/// |-------------------------------|--------|
/// | `trusted_peers_no_reserve`    | []     |
/// | `per_channel_reserve_sats`    | 25000  |
/// | `enable_zero_fee_commitments` | false  |
///
///
/// [BOLT 3]: https://github.com/lightning/bolts/blob/master/03-transactions.md#htlc-timeout-and-htlc-success-transactions
#[derive(Debug, Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct AnchorChannelsConfig {
	/// A list of peers that we trust to get the required channel closing transactions confirmed
	/// on-chain.
	///
	/// Channels with these peers won't count towards the retained on-chain reserve and we won't
	/// take any action to get the required channel closing transactions confirmed ourselves.
	///
	/// **Note:** Trusting the channel counterparty to take the necessary actions to get the
	/// required Anchor spending transactions confirmed on-chain is potentially insecure
	/// as the channel may not be closed if they refuse to do so.
	pub trusted_peers_no_reserve: Vec<PublicKey>,
	/// The amount of satoshis per anchors-negotiated channel with an untrusted peer that we keep
	/// as an emergency reserve in our on-chain wallet.
	///
	/// This allows for having the required Anchor output spending and HTLC transactions confirmed
	/// when the channel is closed.
	///
	/// If the channel peer is not marked as trusted via
	/// [`AnchorChannelsConfig::trusted_peers_no_reserve`], we will always try to spend the Anchor
	/// outputs with *any* on-chain funds available, i.e., the total reserve value as well as any
	/// spendable funds available in the on-chain wallet. Therefore, this per-channel multiplier is
	/// really an emergency reserve that we maintain at all time to reduce the risk of
	/// insufficient funds at time of a channel closure. To this end, we will refuse to open
	/// outbound or accept inbound channels if we don't have sufficient on-chain funds available to
	/// cover the additional reserve requirement.
	///
	/// **Note:** Depending on the fee market at the time of closure, this reserve amount might or
	/// might not suffice to successfully spend the Anchor output and have the HTLC transactions
	/// confirmed on-chain, i.e., you may want to adjust this value accordingly.
	pub per_channel_reserve_sats: u64,
	/// If set, we will first attempt to negotiate `option_zero_fee_commitments` before falling
	/// back to `option_anchors_zero_fee_htlc_tx` and `option_static_remotekey`, as supported by
	/// the peer. Zero-fee commitment channels remove all commitment feerate negotiation from
	/// the channel, which eliminates a very common source of channel force-closures. These
	/// channels instead source *all* the fees required to confirm the commitment from the
	/// anchor reserve of the channel closer at the time of force-close. If set, your chain
	/// source *must* support the `submitpackage` Bitcoin Core RPC, and relay [TRUC], [P2A],
	/// and [Ephemeral Dust].
	/// See [BOLT 3] for more technical details.
	///
	/// [TRUC]: https://github.com/bitcoin/bips/blob/master/bip-0431.mediawiki
	/// [P2A]: https://github.com/bitcoin/bips/blob/master/bip-0433.mediawiki
	/// [Ephemeral Dust]: https://bitcoincore.org/en/releases/29.0
	/// [BOLT 3]: https://github.com/lightning/bolts/blob/master/03-transactions.md#shared_anchor-output-zero_fee_commitments
	pub enable_zero_fee_commitments: bool,
}

impl Default for AnchorChannelsConfig {
	fn default() -> Self {
		Self {
			trusted_peers_no_reserve: Vec::new(),
			per_channel_reserve_sats: DEFAULT_ANCHOR_PER_CHANNEL_RESERVE_SATS,
			enable_zero_fee_commitments: false,
		}
	}
}

/// Returns a [`Config`] object populated with default values.
///
/// See the documentation of [`Config`] for more information on the used defaults.
///
/// This is mostly meant for use in bindings, in Rust this is synonymous with
/// [`Config::default()`].
pub fn default_config() -> Config {
	Config::default()
}

#[derive(Debug, PartialEq)]
pub(crate) enum AnnounceError {
	MissingNodeAlias,
	MissingListeningAddresses,
	MissingAliasAndAddresses,
}

impl fmt::Display for AnnounceError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			AnnounceError::MissingNodeAlias => write!(f, "Node alias is not configured"),
			AnnounceError::MissingListeningAddresses => {
				write!(f, "Listening addresses are not configured")
			},
			AnnounceError::MissingAliasAndAddresses => {
				write!(f, "Node alias and listening addresses are not configured")
			},
		}
	}
}

pub(crate) fn may_announce_channel(config: &Config) -> Result<(), AnnounceError> {
	let has_listening_addresses =
		config.listening_addresses.as_ref().map_or(false, |addrs| !addrs.is_empty());

	match (config.node_alias.is_some(), has_listening_addresses) {
		(true, true) => Ok(()),
		(true, false) => Err(AnnounceError::MissingListeningAddresses),
		(false, true) => Err(AnnounceError::MissingNodeAlias),
		(false, false) => Err(AnnounceError::MissingAliasAndAddresses),
	}
}

pub(crate) fn default_user_config(config: &Config) -> UserConfig {
	// Initialize the default config values.
	//
	// Note that methods such as Node::open_channel and Node::open_announced_channel might override
	// some of the values set here, e.g. the ChannelHandshakeConfig, meaning these default values
	// will mostly be relevant for inbound channels.
	let mut user_config = UserConfig::default();
	user_config.channel_handshake_limits.force_announced_channel_preference = false;
	user_config.channel_handshake_config.negotiate_scid_privacy = true;
	user_config.channel_handshake_config.negotiate_anchor_zero_fee_commitments =
		config.anchor_channels_config.enable_zero_fee_commitments;
	user_config.reject_inbound_splices = false;

	let may_announce = may_announce_channel(config).is_ok();
	user_config.accept_forwards_to_priv_channels = may_announce;
	if !may_announce {
		user_config.channel_handshake_config.announce_for_forwarding = false;
		user_config.channel_handshake_limits.force_announced_channel_preference = true;
	}

	user_config
}

/// Options related to background syncing the Lightning and on-chain wallets.
///
/// ### Defaults
///
/// | Parameter                              | Value              |
/// |----------------------------------------|--------------------|
/// | `onchain_wallet_sync_interval_secs`    | 80                 |
/// | `lightning_wallet_sync_interval_secs`  | 30                 |
/// | `fee_rate_cache_update_interval_secs`  | 600                |
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct BackgroundSyncConfig {
	/// The time in-between background sync attempts of the onchain wallet, in seconds.
	///
	/// **Note:** A minimum of 10 seconds is enforced when background syncing is enabled.
	pub onchain_wallet_sync_interval_secs: u64,

	/// The time in-between background sync attempts of the LDK wallet, in seconds.
	///
	/// **Note:** A minimum of 10 seconds is enforced when background syncing is enabled.
	pub lightning_wallet_sync_interval_secs: u64,

	/// The time in-between background update attempts to our fee rate cache, in seconds.
	///
	/// **Note:** A minimum of 10 seconds is enforced when background syncing is enabled.
	pub fee_rate_cache_update_interval_secs: u64,
}

impl Default for BackgroundSyncConfig {
	fn default() -> Self {
		Self {
			onchain_wallet_sync_interval_secs: DEFAULT_BDK_WALLET_SYNC_INTERVAL_SECS,
			lightning_wallet_sync_interval_secs: DEFAULT_LDK_WALLET_SYNC_INTERVAL_SECS,
			fee_rate_cache_update_interval_secs: DEFAULT_FEE_RATE_CACHE_UPDATE_INTERVAL_SECS,
		}
	}
}

/// Timeout-related parameters for syncing the Lightning and on-chain wallets.
///
/// ### Defaults
///
/// | Parameter                              | Value              |
/// |----------------------------------------|--------------------|
/// | `onchain_wallet_sync_timeout_secs`     | 60                 |
/// | `lightning_wallet_sync_timeout_secs`   | 30                 |
/// | `fee_rate_cache_update_timeout_secs`   | 10                 |
/// | `tx_broadcast_timeout_secs`            | 10                 |
/// | `per_request_timeout_secs`             | 10                 |
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct SyncTimeoutsConfig {
	/// The timeout after which we abort syncing the onchain wallet.
	pub onchain_wallet_sync_timeout_secs: u64,
	/// The timeout after which we abort syncing the LDK wallet.
	pub lightning_wallet_sync_timeout_secs: u64,
	/// The timeout after which we abort updating the fee rate cache.
	pub fee_rate_cache_update_timeout_secs: u64,
	/// The timeout after which we abort broadcasting a transaction.
	pub tx_broadcast_timeout_secs: u64,
	/// The per-request timeout after which we abort a single Electrum or Esplora API request.
	pub per_request_timeout_secs: u8,
}

impl Default for SyncTimeoutsConfig {
	fn default() -> Self {
		Self {
			onchain_wallet_sync_timeout_secs: DEFAULT_BDK_WALLET_SYNC_TIMEOUT_SECS,
			lightning_wallet_sync_timeout_secs: DEFAULT_LDK_WALLET_SYNC_TIMEOUT_SECS,
			fee_rate_cache_update_timeout_secs: DEFAULT_FEE_RATE_CACHE_UPDATE_TIMEOUT_SECS,
			tx_broadcast_timeout_secs: DEFAULT_TX_BROADCAST_TIMEOUT_SECS,
			per_request_timeout_secs: DEFAULT_PER_REQUEST_TIMEOUT_SECS,
		}
	}
}

/// Configuration for syncing with an Esplora backend.
///
/// Background syncing is enabled by default, using the default values specified in
/// [`BackgroundSyncConfig`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct EsploraSyncConfig {
	/// Background sync configuration.
	///
	/// If set to `None`, background syncing will be disabled. Users will need to manually
	/// sync via [`Node::sync_wallets`] for the wallets and fee rate updates.
	///
	/// [`Node::sync_wallets`]: crate::Node::sync_wallets
	pub background_sync_config: Option<BackgroundSyncConfig>,
	/// Sync timeouts configuration.
	pub timeouts_config: SyncTimeoutsConfig,
	/// The stop gap used for BDK full scans of the on-chain wallet.
	///
	/// A full scan for each keychain stops after this many consecutive script pubkeys
	/// with no associated transactions. This value is only used for BDK `full_scan`
	/// calls, which ldk-node performs on the first on-chain wallet sync or when
	/// [`Self::force_wallet_full_scan`] is set. Incremental BDK `sync` calls do not use it.
	///
	/// **Default:** 20 ([`DEFAULT_FULL_SCAN_STOP_GAP`])
	///
	/// **Allowed values:** 1 ([`MIN_FULL_SCAN_STOP_GAP`]) to 1000
	/// ([`MAX_FULL_SCAN_STOP_GAP`]), inclusive. Values outside this range will be clamped to the
	/// nearest bound and a warning will be logged when the full scan runs.
	///
	/// **Note:** Large values can cause many Esplora requests, hit server rate limits,
	/// take a long time to complete, or cause syncs to fail with
	/// [`SyncTimeoutsConfig::onchain_wallet_sync_timeout_secs`].
	pub full_scan_stop_gap: u32,
	/// Whether to force BDK full scans until one succeeds.
	///
	/// This can be useful when restoring a wallet from seed on a node that has already synced
	/// before, but may be missing funds sent to previously-unknown addresses.
	pub force_wallet_full_scan: bool,
}

impl Default for EsploraSyncConfig {
	fn default() -> Self {
		Self {
			background_sync_config: Some(BackgroundSyncConfig::default()),
			timeouts_config: SyncTimeoutsConfig::default(),
			full_scan_stop_gap: DEFAULT_FULL_SCAN_STOP_GAP,
			force_wallet_full_scan: false,
		}
	}
}

/// Configuration for syncing with an Electrum backend.
///
/// Background syncing is enabled by default, using the default values specified in
/// [`BackgroundSyncConfig`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct ElectrumSyncConfig {
	/// Background sync configuration.
	///
	/// If set to `None`, background syncing will be disabled. Users will need to manually
	/// sync via [`Node::sync_wallets`] for the wallets and fee rate updates.
	///
	/// [`Node::sync_wallets`]: crate::Node::sync_wallets
	pub background_sync_config: Option<BackgroundSyncConfig>,
	/// Sync timeouts configuration.
	pub timeouts_config: SyncTimeoutsConfig,
	/// The stop gap used for BDK full scans of the on-chain wallet.
	///
	/// A full scan for each keychain stops after this many consecutive script pubkeys
	/// with no associated transactions. This value is only used for BDK `full_scan`
	/// calls, which ldk-node performs on the first on-chain wallet sync or when
	/// [`Self::force_wallet_full_scan`] is set. Incremental BDK `sync` calls do not use it.
	///
	/// **Default:** 20 ([`DEFAULT_FULL_SCAN_STOP_GAP`])
	///
	/// **Allowed values:** 1 ([`MIN_FULL_SCAN_STOP_GAP`]) to 1000
	/// ([`MAX_FULL_SCAN_STOP_GAP`]), inclusive. Values outside this range will be clamped to the
	/// nearest bound and a warning will be logged when the full scan runs.
	///
	/// **Note:** Large values can cause many Electrum requests, hit server rate limits,
	/// take a long time to complete, or cause syncs to fail with
	/// [`SyncTimeoutsConfig::onchain_wallet_sync_timeout_secs`].
	pub full_scan_stop_gap: u32,
	/// Whether to force BDK full scans until one succeeds.
	///
	/// This can be useful when restoring a wallet from seed on a node that has already synced
	/// before, but may be missing funds sent to previously-unknown addresses.
	pub force_wallet_full_scan: bool,
}

impl Default for ElectrumSyncConfig {
	fn default() -> Self {
		Self {
			background_sync_config: Some(BackgroundSyncConfig::default()),
			timeouts_config: SyncTimeoutsConfig::default(),
			full_scan_stop_gap: DEFAULT_FULL_SCAN_STOP_GAP,
			force_wallet_full_scan: false,
		}
	}
}

pub(crate) fn clamp_full_scan_stop_gap(full_scan_stop_gap: u32) -> u32 {
	full_scan_stop_gap.clamp(MIN_FULL_SCAN_STOP_GAP, MAX_FULL_SCAN_STOP_GAP)
}

pub(crate) fn apply_route_parameters_config(
	route_params: &mut RouteParameters, config: &RouteParametersConfig,
) {
	if let Some(max_total_routing_fee_msat) = config.max_total_routing_fee_msat {
		route_params.max_total_routing_fee_msat = Some(max_total_routing_fee_msat);
	}
	route_params.payment_params.max_total_cltv_expiry_delta = config.max_total_cltv_expiry_delta;
	route_params.payment_params.max_path_count = config.max_path_count;
	route_params.payment_params.max_channel_saturation_power_of_half =
		config.max_channel_saturation_power_of_half;
}

/// Configuration for syncing with Bitcoin Core backend via REST.
#[derive(Debug, Clone)]
pub struct BitcoindRestClientConfig {
	/// Host URL.
	pub rest_host: String,
	/// Host port.
	pub rest_port: u16,
}

/// Configuration for connecting to peers via the Tor Network.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct TorConfig {
	/// Tor daemon SOCKS proxy address. Only connections to OnionV3 peers will be made
	/// via this proxy; other connections (IPv4 peers, Electrum server) will not be
	/// routed over Tor.
	pub proxy_address: SocketAddress,
}

/// Options which apply on a per-channel basis and may change at runtime or based on negotiation
/// with our counterparty.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct ChannelConfig {
	/// Amount (in millionths of a satoshi) charged per satoshi for payments forwarded outbound
	/// over the channel.
	/// This may be allowed to change at runtime in a later update, however doing so must result in
	/// update messages sent to notify all nodes of our updated relay fee.
	///
	/// Please refer to [`LdkChannelConfig`] for further details.
	pub forwarding_fee_proportional_millionths: u32,
	/// Amount (in milli-satoshi) charged for payments forwarded outbound over the channel, in
	/// excess of [`ChannelConfig::forwarding_fee_proportional_millionths`].
	/// This may be allowed to change at runtime in a later update, however doing so must result in
	/// update messages sent to notify all nodes of our updated relay fee.
	///
	/// Please refer to [`LdkChannelConfig`] for further details.
	pub forwarding_fee_base_msat: u32,
	/// The difference in the CLTV value between incoming HTLCs and an outbound HTLC forwarded over
	/// the channel this config applies to.
	///
	/// Please refer to [`LdkChannelConfig`] for further details.
	pub cltv_expiry_delta: u16,
	/// Limit our total exposure to potential loss to on-chain fees on close, including in-flight
	/// HTLCs which are burned to fees as they are too small to claim on-chain and fees on
	/// commitment transaction(s) broadcasted by our counterparty in excess of our own fee estimate.
	///
	/// Please refer to [`LdkChannelConfig`] for further details.
	pub max_dust_htlc_exposure: MaxDustHTLCExposure,
	/// The additional fee we're willing to pay to avoid waiting for the counterparty's
	/// `to_self_delay` to reclaim funds.
	///
	/// Please refer to [`LdkChannelConfig`] for further details.
	pub force_close_avoidance_max_fee_satoshis: u64,
	/// If set, allows this channel's counterparty to skim an additional fee off this node's inbound
	/// HTLCs. Useful for liquidity providers to offload on-chain channel costs to end users.
	///
	/// Please refer to [`LdkChannelConfig`] for further details.
	pub accept_underpaying_htlcs: bool,
}

impl From<LdkChannelConfig> for ChannelConfig {
	fn from(value: LdkChannelConfig) -> Self {
		Self {
			forwarding_fee_proportional_millionths: value.forwarding_fee_proportional_millionths,
			forwarding_fee_base_msat: value.forwarding_fee_base_msat,
			cltv_expiry_delta: value.cltv_expiry_delta,
			max_dust_htlc_exposure: value.max_dust_htlc_exposure.into(),
			force_close_avoidance_max_fee_satoshis: value.force_close_avoidance_max_fee_satoshis,
			accept_underpaying_htlcs: value.accept_underpaying_htlcs,
		}
	}
}

impl From<ChannelConfig> for LdkChannelConfig {
	fn from(value: ChannelConfig) -> Self {
		Self {
			forwarding_fee_proportional_millionths: value.forwarding_fee_proportional_millionths,
			forwarding_fee_base_msat: value.forwarding_fee_base_msat,
			cltv_expiry_delta: value.cltv_expiry_delta,
			max_dust_htlc_exposure: value.max_dust_htlc_exposure.into(),
			force_close_avoidance_max_fee_satoshis: value.force_close_avoidance_max_fee_satoshis,
			accept_underpaying_htlcs: value.accept_underpaying_htlcs,
		}
	}
}

impl Default for ChannelConfig {
	fn default() -> Self {
		LdkChannelConfig::default().into()
	}
}

/// Options for how to set the max dust exposure allowed on a channel.
///
/// See [`LdkChannelConfig::max_dust_htlc_exposure`] for details.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum MaxDustHTLCExposure {
	/// This sets a fixed limit on the total dust exposure in millisatoshis.
	///
	/// Please refer to [`LdkMaxDustHTLCExposure`] for further details.
	FixedLimit {
		/// The fixed limit, in millisatoshis.
		limit_msat: u64,
	},
	/// This sets a multiplier on the feerate to determine the maximum allowed dust exposure.
	///
	/// Please refer to [`LdkMaxDustHTLCExposure`] for further details.
	FeeRateMultiplier {
		/// The applied fee rate multiplier.
		multiplier: u64,
	},
}

impl From<LdkMaxDustHTLCExposure> for MaxDustHTLCExposure {
	fn from(value: LdkMaxDustHTLCExposure) -> Self {
		match value {
			LdkMaxDustHTLCExposure::FixedLimitMsat(limit_msat) => Self::FixedLimit { limit_msat },
			LdkMaxDustHTLCExposure::FeeRateMultiplier(multiplier) => {
				Self::FeeRateMultiplier { multiplier }
			},
		}
	}
}

impl From<MaxDustHTLCExposure> for LdkMaxDustHTLCExposure {
	fn from(value: MaxDustHTLCExposure) -> Self {
		match value {
			MaxDustHTLCExposure::FixedLimit { limit_msat } => Self::FixedLimitMsat(limit_msat),
			MaxDustHTLCExposure::FeeRateMultiplier { multiplier } => {
				Self::FeeRateMultiplier(multiplier)
			},
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
/// The role of the node in an asynchronous payments context.
///
/// See <https://github.com/lightning/bolts/pull/1149> for more information about the async payments protocol.
pub enum AsyncPaymentsRole {
	/// Node acts a client in an async payments context. This means that if possible, it will instruct its peers to hold
	/// HTLCs for it, so that it can go offline.
	Client,
	/// Node acts as a server in an async payments context. This means that it will hold async payments HTLCs and onion
	/// messages for its peers.
	Server,
}

/// Configuration options for PayJoin payments.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct PayjoinConfig {
	/// The URL of the Payjoin directory
	pub payjoin_directory: String,
	/// The URLs of the OHTTP relays to use when reaching the Payjoin directory.
	pub ohttp_relays: Vec<String>,
}

impl PayjoinConfig {
	/// Whether the directory and at least one relay are given, all as `http` or `https` URLs.
	///
	/// Parsed as payjoin parses them when it uses them, so whatever passes here, payjoin accepts.
	pub(crate) fn is_valid(&self) -> bool {
		let is_http_url = |url: &str| {
			payjoin::Url::parse(url)
				.map(|url| url.scheme() == "http" || url.scheme() == "https")
				.unwrap_or(false)
		};
		is_http_url(&self.payjoin_directory)
			&& !self.ohttp_relays.is_empty()
			&& self.ohttp_relays.iter().all(|relay| is_http_url(relay))
	}
}

#[cfg(test)]
mod tests {
	use std::str::FromStr;

	use super::{
		clamp_full_scan_stop_gap, default_user_config, may_announce_channel, AnnounceError, Config,
		ElectrumSyncConfig, EsploraSyncConfig, NodeAlias, PayjoinConfig, SocketAddress,
		DEFAULT_FULL_SCAN_STOP_GAP, MAX_FULL_SCAN_STOP_GAP, MIN_FULL_SCAN_STOP_GAP,
	};

	#[test]
	fn node_announce_channel() {
		// Default configuration with node alias and listening addresses unset
		let mut node_config = Config::default();
		assert_eq!(
			may_announce_channel(&node_config),
			Err(AnnounceError::MissingAliasAndAddresses)
		);

		// Set node alias with listening addresses unset
		let alias_frm_str = |alias: &str| {
			let mut bytes = [0u8; 32];
			bytes[..alias.as_bytes().len()].copy_from_slice(alias.as_bytes());
			NodeAlias(bytes)
		};
		node_config.node_alias = Some(alias_frm_str("LDK_Node"));
		assert_eq!(
			may_announce_channel(&node_config),
			Err(AnnounceError::MissingListeningAddresses)
		);

		// Set announcement addresses with listening addresses unset
		let announcement_address = SocketAddress::from_str("123.45.67.89:9735")
			.expect("Socket address conversion failed.");
		node_config.announcement_addresses = Some(vec![announcement_address]);
		assert_eq!(
			may_announce_channel(&node_config),
			Err(AnnounceError::MissingListeningAddresses)
		);

		// Set node alias with an empty list of listening addresses
		node_config.listening_addresses = Some(vec![]);
		assert_eq!(
			may_announce_channel(&node_config),
			Err(AnnounceError::MissingListeningAddresses)
		);

		// Set node alias with a non-empty list of listening addresses
		let socket_address =
			SocketAddress::from_str("localhost:8000").expect("Socket address conversion failed.");
		if let Some(ref mut addresses) = node_config.listening_addresses {
			addresses.push(socket_address);
		}
		assert!(may_announce_channel(&node_config).is_ok());
	}

	#[test]
	fn forwarding_requires_alias_and_listening_addresses() {
		let address = SocketAddress::from_str("127.0.0.1:9735").unwrap();
		let alias = Some(NodeAlias([1; 32]));
		for (node_alias, listening_addresses, expected_forwarding) in [
			(None, None, false),
			(None, Some(vec![]), false),
			(None, Some(vec![address.clone()]), false),
			(alias, None, false),
			(alias, Some(vec![]), false),
			(alias, Some(vec![address.clone()]), true),
		] {
			let config = Config {
				node_alias,
				listening_addresses,
				// Announcement addresses alone do not configure a forwarding node.
				announcement_addresses: Some(vec![address.clone()]),
				..Config::default()
			};
			let user_config = default_user_config(&config);
			assert_eq!(user_config.accept_forwards_to_priv_channels, expected_forwarding);
			assert_eq!(
				user_config.channel_handshake_limits.force_announced_channel_preference,
				!expected_forwarding
			);
			if !expected_forwarding {
				assert!(!user_config.channel_handshake_config.announce_for_forwarding);
			}
		}
	}

	#[test]
	fn full_scan_stop_gap_defaults() {
		assert_eq!(EsploraSyncConfig::default().full_scan_stop_gap, DEFAULT_FULL_SCAN_STOP_GAP);
		assert_eq!(ElectrumSyncConfig::default().full_scan_stop_gap, DEFAULT_FULL_SCAN_STOP_GAP);
	}

	#[test]
	fn full_scan_stop_gap_is_clamped_to_valid_range() {
		assert_eq!(clamp_full_scan_stop_gap(MIN_FULL_SCAN_STOP_GAP), MIN_FULL_SCAN_STOP_GAP);
		assert_eq!(
			clamp_full_scan_stop_gap(DEFAULT_FULL_SCAN_STOP_GAP),
			DEFAULT_FULL_SCAN_STOP_GAP
		);
		assert_eq!(clamp_full_scan_stop_gap(MAX_FULL_SCAN_STOP_GAP), MAX_FULL_SCAN_STOP_GAP);
		assert_eq!(clamp_full_scan_stop_gap(0), MIN_FULL_SCAN_STOP_GAP);
		assert_eq!(clamp_full_scan_stop_gap(MAX_FULL_SCAN_STOP_GAP + 1), MAX_FULL_SCAN_STOP_GAP);
	}

	#[test]
	fn payjoin_config_needs_http_urls_and_a_relay() {
		let config = |directory: &str, relays: &[&str]| PayjoinConfig {
			payjoin_directory: directory.to_string(),
			ohttp_relays: relays.iter().map(|relay| relay.to_string()).collect(),
		};

		assert!(config("https://payjo.in", &["https://pj.bobspacebkk.com"]).is_valid());
		// Plain http, as for a local directory and relay on regtest.
		assert!(config("http://127.0.0.1:8080", &["http://localhost:3000"]).is_valid());

		assert!(!config("https://payjo.in", &[]).is_valid());
		assert!(!config("ftp://payjo.in", &["https://pj.bobspacebkk.com"]).is_valid());
		assert!(!config("https://payjo.in", &["https://pj.bobspacebkk.com", "socks5://relay"])
			.is_valid());
		assert!(!config("not a url", &["https://pj.bobspacebkk.com"]).is_valid());
		assert!(!config("https://payjo.in", &["payjo.in"]).is_valid());
	}
}
