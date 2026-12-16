//! Turso-backed database connection layer.
//!
//! Turso-native async connection layer. `DbConn` is turso's `Connection`
//! (has query/execute/tx). `DbPool` holds the `Database` factory and
//! produces fresh connections. All access is fully async — no blocking I/O.

use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use turso::Connection;

pub type DbConn = Connection;

#[derive(Clone)]
pub struct DbPool {
    db: turso::Database,
}

impl DbPool {
    /// Get a fresh connection from the database handle.
    pub async fn client(&self) -> Result<DbConn> {
        let conn = self
            .db
            .connect()
            .map_err(|e| anyhow::anyhow!("connection error: {}", e))?;

        // Pragmas are per-connection and the daemon creates a fresh
        // connection per repo call, so they must be reapplied on every
        // connect. The turso `Builder` exposes no cache_size setter.
        // cache_size negative means KiB, so -20000 is ~19.5 MiB.
        conn.execute("PRAGMA cache_size=-20000", ())
            .await
            .map_err(|e| anyhow::anyhow!("cache_size pragma error: {}", e))?;

        // NORMAL (never OFF): in WAL a power loss can lose only the last
        // transaction; an app crash cannot lose committed data.
        conn.execute("PRAGMA synchronous=NORMAL", ())
            .await
            .map_err(|e| anyhow::anyhow!("synchronous pragma error: {}", e))?;

        Ok(conn)
    }
}

pub struct StoreBuilder {
    db_path: PathBuf,
}

impl StoreBuilder {
    pub fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    pub async fn build(self) -> Result<DbPool> {
        let db_path = self.db_path.to_string_lossy().to_string();
        let db = turso::Builder::new_local(&db_path)
            .experimental_generated_columns(true)
            .experimental_multiprocess_wal(true)
            .experimental_vacuum(false)
            .experimental_mvcc_passive_checkpoint(true)
            .build()
            .await
            .context("failed to create turso database")?;

        let pool = DbPool { db };
        let conn = pool.client().await?;

        // Run migrations
        crate::store::migrations::run_migrations(&conn).await?;

        // Populate reversed-domain values for rows predating the column.
        crate::store::migrations::backfill_domain_pattern_revs(&conn).await?;

        Ok(pool)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    async fn read_pragma_i64(conn: &DbConn, pragma: &str) -> i64 {
        let mut rows = conn
            .query(&format!("PRAGMA {pragma}"), ())
            .await
            .expect("query pragma");
        let row = rows
            .next()
            .await
            .expect("pragma row")
            .expect("pragma row present");
        row.get::<i64>(0).expect("pragma value")
    }

    /// Given a temp Turso database, when a client connection is obtained,
    /// then cache_size reads back -20000 and synchronous reads back
    /// NORMAL (1).
    #[tokio::test]
    async fn client_applies_cache_size_and_synchronous_pragmas() {
        let tmp = TempDir::new().expect("temp dir");
        let pool = StoreBuilder::new(tmp.path().join("test.db"))
            .build()
            .await
            .expect("build store");
        let conn = pool.client().await.expect("client");

        assert_eq!(read_pragma_i64(&conn, "cache_size").await, -20000);
        assert_eq!(read_pragma_i64(&conn, "synchronous").await, 1);
    }
}
