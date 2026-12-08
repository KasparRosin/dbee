//! The interface every database driver implements, and that the engine holds without naming a
//! driver: [`Driver`] opens a [`Connection`], whose [`Cancel`] stops what runs on it.

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dbee_config::{ConnectionConfig, DbKind};
use dbee_core::{Catalog, Cell, Column, ResultSet, TableRef, TableStructure};
use dbee_sql::Dialect;
use dbee_ssh::Tunnel;
pub use futures_util::future::BoxFuture;

/// One row of SQLite's `sqlite_schema`: its `type`, `name` and `sql`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaEntry {
    pub kind: String,
    pub name: String,
    pub sql: String,
}

use crate::transfer::{BytesIn, Progress, RowsOut, StatementDone, StreamEnd};
use crate::{ApplyError, ApplyGate, DbError};

/// What every driver call returns: a future that fails with a [`DbError`].
pub type DbFuture<'a, T> = BoxFuture<'a, Result<T, DbError>>;

/// How long each step of opening a connection may take: the TCP connection to each address in
/// turn (as libpq's `connect_timeout`), or the tunnel's channel; the login; the session setup.
/// Also how long delivering a cancel may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// TCP keepalive on direct connections: the first probe after this long without traffic, then
/// one each [`KEEPALIVE_INTERVAL`]; the connection is dead after [`KEEPALIVE_RETRIES`] unanswered.
pub const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub const KEEPALIVE_RETRIES: u32 = 3;

/// A direct connection's socket options: no delay for small messages, and keepalive probes.
pub fn tune(tcp: &tokio::net::TcpStream) -> std::io::Result<()> {
    tcp.set_nodelay(true)?;
    let keepalive = socket2::TcpKeepalive::new().with_time(KEEPALIVE_IDLE).with_interval(KEEPALIVE_INTERVAL).with_retries(KEEPALIVE_RETRIES);
    socket2::SockRef::from(tcp).set_tcp_keepalive(&keepalive)
}

/// `step`, or a [`DbError::Connect`] saying that `what` did not answer within `limit`.
pub async fn within<T>(limit: Duration, what: &str, step: impl Future<Output = Result<T, DbError>>) -> Result<T, DbError> {
    tokio::time::timeout(limit, step).await.unwrap_or_else(|_| Err(DbError::Connect(format!("{what} did not answer within {} s", limit.as_secs()))))
}

/// The first of `addrs`, in turn, that takes a TCP connection within `limit` each, [`tune`]d.
pub async fn connect_first(addrs: &[SocketAddr], limit: Duration) -> Result<(tokio::net::TcpStream, SocketAddr), DbError> {
    let mut last = DbError::Connect("the host name gave no address".into());
    for &addr in addrs {
        let connecting = async {
            tokio::net::TcpStream::connect(addr).await.and_then(|tcp| tune(&tcp).map(|()| tcp)).map_err(|e| DbError::Connect(e.to_string()))
        };
        match within(limit, &addr.to_string(), connecting).await {
            Ok(tcp) => return Ok((tcp, addr)),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Caps on what one run keeps: rows, and bytes of memory its columns and kept rows hold, as
/// [`column_cost`], [`ROW_COST`] and [`cell_cost`] count them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_rows: usize,
    pub max_bytes: usize,
}

/// What a heap block for `len` bytes of text takes as glibc's allocator holds it, the one dbee's
/// builds on Linux use: an 8-byte header, in multiples of 16 bytes, 32 at the least.
fn text_block(len: usize) -> usize {
    len.saturating_add(8).checked_next_multiple_of(16).unwrap_or(usize::MAX).max(32)
}

/// What a kept cell holds, as the byte caps count it: its slot, and its text of `len` bytes
/// (`None` for NULL) in its heap block ([`text_block`]). An empty text takes no heap block.
pub fn cell_cost(len: Option<usize>) -> usize {
    let text = match len {
        None | Some(0) => 0,
        Some(len) => text_block(len),
    };
    size_of::<Cell>().saturating_add(text)
}

/// What a kept row holds beside its cells.
pub const ROW_COST: usize = size_of::<Vec<Cell>>();

/// What a result column holds, as the byte caps count it: the column and its names.
pub fn column_cost(c: &Column) -> usize {
    [size_of::<Column>(), c.name.len(), c.base_type.len(), c.type_label.len()].into_iter().fold(0, usize::saturating_add)
}

/// What `r`'s columns and rows hold, as the byte caps count it.
pub fn result_cost(r: &ResultSet) -> usize {
    let columns = r.columns.iter().map(column_cost).fold(0, usize::saturating_add);
    let rows = r.rows.iter().map(|row| row.iter().map(|c| cell_cost(c.as_ref().map(String::len))).fold(ROW_COST, usize::saturating_add));
    rows.fold(columns, usize::saturating_add)
}

/// The query editor's caps: 10,000 rows or 256 MiB held.
pub const QUERY_LIMITS: Limits = Limits { max_rows: 10_000, max_bytes: 256 * 1024 * 1024 };

/// A table page: 100 rows plus one, so the caller can tell whether another page exists.
pub const PAGE_LIMITS: Limits = Limits { max_rows: 101, max_bytes: 256 * 1024 * 1024 };

/// Catalog queries: far above any real catalog (5 million rows a query, 512 MiB held by all the
/// queries of one read together, [`crate::catalog::CatalogBudget`]), since a catalog is never
/// cut. A result that still hits them is an error, never a partial catalog.
pub const CATALOG_LIMITS: Limits = Limits { max_rows: 5_000_000, max_bytes: 512 * 1024 * 1024 };

/// What protects the link to the server, as the connection found it, from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TlsState {
    /// No TLS: what is sent can be read and changed on the way.
    Off,
    /// TLS, with a certificate dbee did not check: encrypted, but whoever answered could be anyone.
    Unchecked,
    /// TLS, with the certificate checked against the CA file but not the server's name
    /// (`verify-ca`, `require` with a CA file): any certificate from that CA passes.
    CertificateChecked,
    /// TLS, with the server's certificate and its name checked (`verify-full`).
    Checked,
}

impl TlsState {
    /// The id the control channel shows: `off`, `unchecked`, `certificateChecked` or `checked`.
    pub fn id(self) -> &'static str {
        match self {
            TlsState::Off => "off",
            TlsState::Unchecked => "unchecked",
            TlsState::CertificateChecked => "certificateChecked",
            TlsState::Checked => "checked",
        }
    }
}

/// What the server said about itself when the connection opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// The product as the server reports itself: `PostgreSQL`, `MySQL`, `MariaDB` or `SQLite`.
    pub product: String,
    /// The version as the driver shows it beside the product: Postgres's as it prints it (`14.12`,
    /// `18.0 (Debian 18.0-1)`), MySQL's and MariaDB's numbers alone (`8.0.46`, `13.0.2`).
    pub version: String,
    /// The version as one number that grows with it, e.g. Postgres's `server_version_num`
    /// `140012`.
    pub version_num: u32,
    /// New transactions are read-only: set by dbee for a read-only connection, or by the server.
    pub read_only: bool,
    /// Things the user should know, e.g. that the server is older than dbee supports.
    pub warnings: Vec<String>,
    /// TLS on the link to the server; `None` for a database without one, a file.
    pub tls: Option<TlsState>,
    /// The link never leaves this machine: a Unix socket, or a loopback address the connection
    /// reached.
    pub local: bool,
}

/// Whether a connection's session is in a transaction, as the server last reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionState {
    /// No transaction is open: each statement commits on its own.
    Idle,
    /// A transaction is open.
    Open,
    /// A transaction is open and a statement in it failed, so the server refuses every statement
    /// until a ROLLBACK (Postgres only).
    Failed,
    /// The driver cannot tell.
    Unknown,
}

/// What a connection is for. A driver may set its session up differently for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// The catalog, table pages, counts and Apply.
    Browse,
    /// A query tab's statements.
    Query,
    /// An export's, an import's or a dump file's statements. MySQL and MariaDB: the
    /// browse connection's strict `sql_mode` with `NO_BACKSLASH_ESCAPES`, `autocommit = 0`, and no
    /// schema tracking. Postgres and SQLite set it up as [`Purpose::Query`].
    Transfer,
}

/// Where and how to connect. `password` is the database password (never stored in `config`);
/// `tunnel` is the open SSH tunnel when `config.ssh` is set; `create_file` lets a file database
/// make its file when it does not exist yet. `allowed_dirs`, in an isolated run, are the only
/// folders a database file may lie in: a file driver checks its file against them inside its
/// open ([`crate::allowed_file`]) and opens the path that check resolved, and then keeps the
/// connection's SQL from opening or making any other file. A server database's driver ignores it.
#[derive(Clone)]
pub struct Target<'a> {
    pub config: &'a ConnectionConfig,
    pub password: Option<&'a str>,
    pub tunnel: Option<Arc<Tunnel>>,
    pub purpose: Purpose,
    pub create_file: bool,
    pub allowed_dirs: Option<&'a [PathBuf]>,
}

impl std::fmt::Debug for Target<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("config", &self.config)
            .field("password", &self.password.map(|_| "<redacted>"))
            .field("tunnel", &self.tunnel)
            .field("purpose", &self.purpose)
            .field("create_file", &self.create_file)
            .field("allowed_dirs", &self.allowed_dirs)
            .finish()
    }
}

/// A database driver: it opens connections for the database types it serves (a family, such as
/// MySQL and MariaDB).
pub trait Driver: Send + Sync + 'static {
    /// The connection types this driver opens.
    fn kinds(&self) -> &'static [DbKind];
    fn connect<'a>(&'a self, target: Target<'a>) -> DbFuture<'a, Arc<dyn Connection>>;

    /// A connection to read the server's databases through ([`Connection::list_databases`]),
    /// opened as the driver's list needs, whatever database `target` names. `None` for a driver
    /// whose connection is one database, which has no list.
    fn list_connection<'a>(&'a self, _target: Target<'a>) -> DbFuture<'a, Option<Arc<dyn Connection>>> {
        Box::pin(async { Ok(None) })
    }

    /// SQLite only; other drivers refuse. Copies the database in the file `from` into `to`, a
    /// file that is empty or not there yet, with SQLite's own `VACUUM INTO`, through a connection
    /// of its own that opens `from` read-only as [`Driver::connect`] opens a file and may attach
    /// no file but `to`. The copy holds what was committed in `from` when it started, with the
    /// rowids, `sqlite_sequence`, `sqlite_stat1` and the header's settings; SQLite carries no WAL
    /// mode over and does not sync the copy. `allowed_dirs` as in [`Target`]. `stopped` is asked
    /// while it runs: once it answers `true` the copy ends in [`DbError::Cancelled`], and what it
    /// wrote into `to` is the caller's to remove.
    fn copy_file<'a>(&'a self, _from: &'a Path, _to: &'a Path, _allowed_dirs: Option<&'a [PathBuf]>, _stopped: Stopped) -> DbFuture<'a, ()> {
        Box::pin(async { Err(DbError::Other("only SQLite copies a database file".into())) })
    }

    /// SQLite only; other drivers refuse. Makes the database in `file`, a new empty file, from
    /// `sql`, the text of a `.sql` file (no NUL in it), run by SQLite itself statement by
    /// statement on a connection of its own, which may attach and detach no file, load no
    /// extension and move none of SQLite's own files; anything else the text does, it does to
    /// `file`, its schema table included. Each statement's length is added to `progress.bytes`
    /// as it is run. Then the file is closed, opened again as [`Driver::connect`] opens a file
    /// and checked by SQLite (`PRAGMA integrity_check`, `PRAGMA foreign_key_check`): what the
    /// checks found is in the answer. The first statement SQLite refuses ends it in its error;
    /// `stopped` is asked as it runs and ends it in [`DbError::Cancelled`]. A file it failed on
    /// is the caller's to remove.
    fn run_file<'a>(
        &'a self,
        _file: &'a Path,
        _sql: String,
        _allowed_dirs: Option<&'a [PathBuf]>,
        _progress: Arc<Progress>,
        _stopped: Stopped,
    ) -> DbFuture<'a, FileRan> {
        Box::pin(async { Err(DbError::Other("only SQLite runs a .sql file itself".into())) })
    }
}

/// Asked while a long driver call runs: `true` stops it.
pub type Stopped = Arc<dyn Fn() -> bool + Send + Sync>;

/// What [`Driver::run_file`] made of a `.sql` file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileRan {
    /// The text ended inside a transaction it began (its `COMMIT` missing, as in a file cut
    /// short): closing the file rolled that transaction back, and nothing was checked.
    pub unfinished: bool,
    /// Why the database the text made does not pass SQLite's check: it does not open again as a
    /// database, or `PRAGMA integrity_check`'s first line. `None` when it passes.
    pub damaged: Option<String>,
    /// Rows whose foreign keys reference nothing, if any.
    pub dangling: Option<Dangling>,
}

/// Rows whose foreign keys reference nothing (`PRAGMA foreign_key_check`): how many, and the
/// first one's table and the table it references.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dangling {
    pub rows: u64,
    pub table: String,
    pub parent: String,
}

/// An open connection. Operations on it never interleave; dropping the last handle closes it.
pub trait Connection: Send + Sync + 'static {
    fn info(&self) -> &ServerInfo;
    /// The SHA-256 of the certificate the server showed in the TLS handshake and the connection's
    /// check accepted; `None` without TLS, and for a driver that keeps none (MySQL's and
    /// MariaDB's keep it).
    fn tls_fingerprint(&self) -> Option<[u8; 32]> {
        None
    }
    /// The SQL rules of the server this connection reached.
    fn dialect(&self) -> Dialect;
    /// The connection has ended; every further operation fails with [`DbError::ConnectionLost`].
    fn is_closed(&self) -> bool;
    /// Cancels whatever runs on this connection at the time of the call.
    fn canceller(&self) -> Arc<dyn Cancel>;
    /// Typed columns; caps as `limits`. The last row-returning statement's rows are kept.
    fn run<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, ResultSet>;
    /// Columns untyped (table pages take them from the catalog).
    fn run_untyped<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, ResultSet>;
    /// [`Connection::run`], with what a SQL file needs to write each kept value as the literal of
    /// its own type, for an engine whose values each keep one whatever their column declares
    /// (SQLite), counted against `limits.max_bytes` with the rows. `None` from drivers whose
    /// values take their column's type.
    fn run_holding_literals<'a>(&'a self, sql: &'a str, limits: Limits) -> DbFuture<'a, (ResultSet, Option<crate::HeldLiterals>)> {
        Box::pin(async move { Ok((self.run(sql, limits).await?, None)) })
    }
    /// The first cell of the first row as an unsigned integer (a count).
    fn scalar_u64<'a>(&'a self, sql: &'a str) -> DbFuture<'a, u64>;
    fn load_catalog(&self) -> DbFuture<'_, Catalog>;
    /// The indexes and triggers of `table`, which the catalog does not hold: read when asked, with
    /// the catalog's budget ([`crate::structure`]). A table that does not exist has none.
    fn table_structure<'a>(&'a self, _table: &'a TableRef) -> DbFuture<'a, TableStructure> {
        Box::pin(async { Err(DbError::Other("this connection cannot read a table's indexes and triggers".into())) })
    }
    /// The databases of the server this connection reached, by name, to choose one from. A
    /// connection that is one database lists none.
    fn list_databases(&self) -> DbFuture<'_, Vec<String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// All or nothing; each statement must change exactly one row. Stops before COMMIT if `gate` is cancelled.
    fn apply<'a>(&'a self, statements: &'a [String], gate: &'a ApplyGate) -> BoxFuture<'a, Result<u64, ApplyError>>;
    /// Runs `sql`, exactly one statement, and sends its columns into `out`, then its rows in
    /// batches of at most [`BATCH_ROWS`](crate::transfer::BATCH_ROWS) rows and
    /// [`BATCH_BYTES`](crate::transfer::BATCH_BYTES) (a larger row is a batch of its own), holding
    /// no more than the batch it fills and one row while `out` is full: a reader that is behind
    /// holds the driver, and through it the server, back. Runs in the session's transaction when
    /// one is open; stopped through [`Connection::canceller`]. A reader that goes away ends it in
    /// [`DbError::Cancelled`]; each driver says what that leaves of the connection. Drivers that do
    /// not stream yet refuse.
    fn stream<'a>(&'a self, _sql: &'a str, _out: RowsOut) -> DbFuture<'a, StreamEnd> {
        Box::pin(async { Err(DbError::Other("this connection cannot stream rows yet".into())) })
    }
    /// [`Connection::stream`], each value sent as the engine's own SQL literal of the value as it
    /// is stored, NULL as `None`: for an engine whose values each keep a type of their own,
    /// whatever their column declares (SQLite), so that a file of `INSERT`s loads back the same
    /// types and values. Drivers whose values take their column's type refuse.
    fn stream_literals<'a>(&'a self, _sql: &'a str, _out: RowsOut) -> DbFuture<'a, StreamEnd> {
        Box::pin(async { Err(DbError::Other("this connection cannot stream values as SQL literals".into())) })
    }
    /// SQLite: for each of `entries`, in order, whether SQLite itself reads its SQL as exactly one
    /// statement with nothing after it, and whether, built into a scratch database that holds the
    /// entries before it, that statement makes exactly that object (its type and name, besides
    /// what SQLite adds for it: automatic indexes, `sqlite_sequence`, a virtual table's shadow
    /// tables). An entry SQLite cannot build there (an unknown module or function) is judged by
    /// the first part alone. The connection's own database is not touched. Other drivers refuse.
    fn schema_entries_alone<'a>(&'a self, _entries: &'a [SchemaEntry]) -> DbFuture<'a, Vec<bool>> {
        Box::pin(async { Err(DbError::Other("this connection has no SQLite schema to check".into())) })
    }
    /// Sets the session setting `name` to `value`, both sent as bound values in one statement,
    /// so no text of theirs is read as SQL and no session setting changes how they are read.
    /// Drivers without settings of this kind refuse.
    fn set_setting<'a>(&'a self, _name: &'a str, _value: &'a str) -> DbFuture<'a, ()> {
        Box::pin(async { Err(DbError::Other("this connection has no settings set by value".into())) })
    }
    /// Whether the session is in a transaction, as the server reported it at the end of the last
    /// operation: Postgres in each ReadyForQuery, MySQL and MariaDB in each OK and EOF packet (an
    /// error's packet has no report, so the driver asks with a ping), SQLite in its autocommit flag.
    /// No statement is sent. `Unknown` when the driver cannot tell, as on a closed connection.
    fn transaction(&self) -> BoxFuture<'_, TransactionState>;
    /// Ends the session for sure, whatever state its last operation left it in: every later
    /// operation fails with [`DbError::ConnectionLost`], and a transaction left open is rolled
    /// back. A server's session ends with its socket, and a server rolls back what a session
    /// left open when the session ends; SQLite rolls back in-process. For a caller that must
    /// know an operation that failed half-way changed nothing before it says so, when the
    /// connection may no longer carry a `ROLLBACK` (a protocol exchange that went out of step).
    fn close(&self) -> BoxFuture<'_, ()>;

    /// Runs one statement of a dump file as **one** protocol message that the server itself
    /// refuses to read as two commands, so a text the import's splitter read differently from the
    /// server fails instead of running a statement nobody checked. Postgres: an unnamed
    /// Parse/Bind/Execute/Sync (extended protocol); MySQL and MariaDB: one `COM_QUERY` on a
    /// connection without `CLIENT_MULTI_STATEMENTS`; SQLite: one prepare, refused when text is left
    /// after the statement. Rows it returns are read and dropped. Bytes, not text: MySQL dumps
    /// carry raw bytes in string literals; Postgres and SQLite refuse text that is not UTF-8.
    /// A driver without it refuses.
    fn import_statement<'a>(&'a self, _sql: &'a [u8]) -> DbFuture<'a, StatementDone> {
        Box::pin(async { Err(DbError::Other("this connection cannot run a dump file's statements".into())) })
    }
    /// [`Connection::import_statement`] for each of `sql`, in order, stopping at the first error:
    /// the rows changed in all, or the index of the statement that failed and its error. Postgres
    /// keeps up to [`PIPELINE`](crate::transfer::PIPELINE) in flight; the others run them one by one.
    fn import_statements<'a>(&'a self, sql: &'a [Vec<u8>]) -> BoxFuture<'a, Result<u64, (usize, DbError)>> {
        Box::pin(async move {
            let mut rows = 0u64;
            for (i, one) in sql.iter().enumerate() {
                let done = self.import_statement(one).await.map_err(|e| (i, e))?;
                rows = rows.saturating_add(done.rows_affected.unwrap_or(0));
            }
            Ok(rows)
        })
    }
    /// Postgres: runs `sql`, a `COPY … FROM STDIN`, with `data` as its COPY data, sent verbatim
    /// until the channel ends; the rows copied. Other drivers refuse.
    fn copy_in<'a>(&'a self, _sql: &'a str, _data: BytesIn) -> DbFuture<'a, u64> {
        Box::pin(async { Err(DbError::Other("this connection has no COPY".into())) })
    }
}

/// The error of a cancel request that was not delivered within [`CONNECT_TIMEOUT`].
pub fn cancel_not_delivered() -> DbError {
    DbError::Other(format!("the cancel request was not delivered within {} s", CONNECT_TIMEOUT.as_secs()))
}

/// Stops the statement running on one connection, from outside it. Holds no lock.
pub trait Cancel: Send + Sync + 'static {
    /// `Ok` means the cancel was delivered; the statement then fails with the server's interrupt
    /// (a [`DbError::Server`] marked [`Meaning::Interrupted`](crate::Meaning::Interrupted)) or
    /// with [`DbError::Cancelled`], unless it finished first.
    fn cancel(&self) -> DbFuture<'_, ()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_that_times_out_says_so_and_is_no_connect_error() {
        let e = cancel_not_delivered();
        assert_eq!(e.to_string(), "the cancel request was not delivered within 15 s");
        assert_eq!(e.code(), "other");
    }

    // socket2 reads the keepalive times back on Unix only.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn direct_connections_have_keepalive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        tune(&tcp).unwrap();
        let sock = socket2::SockRef::from(&tcp);
        assert!(tcp.nodelay().unwrap() && sock.keepalive().unwrap());
        let set = (sock.tcp_keepalive_time().unwrap(), sock.tcp_keepalive_interval().unwrap(), sock.tcp_keepalive_retries().unwrap());
        assert_eq!(set, (KEEPALIVE_IDLE, KEEPALIVE_INTERVAL, KEEPALIVE_RETRIES));
    }

    /// An address that takes no connection: a listener whose queue is full, so the kernel drops
    /// the next SYN (Linux). The streams keep the queue full.
    #[cfg(target_os = "linux")]
    fn silent_address() -> (socket2::Socket, SocketAddr, Vec<std::net::TcpStream>) {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        socket.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
        socket.listen(0).unwrap();
        let addr = socket.local_addr().unwrap().as_socket().unwrap();
        let mut queued = Vec::new();
        for _ in 0..4 {
            match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
                Ok(s) => queued.push(s),
                Err(_) => break,
            }
        }
        (socket, addr, queued)
    }

    /// The limit holds for each address in turn: one that takes no connection gives way to the
    /// next, as libpq's `connect_timeout` does.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn each_address_has_the_connect_limit() {
        let (_silent, silent, _queued) = silent_address();
        let answering = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = answering.local_addr().unwrap();
        let reached = connect_first(&[silent, good], Duration::from_millis(300)).await.map(|(_, addr)| addr);
        assert_eq!(reached, Ok(good));
        let e = connect_first(&[silent], Duration::from_millis(300)).await.err().unwrap();
        assert_eq!(e, DbError::Connect(format!("{silent} did not answer within 0 s")));
    }

    #[test]
    fn a_kept_cell_costs_its_slot_and_its_block() {
        // A NULL or empty cell holds its 24-byte slot, though it has no text.
        assert_eq!(cell_cost(None), 24);
        assert_eq!(cell_cost(Some(0)), 24);
        // A text takes a heap block as glibc holds it: an 8-byte header, in multiples of 16, 32 at
        // the least.
        assert_eq!(cell_cost(Some(1)), 24 + 32);
        assert_eq!(cell_cost(Some(24)), 24 + 32);
        assert_eq!(cell_cost(Some(25)), 24 + 48);
        assert_eq!(cell_cost(Some(100)), 24 + 112);
        assert_eq!(cell_cost(Some(usize::MAX)), usize::MAX);
        let c = Column { name: "id".into(), base_type: "int4".into(), type_label: "integer".into(), class: dbee_core::TypeClass::Number };
        assert_eq!(column_cost(&c), size_of::<Column>() + 2 + 4 + 7);
        let r = ResultSet { columns: vec![c.clone()], rows: vec![vec![None], vec![Some("x".into())]], ..ResultSet::default() };
        assert_eq!(result_cost(&r), column_cost(&c) + 2 * ROW_COST + 24 + 56);
    }

    #[test]
    fn m1_limits_and_timeout() {
        assert_eq!(QUERY_LIMITS, Limits { max_rows: 10_000, max_bytes: 256 * 1024 * 1024 });
        assert_eq!(PAGE_LIMITS, Limits { max_rows: 101, max_bytes: 256 * 1024 * 1024 });
        assert_eq!(CATALOG_LIMITS, Limits { max_rows: 5_000_000, max_bytes: 512 * 1024 * 1024 });
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(15));
    }

    /// A driver that opens nothing and says nothing about its databases.
    struct Silent;

    impl Driver for Silent {
        fn kinds(&self) -> &'static [DbKind] {
            &[DbKind::Sqlite]
        }

        fn connect<'a>(&'a self, _target: Target<'a>) -> DbFuture<'a, Arc<dyn Connection>> {
            Box::pin(async { Err(DbError::Other("opens nothing".into())) })
        }
    }

    #[test]
    fn a_driver_lists_no_databases_unless_it_says_how() {
        use futures_util::FutureExt as _;
        let config = ConnectionConfig::default();
        let target = Target { config: &config, password: None, tunnel: None, purpose: Purpose::Browse, create_file: false, allowed_dirs: None };
        assert!(matches!(Silent.list_connection(target).now_or_never(), Some(Ok(None))));
    }

    #[test]
    fn target_debug_hides_the_password() {
        let config = ConnectionConfig::default();
        let dirs = [PathBuf::from("/run/allowed")];
        let t = Target {
            config: &config,
            password: Some("hunter2"),
            tunnel: None,
            purpose: Purpose::Query,
            create_file: false,
            allowed_dirs: Some(&dirs),
        };
        let shown = format!("{t:?}");
        assert!(!shown.contains("hunter2") && shown.contains("<redacted>") && shown.contains("Query"), "{shown}");
        assert!(shown.contains("/run/allowed"), "{shown}");
    }
}
