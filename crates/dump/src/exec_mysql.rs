//! A MySQL or MariaDB dump file's statements run into a database of the load's own: the
//! executor ([`crate::exec`]) with the family's allowlist ([`dbee_sql::dumpfilter::mysql`]).
//!
//! The load connection is dbee's own, opened on the new database; it never asks for
//! `CLIENT_MULTI_STATEMENTS` (each statement is one `COM_QUERY` the server refuses to read as
//! two) nor `CLIENT_LOCAL_FILES` (the server cannot ask dbee for a file). MySQL commits each
//! statement as it runs: what keeps a failed load from leaving anything is the caller, which
//! drops the new database.

use dbee_sql::dumpfilter::Verdict;
use dbee_sql::dumpfilter::mysql::{Filter as Allowlist, Target};
use dbee_sql::splitter::{Line, Statement};

use crate::exec::Filter;

/// The MySQL-family allowlist for a load into `database`, with the server's other databases.
pub struct MysqlFilter {
    allowlist: Allowlist,
    database: String,
    others: Vec<String>,
    own: Option<String>,
}

impl MysqlFilter {
    /// `others`: every database of the server the login can see; `database`, the new one, is
    /// left out of them. `own`: the database the file's header says it was made from.
    pub fn new(database: &str, others: Vec<String>, own: Option<String>) -> MysqlFilter {
        let others = others.into_iter().filter(|d| d != database).collect();
        MysqlFilter { allowlist: Allowlist::new(), database: database.to_owned(), others, own }
    }

    /// How many column defaults were made to read the new database's sequence (a rewrite of the
    /// statement the executor runs; the file's bytes, which progress and the trailer check read,
    /// are not changed), and the first table that has one.
    pub fn repointed(&self) -> (u64, Option<&str>) {
        self.allowlist.repointed()
    }
}

impl Filter for MysqlFilter {
    fn statement(&mut self, st: &Statement) -> Verdict {
        let t = Target { database: &self.database, others: &self.others, own: self.own.as_deref() };
        self.allowlist.statement(st, &t)
    }
    fn line(&mut self, l: &Line) -> Verdict {
        dbee_sql::dumpfilter::mysql::line(l)
    }
    /// The server's word on how the session reads text, after each `SET` and each statement whose
    /// answer says backslashes are plain: whatever the file did to get there, a session that
    /// reads quotes, backslashes or bytes otherwise than the allowlist does stops the load.
    fn session(&mut self, sql_mode: &str, charsets: &[&str]) -> Result<(), String> {
        match dbee_sql::dumpfilter::mysql::session_refused(sql_mode, charsets) {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use dbee_core::{Catalog, ResultSet};
    use dbee_driver::transfer::{Progress, StatementDone};
    use dbee_driver::{ApplyError, ApplyGate, BoxFuture, Cancel, Connection, DbError, DbFuture, Limits, ServerInfo, TransactionState};
    use dbee_sql::Dialect;
    use dbee_sql::dumpfilter::trailer::Maker;

    use super::MysqlFilter;
    use crate::exec::{self, Exec, ExecError};

    /// A MySQL-family session that runs every statement it is sent and answers every query with
    /// one row: a session reading UTF-8 in the default mode the first time (the check before the
    /// file's first statement), `answer` from then on, as the server's session state would read.
    struct Session {
        info: ServerInfo,
        answer: [&'static str; 4],
        sent: Mutex<Vec<String>>,
    }

    struct NoCancel;

    impl Cancel for NoCancel {
        fn cancel(&self) -> DbFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    impl Session {
        fn new(answer: [&'static str; 4]) -> Session {
            let info = ServerInfo {
                product: "MySQL".into(),
                version: "8.0.0".into(),
                version_num: 80000,
                read_only: false,
                warnings: Vec::new(),
                tls: None,
                local: true,
            };
            Session { info, answer, sent: Mutex::new(Vec::new()) }
        }
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }
        fn log(&self, sql: &str) {
            self.sent.lock().unwrap_or_else(PoisonError::into_inner).push(sql.to_owned());
        }
    }

    impl Connection for Session {
        fn info(&self) -> &ServerInfo {
            &self.info
        }
        fn dialect(&self) -> Dialect {
            Dialect::MySql
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn canceller(&self) -> Arc<dyn Cancel> {
            Arc::new(NoCancel)
        }
        fn run<'a>(&'a self, _: &'a str, _: Limits) -> DbFuture<'a, ResultSet> {
            Box::pin(async { Err(DbError::Other("not in this test".into())) })
        }
        fn run_untyped<'a>(&'a self, sql: &'a str, _: Limits) -> DbFuture<'a, ResultSet> {
            self.log(sql);
            let first = self.sent().iter().filter(|s| s.contains("@@SESSION.sql_mode")).count() == 1;
            let answer = if first { UTF8 } else { self.answer };
            let row = answer.iter().map(|a| Some((*a).to_owned())).collect();
            Box::pin(async move { Ok(ResultSet { rows: vec![row], rows_seen: 1, complete: true, ..ResultSet::default() }) })
        }
        fn scalar_u64<'a>(&'a self, _: &'a str) -> DbFuture<'a, u64> {
            Box::pin(async { Err(DbError::Other("not in this test".into())) })
        }
        fn load_catalog(&self) -> DbFuture<'_, Catalog> {
            Box::pin(async { Ok(Catalog::default()) })
        }
        fn apply<'a>(&'a self, _: &'a [String], _: &'a ApplyGate) -> BoxFuture<'a, Result<u64, ApplyError>> {
            Box::pin(async { Err(ApplyError { index: 0, error: DbError::Other("not in this test".into()) }) })
        }
        fn transaction(&self) -> BoxFuture<'_, TransactionState> {
            Box::pin(async { TransactionState::Idle })
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
        fn import_statement<'a>(&'a self, sql: &'a [u8]) -> DbFuture<'a, StatementDone> {
            self.log(&String::from_utf8_lossy(sql));
            Box::pin(async { Ok(StatementDone { rows_affected: Some(0), no_backslash_escapes: Some(false) }) })
        }
    }

    /// A session reading UTF-8 in the default mode.
    const UTF8: [&str; 4] = ["", "utf8mb4", "utf8mb4", "utf8mb4_0900_ai_ci"];

    const FILE: &str = "SET NAMES utf8mb4;\nCREATE TABLE t (a int);\n-- Dump completed on 2026-12-06 12:00:00\n";

    /// Runs [`FILE`] into `loaded` on a session that answers `answer` when asked how it reads text.
    fn run(answer: [&'static str; 4]) -> (Result<exec::Done, ExecError>, Vec<String>) {
        let conn = Session::new(answer);
        let mut filter = MysqlFilter::new("loaded", Vec::new(), None);
        let (progress, gate) = (Progress::new(None, None, None), ApplyGate::default());
        let file = std::path::Path::new("piped.sql");
        let x = Exec { conn: &conn, file, maker: Maker::MysqlDump, filter: &mut filter, progress: &progress, gate: &gate };
        let out: Box<dyn std::io::Read + Send> = Box::new(std::io::Cursor::new(FILE.as_bytes().to_vec()));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build();
        let done = match rt {
            Ok(rt) => rt.block_on(exec::run_piped(x, out)),
            Err(e) => panic!("no runtime: {e}"),
        };
        (done, conn.sent())
    }

    /// Every statement of the file passes the allowlist, which takes `SET NAMES utf8mb4` to leave
    /// the session reading quotes and bytes as it does. The server is asked after the `SET`, and
    /// when its answer differs (a quote mode, a character set whose bytes hide a quote) the load
    /// stops there: the next statement is never sent.
    #[test]
    fn a_session_the_server_says_reads_text_otherwise_stops_the_load_after_its_set() {
        let (done, sent) = run(UTF8);
        assert!(done.is_ok(), "{done:?}");
        assert!(sent.iter().any(|s| s.contains("CREATE TABLE")), "{sent:?}");
        assert_eq!(sent.iter().filter(|s| s.contains("@@SESSION.sql_mode")).count(), 2, "asked before the file and after the SET: {sent:?}");
        for (answer, says) in [
            (["ANSI_QUOTES", "utf8mb4", "utf8mb4", "utf8mb4_0900_ai_ci"], "ANSI_QUOTES"),
            (["NO_BACKSLASH_ESCAPES", "utf8mb4", "utf8mb4", "utf8mb4_0900_ai_ci"], "NO_BACKSLASH_ESCAPES"),
            (["", "sjis", "sjis", "sjis_japanese_ci"], "sjis"),
            (["", "utf8mb4", "gbk", "gbk_chinese_ci"], "gbk"),
        ] {
            let (done, sent) = run(answer);
            match done {
                Err(ExecError::Refused { why, line, .. }) => {
                    assert!(why.contains(says), "{answer:?}: {why}");
                    assert_eq!(line, 1, "{answer:?}");
                }
                other => panic!("{answer:?}: not stopped: {other:?}"),
            }
            assert!(!sent.iter().any(|s| s.contains("CREATE TABLE")), "{answer:?}: the next statement was sent: {sent:?}");
        }
    }
}
