//! Postgres pool and migrations. Postgres is the source of truth for the whole
//! shop; see AGENTS.md.

use std::time::Duration;

use serde::Serialize;
use sqlx::{PgPool, postgres::PgPoolOptions};

use crate::config::DatabaseConfig;

/// Opens the connection pool. Fails fast if the database is unreachable at startup.
/// # Errors
/// The connection error if Postgres can't be reached within five seconds or
/// refuses the credentials in `database.url`.
pub async fn connect(cfg: &DatabaseConfig) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(cfg.max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&cfg.url)
        .await
}

/// Applies pending migrations, which are embedded in the binary at compile time.
/// sqlx holds a Postgres advisory lock while migrating, so many instances can
/// start at once without racing each other.
/// # Errors
/// `MigrateError` if a migration fails (it's rolled back) or one already
/// applied has changed since; see AGENTS.md on never editing migrations.
pub async fn migrate(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    sqlx::migrate!("./migrations").run(pool).await
}

/// Serializes `value` for a `JSONB` query parameter.
///
/// Our types serialize without fail (string keys, no custom serializers), but
/// if one ever didn't, this reports it as the query failing to encode a value,
/// which is what it is, instead of panicking mid-request.
///
/// ```
/// let contents = gnerkulfloot::db::json(&["mug", "tea"]).unwrap();
/// assert_eq!(contents, serde_json::json!(["mug", "tea"]));
/// ```
///
/// # Errors
/// `sqlx::Error::Encode` if serialization fails.
pub fn json<T: Serialize + ?Sized>(value: &T) -> Result<serde_json::Value, sqlx::Error> {
    serde_json::to_value(value).map_err(|e| sqlx::Error::Encode(Box::new(e)))
}

/// Serializes `value` to JSON bytes, to fingerprint a request for
/// idempotency.
///
/// Fields come out in declaration order, so a type's hash only changes when
/// the type does. (Going through [`json`] instead would sort the keys, and
/// change every stored fingerprint.)
///
/// # Errors
/// As [`json`].
pub fn json_bytes<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, sqlx::Error> {
    serde_json::to_vec(value).map_err(|e| sqlx::Error::Encode(Box::new(e)))
}
