//! # `RustyCog` Database
//!
//! Database management utilities including connection pooling and migrations.
use crate::rustycog_config::DatabaseConfig;
use sea_orm::sqlx::postgres::PgConnectOptions;
use sea_orm::{
    ConnectOptions, Database, DatabaseConnection, DatabaseTransaction, DbErr, TransactionTrait,
};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Database connection pool with read-write split capabilities
pub struct DbConnectionPool {
    /// Primary/write connection for database modifications
    write_connection: Arc<DatabaseConnection>,
    /// Read connections for database queries
    read_connections: Vec<Arc<DatabaseConnection>>,
    /// Current read connection index for round-robin load balancing
    current_read_index: std::sync::atomic::AtomicUsize,
}

impl Clone for DbConnectionPool {
    fn clone(&self) -> Self {
        Self {
            write_connection: self.write_connection.clone(),
            read_connections: self.read_connections.clone(),
            current_read_index: std::sync::atomic::AtomicUsize::new(
                self.current_read_index
                    .load(std::sync::atomic::Ordering::SeqCst),
            ),
        }
    }
}

/// Set server-side time limits for each physical connection in a runtime pool.
///
/// Apply this to application connections only. Migration jobs own their
/// separate connection policy. Transaction-local limits may be tighter.
#[must_use]
pub fn runtime_postgres_options(options: PgConnectOptions) -> PgConnectOptions {
    options.options([
        ("statement_timeout", "3s"),
        ("idle_in_transaction_session_timeout", "5s"),
    ])
}

fn runtime_pool_options(url: String) -> ConnectOptions {
    let mut options = ConnectOptions::new(url);
    options
        .max_connections(32)
        .min_connections(5)
        .connect_timeout(Duration::from_secs(8))
        .acquire_timeout(Duration::from_secs(8))
        .idle_timeout(Duration::from_secs(8))
        .max_lifetime(Duration::from_secs(8))
        .map_sqlx_postgres_opts(runtime_postgres_options)
        .sqlx_logging(true);
    options
}

impl DbConnectionPool {
    /// Create a new connection pool with the given database configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the primary database connection cannot be opened.
    pub async fn new(db_config: &DatabaseConfig) -> Result<Self, DbErr> {
        let write_conn = Arc::new(Database::connect(runtime_pool_options(db_config.url())).await?);

        // Create read connections (replicas if provided, otherwise use the main connection)
        let mut read_connections = Vec::new();

        if db_config.read_replicas.is_empty() {
            // Use the write connection for reads if no replicas are provided
            info!("No read replicas specified, using primary database for reads");
            read_connections.push(Arc::clone(&write_conn));
        } else {
            // Connect to each read replica
            for (i, replica_url) in db_config.read_replicas.iter().enumerate() {
                info!("Connecting to read replica {}", i + 1);
                match Database::connect(runtime_pool_options(replica_url.to_owned())).await {
                    Ok(conn) => {
                        read_connections.push(Arc::new(conn));
                    }
                    Err(e) => {
                        warn!("Failed to connect to read replica {}: {}", i + 1, e);
                    }
                }
            }

            // If all replicas failed, fall back to the write connection
            if read_connections.is_empty() {
                warn!("All read replicas failed to connect, falling back to primary database for reads");
                read_connections.push(Arc::clone(&write_conn));
            }
        }

        Ok(Self {
            write_connection: write_conn,
            read_connections,
            current_read_index: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Create a new connection pool with the given database URL (for backward compatibility).
    ///
    /// # Errors
    ///
    /// Returns an error if the URL cannot be parsed or the pool cannot be created.
    pub async fn new_from_url(db_url: &str, read_replicas: Vec<String>) -> Result<Self, DbErr> {
        // Parse the URL to create a DatabaseConfig
        let db_config = DatabaseConfig::from_url(db_url)
            .map_err(|e| DbErr::Custom(format!("Failed to parse database URL: {e}")))?;

        let mut config = db_config;
        config.read_replicas = read_replicas;

        Self::new(&config).await
    }

    /// Get a connection for write operations
    pub fn get_write_connection(&self) -> Arc<DatabaseConnection> {
        self.write_connection.clone()
    }

    /// Begin a transaction on the primary/write connection.
    ///
    /// Transactional workflows must use the primary connection so reads and
    /// writes participate in the same committed unit instead of crossing read
    /// replicas that may lag behind the write.
    ///
    /// # Errors
    ///
    /// Returns an error if a transaction cannot be started on the write connection.
    pub async fn begin_write_transaction(&self) -> Result<DatabaseTransaction, DbErr> {
        self.write_connection.begin().await
    }

    /// Get a connection for read operations (round-robin if multiple replicas)
    pub fn get_read_connection(&self) -> Arc<DatabaseConnection> {
        let len = self.read_connections.len();
        if len == 0 {
            return self.write_connection.clone();
        }

        if len == 1 {
            return self.read_connections[0].clone();
        }

        // Round-robin selection of read connections
        let index = self
            .current_read_index
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            % len;
        self.read_connections[index].clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runtime_pool_supplies_both_limits_to_postgres() -> Result<(), DbErr> {
        let mut options = runtime_pool_options(
            "postgres://localhost/fixture?application_name=reader&sslmode=verify-full".to_owned(),
        );
        options.min_connections(0).connect_lazy(true);
        let db = Database::connect(options).await?;
        let startup = db.get_postgres_connection_pool().connect_options();
        assert_eq!(startup.get_application_name(), Some("reader"));
        assert!(matches!(
            startup.get_ssl_mode(),
            sea_orm::sqlx::postgres::PgSslMode::VerifyFull
        ));
        let settings = startup.get_options().unwrap_or_default();
        assert!(
            settings.ends_with("-c statement_timeout=3s -c idle_in_transaction_session_timeout=5s"),
            "runtime statement and idle transaction limits are required at connection startup"
        );
        Ok(())
    }
}
