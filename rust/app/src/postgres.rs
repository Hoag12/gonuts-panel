//! PostgreSQL snapshot mirror.
//!
//! A port of `panel/internal/store/postgres.go`: one small table holds a single
//! durable JSON snapshot of the panel state so accounts and sessions survive a
//! redeploy that wipes the service's ephemeral disk. The table name, column
//! types, and SQL statements are byte-compatible with the Go panel, so either
//! server can read the snapshot the other wrote.
//!
//! The Go sink wraps `database/sql`, which reconnects on demand. This port uses
//! one lazily reconnected `tokio-postgres` client: a closed connection is
//! replaced on the next load or save. A single client multiplexes concurrent
//! queries, so the Go pool's second connection buys nothing here.

use std::str::FromStr;
use std::sync::Arc;

use tokio_postgres::config::{Config as PgConfig, SslMode};
use tokio_postgres::{Client, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::error::Error;
use crate::store::{Sink, SinkFuture};

/// Prepares the snapshot table exactly as the Go panel creates it.
const CREATE_TABLE_SQL: &str = r#"CREATE TABLE IF NOT EXISTS panel_state (
		id integer PRIMARY KEY,
		body bytea NOT NULL,
		saved_at timestamptz NOT NULL DEFAULT now()
	)"#;

/// Reads the single snapshot row (Go `LoadState`).
const LOAD_STATE_SQL: &str = "SELECT body FROM panel_state WHERE id = 1";

/// Replaces the snapshot row (Go `SaveState`).
const SAVE_STATE_SQL: &str = r#"INSERT INTO panel_state (id, body, saved_at)
			VALUES (1, $1, now())
			ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body, saved_at = now()"#;

/// Durable state storage in PostgreSQL.
pub struct PostgresSink {
    dsn: String,
    client: tokio::sync::Mutex<Option<Arc<Client>>>,
}

impl PostgresSink {
    /// Connects to `dsn` and prepares the snapshot table (Go `NewPostgresSink`).
    ///
    /// The DSN uses the libpq syntax the Go panel already accepts. TLS is not
    /// negotiated, so an unreachable or TLS-requiring server is reported at
    /// startup exactly like Go's failed `Ping`, rather than at the first save.
    pub async fn connect(dsn: &str) -> Result<PostgresSink, Error> {
        crate::crypto::install_tls_provider();
        let sink = PostgresSink {
            dsn: dsn.to_owned(),
            client: tokio::sync::Mutex::new(None),
        };
        let client = sink.client().await?;
        client
            .batch_execute(CREATE_TABLE_SQL)
            .await
            .map_err(|error| {
                Error::store(format!("postgres: prepare panel_state table: {error}"))
            })?;
        Ok(sink)
    }

    /// Returns a live client, reconnecting when the previous one closed.
    ///
    /// The lock is the sink's own; it is never held while the store mutex is
    /// held, and it never spans a store operation. A reconnect keeps giving the
    /// mirror a chance after a database restart, like `database/sql` does.
    async fn client(&self) -> Result<Arc<Client>, Error> {
        let mut guard = self.client.lock().await;
        if let Some(client) = guard.as_ref()
            && !client.is_closed()
        {
            return Ok(Arc::clone(client));
        }
        let config = connection_config(&self.dsn)?;
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| Error::store("postgres: the state mirror needs a tokio runtime"))?;
        if config.get_ssl_mode() == SslMode::Disable {
            let (client, connection) = config
                .connect(NoTls)
                .await
                .map_err(|error| Error::store(format!("postgres: connect: {error}")))?;
            handle.spawn(async move {
                if let Err(error) = connection.await {
                    eprintln!("postgres state mirror connection closed: {error}");
                }
            });
            let client = Arc::new(client);
            *guard = Some(Arc::clone(&client));
            return Ok(client);
        }
        let (tls, warnings) = MakeRustlsConnect::with_native_certs().map_err(|errors| {
            Error::store(format!(
                "postgres: load native certificates: {}",
                errors
                    .into_iter()
                    .map(|error| error.to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            ))
        })?;
        for warning in warnings {
            eprintln!("postgres state mirror certificate warning: {warning}");
        }
        let (client, connection) = config
            .connect(tls)
            .await
            .map_err(|error| Error::store(format!("postgres: connect: {error}")))?;
        handle.spawn(async move {
            if let Err(error) = connection.await {
                eprintln!("postgres state mirror connection closed: {error}");
            }
        });
        let client = Arc::new(client);
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }
}

/// Parses the DSN and applies the Go driver's TLS default.
///
/// `lib/pq` defaults to `sslmode=require`; `tokio-postgres` defaults to
/// `prefer`, which would silently fall back to plaintext. Only the modes the
/// Go driver accepts are meaningful here.
fn connection_config(dsn: &str) -> Result<PgConfig, Error> {
    let mut config = PgConfig::from_str(dsn)
        .map_err(|error| Error::store(format!("postgres: parse dsn: {error}")))?;
    if config.get_ssl_mode() == SslMode::Prefer {
        config.ssl_mode(SslMode::Require);
    }
    Ok(config)
}

impl Sink for PostgresSink {
    fn load_state(&self) -> SinkFuture<'_, Option<Vec<u8>>> {
        Box::pin(async move {
            let client = self.client().await?;
            let row = client
                .query_opt(LOAD_STATE_SQL, &[])
                .await
                .map_err(|error| Error::store(format!("postgres: load state: {error}")))?;
            match row {
                Some(row) => row
                    .try_get::<_, Vec<u8>>(0)
                    .map(Some)
                    .map_err(|error| Error::store(format!("postgres: read state body: {error}"))),
                None => Ok(None),
            }
        })
    }

    fn save_state(&self, body: Vec<u8>) -> SinkFuture<'_, ()> {
        Box::pin(async move {
            let client = self.client().await?;
            client
                .execute(SAVE_STATE_SQL, &[&body.as_slice()])
                .await
                .map_err(|error| Error::store(format!("postgres: save state: {error}")))?;
            Ok(())
        })
    }

    fn close(&self) -> SinkFuture<'_, ()> {
        Box::pin(async move {
            let mut guard = self.client.lock().await;
            *guard = None;
            Ok(())
        })
    }
}

impl std::fmt::Debug for PostgresSink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PostgresSink")
            .field("dsn", &"<redacted>")
            .field(
                "connected",
                &self.client.try_lock().map(|guard| guard.is_some()),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unspecified_sslmode_requires_tls_like_go() {
        let config = connection_config("host=localhost user=panel").expect("config");
        assert_eq!(config.get_ssl_mode(), SslMode::Require);
    }

    #[test]
    fn explicit_sslmode_disable_is_preserved() {
        let config =
            connection_config("postgres://panel@localhost/panel?sslmode=disable").expect("config");
        assert_eq!(config.get_ssl_mode(), SslMode::Disable);
    }

    #[test]
    fn explicit_sslmode_require_is_preserved() {
        let config =
            connection_config("sslmode=require host=localhost user=panel").expect("config");
        assert_eq!(config.get_ssl_mode(), SslMode::Require);
    }
}
