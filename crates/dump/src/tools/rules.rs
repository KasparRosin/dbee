//! The version rules (arch §5.1 "Rules"): which found tool a run needs, and why each other one
//! does not fit.

use std::cmp::Reverse;

use super::{Found, ToolFamily, Version};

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

/// What a run needs a tool for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Exporting a whole database from a server of `family` at `server`.
    Export { family: ToolFamily, server: Version },
    /// Importing a Postgres custom-format archive: only `pg_restore`, which never connects.
    PgImport { archive: ArchiveFormat },
}

impl Need {
    /// The tool the run starts: `pg_dump`, `mysqldump`, `mariadb-dump` or `pg_restore`.
    pub fn tool(&self) -> &'static str {
        match self {
            Need::Export { family: ToolFamily::Postgres, .. } => "pg_dump",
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
            Need::Export { server, .. } => format!("{}.{}", server.major, server.minor),
            Need::PgImport { archive } => READS.iter().find(|(_, f)| f >= archive).map_or(NEWEST_KNOWN_PG.saturating_add(1), |(m, _)| *m).to_string(),
        }
    }
}

/// Why a found tool does not fit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Misfit {
    /// A tool of another family: MariaDB's `mysqldump` for a MySQL server.
    WrongFamily { is: ToolFamily, needed: ToolFamily },
    /// It did not answer `--version` with a line dbee reads (in time, short enough).
    NoVersion,
    /// Older than the server: the text is [`Need::at_least`].
    OlderThan(String),
    /// A `pg_restore` too old for the archive's format.
    CannotReadArchive(ArchiveFormat),
}

impl Misfit {
    /// The line the dialog shows beside the tool (`older than 18`).
    pub fn why(&self) -> String {
        match self {
            Misfit::WrongFamily { is, needed } => format!("{}'s tool, not {}'s", product(*is), product(*needed)),
            Misfit::NoVersion => "did not tell its version".into(),
            Misfit::OlderThan(v) => format!("older than {v}"),
            Misfit::CannotReadArchive(a) => format!("cannot read archive format {}.{}", a.major, a.minor),
        }
    }
}

fn product(family: ToolFamily) -> &'static str {
    match family {
        ToolFamily::Postgres => "PostgreSQL",
        ToolFamily::Mysql => "MySQL",
        ToolFamily::Mariadb => "MariaDB",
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
    /// `pg_restore` 16 and older cannot read (arch `needsTool17`).
    pub needs_tool17: bool,
}

/// Applies arch §5.1's rules to `found` (in search order):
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
        Need::Export { family: ToolFamily::Postgres, .. } => fitting().min_by_key(|(_, _, v)| (v.major, Reverse(*v))),
        Need::Export { .. } | Need::PgImport { .. } => fitting().min_by_key(|(_, _, v)| Reverse(*v)),
    };
    let chosen = picked.or(best);
    let needs_tool17 = matches!(need, Need::Export { family: ToolFamily::Postgres, .. }) && chosen.is_some_and(|(_, _, v)| v.major >= TOOL17);
    Verdict { misfits, chosen: chosen.map(|(i, _, _)| i), needs_tool17 }
}

fn misfit(found: &Found, need: &Need) -> Option<Misfit> {
    let Some(r) = &found.reported else {
        return Some(Misfit::NoVersion);
    };
    let needed = match need {
        Need::Export { family, .. } => *family,
        Need::PgImport { .. } => ToolFamily::Postgres,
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
        Need::PgImport { archive } if !reads(r.version.major, *archive) => Some(Misfit::CannotReadArchive(*archive)),
        _ => None,
    }
}
