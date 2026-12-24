// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Objects related to [`VssStore`] live here.

use std::boxed::Box;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
#[cfg(test)]
use std::panic::RefUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bitcoin::bip32::{ChildNumber, Xpriv};
use bitcoin::hashes::{sha256, Hash, HashEngine, Hmac, HmacEngine};
use bitcoin::key::Secp256k1;
use bitcoin::Network;
use lightning::impl_writeable_tlv_based_enum;
use lightning::io::{self, Error, ErrorKind};
use lightning::sign::{EntropySource as LdkEntropySource, RandomBytes};
use lightning::util::persist::{
	KVStore, MigratableKVStore, PageToken, PaginatedKVStore, PaginatedListResponse,
};
use lightning::util::ser::{Readable, Writeable};
use prost::Message;
use vss_client::client::VssClient;
use vss_client::error::VssError;
use vss_client::headers::sigs_auth::SigsAuthProvider;
use vss_client::headers::{FixedHeaders, LnurlAuthToJwtProvider, VssHeaderProvider};
use vss_client::types::{
	DeleteObjectRequest, GetObjectRequest, KeyValue, ListKeyVersionsRequest, PutObjectRequest,
	Storable,
};
use vss_client::util::key_obfuscator::KeyObfuscator;
use vss_client::util::retry::{
	ExponentialBackoffRetryPolicy, FilteredRetryPolicy, JitteredRetryPolicy,
	MaxAttemptsRetryPolicy, MaxTotalDelayRetryPolicy, RetryPolicy,
};
use vss_client::util::storable_builder::{EntropySource, StorableBuilder};

use crate::builder::optionally_install_rustls_cryptoprovider;
use crate::entropy::NodeEntropy;
use crate::io::utils::check_namespace_key_validity;
use crate::lnurl_auth::LNURL_AUTH_HARDENED_CHILD_INDEX;
use crate::runtime::StoreRuntime;

type CustomRetryPolicy = FilteredRetryPolicy<
	JitteredRetryPolicy<
		MaxTotalDelayRetryPolicy<MaxAttemptsRetryPolicy<ExponentialBackoffRetryPolicy<VssError>>>,
	>,
	Box<dyn Fn(&VssError) -> bool + 'static + Send + Sync>,
>;

#[derive(Debug, PartialEq)]
enum VssSchemaVersion {
	// The initial schema version.
	// This used an empty `aad` and unobfuscated `primary_namespace`/`secondary_namespace`s in the
	// stored key.
	V0,
	// The second deployed schema version.
	// Here we started to obfuscate the primary and secondary namespaces and the obfuscated `store_key` (`obfuscate(primary_namespace#secondary_namespace)#obfuscate(key)`) is now used as `aad` for encryption, ensuring that the encrypted blobs commit to the key they're stored under.
	V1,
}

impl_writeable_tlv_based_enum!(VssSchemaVersion,
	(0, V0) => {},
	(1, V1) => {},
);

const PAGE_SIZE: i32 = 50;

const VSS_HARDENED_CHILD_INDEX: u32 = 877;
const VSS_SIGS_AUTH_HARDENED_CHILD_INDEX: u32 = 139;
const VSS_SCHEMA_VERSION_KEY: &str = "vss_schema_version";

// We set this to a small number of threads that would still allow to make some progress if one
// would hit a blocking case
const INTERNAL_RUNTIME_WORKERS: usize = 2;

/// A [`KVStore`] implementation that writes to and reads from a [VSS] backend.
///
/// [VSS]: https://github.com/lightningdevkit/vss-server/blob/main/README.md
pub struct VssStore {
	inner: Arc<VssStoreInner>,
	// Version counter to ensure that writes are applied in the correct order. It is assumed that read and list
	// operations aren't sensitive to the order of execution.
	next_version: AtomicU64,
	// A VSS-internal runtime that drives VSS I/O independently from the node runtime.
	internal_runtime: Option<Arc<StoreRuntime>>,
}

impl VssStore {
	pub(crate) fn new(
		base_url: String, store_id: String, vss_seed: [u8; 32],
		header_provider: Arc<dyn VssHeaderProvider>,
	) -> io::Result<Self> {
		// Setting up the store already issues requests to the VSS server, which requires a
		// `CryptoProvider` to be available for TLS connections.
		optionally_install_rustls_cryptoprovider();

		let next_version = AtomicU64::new(1);
		let internal_runtime =
			Arc::new(StoreRuntime::new("ldk-node-vss-runtime", INTERNAL_RUNTIME_WORKERS, "VSS")?);

		let (data_encryption_key, obfuscation_master_key) =
			derive_data_encryption_and_obfuscation_keys(&vss_seed);
		let key_obfuscator = KeyObfuscator::new(obfuscation_master_key);
		let setup_key_obfuscator = KeyObfuscator::new(obfuscation_master_key);

		let mut entropy_seed = [0u8; 32];
		getrandom::fill(&mut entropy_seed).expect("Failed to generate random bytes");
		let entropy_source = RandomBytes::new(entropy_seed);

		let setup_retry_policy = retry_policy();
		let setup_client = VssClient::new_with_headers(
			base_url.clone(),
			setup_retry_policy,
			Arc::clone(&header_provider),
		);

		let async_retry_policy = retry_policy();
		let async_client =
			VssClient::new_with_headers(base_url, async_retry_policy, header_provider);

		let setup_store_id = store_id.clone();
		let runtime_handle = internal_runtime.handle().clone();
		let schema_version = std::thread::scope(|scope| {
			scope
				.spawn(|| {
					runtime_handle.block_on(async {
						determine_and_write_schema_version(
							&setup_client,
							&setup_store_id,
							data_encryption_key,
							&setup_key_obfuscator,
							&entropy_source,
						)
						.await
					})
				})
				.join()
		})
		.map_err(|_| io::Error::new(io::ErrorKind::Other, "VSS schema setup task panicked"))??;

		let inner = Arc::new(VssStoreInner::new(
			schema_version,
			async_client,
			store_id,
			data_encryption_key,
			key_obfuscator,
			entropy_source,
		));

		Ok(Self { inner, next_version, internal_runtime: Some(internal_runtime) })
	}

	fn internal_runtime(&self) -> Arc<StoreRuntime> {
		Arc::clone(self.internal_runtime.as_ref().expect("VSS runtime must be available"))
	}
	/// Returns a [`VssStoreBuilder`] allowing to build a [`VssStore`].
	pub fn builder(
		node_entropy: NodeEntropy, vss_url: String, store_id: String, network: Network,
	) -> VssStoreBuilder {
		VssStoreBuilder::new(node_entropy, vss_url, store_id, network)
	}

	// Same logic as for the obfuscated keys below, but just for locking, using the plaintext keys
	fn build_locking_key(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> String {
		if primary_namespace.is_empty() {
			key.to_owned()
		} else {
			format!("{}#{}#{}", primary_namespace, secondary_namespace, key)
		}
	}

	fn get_new_version_and_lock_ref(
		&self, locking_key: String,
	) -> (Arc<tokio::sync::Mutex<u64>>, u64) {
		let version = self.next_version.fetch_add(1, Ordering::Relaxed);
		if version == u64::MAX {
			panic!("VssStore version counter overflowed");
		}

		// Get a reference to the inner lock. We do this early so that the arc can double as an in-flight counter for
		// cleaning up unused locks.
		let inner_lock_ref = self.inner.get_inner_lock_ref(locking_key);

		(inner_lock_ref, version)
	}
}

impl KVStore for VssStore {
	fn read(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let key = key.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = self.internal_runtime();
		async move {
			let task = runtime.spawn(async move {
				inner
					.read_internal(&inner.async_client, primary_namespace, secondary_namespace, key)
					.await
			});
			task.await.map_err(|e| {
				io::Error::new(io::ErrorKind::Other, format!("VSS runtime task failed: {}", e))
			})?
		}
	}
	fn write(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
	) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
		let locking_key = self.build_locking_key(primary_namespace, secondary_namespace, key);
		let (inner_lock_ref, version) = self.get_new_version_and_lock_ref(locking_key.clone());
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let key = key.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = self.internal_runtime();
		async move {
			let task = runtime.spawn(async move {
				inner
					.write_internal(
						&inner.async_client,
						inner_lock_ref,
						locking_key,
						version,
						primary_namespace,
						secondary_namespace,
						key,
						buf,
					)
					.await
			});
			task.await.map_err(|e| {
				io::Error::new(io::ErrorKind::Other, format!("VSS runtime task failed: {}", e))
			})?
		}
	}
	fn remove(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, lazy: bool,
	) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
		let locking_key = self.build_locking_key(primary_namespace, secondary_namespace, key);
		let (inner_lock_ref, version) = self.get_new_version_and_lock_ref(locking_key.clone());
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let key = key.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = self.internal_runtime();
		let fut = async move {
			inner
				.remove_internal(
					&inner.async_client,
					inner_lock_ref,
					locking_key,
					version,
					primary_namespace,
					secondary_namespace,
					key,
				)
				.await
		};
		async move {
			if lazy {
				runtime.spawn(async move {
					let _ = fut.await;
				});
				Ok(())
			} else {
				let task = runtime.spawn(fut);
				task.await.map_err(|e| {
					io::Error::new(io::ErrorKind::Other, format!("VSS runtime task failed: {}", e))
				})?
			}
		}
	}
	fn list(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = self.internal_runtime();
		async move {
			let task = runtime.spawn(async move {
				inner
					.list_internal(&inner.async_client, primary_namespace, secondary_namespace)
					.await
			});
			task.await.map_err(|e| {
				io::Error::new(io::ErrorKind::Other, format!("VSS runtime task failed: {}", e))
			})?
		}
	}
}

impl PaginatedKVStore for VssStore {
	fn list_paginated(
		&self, primary_namespace: &str, secondary_namespace: &str, page_token: Option<PageToken>,
	) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send {
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = self.internal_runtime();
		async move {
			let task = runtime.spawn(async move {
				inner
					.list_paginated_internal(
						&inner.async_client,
						primary_namespace,
						secondary_namespace,
						page_token,
					)
					.await
			});
			task.await.map_err(|e| {
				io::Error::new(io::ErrorKind::Other, format!("VSS runtime task failed: {}", e))
			})?
		}
	}
}

impl MigratableKVStore for VssStore {
	fn list_all_keys(
		&self,
	) -> impl Future<Output = Result<Vec<(String, String, String)>, io::Error>> + 'static + Send
	{
		let inner = Arc::clone(&self.inner);
		let runtime = self.internal_runtime();
		async move {
			let task = runtime
				.spawn(async move { inner.list_all_keys_internal(&inner.async_client).await });
			task.await.map_err(|e| {
				io::Error::new(io::ErrorKind::Other, format!("VSS runtime task failed: {}", e))
			})?
		}
	}
}

impl Drop for VssStore {
	fn drop(&mut self) {
		if let Some(runtime) = self.internal_runtime.take() {
			if let Ok(runtime) = Arc::try_unwrap(runtime) {
				runtime.shutdown_background();
			}
		}
	}
}

struct VssStoreInner {
	schema_version: VssSchemaVersion,
	// A secondary client that will only be used for async persistence via `KVStore`, to ensure TCP
	// connections aren't shared between our outer and the internal runtime.
	async_client: VssClient<CustomRetryPolicy>,
	store_id: String,
	data_encryption_key: [u8; 32],
	key_obfuscator: KeyObfuscator,
	entropy_source: RandomBytes,
	// Per-key locks that ensures that we don't have concurrent writes to the same namespace/key.
	// The lock also encapsulates the latest written version per key.
	locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<u64>>>>,
}

impl VssStoreInner {
	pub(crate) fn new(
		schema_version: VssSchemaVersion, async_client: VssClient<CustomRetryPolicy>,
		store_id: String, data_encryption_key: [u8; 32], key_obfuscator: KeyObfuscator,
		entropy_source: RandomBytes,
	) -> Self {
		let locks = Mutex::new(HashMap::new());
		Self {
			schema_version,
			async_client,
			store_id,
			data_encryption_key,
			key_obfuscator,
			entropy_source,
			locks,
		}
	}

	fn get_inner_lock_ref(&self, locking_key: String) -> Arc<tokio::sync::Mutex<u64>> {
		let mut outer_lock = self.locks.lock().expect("lock");
		Arc::clone(&outer_lock.entry(locking_key).or_default())
	}

	fn build_obfuscated_key(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> String {
		if self.schema_version == VssSchemaVersion::V1 {
			let obfuscated_prefix =
				self.build_obfuscated_prefix(primary_namespace, secondary_namespace);
			let obfuscated_key = self.key_obfuscator.obfuscate(key);
			format!("{}#{}", obfuscated_prefix, obfuscated_key)
		} else {
			// Default to V0 schema
			let obfuscated_key = self.key_obfuscator.obfuscate(key);
			if primary_namespace.is_empty() {
				obfuscated_key
			} else {
				format!("{}#{}#{}", primary_namespace, secondary_namespace, obfuscated_key)
			}
		}
	}

	fn build_obfuscated_prefix(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> String {
		if self.schema_version == VssSchemaVersion::V1 {
			let prefix = format!("{}#{}", primary_namespace, secondary_namespace);
			self.key_obfuscator.obfuscate(&prefix)
		} else {
			// Default to V0 schema
			format!("{}#{}", primary_namespace, secondary_namespace)
		}
	}

	fn extract_obfuscated_key<'a>(&self, unified_key: &'a str) -> io::Result<&'a str> {
		let mut parts = if self.schema_version == VssSchemaVersion::V1 {
			let mut parts = unified_key.splitn(2, '#');
			let _obfuscated_namespace = parts.next();
			parts
		} else {
			// Default to V0 schema
			let mut parts = unified_key.splitn(3, '#');
			let (_primary_namespace, _secondary_namespace) = (parts.next(), parts.next());
			parts
		};
		match parts.next() {
			Some(obfuscated_key) => Ok(obfuscated_key),
			None => Err(Error::new(ErrorKind::InvalidData, "Invalid key format")),
		}
	}

	fn extract_key(&self, unified_key: &str) -> io::Result<String> {
		let obfuscated_key = self.extract_obfuscated_key(unified_key)?;
		let actual_key = self.key_obfuscator.deobfuscate(obfuscated_key)?;
		Ok(actual_key)
	}

	fn extract_namespaces(&self, unified_key: &str) -> io::Result<(String, String)> {
		if self.schema_version == VssSchemaVersion::V1 {
			let mut parts = unified_key.splitn(2, '#');
			let obfuscated_namespace = parts.next();
			let _obfuscated_key = parts.next();
			match (obfuscated_namespace, _obfuscated_key) {
				(Some(obfuscated_namespace), Some(_obfuscated_key)) => {
					let namespace = self.key_obfuscator.deobfuscate(obfuscated_namespace)?;
					let mut namespace_parts = namespace.splitn(2, '#');
					let primary_namespace = namespace_parts.next();
					let secondary_namespace = namespace_parts.next();
					match (primary_namespace, secondary_namespace) {
						(Some(primary_namespace), Some(secondary_namespace)) => {
							Ok((primary_namespace.to_string(), secondary_namespace.to_string()))
						},
						_ => Err(Error::new(ErrorKind::InvalidData, "Invalid namespace format")),
					}
				},
				_ => Err(Error::new(ErrorKind::InvalidData, "Invalid key format")),
			}
		} else {
			// Default to V0 schema.
			let mut parts = unified_key.splitn(3, '#');
			let primary_namespace = parts.next();
			let secondary_namespace = parts.next();
			match (primary_namespace, secondary_namespace) {
				(Some(_obfuscated_key), None) => Ok(("".to_string(), "".to_string())),
				(Some(primary_namespace), Some(secondary_namespace)) => {
					Ok((primary_namespace.to_string(), secondary_namespace.to_string()))
				},
				_ => Err(Error::new(ErrorKind::InvalidData, "Invalid key format")),
			}
		}
	}

	async fn list_keys(
		&self, client: &VssClient<CustomRetryPolicy>, primary_namespace: &str,
		secondary_namespace: &str, key_prefix: String, page_token: Option<String>,
		page_size: Option<i32>,
	) -> io::Result<(Vec<String>, Option<String>)> {
		let page_token_was_supplied = page_token.is_some();
		let request = ListKeyVersionsRequest {
			store_id: self.store_id.clone(),
			key_prefix: Some(key_prefix),
			page_token,
			page_size,
		};

		let response = client.list_key_versions(&request).await.map_err(|e| {
			let msg = format!(
				"Failed to list keys in {}/{}: {}",
				primary_namespace, secondary_namespace, e
			);
			let kind = if page_token_was_supplied && matches!(e, VssError::InvalidRequestError(..))
			{
				ErrorKind::InvalidInput
			} else {
				ErrorKind::Other
			};
			Error::new(kind, msg)
		})?;

		let mut keys = Vec::with_capacity(response.key_versions.len());
		for kv in response.key_versions {
			keys.push(self.extract_key(&kv.key)?);
		}

		// VSS may return an empty string instead of None to signal the last page.
		let next_page_token = response.next_page_token.filter(|t| !t.is_empty());
		Ok((keys, next_page_token))
	}

	async fn read_internal(
		&self, client: &VssClient<CustomRetryPolicy>, primary_namespace: String,
		secondary_namespace: String, key: String,
	) -> io::Result<Vec<u8>> {
		check_namespace_key_validity(&primary_namespace, &secondary_namespace, Some(&key), "read")?;

		let store_key = self.build_obfuscated_key(&primary_namespace, &secondary_namespace, &key);
		let request = GetObjectRequest { store_id: self.store_id.clone(), key: store_key.clone() };
		let resp = client.get_object(&request).await.map_err(|e| {
			let msg = format!(
				"Failed to read from key {}/{}/{}: {}",
				primary_namespace, secondary_namespace, key, e
			);
			match e {
				VssError::NoSuchKeyError(..) => Error::new(ErrorKind::NotFound, msg),
				_ => Error::new(ErrorKind::Other, msg),
			}
		})?;

		let value = resp.value.ok_or_else(|| {
			let msg = format!(
				"Failed to read from key {}/{}/{}: VSS response did not contain a value",
				primary_namespace, secondary_namespace, key
			);
			Error::new(ErrorKind::Other, msg)
		})?;
		let storable = Storable::decode(&value.value[..]).map_err(|e| {
			let msg = format!(
				"Failed to decode data read from key {}/{}/{}: {}",
				primary_namespace, secondary_namespace, key, e
			);
			Error::new(ErrorKind::Other, msg)
		})?;

		let storable_builder = StorableBuilder::new(VssEntropySource(&self.entropy_source));
		let aad =
			if self.schema_version == VssSchemaVersion::V1 { store_key.as_bytes() } else { &[] };
		let decrypted = storable_builder.deconstruct(storable, &self.data_encryption_key, aad)?.0;
		Ok(decrypted)
	}

	async fn write_internal(
		&self, client: &VssClient<CustomRetryPolicy>, inner_lock_ref: Arc<tokio::sync::Mutex<u64>>,
		locking_key: String, version: u64, primary_namespace: String, secondary_namespace: String,
		key: String, buf: Vec<u8>,
	) -> io::Result<()> {
		check_namespace_key_validity(
			&primary_namespace,
			&secondary_namespace,
			Some(&key),
			"write",
		)?;

		let store_key = self.build_obfuscated_key(&primary_namespace, &secondary_namespace, &key);
		let vss_version = -1;
		let storable_builder = StorableBuilder::new(VssEntropySource(&self.entropy_source));
		let aad =
			if self.schema_version == VssSchemaVersion::V1 { store_key.as_bytes() } else { &[] };
		let storable =
			storable_builder.build(buf.to_vec(), vss_version, &self.data_encryption_key, aad);
		let request = PutObjectRequest {
			store_id: self.store_id.clone(),
			global_version: None,
			transaction_items: vec![KeyValue {
				key: store_key,
				version: vss_version,
				value: storable.encode_to_vec(),
			}],
			delete_items: vec![],
		};

		self.execute_locked_write(inner_lock_ref, locking_key, version, async move || {
			client.put_object(&request).await.map_err(|e| {
				let msg = format!(
					"Failed to write to key {}/{}/{}: {}",
					primary_namespace, secondary_namespace, key, e
				);
				Error::new(ErrorKind::Other, msg)
			})?;

			Ok(())
		})
		.await
	}

	async fn remove_internal(
		&self, client: &VssClient<CustomRetryPolicy>, inner_lock_ref: Arc<tokio::sync::Mutex<u64>>,
		locking_key: String, version: u64, primary_namespace: String, secondary_namespace: String,
		key: String,
	) -> io::Result<()> {
		check_namespace_key_validity(
			&primary_namespace,
			&secondary_namespace,
			Some(&key),
			"remove",
		)?;

		let obfuscated_key =
			self.build_obfuscated_key(&primary_namespace, &secondary_namespace, &key);

		let key_value = KeyValue { key: obfuscated_key, version: -1, value: vec![] };
		self.execute_locked_write(inner_lock_ref, locking_key, version, async move || {
			let request =
				DeleteObjectRequest { store_id: self.store_id.clone(), key_value: Some(key_value) };

			client.delete_object(&request).await.map_err(|e| {
				let msg = format!(
					"Failed to delete key {}/{}/{}: {}",
					primary_namespace, secondary_namespace, key, e
				);
				Error::new(ErrorKind::Other, msg)
			})?;

			Ok(())
		})
		.await
	}

	async fn list_internal(
		&self, client: &VssClient<CustomRetryPolicy>, primary_namespace: String,
		secondary_namespace: String,
	) -> io::Result<Vec<String>> {
		check_namespace_key_validity(&primary_namespace, &secondary_namespace, None, "list")?;

		let key_prefix = self.build_obfuscated_prefix(&primary_namespace, &secondary_namespace);
		let mut page_token: Option<String> = None;
		let mut keys = vec![];
		loop {
			let (page_keys, next_page_token) = self
				.list_keys(
					client,
					&primary_namespace,
					&secondary_namespace,
					key_prefix.clone(),
					page_token,
					None,
				)
				.await?;
			keys.extend(page_keys);
			match next_page_token {
				Some(t) => page_token = Some(t),
				None => break,
			}
		}
		Ok(keys)
	}

	async fn list_paginated_internal(
		&self, client: &VssClient<CustomRetryPolicy>, primary_namespace: String,
		secondary_namespace: String, page_token: Option<PageToken>,
	) -> io::Result<PaginatedListResponse> {
		check_namespace_key_validity(
			&primary_namespace,
			&secondary_namespace,
			None,
			"list_paginated",
		)?;

		let key_prefix = self.build_obfuscated_prefix(&primary_namespace, &secondary_namespace);
		let vss_page_token = page_token.map(|t| t.to_string());
		let (keys, next_page_token) = self
			.list_keys(
				client,
				&primary_namespace,
				&secondary_namespace,
				key_prefix,
				vss_page_token,
				Some(PAGE_SIZE),
			)
			.await?;

		let next_page_token = next_page_token.map(PageToken::new);

		Ok(PaginatedListResponse { keys, next_page_token })
	}

	async fn list_all_keys_internal(
		&self, client: &VssClient<CustomRetryPolicy>,
	) -> io::Result<Vec<(String, String, String)>> {
		let mut page_token: Option<String> = None;
		let mut keys = vec![];
		loop {
			let request = ListKeyVersionsRequest {
				store_id: self.store_id.clone(),
				key_prefix: None,
				page_token,
				page_size: Some(PAGE_SIZE),
			};

			let response = client.list_key_versions(&request).await.map_err(|e| {
				let msg = format!("Failed to list all keys: {}", e);
				Error::new(ErrorKind::Other, msg)
			})?;

			for kv in response.key_versions {
				let (primary_namespace, secondary_namespace) = self.extract_namespaces(&kv.key)?;
				let key = match self.extract_key(&kv.key) {
					Ok(key) => key,
					Err(_)
						if self.schema_version == VssSchemaVersion::V0 && !kv.key.contains('#') =>
					{
						self.key_obfuscator.deobfuscate(&kv.key)?
					},
					Err(e) => return Err(e),
				};
				if primary_namespace.is_empty()
					&& secondary_namespace.is_empty()
					&& key == VSS_SCHEMA_VERSION_KEY
				{
					continue;
				}
				keys.push((primary_namespace, secondary_namespace, key));
			}

			match response.next_page_token.filter(|t| !t.is_empty()) {
				Some(t) => page_token = Some(t),
				None => break,
			}
		}
		Ok(keys)
	}

	async fn execute_locked_write<
		F: Future<Output = Result<(), lightning::io::Error>>,
		FN: FnOnce() -> F,
	>(
		&self, inner_lock_ref: Arc<tokio::sync::Mutex<u64>>, locking_key: String, version: u64,
		callback: FN,
	) -> Result<(), lightning::io::Error> {
		let res = {
			let mut last_written_version = inner_lock_ref.lock().await;

			// Check if we already have a newer version written/removed. This is used in async contexts to realize eventual
			// consistency.
			let is_stale_version = version <= *last_written_version;

			// If the version is not stale, we execute the callback. Otherwise we can and must skip writing.
			if is_stale_version {
				Ok(())
			} else {
				callback().await.map(|_| {
					*last_written_version = version;
				})
			}
		};

		self.clean_locks(inner_lock_ref, locking_key);

		res
	}

	fn clean_locks(&self, inner_lock_ref: Arc<tokio::sync::Mutex<u64>>, locking_key: String) {
		// If there no arcs in use elsewhere, this means that there are no in-flight writes. We can remove the map entry
		// to prevent leaking memory. The outer lock is obtained first, to avoid a new arc being cloned after we've already
		// counted. Our own arc is dropped before counting, so two operations finishing at the same time can't each count
		// the other's arc and both keep the entry.
		let mut outer_lock = self.locks.lock().expect("lock");
		debug_assert!(Arc::strong_count(&inner_lock_ref) >= 2, "Unexpected VssStore strong count");
		drop(inner_lock_ref);

		if outer_lock.get(&locking_key).is_some_and(|lock| Arc::strong_count(lock) == 1) {
			outer_lock.remove(&locking_key);
		}
	}
}

fn derive_data_encryption_and_obfuscation_keys(vss_seed: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
	let hkdf = |initial_key_material: &[u8], salt: &[u8]| -> [u8; 32] {
		let mut engine = HmacEngine::<sha256::Hash>::new(salt);
		engine.input(initial_key_material);
		Hmac::from_engine(engine).to_byte_array()
	};

	let prk = hkdf(vss_seed, b"pseudo_random_key");
	let k1 = hkdf(&prk, b"data_encryption_key");
	let k2 = hkdf(&prk, &[&k1[..], b"obfuscation_key"].concat());
	(k1, k2)
}

fn retry_policy() -> CustomRetryPolicy {
	ExponentialBackoffRetryPolicy::new(Duration::from_millis(10))
		.with_max_attempts(100)
		.with_max_total_delay(Duration::from_secs(180))
		.with_max_jitter(Duration::from_millis(100))
		.skip_retry_on_error(Box::new(|e: &VssError| {
			matches!(
				e,
				VssError::NoSuchKeyError(..)
					| VssError::InvalidRequestError(..)
					| VssError::ConflictError(..)
					| VssError::VSSVersionMismatchError { .. }
			)
		}) as _)
}

async fn determine_and_write_schema_version(
	client: &VssClient<CustomRetryPolicy>, store_id: &String, data_encryption_key: [u8; 32],
	key_obfuscator: &KeyObfuscator, entropy_source: &RandomBytes,
) -> io::Result<VssSchemaVersion> {
	// Build the obfuscated `vss_schema_version` key.
	let obfuscated_prefix = key_obfuscator.obfuscate(&format! {"{}#{}", "", ""});
	let obfuscated_key = key_obfuscator.obfuscate(VSS_SCHEMA_VERSION_KEY);
	let store_key = format!("{}#{}", obfuscated_prefix, obfuscated_key);

	// Try to read the stored schema version.
	let request = GetObjectRequest { store_id: store_id.clone(), key: store_key.clone() };
	let resp = match client.get_object(&request).await {
		Ok(resp) => Some(resp),
		Err(VssError::NoSuchKeyError(..)) => {
			// The value is not set.
			None
		},
		Err(VssError::VSSVersionMismatchError { version_served, version_expected }) => {
			let msg = format!(
				"VSS version mismatch, expected: {version_expected}, got: {version_served:?}"
			);
			return Err(Error::new(ErrorKind::Other, msg));
		},
		Err(e) => {
			let msg = format!("Failed to read schema version: {}", e);
			return Err(Error::new(ErrorKind::Other, msg));
		},
	};

	if let Some(resp) = resp {
		// The schema version was present, so just decrypt the stored data.

		let value = resp.value.ok_or_else(|| {
			let msg = "Failed to read schema version: VSS response did not contain a value";
			Error::new(ErrorKind::Other, msg)
		})?;
		let storable = Storable::decode(&value.value[..]).map_err(|e| {
			let msg = format!("Failed to decode schema version: {}", e);
			Error::new(ErrorKind::Other, msg)
		})?;

		let storable_builder = StorableBuilder::new(VssEntropySource(entropy_source));
		// Schema version was added starting with V1, so if set at all, we use the key as `aad`
		let aad = store_key.as_bytes();
		let decrypted = storable_builder
			.deconstruct(storable, &data_encryption_key, aad)
			.map_err(|e| {
				let msg = format!("Failed to decode schema version: {}", e);
				Error::new(ErrorKind::Other, msg)
			})?
			.0;

		let schema_version: VssSchemaVersion = Readable::read(&mut &*decrypted).map_err(|e| {
			let msg = format!("Failed to decode schema version: {}", e);
			Error::new(ErrorKind::Other, msg)
		})?;
		Ok(schema_version)
	} else {
		// The schema version wasn't present, this either means we're running for the first time *or* it's V0 pre-migration (predating writing of the schema version).

		// Check if any `bdk_wallet` data was written by listing keys under the respective
		// (unobfuscated) prefix.
		const V0_BDK_WALLET_PREFIX: &str = "bdk_wallet#";
		let request = ListKeyVersionsRequest {
			store_id: store_id.clone(),
			key_prefix: Some(V0_BDK_WALLET_PREFIX.to_string()),
			page_token: None,
			page_size: None,
		};

		let response = client.list_key_versions(&request).await.map_err(|e| {
			let msg = format!("Failed to determine schema version: {}", e);
			Error::new(ErrorKind::Other, msg)
		})?;

		if let Some(wallet_key) = response.key_versions.first().map(|kv| kv.key.clone()) {
			// If the wallet data is present, it means we're not running for the first time.
			//
			// The key listing isn't authenticated, so we only trust it if the listed entry was
			// indeed written by us, i.e., decrypts with the empty `aad` used by V0. Otherwise we
			// abort rather than assuming V1, as that would hide the data of a damaged V0 store.
			let request = GetObjectRequest { store_id: store_id.clone(), key: wallet_key };
			let resp = client.get_object(&request).await.map_err(|e| {
				let msg = format!("Failed to verify schema version: {}", e);
				Error::new(ErrorKind::Other, msg)
			})?;

			let value = resp.value.ok_or_else(|| {
				let msg = "Failed to verify schema version: VSS response did not contain a value";
				Error::new(ErrorKind::Other, msg)
			})?;
			let storable = Storable::decode(&value.value[..]).map_err(|e| {
				let msg = format!("Failed to verify schema version: {}", e);
				Error::new(ErrorKind::Other, msg)
			})?;

			let storable_builder = StorableBuilder::new(VssEntropySource(entropy_source));
			storable_builder.deconstruct(storable, &data_encryption_key, &[]).map_err(|e| {
				let msg = format!("Failed to verify schema version: {}", e);
				Error::new(ErrorKind::Other, msg)
			})?;

			Ok(VssSchemaVersion::V0)
		} else {
			// We're running for the first time, write the schema version to save unnecessary IOps
			// on future startup.
			let schema_version = VssSchemaVersion::V1;
			let encoded_version = schema_version.encode();

			let storable_builder = StorableBuilder::new(VssEntropySource(entropy_source));
			let vss_version = -1;
			let aad = store_key.as_bytes();
			let storable =
				storable_builder.build(encoded_version, vss_version, &data_encryption_key, aad);

			let request = PutObjectRequest {
				store_id: store_id.clone(),
				global_version: None,
				transaction_items: vec![KeyValue {
					key: store_key,
					version: vss_version,
					value: storable.encode_to_vec(),
				}],
				delete_items: vec![],
			};

			client.put_object(&request).await.map_err(|e| {
				let msg = format!("Failed to write schema version: {}", e);
				Error::new(ErrorKind::Other, msg)
			})?;

			Ok(schema_version)
		}
	}
}

/// A thin wrapper bridging LDK's [`RandomBytes`] to the vss-client [`EntropySource`] trait.
struct VssEntropySource<'a>(&'a RandomBytes);

impl EntropySource for VssEntropySource<'_> {
	fn fill_bytes(&self, buffer: &mut [u8]) {
		let mut offset = 0;
		while offset < buffer.len() {
			let random = self.0.get_secure_random_bytes();
			let to_copy = (buffer.len() - offset).min(32);
			buffer[offset..offset + to_copy].copy_from_slice(&random[..to_copy]);
			offset += to_copy;
		}
	}
}

#[cfg(test)]
impl RefUnwindSafe for VssStore {}

/// An error that could arise during [`VssStore`] building.
#[derive(Debug, Clone, PartialEq)]
pub enum VssStoreBuildError {
	/// Key derivation failed
	KeyDerivationFailed,
	/// Store setup failed
	StoreSetupFailed,
}

impl fmt::Display for VssStoreBuildError {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match *self {
			Self::KeyDerivationFailed => write!(f, "Key derivation failed"),
			Self::StoreSetupFailed => write!(f, "Store setup failed"),
		}
	}
}

impl std::error::Error for VssStoreBuildError {}

/// A builder for a [`VssStore`] instance.
pub struct VssStoreBuilder {
	node_entropy: NodeEntropy,
	vss_url: String,
	store_id: String,
	network: Network,
}

impl VssStoreBuilder {
	/// Create a new [`VssStoreBuilder`].
	pub fn new(
		node_entropy: NodeEntropy, vss_url: String, store_id: String, network: Network,
	) -> Self {
		Self { node_entropy, vss_url, store_id, network }
	}

	/// Builds a [`VssStore`] with the simple signature-based authentication scheme.
	///
	/// `fixed_headers` are included as it is in all the requests made to VSS and LNURL auth
	/// server.
	///
	/// **Caution**: VSS support is in **alpha** and is considered experimental. Using VSS (or any
	/// remote persistence) may cause LDK to panic if persistence failures are unrecoverable, i.e.,
	/// if they remain unresolved after internal retries are exhausted.
	///
	/// [VSS]: https://github.com/lightningdevkit/vss-server/blob/main/README.md
	/// [LNURL-auth]: https://github.com/lnurl/luds/blob/luds/04.md
	pub fn build_with_sigs_auth(
		&self, fixed_headers: HashMap<String, String>,
	) -> Result<VssStore, VssStoreBuildError> {
		let secp_ctx = Secp256k1::new();
		let seed_bytes = self.node_entropy.to_seed_bytes();
		let vss_xprv = Xpriv::new_master(self.network, &seed_bytes)
			.map_err(|_| VssStoreBuildError::KeyDerivationFailed)
			.and_then(|master| {
				master
					.derive_priv(
						&secp_ctx,
						&[ChildNumber::Hardened { index: VSS_HARDENED_CHILD_INDEX }],
					)
					.map_err(|_| VssStoreBuildError::KeyDerivationFailed)
			})?;

		let sigs_auth_xprv = vss_xprv
			.derive_priv(
				&secp_ctx,
				&[ChildNumber::Hardened { index: VSS_SIGS_AUTH_HARDENED_CHILD_INDEX }],
			)
			.map_err(|_| VssStoreBuildError::KeyDerivationFailed)?;

		let auth_provider = SigsAuthProvider::new(sigs_auth_xprv.private_key, fixed_headers);
		self.build_with_header_provider(Arc::new(auth_provider))
	}

	/// Builds a [`VssStore`] with [LNURL-auth] based authentication scheme as default method for
	/// authentication/authorization.
	///
	/// The LNURL challenge will be retrieved by making a request to the given
	/// `lnurl_auth_server_url`. The returned JWT token in response to the signed LNURL request,
	/// will be used for authentication/authorization of all the requests made to VSS.
	///
	/// `fixed_headers` are included as it is in all the requests made to VSS and LNURL auth
	/// server.
	///
	/// **Caution**: VSS support is in **alpha** and is considered experimental. Using VSS (or any
	/// remote persistence) may cause LDK to panic if persistence failures are unrecoverable, i.e.,
	/// if they remain unresolved after internal retries are exhausted.
	///
	/// [VSS]: https://github.com/lightningdevkit/vss-server/blob/main/README.md
	/// [LNURL-auth]: https://github.com/lnurl/luds/blob/luds/04.md
	pub fn build_with_lnurl(
		&self, lnurl_auth_server_url: String, fixed_headers: HashMap<String, String>,
	) -> Result<VssStore, VssStoreBuildError> {
		let secp_ctx = Secp256k1::new();
		let seed_bytes = self.node_entropy.to_seed_bytes();
		let vss_xprv = Xpriv::new_master(self.network, &seed_bytes)
			.map_err(|_| VssStoreBuildError::KeyDerivationFailed)
			.and_then(|master| {
				master
					.derive_priv(
						&secp_ctx,
						&[ChildNumber::Hardened { index: VSS_HARDENED_CHILD_INDEX }],
					)
					.map_err(|_| VssStoreBuildError::KeyDerivationFailed)
			})?;

		let lnurl_auth_xprv = vss_xprv
			.derive_priv(
				&secp_ctx,
				&[ChildNumber::Hardened { index: LNURL_AUTH_HARDENED_CHILD_INDEX }],
			)
			.map_err(|_| VssStoreBuildError::KeyDerivationFailed)?;

		let lnurl_auth_jwt_provider =
			LnurlAuthToJwtProvider::new(lnurl_auth_xprv, lnurl_auth_server_url, fixed_headers);

		let header_provider = Arc::new(lnurl_auth_jwt_provider);

		self.build_with_header_provider(header_provider)
	}

	/// Builds a [`VssStore`] with [`FixedHeaders`] as default method for
	/// authentication/authorization.
	///
	/// Given `fixed_headers` are included as it is in all the requests made to VSS.
	///
	/// **Caution**: VSS support is in **alpha** and is considered experimental. Using VSS (or any
	/// remote persistence) may cause LDK to panic if persistence failures are unrecoverable, i.e.,
	/// if they remain unresolved after internal retries are exhausted.
	///
	/// [VSS]: https://github.com/lightningdevkit/vss-server/blob/main/README.md
	pub fn build_with_fixed_headers(
		&self, fixed_headers: HashMap<String, String>,
	) -> Result<VssStore, VssStoreBuildError> {
		let header_provider = Arc::new(FixedHeaders::new(fixed_headers));
		self.build_with_header_provider(header_provider)
	}

	/// Builds a [`VssStore`] with [`VssHeaderProvider`].
	///
	/// Any headers provided by `header_provider` will be attached to every request made to VSS.
	///
	/// **Caution**: VSS support is in **alpha** and is considered experimental.
	/// Using VSS (or any remote persistence) may cause LDK to panic if persistence failures are
	/// unrecoverable, i.e., if they remain unresolved after internal retries are exhausted.
	///
	/// [VSS]: https://github.com/lightningdevkit/vss-server/blob/main/README.md
	pub fn build_with_header_provider(
		&self, header_provider: Arc<dyn VssHeaderProvider>,
	) -> Result<VssStore, VssStoreBuildError> {
		let seed_bytes = self.node_entropy.to_seed_bytes();
		let vss_xprv = Xpriv::new_master(self.network, &seed_bytes)
			.map_err(|_| VssStoreBuildError::KeyDerivationFailed)
			.and_then(|master| {
				master
					.derive_priv(
						&Secp256k1::new(),
						&[ChildNumber::Hardened { index: VSS_HARDENED_CHILD_INDEX }],
					)
					.map_err(|_| VssStoreBuildError::KeyDerivationFailed)
			})?;

		let vss_seed_bytes: [u8; 32] = vss_xprv.private_key.secret_bytes();

		let vss_store = VssStore::new(
			self.vss_url.clone(),
			self.store_id.clone(),
			vss_seed_bytes,
			header_provider,
		)
		.map_err(|_| VssStoreBuildError::StoreSetupFailed)?;

		Ok(vss_store)
	}
}

#[cfg(test)]
mod nonce_tests {
	use std::io::{Read, Write};
	use std::net::{TcpListener, TcpStream};

	use vss_client::types::{ErrorCode, ErrorResponse, ListKeyVersionsResponse, PutObjectResponse};

	use super::*;

	pub(super) fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
		let mut request = Vec::new();
		let header_end = loop {
			let mut buffer = [0; 1024];
			let bytes_read = stream.read(&mut buffer).unwrap();
			assert!(bytes_read > 0, "HTTP request ended before its headers");
			request.extend_from_slice(&buffer[..bytes_read]);
			if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
				break header_end + 4;
			}
		};

		let headers = std::str::from_utf8(&request[..header_end]).unwrap();
		let path = headers.split_whitespace().nth(1).unwrap().to_string();
		let content_length = headers
			.lines()
			.filter_map(|line| line.split_once(':'))
			.find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
			.map(|(_, value)| value.trim().parse::<usize>().unwrap())
			.unwrap_or(0);
		while request.len() < header_end + content_length {
			let mut buffer = [0; 1024];
			let bytes_read = stream.read(&mut buffer).unwrap();
			assert!(bytes_read > 0, "HTTP request ended before its body");
			request.extend_from_slice(&buffer[..bytes_read]);
		}

		(path, request[header_end..header_end + content_length].to_vec())
	}

	pub(super) fn write_response(stream: &mut TcpStream, status: &str, body: Vec<u8>) {
		let headers = format!(
			"HTTP/1.1 {status}\r\ncontent-length: {}\r\nvss-protocol-version: 0\r\nconnection: close\r\n\r\n",
			body.len()
		);
		stream.write_all(headers.as_bytes()).unwrap();
		stream.write_all(&body).unwrap();
	}

	fn serve_empty_vss(listener: TcpListener) -> Vec<PutObjectRequest> {
		let mut put_requests = Vec::new();
		while put_requests.len() < 2 {
			let (mut stream, _) = listener.accept().unwrap();
			let (path, body) = read_request(&mut stream);
			match path.as_str() {
				"/getObject" => {
					let response = ErrorResponse {
						error_code: ErrorCode::NoSuchKeyException.into(),
						message: "missing".to_string(),
					};
					write_response(&mut stream, "404 Not Found", response.encode_to_vec());
				},
				"/listKeyVersions" => write_response(
					&mut stream,
					"200 OK",
					ListKeyVersionsResponse::default().encode_to_vec(),
				),
				"/putObjects" => {
					put_requests.push(PutObjectRequest::decode(&body[..]).unwrap());
					write_response(
						&mut stream,
						"200 OK",
						PutObjectResponse::default().encode_to_vec(),
					);
				},
				_ => panic!("unexpected VSS endpoint: {path}"),
			}
		}
		put_requests
	}

	fn nonce(request: &PutObjectRequest) -> Vec<u8> {
		let storable = Storable::decode(&request.transaction_items[0].value[..]).unwrap();
		storable.encryption_metadata.unwrap().nonce
	}

	#[tokio::test]
	async fn schema_and_main_writes_use_unique_nonces() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let base_url = format!("http://{}", listener.local_addr().unwrap());
		let server = std::thread::spawn(move || serve_empty_vss(listener));

		let store = VssStore::new(
			base_url,
			"store".to_string(),
			[42; 32],
			Arc::new(FixedHeaders::new(HashMap::new())),
		)
		.unwrap();
		KVStore::write(&store, "namespace", "", "key", vec![42]).await.unwrap();

		let put_requests = server.join().unwrap();
		assert_ne!(
			nonce(&put_requests[0]),
			nonce(&put_requests[1]),
			"schema setup and the first store write reused an encryption nonce"
		);
	}
}

#[cfg(test)]
mod schema_version_tests {
	use std::net::TcpListener;

	use vss_client::types::{
		ErrorCode, ErrorResponse, GetObjectResponse, ListKeyVersionsResponse, PutObjectResponse,
	};

	use super::nonce_tests::{read_request, write_response};
	use super::*;

	const VSS_SEED: [u8; 32] = [42; 32];
	const V0_WALLET_KEY: &str = "bdk_wallet##descriptor";

	// Serves a store that lacks the schema version key and lists a single V0-style wallet key,
	// for which it returns `wallet_value`, if any.
	fn serve_v0_wallet_entry(listener: TcpListener, wallet_value: Option<Vec<u8>>) {
		loop {
			let (mut stream, _) = listener.accept().unwrap();
			let (path, body) = read_request(&mut stream);
			match path.as_str() {
				"/getObject" => {
					let request = GetObjectRequest::decode(&body[..]).unwrap();
					match wallet_value.clone().filter(|_| request.key == V0_WALLET_KEY) {
						Some(value) => {
							let response = GetObjectResponse {
								value: Some(KeyValue { key: request.key, version: 0, value }),
							};
							write_response(&mut stream, "200 OK", response.encode_to_vec());
						},
						None => {
							let response = ErrorResponse {
								error_code: ErrorCode::NoSuchKeyException.into(),
								message: "missing".to_string(),
							};
							write_response(&mut stream, "404 Not Found", response.encode_to_vec());
						},
					}
				},
				"/listKeyVersions" => {
					let response = ListKeyVersionsResponse {
						key_versions: vec![KeyValue {
							key: V0_WALLET_KEY.to_string(),
							version: 0,
							value: Vec::new(),
						}],
						..Default::default()
					};
					write_response(&mut stream, "200 OK", response.encode_to_vec());
				},
				"/putObjects" => write_response(
					&mut stream,
					"200 OK",
					PutObjectResponse::default().encode_to_vec(),
				),
				_ => panic!("unexpected VSS endpoint: {path}"),
			}
		}
	}

	fn build_store(wallet_value: Option<Vec<u8>>) -> io::Result<VssStore> {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let base_url = format!("http://{}", listener.local_addr().unwrap());
		std::thread::spawn(move || serve_v0_wallet_entry(listener, wallet_value));

		VssStore::new(
			base_url,
			"store".to_string(),
			VSS_SEED,
			Arc::new(FixedHeaders::new(HashMap::new())),
		)
	}

	fn encrypted_value(data_encryption_key: &[u8; 32], aad: &[u8]) -> Vec<u8> {
		let entropy_source = RandomBytes::new([1; 32]);
		StorableBuilder::new(VssEntropySource(&entropy_source))
			.build(vec![42], 0, data_encryption_key, aad)
			.encode_to_vec()
	}

	#[tokio::test]
	async fn authentic_v0_wallet_data_selects_v0() {
		let (data_encryption_key, _) = derive_data_encryption_and_obfuscation_keys(&VSS_SEED);
		let store = build_store(Some(encrypted_value(&data_encryption_key, &[]))).unwrap();
		assert_eq!(store.inner.schema_version, VssSchemaVersion::V0);
	}

	#[tokio::test]
	async fn unauthenticated_v0_wallet_data_fails_setup() {
		let (data_encryption_key, _) = derive_data_encryption_and_obfuscation_keys(&VSS_SEED);
		let cases = [
			("value encrypted under a foreign key", Some(encrypted_value(&[43; 32], &[]))),
			(
				"value encrypted with a non-empty aad",
				Some(encrypted_value(&data_encryption_key, V0_WALLET_KEY.as_bytes())),
			),
			("garbage value", Some(vec![0xff; 64])),
			("listed key without a value", None),
		];
		for (description, wallet_value) in cases {
			assert!(
				build_store(wallet_value).is_err(),
				"store setup accepted a listed wallet key with a {description}"
			);
		}
	}
}

#[cfg(test)]
#[cfg(vss_test)]
mod tests {
	use std::collections::HashMap;

	use rand::distr::Alphanumeric;
	use rand::{rng, Rng, RngCore};

	use super::*;
	use crate::io::test_utils::do_read_write_remove_list_persist;

	fn build_vss_store() -> VssStore {
		let vss_base_url = std::env::var("TEST_VSS_BASE_URL").unwrap();
		let mut rng = rng();
		let rand_store_id: String = (0..7).map(|_| rng.sample(Alphanumeric) as char).collect();
		let mut node_seed = [0u8; 64];
		rng.fill_bytes(&mut node_seed);
		let entropy = NodeEntropy::from_seed_bytes(node_seed);
		VssStoreBuilder::new(entropy, vss_base_url, rand_store_id, Network::Testnet)
			.build_with_sigs_auth(HashMap::new())
			.unwrap()
	}

	#[tokio::test]
	async fn vss_read_write_remove_list_persist() {
		let vss_store = build_vss_store();
		do_read_write_remove_list_persist(&vss_store).await;
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn vss_read_write_remove_list_persist_in_runtime_context() {
		let vss_store = build_vss_store();
		do_read_write_remove_list_persist(&vss_store).await;
		drop(vss_store)
	}

	#[tokio::test]
	async fn vss_list_all_keys() {
		let store = build_vss_store();

		KVStore::write(&store, "ns_a", "sub_a", "key_a", vec![1u8]).await.unwrap();
		KVStore::write(&store, "ns_a", "sub_b", "key_b", vec![2u8]).await.unwrap();
		KVStore::write(&store, "ns_b", "", "key_c", vec![3u8]).await.unwrap();

		let mut keys = MigratableKVStore::list_all_keys(&store).await.unwrap();
		keys.sort();

		assert_eq!(
			keys,
			vec![
				("ns_a".to_string(), "sub_a".to_string(), "key_a".to_string()),
				("ns_a".to_string(), "sub_b".to_string(), "key_b".to_string()),
				("ns_b".to_string(), "".to_string(), "key_c".to_string()),
			]
		);
	}

	#[tokio::test]
	async fn vss_paginated_listing() {
		let store = build_vss_store();
		let ns = "test_paginated";
		let sub = "listing";
		let num_entries = 5;

		for i in 0..num_entries {
			let key = format!("key_{:04}", i);
			let data = vec![i as u8; 32];
			KVStore::write(&store, ns, sub, &key, data).await.unwrap();
		}

		let mut all_keys = Vec::new();
		let mut page_token = None;

		loop {
			let response =
				PaginatedKVStore::list_paginated(&store, ns, sub, page_token).await.unwrap();
			all_keys.extend(response.keys);
			match response.next_page_token {
				Some(token) => page_token = Some(token),
				_ => break,
			}
		}

		assert_eq!(all_keys.len(), num_entries);

		// Verify no duplicates
		let mut unique = all_keys.clone();
		unique.sort();
		unique.dedup();
		assert_eq!(unique.len(), num_entries);
	}

	#[tokio::test]
	async fn vss_paginated_empty_namespace() {
		let store = build_vss_store();
		let response =
			PaginatedKVStore::list_paginated(&store, "nonexistent", "ns", None).await.unwrap();
		assert!(response.keys.is_empty());
		assert!(response.next_page_token.is_none());
	}

	#[tokio::test]
	async fn vss_paginated_removal() {
		let store = build_vss_store();
		let ns = "test_paginated";
		let sub = "removal";

		KVStore::write(&store, ns, sub, "a", vec![1u8; 8]).await.unwrap();
		KVStore::write(&store, ns, sub, "b", vec![2u8; 8]).await.unwrap();
		KVStore::write(&store, ns, sub, "c", vec![3u8; 8]).await.unwrap();

		KVStore::remove(&store, ns, sub, "b", false).await.unwrap();

		let response = PaginatedKVStore::list_paginated(&store, ns, sub, None).await.unwrap();
		assert_eq!(response.keys.len(), 2);
		assert!(response.keys.contains(&"a".to_string()));
		assert!(!response.keys.contains(&"b".to_string()));
		assert!(response.keys.contains(&"c".to_string()));
	}

	#[tokio::test]
	async fn vss_paginated_namespace_isolation() {
		let store = build_vss_store();

		KVStore::write(&store, "ns_a", "sub", "key_1", vec![1u8; 8]).await.unwrap();
		KVStore::write(&store, "ns_a", "sub", "key_2", vec![2u8; 8]).await.unwrap();
		KVStore::write(&store, "ns_b", "sub", "key_3", vec![3u8; 8]).await.unwrap();

		let response = PaginatedKVStore::list_paginated(&store, "ns_a", "sub", None).await.unwrap();
		assert_eq!(response.keys.len(), 2);
		assert!(response.keys.contains(&"key_1".to_string()));
		assert!(response.keys.contains(&"key_2".to_string()));

		let response = PaginatedKVStore::list_paginated(&store, "ns_b", "sub", None).await.unwrap();
		assert_eq!(response.keys.len(), 1);
		assert!(response.keys.contains(&"key_3".to_string()));
	}

	#[tokio::test]
	async fn vss_reclaims_lock_after_overlapping_cleanups() {
		let store = build_vss_store();
		let locking_key = store.build_locking_key("namespace", "", "key");

		// Two overlapping operations on the same key reach their final cleanup while both still hold
		// a reference. The first cleanup must keep the entry for the second, which must remove it.
		let (first_lock_ref, _) = store.get_new_version_and_lock_ref(locking_key.clone());
		let (second_lock_ref, _) = store.get_new_version_and_lock_ref(locking_key.clone());
		store.inner.clean_locks(first_lock_ref, locking_key.clone());
		assert!(store.inner.locks.lock().unwrap().contains_key(&locking_key));
		store.inner.clean_locks(second_lock_ref, locking_key);
		assert!(store.inner.locks.lock().unwrap().is_empty());
	}
}
