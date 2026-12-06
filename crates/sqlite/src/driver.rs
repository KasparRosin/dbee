//! SQLite behind the driver interface: [`SqliteDriver`], and the traits on [`SqliteConnection`]
//! and [`Canceller`], each method forwarding to the connection's own.

use std::sync::Arc;

use dbee_config::DbKind;
use dbee_core::{Catalog, ResultSet, TableRef, TableStructure};
use dbee_driver::transfer::{RowsOut, StatementDone, StreamEnd};
use dbee_driver::{ApplyError, ApplyGate, BoxFuture, Cancel, Connection, DbFuture, Driver, Limits, ServerInfo, Target, TransactionState};
use dbee_sql::Dialect;

use crate::connect::{self, Canceller, SqliteConnection};

/// The SQLite driver: a database file on this machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct SqliteDriver;

impl Driver for SqliteDriver {
    fn kinds(&self) -> &'static [DbKind] {
        &[DbKind::Sqlite]
    }

    fn connect<'a>(&'a self, target: Target<'a>) -> DbFuture<'a, Arc<dyn Connection>> {
        Box::pin(async move {
            let conn: Arc<dyn Connection> = Arc::new(connect::connect(target).await?);
            Ok(conn)
        })
    }
}

impl Connection for SqliteConnection {
    fn info(&self) -> &ServerInfo {
        SqliteConnection::info(self)
    }

    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn is_closed(&self) -> bool {
        SqliteConnection::is_closed(self)
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(SqliteConnection::close(self))
    }

    fn canceller(&self) -> Arc<dyn Cancel> {
        Arc::new(SqliteConnection::canceller(self))
    }

    fn run<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, ResultSet> {
        Box::pin(SqliteConnection::run(self, sql, limits))
    }

    fn run_untyped<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, ResultSet> {
        Box::pin(SqliteConnection::run_untyped(self, sql, limits))
    }

    fn scalar_u64<'a>(&'a self, sql: &'a str) -> DbFuture<'a, u64> {
        Box::pin(SqliteConnection::scalar_u64(self, sql))
    }

    fn load_catalog(&self) -> DbFuture<'_, Catalog> {
        Box::pin(SqliteConnection::load_catalog(self))
    }

    fn table_structure<'a>(&'a self, table: &'a TableRef) -> DbFuture<'a, TableStructure> {
        Box::pin(SqliteConnection::table_structure(self, table))
    }

    fn apply<'a>(&'a self, statements: &'a [String], gate: &'a ApplyGate) -> BoxFuture<'a, Result<u64, ApplyError>> {
        Box::pin(SqliteConnection::apply(self, statements, gate))
    }

    fn run_holding_literals<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, (ResultSet, Option<dbee_driver::HeldLiterals>)> {
        Box::pin(SqliteConnection::run_holding_literals(self, sql, limits))
    }

    fn stream<'a>(&'a self, sql: &'a str, out: RowsOut) -> DbFuture<'a, StreamEnd> {
        Box::pin(SqliteConnection::stream(self, sql, out))
    }

    fn stream_literals<'a>(&'a self, sql: &'a str, out: RowsOut) -> DbFuture<'a, StreamEnd> {
        Box::pin(SqliteConnection::stream_literals(self, sql, out))
    }

    fn schema_entries_alone<'a>(&'a self, entries: &'a [dbee_driver::SchemaEntry]) -> DbFuture<'a, Vec<bool>> {
        let entries = entries.to_vec();
        Box::pin(async move {
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| dbee_driver::DbError::Other("SQLite calls need a tokio runtime".into()))?;
            runtime.spawn_blocking(move || crate::schema_check::alone(&entries)).await.map_err(|e| dbee_driver::DbError::Other(e.to_string()))?
        })
    }

    fn transaction(&self) -> BoxFuture<'_, TransactionState> {
        Box::pin(SqliteConnection::transaction(self))
    }

    fn import_statement<'a>(&'a self, sql: &'a [u8]) -> DbFuture<'a, StatementDone> {
        Box::pin(SqliteConnection::import_statement(self, sql))
    }
}

impl Cancel for Canceller {
    fn cancel(&self) -> DbFuture<'_, ()> {
        Box::pin(Canceller::cancel(self))
    }
}
