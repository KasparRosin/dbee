//! The version rules: which found tool a run needs, and why each other one
//! does not fit.

use std::cmp::Reverse;

use super::{Client, Found, ToolFamily, Version, product};

/// A Postgres custom-format archive's format version, from its header (`1.16`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ArchiveFormat {
    pub major: u8,
    pub minor: u8,
}

/// The newest archive format each `pg_restore` reads, by the first major that reads it
/// (PostgreSQL's `K_VERS_1_*`): 12 to 15 write and read 1.14, 16 adds 1.15, 17 and 18 1.16.
/// Older tools read at most 1.13. A major newer than the last row is newer than dbee knows, and is
/// taken to read any format: `pg_restore` itself refuses one it cannot.
const READS: &[(u32, ArchiveFormat)] =
    &[(12, ArchiveFormat { major: 1, minor: 14 }), (16, ArchiveFormat { major: 1, minor: 15 }), (17, ArchiveFormat { major: 1, minor: 16 })];

/// The newest Postgres major whose formats dbee knows.
const NEWEST_KNOWN_PG: u32 = 18;

/// Whether `pg_restore` of `major` reads `archive`.
fn reads(major: u32, archive: ArchiveFormat) -> bool {
    if major > NEWEST_KNOWN_PG {
        return true;
    }
    let newest = READS.iter().rev().find(|(first, _)| *first <= major).map_or(ArchiveFormat { major: 1, minor: 13 }, |(_, f)| *f);
    archive <= newest
}

/// The first minor of each `pg_dump` major whose plain SQL output starts with `\restrict`: psql
/// then runs no meta-command (`\!` among them) that a hostile server's object names or comments
/// could put into the file. Every major after the last row has it from its first release.
const RESTRICT_FIX: &[(u32, u32)] = &[(13, 22), (14, 19), (15, 14), (16, 10), (17, 6)];
/// The first major of [`RESTRICT_FIX`]: older majors never got the fix.
const RESTRICT_FIRST: u32 = 13;

/// The lowest `pg_dump` of `major` with the fix (`16.10`); for a major older than every row, the
/// first fixed release of the oldest; `None` for a major that always had it.
fn restrict_fix(major: u32) -> Option<(u32, u32)> {
    if major < RESTRICT_FIRST {
        return RESTRICT_FIX.first().copied();
    }
    RESTRICT_FIX.iter().find(|(m, _)| *m == major).copied()
}

/// The first release of each MySQL series whose `mysqldump` keeps a hostile server's names and
/// comments from running client commands (`\\!`, `system`) when the file is loaded with `mysql`
/// (CVE-2024-21096: "8.0.36 and prior and 8.3.0 and prior" affected; 8.0.37 and 8.4.0 fixed).
/// 5.7 and the 8.1 to 8.3 series never got it.
const MY_CLIENT_FIX: &[Version] = &[Version { major: 8, minor: 0, patch: 37 }, Version { major: 8, minor: 4, patch: 0 }];
/// The same for `mariadb-dump`, which from these releases starts its file with the line that puts
/// the `mariadb` client in sandbox mode (MDEV-33727). 10.4, 10.7 to 10.10 and 11.3 never got it.
const MARIADB_CLIENT_FIX: &[Version] = &[
    Version { major: 10, minor: 5, patch: 25 },
    Version { major: 10, minor: 6, patch: 18 },
    Version { major: 10, minor: 11, patch: 8 },
    Version { major: 11, minor: 0, patch: 6 },
    Version { major: 11, minor: 1, patch: 5 },
    Version { major: 11, minor: 2, patch: 4 },
    Version { major: 11, minor: 4, patch: 2 },
];

/// The lowest MySQL-family tool version with the client-command fix in the series of `v` or
/// after it: the series' own fixed release; for a series that never got it, the next series'; a
/// series newer than every row had it from its first release (`None`).
fn client_fix(family: ToolFamily, v: Version) -> Option<Version> {
    let fixes = match family {
        ToolFamily::Mysql => MY_CLIENT_FIX,
        ToolFamily::Mariadb => MARIADB_CLIENT_FIX,
        ToolFamily::Postgres => return None,
    };
    fixes.iter().find(|f| (f.major, f.minor) >= (v.major, v.minor)).copied()
}

/// `v` as the dialog says a version: `8.0.37`, or `8.4` for a series' first release.
fn said(v: Version) -> String {
    if v.patch == 0 { format!("{}.{}", v.major, v.minor) } else { format!("{}.{}.{}", v.major, v.minor, v.patch) }
}

/// What a run needs a tool for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Exporting a whole database from a server of `family` at `server`, as a Postgres archive or
    /// in the MySQL-family tools' only format.
    Export { family: ToolFamily, server: Version },
    /// Exporting a Postgres database as plain SQL: as [`Need::Export`], and a `pg_dump` with the
    /// `\restrict` fix ([`RESTRICT_FIX`]), since a plain file is meant to be run by `psql`. An
    /// archive needs no such minor: it holds no psql script, and `pg_restore` reads it. A plain
    /// file is imported only by a `psql` whose help lists `\restrict` ([`Need::Import`]).
    PgPlainExport { server: Version },
    /// Importing a Postgres custom-format archive: `pg_restore`, which never connects, writes it as
    /// a script that the `psql` beside it ([`Found::client`]) runs, a `psql` as [`Need::Import`]
    /// takes one.
    PgImport { archive: ArchiveFormat },
    /// Importing a plain dump into a `family` server at `server`: the family's client found beside
    /// a dump tool ([`Found::client`]), of the server's family, whose help lists the switch that
    /// turns its own commands off ([`Client::has_switch`]). Its version is the client's own.
    Import { family: ToolFamily, server: Version },
}

impl Need {
    /// The family of the server the tool is for.
    pub fn family(&self) -> ToolFamily {
        match self {
            Need::Export { family, .. } | Need::Import { family, .. } => *family,
            Need::PgPlainExport { .. } | Need::PgImport { .. } => ToolFamily::Postgres,
        }
    }

    /// The tool the run starts: `pg_dump`, `mysqldump`, `mariadb-dump` or `pg_restore`.
    pub fn tool(&self) -> &'static str {
        match self {
            Need::Export { family: ToolFamily::Postgres, .. } | Need::PgPlainExport { .. } => "pg_dump",
            Need::Export { family: ToolFamily::Mysql, .. } => "mysqldump",
            Need::Export { family: ToolFamily::Mariadb, .. } => "mariadb-dump",
            Need::PgImport { .. } => "pg_restore",
            Need::Import { family: ToolFamily::Postgres, .. } => "psql",
            Need::Import { family: ToolFamily::Mysql, .. } => "mysql",
            Need::Import { family: ToolFamily::Mariadb, .. } => "mariadb",
        }
    }

    /// The import of a plain dump into the server this need is for: [`Need::Import`] of its family
    /// and server version (a [`Need::PgImport`], which names no server, at version 0). An export's
    /// search, turned to the client: the same folders, and TLS rules read for the client's version.
    pub fn plain_import(&self) -> Need {
        match *self {
            Need::Export { family, server } | Need::Import { family, server } => Need::Import { family, server },
            Need::PgPlainExport { server } => Need::Import { family: ToolFamily::Postgres, server },
            Need::PgImport { .. } => Need::Import { family: ToolFamily::Postgres, server: Version { major: 0, minor: 0, patch: 0 } },
        }
    }

    /// The version the rules read of `found`: its client's for [`Need::Import`], else its own.
    pub fn version_of(&self, found: &Found) -> Option<Version> {
        let reported = match self {
            Need::Import { .. } => found.client()?.reported.as_ref(),
            _ => found.reported.as_ref(),
        };
        reported.map(|r| r.version)
    }

    /// The lowest version that fits, as the dialog says it: `18` for Postgres, `8.0` for MySQL and
    /// MariaDB, the first major that reads an archive's format. For an import's client, where the
    /// help decides, the release to install: as a plain export's (Postgres) or an export's
    /// (MariaDB) of the server's series, the server's major.minor for MySQL, whose first client
    /// with the switches dbee does not know.
    pub fn at_least(&self) -> String {
        match self {
            Need::Import { family: ToolFamily::Postgres, server } => Need::PgPlainExport { server: *server }.at_least(),
            Need::Import { family: ToolFamily::Mariadb, server } => Need::Export { family: ToolFamily::Mariadb, server: *server }.at_least(),
            Need::Import { family: ToolFamily::Mysql, server } => said(Version { major: server.major, minor: server.minor, patch: 0 }),
            Need::Export { family: ToolFamily::Postgres, server } => server.major.to_string(),
            Need::PgPlainExport { server } => match restrict_fix(server.major) {
                Some((major, minor)) => format!("{major}.{minor}"),
                None => server.major.to_string(),
            },
            // At least the server's major.minor, and a release with the client-command fix.
            Need::Export { family, server } => {
                let series = Version { major: server.major, minor: server.minor, patch: 0 };
                said(client_fix(*family, series).map_or(series, |fix| fix.max(series)))
            }
            Need::PgImport { archive } => READS.iter().find(|(_, f)| f >= archive).map_or(NEWEST_KNOWN_PG.saturating_add(1), |(m, _)| *m).to_string(),
        }
    }
}

/// Why a found tool does not fit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Misfit {
    /// A tool of another family: MariaDB's `mysqldump` for a MySQL server.
    WrongFamily { is: ToolFamily, needed: ToolFamily },
    /// It did not answer `--version` with a line dbee reads (short enough).
    NoVersion,
    /// It was still running when its `--version` passed the search's limit.
    NoAnswer,
    /// Older than the server: the text is [`Need::at_least`].
    OlderThan(String),
    /// A `pg_restore` too old for the archive's format.
    CannotReadArchive(ArchiveFormat),
    /// Another user could have replaced it: what is writable by others or another account's, as
    /// [`Found::not_trusted`] says it. It was not run, not even for its version.
    NotTrusted(String),
    /// An import's client (`tool`, as it is named) whose help does not list the switch that turns
    /// its own commands off: a `family` client too old for it, or one built without it.
    ClientTooOld { tool: String, family: ToolFamily },
    /// No import client (`tool`) beside the dump tool.
    NoClient(String),
}

impl Misfit {
    /// The line the dialog shows beside the tool (`older than 18`).
    pub fn why(&self) -> String {
        match self {
            Misfit::WrongFamily { is, needed } => format!("{}'s tool, not {}'s", product(*is), product(*needed)),
            Misfit::NoVersion => "did not tell its version".into(),
            Misfit::NoAnswer => "did not answer in time; LOOK AGAIN asks it again".into(),
            Misfit::OlderThan(v) => format!("older than {v}"),
            Misfit::CannotReadArchive(a) => format!("cannot read archive format {}.{}", a.major, a.minor),
            Misfit::NotTrusted(what) => format!("not run: {what}"),
            Misfit::ClientTooOld { tool, family } => {
                let releases: Vec<String> = match family {
                    ToolFamily::Postgres => RESTRICT_FIX.iter().map(|(major, minor)| format!("{major}.{minor}")).collect(),
                    ToolFamily::Mariadb => MARIADB_CLIENT_FIX.iter().map(|v| said(*v)).collect(),
                    // The first MySQL client with `--commands` and `--system-command` is not known here.
                    ToolFamily::Mysql => Vec::new(),
                };
                let product = product(*family);
                let install = match releases.split_last() {
                    Some((newest, [])) => format!("the {product} client {newest} or newer"),
                    Some((newest, older)) => format!("the {product} client {newest} or newer (or {})", older.join(", ")),
                    None => format!("a newer {product} client"),
                };
                format!("this {tool} cannot turn off its own commands; install {install}")
            }
            Misfit::NoClient(tool) => format!("no {tool} beside it"),
        }
    }
}

impl Client {
    /// Why this client may not run an import into a `family` server, or `None`: not trusted, no
    /// version, another family's, or without the switch ([`Client::has_switch`]).
    pub fn misfit(&self, family: ToolFamily) -> Option<Misfit> {
        if let Some(what) = &self.not_trusted {
            return Some(Misfit::NotTrusted(what.clone()));
        }
        if self.no_answer {
            return Some(Misfit::NoAnswer);
        }
        let Some(r) = &self.reported else {
            return Some(Misfit::NoVersion);
        };
        if r.family != family {
            return Some(Misfit::WrongFamily { is: r.family, needed: family });
        }
        (!self.has_switch).then(|| Misfit::ClientTooOld { tool: self.tool.clone(), family })
    }
}

/// The rules applied to a search's tools: per tool its misfit (`None`: it fits), and the index of
/// the one a run uses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    /// One per found tool, in the same order.
    pub misfits: Vec<Option<Misfit>>,
    /// The tool a run uses, an index into the found tools; `None` when none fits.
    pub chosen: Option<usize>,
}

/// Applies the rules to `found` (in search order):
/// - the user's pick, when it fits;
/// - a Postgres export: the set of the server's own major, else the lowest major above it, never
///   the newest; of that major the newest minor;
/// - a MySQL or MariaDB export: a tool of the server's family at least its major.minor, the newest;
/// - a Postgres archive's import: the newest `pg_restore` that reads its format;
/// - a plain dump's import: the newest client that may run ([`Client::misfit`]).
///
/// Of equal versions the first in search order is taken.
pub fn choose(found: &[Found], need: &Need) -> Verdict {
    let misfits: Vec<Option<Misfit>> = found.iter().map(|f| misfit(f, need)).collect();
    let fitting = || {
        found.iter().zip(&misfits).enumerate().filter(|(_, (_, m))| m.is_none()).filter_map(|(i, (f, _))| Some((i, f.picked, need.version_of(f)?)))
    };
    let picked = fitting().find(|(_, picked, _)| *picked);
    let best = match need {
        // The lowest fitting major, and of it the newest minor: a set with fewer fixes never wins
        // over a newer one beside it.
        Need::Export { family: ToolFamily::Postgres, .. } | Need::PgPlainExport { .. } => fitting().min_by_key(|(_, _, v)| (v.major, Reverse(*v))),
        Need::Export { .. } | Need::PgImport { .. } | Need::Import { .. } => fitting().min_by_key(|(_, _, v)| Reverse(*v)),
    };
    let chosen = picked.or(best);
    Verdict { misfits, chosen: chosen.map(|(i, _, _)| i) }
}

fn misfit(found: &Found, need: &Need) -> Option<Misfit> {
    if let Need::Import { family, .. } = need {
        return match found.client() {
            Some(client) => client.misfit(*family),
            None => Some(Misfit::NoClient(need.tool().to_owned())),
        };
    }
    if let Some(what) = &found.not_trusted {
        return Some(Misfit::NotTrusted(what.clone()));
    }
    if found.no_answer {
        return Some(Misfit::NoAnswer);
    }
    let Some(r) = &found.reported else {
        return Some(Misfit::NoVersion);
    };
    let needed = match need {
        Need::Export { family, .. } => *family,
        Need::PgPlainExport { .. } | Need::PgImport { .. } => ToolFamily::Postgres,
        Need::Import { family, .. } => *family,
    };
    if r.family != needed {
        return Some(Misfit::WrongFamily { is: r.family, needed });
    }
    match need {
        Need::Export { family: ToolFamily::Postgres, server } if r.version.major < server.major => Some(Misfit::OlderThan(need.at_least())),
        Need::Export { family: ToolFamily::Mysql | ToolFamily::Mariadb, server }
            if (r.version.major, r.version.minor) < (server.major, server.minor) =>
        {
            Some(Misfit::OlderThan(need.at_least()))
        }
        // The file is plain SQL meant for the family's client: a tool without the fix never fits.
        Need::Export { family: family @ (ToolFamily::Mysql | ToolFamily::Mariadb), .. } => match client_fix(*family, r.version) {
            Some(fix) if r.version < fix => Some(Misfit::OlderThan(said(fix))),
            _ => None,
        },
        Need::PgPlainExport { server } if r.version.major < server.major => Some(Misfit::OlderThan(need.at_least())),
        Need::PgPlainExport { .. } => match restrict_fix(r.version.major) {
            Some((major, minor)) if (r.version.major, r.version.minor) < (major, minor) => Some(Misfit::OlderThan(format!("{major}.{minor}"))),
            _ => None,
        },
        Need::PgImport { archive } if !reads(r.version.major, *archive) => Some(Misfit::CannotReadArchive(*archive)),
        Need::PgImport { .. } => match found.client() {
            Some(client) => client.misfit(ToolFamily::Postgres),
            None => Some(Misfit::NoClient("psql".into())),
        },
        _ => None,
    }
}
