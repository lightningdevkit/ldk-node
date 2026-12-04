// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Objects related to [`SqliteStore`] live here.
use std::collections::HashMap;
#[cfg(test)]
use std::fs;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use lightning::io;
use lightning::util::persist::{
	KVStore, MigratableKVStore, PageToken, PaginatedKVStore, PaginatedListResponse,
};
use lightning_types::string::PrintableString;
use sqlite_thin::{named_params, Connection};

use crate::io::utils::{check_namespace_key_validity, create_dir_all_private};
use crate::runtime::StoreRuntime;

mod migrations;

/// LDK Node's database file name.
pub const SQLITE_DB_FILE_NAME: &str = "ldk_node_data.sqlite";
/// LDK Node's table in which we store all data.
pub const KV_TABLE_NAME: &str = "ldk_node_data";

/// The default database file name.
pub const DEFAULT_SQLITE_DB_FILE_NAME: &str = "ldk_data.sqlite";

/// The default table in which we store all data.
pub const DEFAULT_KV_TABLE_NAME: &str = "ldk_data";

// The current SQLite `user_version`, which we can use if we'd ever need to do a schema migration.
const SCHEMA_USER_VERSION: u16 = 3;

// The number of entries returned per page in paginated list operations.
const PAGE_SIZE: usize = 50;

/// A [`KVStore`] implementation that writes to and reads from an [SQLite] database.
///
/// [SQLite]: https://sqlite.org
pub struct SqliteStore {
	inner: Arc<SqliteStoreInner>,
	// Drive I/O independently of synchronous callers that can exhaust their blocking pool.
	internal_runtime: Arc<StoreRuntime>,

	// Version counter to ensure that writes are applied in the correct order. It is assumed that read and list
	// operations aren't sensitive to the order of execution.
	next_write_version: AtomicU64,
}

impl SqliteStore {
	/// Constructs a new [`SqliteStore`].
	///
	/// If not already existing, a new SQLite database will be created in the given `data_dir` under the
	/// given `db_file_name` (or the default to [`DEFAULT_SQLITE_DB_FILE_NAME`] if set to `None`).
	///
	/// SQLite's `:memory:` database name and `file:` URI filenames are not supported.
	///
	/// Similarly, the given `kv_table_name` will be used or default to [`DEFAULT_KV_TABLE_NAME`].
	pub fn new(
		data_dir: PathBuf, db_file_name: Option<String>, kv_table_name: Option<String>,
	) -> io::Result<Self> {
		let inner = Arc::new(SqliteStoreInner::new(data_dir, db_file_name, kv_table_name)?);
		let internal_runtime = Arc::new(StoreRuntime::new("ldk-node-sqlite-runtime", 2, "SQLite")?);

		let next_write_version = AtomicU64::new(1);
		Ok(Self { inner, internal_runtime, next_write_version })
	}

	fn build_locking_key(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> String {
		format!("{}#{}#{}", primary_namespace, secondary_namespace, key)
	}

	fn get_new_version_and_lock_ref(&self, locking_key: String) -> (Arc<Mutex<u64>>, u64) {
		let version = self.next_write_version.fetch_add(1, Ordering::Relaxed);
		if version == u64::MAX {
			panic!("SqliteStore version counter overflowed");
		}

		// Get a reference to the inner lock. We do this early so that the arc can double as an in-flight counter for
		// cleaning up unused locks.
		let inner_lock_ref = self.inner.get_inner_lock_ref(locking_key);

		(inner_lock_ref, version)
	}

	/// Returns the data directory.
	pub fn get_data_dir(&self) -> PathBuf {
		self.inner.data_dir.clone()
	}
}

impl KVStore for SqliteStore {
	fn read(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let key = key.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = Arc::clone(&self.internal_runtime);
		let fut = runtime.handle().spawn_blocking(move || {
			inner.read_internal(&primary_namespace, &secondary_namespace, &key)
		});
		async move {
			let _runtime = runtime;
			fut.await.unwrap_or_else(|e| {
				let msg = format!("Failed to IO operation due join error: {}", e);
				Err(io::Error::new(io::ErrorKind::Other, msg))
			})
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
		let runtime = Arc::clone(&self.internal_runtime);
		let fut = runtime.handle().spawn_blocking(move || {
			inner.write_internal(
				inner_lock_ref,
				locking_key,
				version,
				&primary_namespace,
				&secondary_namespace,
				&key,
				buf,
			)
		});
		async move {
			let _runtime = runtime;
			fut.await.unwrap_or_else(|e| {
				let msg = format!("Failed to IO operation due join error: {}", e);
				Err(io::Error::new(io::ErrorKind::Other, msg))
			})
		}
	}

	fn remove(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, _lazy: bool,
	) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
		let locking_key = self.build_locking_key(primary_namespace, secondary_namespace, key);
		let (inner_lock_ref, version) = self.get_new_version_and_lock_ref(locking_key.clone());
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let key = key.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = Arc::clone(&self.internal_runtime);
		let fut = runtime.handle().spawn_blocking(move || {
			inner.remove_internal(
				inner_lock_ref,
				locking_key,
				version,
				&primary_namespace,
				&secondary_namespace,
				&key,
			)
		});
		async move {
			let _runtime = runtime;
			fut.await.unwrap_or_else(|e| {
				let msg = format!("Failed to IO operation due join error: {}", e);
				Err(io::Error::new(io::ErrorKind::Other, msg))
			})
		}
	}

	fn list(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = Arc::clone(&self.internal_runtime);
		let fut = runtime
			.handle()
			.spawn_blocking(move || inner.list_internal(&primary_namespace, &secondary_namespace));
		async move {
			let _runtime = runtime;
			fut.await.unwrap_or_else(|e| {
				let msg = format!("Failed to IO operation due join error: {}", e);
				Err(io::Error::new(io::ErrorKind::Other, msg))
			})
		}
	}
}

impl PaginatedKVStore for SqliteStore {
	fn list_paginated(
		&self, primary_namespace: &str, secondary_namespace: &str, page_token: Option<PageToken>,
	) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send {
		let primary_namespace = primary_namespace.to_string();
		let secondary_namespace = secondary_namespace.to_string();
		let inner = Arc::clone(&self.inner);
		let runtime = Arc::clone(&self.internal_runtime);
		let fut = runtime.handle().spawn_blocking(move || {
			inner.list_paginated_internal(&primary_namespace, &secondary_namespace, page_token)
		});
		async move {
			let _runtime = runtime;
			fut.await.unwrap_or_else(|e| {
				let msg = format!("Failed to IO operation due join error: {}", e);
				Err(io::Error::new(io::ErrorKind::Other, msg))
			})
		}
	}
}

impl MigratableKVStore for SqliteStore {
	fn list_all_keys(
		&self,
	) -> impl Future<Output = Result<Vec<(String, String, String)>, io::Error>> + 'static + Send
	{
		let inner = Arc::clone(&self.inner);
		let runtime = Arc::clone(&self.internal_runtime);
		let fut = runtime.handle().spawn_blocking(move || inner.list_all_keys_internal());
		async move {
			let _runtime = runtime;
			fut.await.unwrap_or_else(|e| {
				let msg = format!("Failed to IO operation due join error: {}", e);
				Err(io::Error::new(io::ErrorKind::Other, msg))
			})
		}
	}
}

struct SqliteStoreInner {
	connection: Arc<Mutex<Connection>>,
	data_dir: PathBuf,
	kv_table_name: String,
	write_version_locks: Mutex<HashMap<String, Arc<Mutex<u64>>>>,
	next_sort_order: AtomicI64,
}

impl SqliteStoreInner {
	fn new(
		data_dir: PathBuf, db_file_name: Option<String>, kv_table_name: Option<String>,
	) -> io::Result<Self> {
		let db_file_name = db_file_name.unwrap_or(DEFAULT_SQLITE_DB_FILE_NAME.to_string());
		let mut db_file_path = data_dir.clone();
		db_file_path.push(&db_file_name);
		if db_file_name == ":memory:"
			|| db_file_name.starts_with("file:")
			|| db_file_path.to_string_lossy().starts_with("file:")
		{
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				"SQLite :memory: and file: database names are not supported",
			));
		}
		let kv_table_name = kv_table_name.unwrap_or(DEFAULT_KV_TABLE_NAME.to_string());

		create_dir_all_private(&data_dir).map_err(|e| {
			let msg = format!(
				"Failed to create database destination directory {}: {}",
				data_dir.display(),
				e
			);
			io::Error::new(io::ErrorKind::Other, msg)
		})?;
		#[cfg(unix)]
		match OpenOptions::new().create_new(true).write(true).mode(0o600).open(&db_file_path) {
			Ok(_) => {},
			Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {},
			Err(e) => {
				let msg =
					format!("Failed to create database file {}: {}", db_file_path.display(), e);
				return Err(io::Error::new(io::ErrorKind::Other, msg));
			},
		}

		let mut connection = Connection::open(db_file_path.clone()).map_err(|e| {
			let msg =
				format!("Failed to open/create database file {}: {}", db_file_path.display(), e);
			io::Error::new(io::ErrorKind::Other, msg)
		})?;

		let sql = format!("SELECT user_version FROM pragma_user_version");
		let version_res: u16 = connection.query_row(&sql, [], |row| row.get(0)).map_err(|e| {
			let msg = format!("Failed to read PRAGMA user_version: {}", e);
			io::Error::new(io::ErrorKind::Other, msg)
		})?;

		if version_res == 0 {
			// New database, set our SCHEMA_USER_VERSION and continue
			connection.pragma_update(None, "user_version", SCHEMA_USER_VERSION).map_err(|e| {
				let msg = format!("Failed to set PRAGMA user_version: {}", e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?;
		} else if version_res < SCHEMA_USER_VERSION {
			migrations::migrate_schema(
				&mut connection,
				&kv_table_name,
				version_res,
				SCHEMA_USER_VERSION,
			)?;
		} else if version_res > SCHEMA_USER_VERSION {
			let msg = format!(
				"Failed to open database: incompatible schema version {}. Expected: {}",
				version_res, SCHEMA_USER_VERSION
			);
			return Err(io::Error::new(io::ErrorKind::Other, msg));
		}

		let sql = format!(
			"CREATE TABLE IF NOT EXISTS {} (
			primary_namespace TEXT NOT NULL,
			secondary_namespace TEXT DEFAULT \"\" NOT NULL,
			key TEXT NOT NULL CHECK (key <> ''),
			value BLOB,
			sort_order INTEGER NOT NULL DEFAULT 0,
			PRIMARY KEY ( primary_namespace, secondary_namespace, key )
			);",
			kv_table_name
		);

		connection.execute(&sql, []).map_err(|e| {
			let msg = format!("Failed to create table {}: {}", kv_table_name, e);
			io::Error::new(io::ErrorKind::Other, msg)
		})?;

		// Create composite index for paginated listing (IF NOT EXISTS for idempotency)
		let sql = format!(
			"CREATE INDEX IF NOT EXISTS idx_{}_paginated ON {} (primary_namespace, secondary_namespace, sort_order DESC, key ASC)",
			kv_table_name, kv_table_name
		);

		connection.execute(&sql, []).map_err(|e| {
			let msg = format!("Failed to create index on table {}: {}", kv_table_name, e);
			io::Error::new(io::ErrorKind::Other, msg)
		})?;

		let max_sort_order: i64 = connection
			.query_row(
				&format!("SELECT COALESCE(MAX(sort_order), 0) FROM {}", kv_table_name),
				[],
				|row| row.get(0),
			)
			.map_err(|e| {
				let msg = format!("Failed to read max sort_order from {}: {}", kv_table_name, e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?;
		let next_sort_order = AtomicI64::new(max_sort_order + 1);

		let connection = Arc::new(Mutex::new(connection));
		let write_version_locks = Mutex::new(HashMap::new());
		Ok(Self { connection, data_dir, kv_table_name, write_version_locks, next_sort_order })
	}

	fn get_inner_lock_ref(&self, locking_key: String) -> Arc<Mutex<u64>> {
		let mut outer_lock = self.write_version_locks.lock().expect("lock");
		Arc::clone(&outer_lock.entry(locking_key).or_default())
	}

	fn read_internal(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> io::Result<Vec<u8>> {
		check_namespace_key_validity(primary_namespace, secondary_namespace, Some(key), "read")?;

		let locked_conn = self.connection.lock().expect("lock");
		let sql =
			format!("SELECT value FROM {} WHERE primary_namespace=:primary_namespace AND secondary_namespace=:secondary_namespace AND key=:key;",
			self.kv_table_name);

		let mut stmt = locked_conn.prepare_cached(&sql).map_err(|e| {
			let msg = format!("Failed to prepare statement: {}", e);
			io::Error::new(io::ErrorKind::Other, msg)
		})?;

		let res = stmt
			.query_row(
				named_params! {
					":primary_namespace": primary_namespace,
					":secondary_namespace": secondary_namespace,
					":key": key,
				},
				|row| row.get(0),
			)
			.map_err(|e| match e {
				sqlite_thin::Error::QueryReturnedNoRows => {
					let msg = format!(
						"Failed to read as key could not be found: {}/{}/{}",
						PrintableString(primary_namespace),
						PrintableString(secondary_namespace),
						PrintableString(key)
					);
					io::Error::new(io::ErrorKind::NotFound, msg)
				},
				e => {
					let msg = format!(
						"Failed to read from key {}/{}/{}: {}",
						PrintableString(primary_namespace),
						PrintableString(secondary_namespace),
						PrintableString(key),
						e
					);
					io::Error::new(io::ErrorKind::Other, msg)
				},
			})?;
		Ok(res)
	}

	fn write_internal(
		&self, inner_lock_ref: Arc<Mutex<u64>>, locking_key: String, version: u64,
		primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
	) -> io::Result<()> {
		if let Err(e) =
			check_namespace_key_validity(primary_namespace, secondary_namespace, Some(key), "write")
		{
			self.clean_locks(inner_lock_ref, locking_key);
			return Err(e.into());
		}

		self.execute_locked_write(inner_lock_ref, locking_key, version, || {
			let locked_conn = self.connection.lock().expect("lock");

			let sort_order = self.next_sort_order.fetch_add(1, Ordering::Relaxed);

			let sql = format!(
				"INSERT INTO {} (primary_namespace, secondary_namespace, key, value, sort_order) \
				 VALUES (:primary_namespace, :secondary_namespace, :key, :value, :sort_order) \
				 ON CONFLICT(primary_namespace, secondary_namespace, key) DO UPDATE SET value = excluded.value;",
				self.kv_table_name
			);

			let mut stmt = locked_conn.prepare_cached(&sql).map_err(|e| {
				let msg = format!("Failed to prepare statement: {}", e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?;

			stmt.execute(named_params! {
				":primary_namespace": primary_namespace,
				":secondary_namespace": secondary_namespace,
				":key": key,
				":value": buf,
				":sort_order": sort_order,
			})
			.map(|_| ())
			.map_err(|e| {
				let msg = format!(
					"Failed to write to key {}/{}/{}: {}",
					PrintableString(primary_namespace),
					PrintableString(secondary_namespace),
					PrintableString(key),
					e
				);
				io::Error::new(io::ErrorKind::Other, msg)
			})
		})
	}

	fn remove_internal(
		&self, inner_lock_ref: Arc<Mutex<u64>>, locking_key: String, version: u64,
		primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> io::Result<()> {
		if let Err(e) = check_namespace_key_validity(
			primary_namespace,
			secondary_namespace,
			Some(key),
			"remove",
		) {
			self.clean_locks(inner_lock_ref, locking_key);
			return Err(e.into());
		}

		self.execute_locked_write(inner_lock_ref, locking_key, version, || {
			let locked_conn = self.connection.lock().expect("lock");

			let sql = format!("DELETE FROM {} WHERE primary_namespace=:primary_namespace AND secondary_namespace=:secondary_namespace AND key=:key;", self.kv_table_name);

			let mut stmt = locked_conn.prepare_cached(&sql).map_err(|e| {
				let msg = format!("Failed to prepare statement: {}", e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?;

			stmt.execute(named_params! {
				":primary_namespace": primary_namespace,
				":secondary_namespace": secondary_namespace,
				":key": key,
			})
			.map_err(|e| {
				let msg = format!(
					"Failed to delete key {}/{}/{}: {}",
					PrintableString(primary_namespace),
					PrintableString(secondary_namespace),
					PrintableString(key),
					e
				);
				io::Error::new(io::ErrorKind::Other, msg)
			})?;
			Ok(())
		})
	}

	fn list_internal(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> io::Result<Vec<String>> {
		check_namespace_key_validity(primary_namespace, secondary_namespace, None, "list")?;

		let locked_conn = self.connection.lock().expect("lock");

		let sql = format!(
			"SELECT key FROM {} WHERE primary_namespace=:primary_namespace AND secondary_namespace=:secondary_namespace",
			self.kv_table_name
		);
		let mut stmt = locked_conn.prepare_cached(&sql).map_err(|e| {
			let msg = format!("Failed to prepare statement: {}", e);
			io::Error::new(io::ErrorKind::Other, msg)
		})?;

		let mut keys = Vec::new();

		let rows_iter = stmt
			.query_map(
				named_params! {
						":primary_namespace": primary_namespace,
						":secondary_namespace": secondary_namespace,
				},
				|row| row.get(0),
			)
			.map_err(|e| {
				let msg = format!("Failed to retrieve queried rows: {}", e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?;

		for k in rows_iter {
			keys.push(k.map_err(|e| {
				let msg = format!("Failed to retrieve queried rows: {}", e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?);
		}

		Ok(keys)
	}

	fn list_all_keys_internal(&self) -> io::Result<Vec<(String, String, String)>> {
		let locked_conn = self.connection.lock().expect("lock");

		let sql = format!(
			"SELECT primary_namespace, secondary_namespace, key FROM {}",
			self.kv_table_name
		);
		let count_sql = format!("SELECT COUNT(*) FROM {}", self.kv_table_name);
		let count = locked_conn
			.query_row(&count_sql, [], |row| {
				let count: i64 = row.get(0)?;
				usize::try_from(count)
					.map_err(|_| sqlite_thin::Error::IntegralValueOutOfRange(0, count))
			})
			.map_err(|e| {
				let msg = format!("Failed to count rows: {}", e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?;

		let mut stmt = locked_conn.prepare_cached(&sql).map_err(|e| {
			let msg = format!("Failed to prepare statement: {}", e);
			io::Error::new(io::ErrorKind::Other, msg)
		})?;

		let mut keys = Vec::with_capacity(count);
		let rows_iter =
			stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).map_err(|e| {
				let msg = format!("Failed to retrieve queried rows: {}", e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?;

		for key in rows_iter {
			keys.push(key.map_err(|e| {
				let msg = format!("Failed to retrieve queried rows: {}", e);
				io::Error::new(io::ErrorKind::Other, msg)
			})?);
		}

		Ok(keys)
	}

	fn list_paginated_internal(
		&self, primary_namespace: &str, secondary_namespace: &str, page_token: Option<PageToken>,
	) -> io::Result<PaginatedListResponse> {
		check_namespace_key_validity(
			primary_namespace,
			secondary_namespace,
			None,
			"list_paginated",
		)?;

		let locked_conn = self.connection.lock().expect("lock");

		// Fetch one extra row beyond PAGE_SIZE to determine whether a next page exists.
		let fetch_limit = (PAGE_SIZE + 1) as i64;

		let mut entries: Vec<(String, i64)> = match page_token {
			Some(ref token) => {
				let token_sort_order: i64 = token.as_str().parse().map_err(|_| {
					let msg = format!("Invalid page token: {}", token.as_str());
					io::Error::new(io::ErrorKind::InvalidInput, msg)
				})?;
				let sql = format!(
					"SELECT key, sort_order FROM {} \
					 WHERE primary_namespace=:primary_namespace \
					 AND secondary_namespace=:secondary_namespace \
					 AND sort_order < :token_sort_order \
					 ORDER BY sort_order DESC, key ASC \
					 LIMIT :limit",
					self.kv_table_name
				);
				let mut stmt = locked_conn.prepare_cached(&sql).map_err(|e| {
					let msg = format!("Failed to prepare statement: {}", e);
					io::Error::new(io::ErrorKind::Other, msg)
				})?;

				let rows = stmt
					.query_map(
						named_params! {
							":primary_namespace": primary_namespace,
							":secondary_namespace": secondary_namespace,
							":token_sort_order": token_sort_order,
							":limit": fetch_limit,
						},
						|row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
					)
					.map_err(|e| {
						let msg = format!("Failed to retrieve queried rows: {}", e);
						io::Error::new(io::ErrorKind::Other, msg)
					})?;

				rows.collect::<Result<Vec<_>, _>>().map_err(|e| {
					let msg = format!("Failed to retrieve queried rows: {}", e);
					io::Error::new(io::ErrorKind::Other, msg)
				})?
			},
			None => {
				let sql = format!(
					"SELECT key, sort_order FROM {} \
					 WHERE primary_namespace=:primary_namespace \
					 AND secondary_namespace=:secondary_namespace \
					 ORDER BY sort_order DESC, key ASC \
					 LIMIT :limit",
					self.kv_table_name
				);
				let mut stmt = locked_conn.prepare_cached(&sql).map_err(|e| {
					let msg = format!("Failed to prepare statement: {}", e);
					io::Error::new(io::ErrorKind::Other, msg)
				})?;

				let rows = stmt
					.query_map(
						named_params! {
							":primary_namespace": primary_namespace,
							":secondary_namespace": secondary_namespace,
							":limit": fetch_limit,
						},
						|row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
					)
					.map_err(|e| {
						let msg = format!("Failed to retrieve queried rows: {}", e);
						io::Error::new(io::ErrorKind::Other, msg)
					})?;

				rows.collect::<Result<Vec<_>, _>>().map_err(|e| {
					let msg = format!("Failed to retrieve queried rows: {}", e);
					io::Error::new(io::ErrorKind::Other, msg)
				})?
			},
		};

		let has_more = entries.len() > PAGE_SIZE;
		entries.truncate(PAGE_SIZE);

		let next_page_token = if has_more {
			let (_, last_sort_order) = *entries.last().expect("must be non-empty");
			Some(PageToken::new(last_sort_order.to_string()))
		} else {
			None
		};

		let keys = entries.into_iter().map(|(k, _)| k).collect();
		Ok(PaginatedListResponse { keys, next_page_token })
	}

	fn execute_locked_write<F: FnOnce() -> Result<(), lightning::io::Error>>(
		&self, inner_lock_ref: Arc<Mutex<u64>>, locking_key: String, version: u64, callback: F,
	) -> Result<(), lightning::io::Error> {
		let res = {
			let mut last_written_version = inner_lock_ref.lock().expect("lock");

			// Check if we already have a newer version written/removed. This is used in async contexts to realize eventual
			// consistency.
			let is_stale_version = version <= *last_written_version;

			// If the version is not stale, we execute the callback. Otherwise we can and must skip writing.
			if is_stale_version {
				Ok(())
			} else {
				callback().map(|_| {
					*last_written_version = version;
				})
			}
		};

		self.clean_locks(inner_lock_ref, locking_key);

		res
	}

	fn clean_locks(&self, inner_lock_ref: Arc<Mutex<u64>>, locking_key: String) {
		// If there no arcs in use elsewhere, this means that there are no in-flight writes. We can remove the map entry
		// to prevent leaking memory. The outer lock is obtained first, to avoid a new arc being cloned after we've already
		// counted. Our own arc is dropped before counting, so two operations finishing at the same time can't each count
		// the other's arc and both keep the entry.
		let mut outer_lock = self.write_version_locks.lock().expect("lock");
		debug_assert!(
			Arc::strong_count(&inner_lock_ref) >= 2,
			"Unexpected SqliteStore strong count"
		);
		drop(inner_lock_ref);

		if outer_lock.get(&locking_key).is_some_and(|lock| Arc::strong_count(lock) == 1) {
			outer_lock.remove(&locking_key);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::io::test_utils::{
		do_read_write_remove_list_persist, do_test_store, random_storage_path,
	};

	impl Drop for SqliteStoreInner {
		fn drop(&mut self) {
			match fs::remove_dir_all(&self.data_dir) {
				Err(e) => println!("Failed to remove test store directory: {}", e),
				_ => {},
			}
		}
	}

	#[tokio::test]
	async fn pending_operations_keep_runtime_alive_after_store_drop() {
		async fn check_operation(
			operation: impl FnOnce(
				&SqliteStore,
				Arc<SqliteStoreInner>,
			) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
		) {
			let store = SqliteStore::new(random_storage_path(), None, None).unwrap();
			KVStore::write(&store, "test", "", "key", vec![42]).await.unwrap();
			let runtime_handle = store.internal_runtime.handle().clone();

			// Occupy both blocking threads so the operation cannot start before the store is
			// dropped. Channels make this deterministic without relying on scheduling delays.
			let mut blockers = Vec::new();
			let mut releases = Vec::new();
			for _ in 0..2 {
				let (started_tx, started_rx) = std::sync::mpsc::channel();
				let (release_tx, release_rx) = std::sync::mpsc::channel();
				blockers.push(store.internal_runtime.handle().spawn_blocking(move || {
					started_tx.send(()).unwrap();
					let _ = release_rx.recv();
				}));
				started_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
				releases.push(release_tx);
			}

			let future = operation(&store, Arc::clone(&store.inner));
			drop(store);
			// A handle alone does not keep a runtime alive. Probe it while the operation is
			// still pending, since eagerly spawned blocking work can survive runtime shutdown.
			tokio::time::timeout(std::time::Duration::from_secs(5), runtime_handle.spawn(async {}))
				.await
				.unwrap()
				.expect("SQLite runtime shut down while an operation future was still outstanding");
			for release in releases {
				release.send(()).unwrap();
			}
			tokio::time::timeout(std::time::Duration::from_secs(5), future)
				.await
				.expect("SQLite operation did not complete after the store was dropped");
			for blocker in blockers {
				blocker.await.unwrap();
			}
			assert!(runtime_handle.spawn(async {}).await.unwrap_err().is_cancelled());
		}

		check_operation(|store, _| {
			let future = KVStore::read(store, "test", "", "key");
			Box::pin(async move {
				assert_eq!(future.await.expect("read was cancelled after store drop"), vec![42]);
			})
		})
		.await;
		check_operation(|store, inner| {
			let future = KVStore::write(store, "test", "", "key", vec![43]);
			Box::pin(async move {
				future.await.expect("write was cancelled after store drop");
				assert_eq!(inner.read_internal("test", "", "key").unwrap(), vec![43]);
			})
		})
		.await;
		check_operation(|store, inner| {
			let future = KVStore::remove(store, "test", "", "key", false);
			Box::pin(async move {
				future.await.expect("remove was cancelled after store drop");
				assert_eq!(
					inner.read_internal("test", "", "key").unwrap_err().kind(),
					io::ErrorKind::NotFound
				);
			})
		})
		.await;
		check_operation(|store, _| {
			let future = KVStore::list(store, "test", "");
			Box::pin(async move {
				assert_eq!(future.await.expect("list was cancelled after store drop"), vec!["key"]);
			})
		})
		.await;
		check_operation(|store, _| {
			let future = PaginatedKVStore::list_paginated(store, "test", "", None);
			Box::pin(async move {
				let page = future.await.expect("paginated list was cancelled after store drop");
				assert_eq!(page.keys, vec!["key"]);
				assert!(page.next_page_token.is_none());
			})
		})
		.await;
		check_operation(|store, _| {
			let future = MigratableKVStore::list_all_keys(store);
			Box::pin(async move {
				assert_eq!(
					future.await.expect("list_all_keys was cancelled after store drop"),
					vec![("test".to_string(), "".to_string(), "key".to_string())]
				);
			})
		})
		.await;
	}

	#[test]
	fn io_completes_with_a_saturated_caller_blocking_pool() {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.max_blocking_threads(1)
			.enable_all()
			.build()
			.unwrap();
		let store = SqliteStore::new(random_storage_path(), None, None).unwrap();

		let result = runtime.block_on(async move {
			// This synchronous caller occupies the only blocking thread. SQLite must be able
			// to make progress without submitting its I/O to that same pool.
			tokio::task::spawn_blocking(move || {
				tokio::task::block_in_place(|| {
					tokio::runtime::Handle::current().block_on(async {
						// The async worker remains free to drive the timeout even if I/O deadlocks.
						tokio::time::timeout(std::time::Duration::from_secs(5), async {
							KVStore::write(&store, "test", "", "key", vec![42]).await.unwrap();
							assert_eq!(
								KVStore::read(&store, "test", "", "key").await.unwrap(),
								vec![42]
							);
							assert_eq!(
								KVStore::list(&store, "test", "").await.unwrap(),
								vec!["key"]
							);
							let page = PaginatedKVStore::list_paginated(&store, "test", "", None)
								.await
								.unwrap();
							assert_eq!(page.keys, vec!["key"]);
							assert_eq!(
								MigratableKVStore::list_all_keys(&store).await.unwrap(),
								vec![("test".to_string(), "".to_string(), "key".to_string())]
							);
							KVStore::remove(&store, "test", "", "key", false).await.unwrap();
							assert!(KVStore::list(&store, "test", "").await.unwrap().is_empty());
						})
						.await
					})
				})
			})
			.await
			.unwrap()
		});
		assert!(result.is_ok(), "SQLite I/O deadlocked on the caller's blocking pool");
	}

	#[cfg(unix)]
	#[test]
	fn creates_private_database_storage() {
		use std::os::unix::fs::PermissionsExt;

		let mut data_dir = random_storage_path();
		data_dir.push("creates_private_database_storage");
		let db_file_name = "test_db";
		let db_file_path = data_dir.join(db_file_name);
		let _store = SqliteStore::new(
			data_dir.clone(),
			Some(db_file_name.to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

		let dir_mode = data_dir.metadata().unwrap().permissions().mode();
		let file_mode = db_file_path.metadata().unwrap().permissions().mode();
		assert_eq!(dir_mode & 0o077, 0);
		assert_eq!(file_mode & 0o077, 0);
	}

	#[test]
	fn rejects_sqlite_pseudo_filenames() {
		for (data_dir, db_file_name) in [
			(random_storage_path(), ":memory:"),
			(random_storage_path(), "file:/tmp/node.db?mode=rwc"),
			(PathBuf::from("file:."), "test_db"),
		] {
			let result = SqliteStore::new(
				data_dir.clone(),
				Some(db_file_name.to_string()),
				Some("test_table".to_string()),
			);
			let error = match result {
				Ok(_) => panic!("SQLite pseudo-filename was accepted"),
				Err(e) => e,
			};

			assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
			assert!(!data_dir.exists());
		}
	}

	#[test]
	fn reclaims_lock_after_overlapping_cleanups() {
		let mut temp_path = random_storage_path();
		temp_path.push("reclaims_lock_after_overlapping_cleanups");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();
		let locking_key = store.build_locking_key("namespace", "", "key");

		// Two overlapping operations on the same key reach their final cleanup while both still hold
		// a reference.
		let (first_lock_ref, _) = store.get_new_version_and_lock_ref(locking_key.clone());
		let (second_lock_ref, _) = store.get_new_version_and_lock_ref(locking_key.clone());
		store.inner.clean_locks(first_lock_ref, locking_key.clone());
		store.inner.clean_locks(second_lock_ref, locking_key);

		assert!(store.inner.write_version_locks.lock().unwrap().is_empty());
	}

	#[test]
	fn new_writer_racing_cleanup_shares_live_lock() {
		let mut temp_path = random_storage_path();
		temp_path.push("new_writer_racing_cleanup_shares_live_lock");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();
		let locking_key = store.build_locking_key("namespace", "", "key");

		// A new writer takes its lock reference just before another write on the same key cleans up.
		let (finishing_lock_ref, finishing_version) =
			store.get_new_version_and_lock_ref(locking_key.clone());
		let (new_lock_ref, new_version) = store.get_new_version_and_lock_ref(locking_key.clone());
		store
			.inner
			.execute_locked_write(
				finishing_lock_ref,
				locking_key.clone(),
				finishing_version,
				|| Ok(()),
			)
			.unwrap();

		// The cleanup must keep the entry, so the new writer still holds the only lock for the key and
		// sees the version written before it.
		assert!(store
			.inner
			.write_version_locks
			.lock()
			.unwrap()
			.get(&locking_key)
			.is_some_and(|lock| Arc::ptr_eq(lock, &new_lock_ref)));
		assert_eq!(*new_lock_ref.lock().unwrap(), finishing_version);

		store
			.inner
			.execute_locked_write(new_lock_ref, locking_key, new_version, || Ok(()))
			.unwrap();
		assert!(store.inner.write_version_locks.lock().unwrap().is_empty());
	}

	#[tokio::test]
	async fn read_write_remove_list_persist() {
		let mut temp_path = random_storage_path();
		temp_path.push("read_write_remove_list_persist");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();
		do_read_write_remove_list_persist(&store).await;
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_sqlite_store() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store");
		let store_0 = SqliteStore::new(
			temp_path.clone(),
			Some("test_db_0".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();
		let store_1 = SqliteStore::new(
			temp_path,
			Some("test_db_1".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();
		do_test_store(&store_0, &store_1)
	}

	#[tokio::test]
	async fn test_sqlite_store_list_all_keys() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_list_all_keys");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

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
	async fn test_sqlite_store_paginated_listing() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_paginated_listing");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

		let primary_namespace = "test_ns";
		let secondary_namespace = "test_sub";
		let num_entries = 225;

		for i in 0..num_entries {
			let key = format!("key_{:04}", i);
			let data = vec![i as u8; 32];
			KVStore::write(&store, primary_namespace, secondary_namespace, &key, data)
				.await
				.unwrap();
		}

		// Paginate through all entries and collect them
		let mut all_keys = Vec::new();
		let mut page_token = None;
		let mut page_count = 0;

		loop {
			let response = PaginatedKVStore::list_paginated(
				&store,
				primary_namespace,
				secondary_namespace,
				page_token,
			)
			.await
			.unwrap();

			all_keys.extend(response.keys.clone());
			page_count += 1;

			match response.next_page_token {
				Some(token) => page_token = Some(token),
				None => break,
			}
		}

		// Verify we got exactly the right number of entries
		assert_eq!(all_keys.len(), num_entries);

		// Verify correct number of pages (225 entries at 50 per page = 5 pages)
		assert_eq!(page_count, 5);

		// Verify no duplicates
		let mut unique_keys = all_keys.clone();
		unique_keys.sort();
		unique_keys.dedup();
		assert_eq!(unique_keys.len(), num_entries);

		// Verify ordering: newest first (highest sort_order first).
		// Since we wrote key_0000 first and key_0249 last, key_0249 should appear first
		// in the paginated results.
		assert_eq!(all_keys[0], format!("key_{:04}", num_entries - 1));
		assert_eq!(all_keys[num_entries - 1], "key_0000");
	}

	#[tokio::test]
	async fn test_sqlite_store_paginated_update_preserves_order() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_paginated_update");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

		let primary_namespace = "test_ns";
		let secondary_namespace = "test_sub";

		KVStore::write(&store, primary_namespace, secondary_namespace, "first", vec![1u8; 8])
			.await
			.unwrap();
		KVStore::write(&store, primary_namespace, secondary_namespace, "second", vec![2u8; 8])
			.await
			.unwrap();
		KVStore::write(&store, primary_namespace, secondary_namespace, "third", vec![3u8; 8])
			.await
			.unwrap();

		// Update the first entry
		KVStore::write(&store, primary_namespace, secondary_namespace, "first", vec![99u8; 8])
			.await
			.unwrap();

		// Paginated listing should still show "first" with its original creation order
		let response =
			PaginatedKVStore::list_paginated(&store, primary_namespace, secondary_namespace, None)
				.await
				.unwrap();

		// Newest first: third, second, first
		assert_eq!(response.keys, vec!["third", "second", "first"]);

		// Verify the updated value was persisted
		let data =
			KVStore::read(&store, primary_namespace, secondary_namespace, "first").await.unwrap();
		assert_eq!(data, vec![99u8; 8]);
	}

	#[tokio::test]
	async fn test_sqlite_store_paginated_empty_namespace() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_paginated_empty");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

		// Paginating an empty or unknown namespace returns an empty result with no token.
		let response =
			PaginatedKVStore::list_paginated(&store, "nonexistent", "ns", None).await.unwrap();
		assert!(response.keys.is_empty());
		assert!(response.next_page_token.is_none());
	}

	#[tokio::test]
	async fn test_sqlite_store_paginated_namespace_isolation() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_paginated_isolation");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

		KVStore::write(&store, "ns_a", "sub", "key_1", vec![1u8; 8]).await.unwrap();
		KVStore::write(&store, "ns_a", "sub", "key_2", vec![2u8; 8]).await.unwrap();
		KVStore::write(&store, "ns_b", "sub", "key_3", vec![3u8; 8]).await.unwrap();
		KVStore::write(&store, "ns_a", "other", "key_4", vec![4u8; 8]).await.unwrap();

		// ns_a/sub should only contain key_1 and key_2 (newest first).
		let response = PaginatedKVStore::list_paginated(&store, "ns_a", "sub", None).await.unwrap();
		assert_eq!(response.keys, vec!["key_2", "key_1"]);
		assert!(response.next_page_token.is_none());

		// ns_b/sub should only contain key_3.
		let response = PaginatedKVStore::list_paginated(&store, "ns_b", "sub", None).await.unwrap();
		assert_eq!(response.keys, vec!["key_3"]);

		// ns_a/other should only contain key_4.
		let response =
			PaginatedKVStore::list_paginated(&store, "ns_a", "other", None).await.unwrap();
		assert_eq!(response.keys, vec!["key_4"]);
	}

	#[tokio::test]
	async fn test_sqlite_store_paginated_removal() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_paginated_removal");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

		let ns = "test_ns";
		let sub = "test_sub";

		KVStore::write(&store, ns, sub, "a", vec![1u8; 8]).await.unwrap();
		KVStore::write(&store, ns, sub, "b", vec![2u8; 8]).await.unwrap();
		KVStore::write(&store, ns, sub, "c", vec![3u8; 8]).await.unwrap();

		KVStore::remove(&store, ns, sub, "b", false).await.unwrap();

		let response = PaginatedKVStore::list_paginated(&store, ns, sub, None).await.unwrap();
		assert_eq!(response.keys, vec!["c", "a"]);
		assert!(response.next_page_token.is_none());
	}

	#[tokio::test]
	async fn test_sqlite_store_paginated_exact_page_boundary() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_paginated_boundary");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

		let ns = "test_ns";
		let sub = "test_sub";

		// Write exactly PAGE_SIZE entries (50).
		for i in 0..PAGE_SIZE {
			let key = format!("key_{:04}", i);
			KVStore::write(&store, ns, sub, &key, vec![i as u8; 8]).await.unwrap();
		}

		// Exactly PAGE_SIZE entries: all returned in one page with no next-page token.
		let response = PaginatedKVStore::list_paginated(&store, ns, sub, None).await.unwrap();
		assert_eq!(response.keys.len(), PAGE_SIZE);
		assert!(response.next_page_token.is_none());

		// Add one more entry (PAGE_SIZE + 1 total). First page should now have a token.
		KVStore::write(&store, ns, sub, "key_extra", vec![0u8; 8]).await.unwrap();
		let response = PaginatedKVStore::list_paginated(&store, ns, sub, None).await.unwrap();
		assert_eq!(response.keys.len(), PAGE_SIZE);
		assert!(response.next_page_token.is_some());

		// Second page should have exactly 1 entry and no token.
		let response = PaginatedKVStore::list_paginated(&store, ns, sub, response.next_page_token)
			.await
			.unwrap();
		assert_eq!(response.keys.len(), 1);
		assert!(response.next_page_token.is_none());
	}

	#[tokio::test]
	async fn test_sqlite_store_paginated_fewer_than_page_size() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_paginated_few");
		let store = SqliteStore::new(
			temp_path,
			Some("test_db".to_string()),
			Some("test_table".to_string()),
		)
		.unwrap();

		let ns = "test_ns";
		let sub = "test_sub";

		// Write fewer entries than PAGE_SIZE.
		for i in 0..5 {
			let key = format!("key_{}", i);
			KVStore::write(&store, ns, sub, &key, vec![i as u8; 8]).await.unwrap();
		}

		let response = PaginatedKVStore::list_paginated(&store, ns, sub, None).await.unwrap();
		assert_eq!(response.keys.len(), 5);
		// Fewer than PAGE_SIZE means no next page.
		assert!(response.next_page_token.is_none());
		// Newest first.
		assert_eq!(response.keys, vec!["key_4", "key_3", "key_2", "key_1", "key_0"]);
	}

	#[tokio::test]
	async fn test_sqlite_store_write_version_persists_across_restart() {
		let mut temp_path = random_storage_path();
		temp_path.push("test_sqlite_store_write_version_restart");

		let primary_namespace = "test_ns";
		let secondary_namespace = "test_sub";

		{
			let store = SqliteStore::new(
				temp_path.clone(),
				Some("test_db".to_string()),
				Some("test_table".to_string()),
			)
			.unwrap();

			KVStore::write(&store, primary_namespace, secondary_namespace, "key_a", vec![1u8; 8])
				.await
				.unwrap();
			KVStore::write(&store, primary_namespace, secondary_namespace, "key_b", vec![2u8; 8])
				.await
				.unwrap();

			// Don't drop/cleanup since we want to reopen
			std::mem::forget(store);
		}

		// Open a new store instance on the same database and write more
		{
			let store = SqliteStore::new(
				temp_path,
				Some("test_db".to_string()),
				Some("test_table".to_string()),
			)
			.unwrap();

			KVStore::write(&store, primary_namespace, secondary_namespace, "key_c", vec![3u8; 8])
				.await
				.unwrap();

			// Paginated listing should show newest first: key_c, key_b, key_a
			let response = PaginatedKVStore::list_paginated(
				&store,
				primary_namespace,
				secondary_namespace,
				None,
			)
			.await
			.unwrap();

			assert_eq!(response.keys, vec!["key_c", "key_b", "key_a"]);
		}
	}

	fn read_user_version(connection: &Connection) -> u16 {
		connection
			.query_row("SELECT user_version FROM pragma_user_version", [], |row| row.get(0))
			.unwrap()
	}

	#[tokio::test]
	async fn value_edge_cases_persist_as_blobs() {
		let mut temp_path = random_storage_path();
		temp_path.push("value_edge_cases_persist_as_blobs");
		let db_file_name = "test_db".to_string();
		let kv_table_name = "test_table".to_string();

		let ns = "test_ns";
		let sub = "test_sub";
		let values: Vec<(&str, Vec<u8>)> = vec![
			("empty", Vec::new()),
			("nul_bytes", vec![0u8; 64]),
			("all_bytes", (0..=u8::MAX).collect()),
			("large", (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect()),
		];

		{
			let store = SqliteStore::new(
				temp_path.clone(),
				Some(db_file_name.clone()),
				Some(kv_table_name.clone()),
			)
			.unwrap();

			for (key, value) in &values {
				KVStore::write(&store, ns, sub, key, value.clone()).await.unwrap();
				assert_eq!(&KVStore::read(&store, ns, sub, key).await.unwrap(), value);
			}

			// Replacing a large value with a shorter one must not leave stale bytes behind.
			KVStore::write(&store, ns, sub, "shrunk", vec![7u8; 1024 * 1024]).await.unwrap();
			KVStore::write(&store, ns, sub, "shrunk", vec![8u8; 3]).await.unwrap();

			// Don't drop/cleanup since we want to reopen
			std::mem::forget(store);
		}

		{
			// Values of any length, including zero, need to be stored as BLOBs rather than as
			// NULL or TEXT, as they otherwise couldn't be read back.
			let connection = Connection::open(temp_path.join(&db_file_name)).unwrap();
			assert_eq!(read_user_version(&connection), SCHEMA_USER_VERSION);

			let sql = format!(
				"SELECT typeof(value), length(value) FROM {} WHERE key=:key;",
				kv_table_name
			);
			let mut stmt = connection.prepare_cached(&sql).unwrap();
			let expected = values.iter().map(|(key, value)| (*key, value.len()));
			for (key, expected_len) in expected.chain(std::iter::once(("shrunk", 3))) {
				let (value_type, len): (String, i64) = stmt
					.query_row(named_params! { ":key": key }, |row| Ok((row.get(0)?, row.get(1)?)))
					.unwrap();
				assert_eq!(value_type, "blob", "unexpected storage class for {}", key);
				assert_eq!(len as usize, expected_len, "unexpected length for {}", key);
			}
		}

		let store = SqliteStore::new(temp_path, Some(db_file_name), Some(kv_table_name)).unwrap();
		for (key, value) in &values {
			assert_eq!(&KVStore::read(&store, ns, sub, key).await.unwrap(), value);
		}
		assert_eq!(KVStore::read(&store, ns, sub, "shrunk").await.unwrap(), vec![8u8; 3]);

		let mut listed_keys = KVStore::list(&store, ns, sub).await.unwrap();
		listed_keys.sort();
		assert_eq!(listed_keys, vec!["all_bytes", "empty", "large", "nul_bytes", "shrunk"]);
	}

	#[tokio::test]
	async fn migrates_database_written_by_v0_7() {
		use ldk_node_070::io::sqlite_store::SqliteStore as OldSqliteStore;
		use ldk_node_070::lightning::util::persist::KVStoreSync as OldKVStoreSync;

		let mut temp_path = random_storage_path();
		temp_path.push("migrates_database_written_by_v0_7");
		let db_file_name = "test_db".to_string();
		let kv_table_name = "test_table".to_string();

		let ns = "test_ns";
		let sub = "test_sub";
		let values: Vec<(&str, Vec<u8>)> = vec![
			("key_0", vec![42u8; 32]),
			("key_1", Vec::new()),
			("key_2", (0..=u8::MAX).collect()),
			("key_3", (0..1024 * 1024).map(|i| (i % 251) as u8).collect()),
		];

		{
			let old_store = OldSqliteStore::new(
				temp_path.clone(),
				Some(db_file_name.clone()),
				Some(kv_table_name.clone()),
			)
			.unwrap();
			for (key, value) in &values {
				OldKVStoreSync::write(&old_store, ns, sub, key, value.clone()).unwrap();
			}
			OldKVStoreSync::write(&old_store, "other_ns", "", "other_key", vec![1u8; 8]).unwrap();
		}

		{
			let connection = Connection::open(temp_path.join(&db_file_name)).unwrap();
			assert_eq!(read_user_version(&connection), 2);
		}

		let store =
			SqliteStore::new(temp_path.clone(), Some(db_file_name.clone()), Some(kv_table_name))
				.unwrap();

		{
			let connection = Connection::open(temp_path.join(&db_file_name)).unwrap();
			assert_eq!(read_user_version(&connection), SCHEMA_USER_VERSION);
		}

		for (key, value) in &values {
			assert_eq!(&KVStore::read(&store, ns, sub, key).await.unwrap(), value);
		}
		assert_eq!(KVStore::read(&store, "other_ns", "", "other_key").await.unwrap(), vec![1u8; 8]);

		// Pre-existing entries are ordered by their insertion order, newest first.
		let response = PaginatedKVStore::list_paginated(&store, ns, sub, None).await.unwrap();
		assert_eq!(response.keys, vec!["key_3", "key_2", "key_1", "key_0"]);

		KVStore::write(&store, ns, sub, "key_new", vec![99u8; 8]).await.unwrap();
		KVStore::write(&store, ns, sub, "key_0", vec![43u8; 32]).await.unwrap();
		KVStore::remove(&store, ns, sub, "key_2", false).await.unwrap();
		let response = PaginatedKVStore::list_paginated(&store, ns, sub, None).await.unwrap();
		assert_eq!(response.keys, vec!["key_new", "key_3", "key_1", "key_0"]);
		assert_eq!(KVStore::read(&store, ns, sub, "key_0").await.unwrap(), vec![43u8; 32]);

		do_read_write_remove_list_persist(&store).await;
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn write_waits_for_lock_held_by_other_connection() {
		use std::time::{Duration, Instant};

		let mut temp_path = random_storage_path();
		temp_path.push("write_waits_for_lock_held_by_other_connection");
		let db_file_name = "test_db".to_string();

		let store = SqliteStore::new(
			temp_path.clone(),
			Some(db_file_name.clone()),
			Some("test_table".to_string()),
		)
		.unwrap();
		KVStore::write(&store, "test_ns", "", "key_a", vec![1u8; 8]).await.unwrap();

		let competing_connection = Connection::open(temp_path.join(&db_file_name)).unwrap();
		competing_connection.execute_batch("BEGIN IMMEDIATE").unwrap();

		let hold_duration = Duration::from_millis(500);
		let start = Instant::now();
		let competing_thread = std::thread::spawn(move || {
			std::thread::sleep(hold_duration);
			competing_connection.execute_batch("COMMIT").unwrap();
		});

		// Rather than failing right away, the write needs to wait for the lock to be released.
		KVStore::write(&store, "test_ns", "", "key_b", vec![2u8; 8]).await.unwrap();
		assert!(start.elapsed() >= hold_duration);
		competing_thread.join().unwrap();

		assert_eq!(KVStore::read(&store, "test_ns", "", "key_a").await.unwrap(), vec![1u8; 8]);
		assert_eq!(KVStore::read(&store, "test_ns", "", "key_b").await.unwrap(), vec![2u8; 8]);
	}
}

#[cfg(ldk_bench)]
/// Benches
pub mod bench {
	use criterion::Criterion;

	/// Bench!
	pub fn bench_sends(bench: &mut Criterion) {
		let store_a = super::SqliteStore::new("bench_sqlite_store_a".into(), None, None).unwrap();
		let store_b = super::SqliteStore::new("bench_sqlite_store_b".into(), None, None).unwrap();
		lightning::ln::channelmanager::bench::bench_two_sends(
			bench,
			"bench_sqlite_persisted_sends",
			store_a,
			store_b,
		);
	}
}
