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
        self.allowlist.line(l)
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
