//! The version rules: which found tool a run needs, and why each other one
//! does not fit.

use std::cmp::Reverse;

use super::{Found, ToolFamily, Version, product};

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

/// From this major on `pg_dump` writes format 1.16, which `pg_restore` 16 and older cannot read.
const TOOL17: u32 = 17;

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
    /// archive needs no such minor: it holds no psql script; the script a restore makes comes from
    /// the `pg_restore` that reads it, and dbee's own import runs no psql meta-command.
    PgPlainExport { server: Version },
    /// Importing a Postgres custom-format archive: only `pg_restore`, which never connects.
    PgImport { archive: ArchiveFormat },
}

impl Need {
    /// The tool the run starts: `pg_dump`, `mysqldump`, `mariadb-dump` or `pg_restore`.
    pub fn tool(&self) -> &'static str {
        match self {
            Need::Export { family: ToolFamily::Postgres, .. } | Need::PgPlainExport { .. } => "pg_dump",
            Need::Export { family: ToolFamily::Mysql, .. } => "mysqldump",
            Need::Export { family: ToolFamily::Mariadb, .. } => "mariadb-dump",
            Need::PgImport { .. } => "pg_restore",
        }
    }

    /// The lowest version that fits, as the dialog says it: `18` for Postgres, `8.0` for MySQL and
    /// MariaDB, the first major that reads an archive's format.
    pub fn at_least(&self) -> String {
        match self {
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
    /// Another user could have replaced it: what is writable by others, as [`Found::not_trusted`]
    /// says it. It was not run, not even for its version.
    NotTrusted(String),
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
        }
    }
}

/// The rules applied to a search's tools: per tool its misfit (`None`: it fits), the index of
/// the one a run uses, and whether the file will need a tool of 17 or newer to read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    /// One per found tool, in the same order.
    pub misfits: Vec<Option<Misfit>>,
    /// The tool a run uses, an index into the found tools; `None` when none fits.
    pub chosen: Option<usize>,
    /// A Postgres export whose chosen `pg_dump` is 17 or newer: its archive is format 1.16, which
    /// `pg_restore` 16 and older cannot read (`needsTool17`).
    pub needs_tool17: bool,
}

/// Applies the rules to `found` (in search order):
/// - the user's pick, when it fits;
/// - a Postgres export: the set of the server's own major, else the lowest major above it, never
///   the newest; of that major the newest minor;
/// - a MySQL or MariaDB export: a tool of the server's family at least its major.minor, the newest;
/// - a Postgres archive's import: the newest `pg_restore` that reads its format.
///
/// Of equal versions the first in search order is taken.
pub fn choose(found: &[Found], need: &Need) -> Verdict {
    let misfits: Vec<Option<Misfit>> = found.iter().map(|f| misfit(f, need)).collect();
    let fitting = || {
        found
            .iter()
            .zip(&misfits)
            .enumerate()
            .filter(|(_, (_, m))| m.is_none())
            .filter_map(|(i, (f, _))| Some((i, f.picked, f.reported.as_ref()?.version)))
    };
    let picked = fitting().find(|(_, picked, _)| *picked);
    let best = match need {
        // The lowest fitting major, and of it the newest minor: a set with fewer fixes never wins
        // over a newer one beside it.
        Need::Export { family: ToolFamily::Postgres, .. } | Need::PgPlainExport { .. } => fitting().min_by_key(|(_, _, v)| (v.major, Reverse(*v))),
        Need::Export { .. } | Need::PgImport { .. } => fitting().min_by_key(|(_, _, v)| Reverse(*v)),
    };
    let chosen = picked.or(best);
    let needs_tool17 = matches!(need, Need::Export { family: ToolFamily::Postgres, .. }) && chosen.is_some_and(|(_, _, v)| v.major >= TOOL17);
    Verdict { misfits, chosen: chosen.map(|(i, _, _)| i), needs_tool17 }
}

fn misfit(found: &Found, need: &Need) -> Option<Misfit> {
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
        _ => None,
    }
}
