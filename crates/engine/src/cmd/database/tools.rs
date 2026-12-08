//! The tool state of a connection (`database.findTools`): which tool a run would
//! use and from where, every candidate with why it does not fit, what to install when none does,
//! the refusal known before a run, and the Flatpak case. `database.findTools` and the export's
//! job both build it here, from one search, so they never disagree.

use std::cmp::Reverse;
use std::path::PathBuf;

use dbee_config::settings::load_tool_pick;
use dbee_config::{DbKind, SslMode};
use dbee_driver::Connection;
use dbee_dump::tls::{TlsInput, TlsRefusal, ToolTls, Via, tls_plan};
use dbee_dump::tools::{Found, Hint, Misfit, Need, Search, ToolEnv, ToolFamily, Verdict, Version, choose, install_hint};

use super::{FormatFit, InstallHint, Refusal, Repository, ToolChosen, ToolFound, ToolNeed, ToolState};
use crate::transfers::Words;
use crate::{ConnectionId, Session, Which};

/// The first libpq that checks a certificate against the system's roots (`sslrootcert=system`).
const LIBPQ_SYSTEM_ROOT: u32 = 16;

/// What a search is for, taken from the connection on the command's own turn.
#[derive(Clone, Debug)]
pub(crate) struct Ask {
    pub family: ToolFamily,
    pub need: Need,
    pub mode: SslMode,
    pub ca: Option<PathBuf>,
    pub browse_tls: bool,
    pub via: Via,
    pub env: ToolEnv,
    /// The SHA-256 of the certificate the browse connection accepted (MySQL and MariaDB).
    pub fingerprint: Option<[u8; 32]>,
}

/// The tool family a connection's export needs; `None` for SQLite, which needs none.
fn family_of(kind: DbKind) -> Option<ToolFamily> {
    match kind {
        DbKind::Postgres => Some(ToolFamily::Postgres),
        DbKind::MySql => Some(ToolFamily::Mysql),
        DbKind::MariaDb => Some(ToolFamily::Mariadb),
        DbKind::Sqlite => None,
    }
}

/// Where `family`'s tools are looked for: an isolated run only in `DBEE_TOOLS_PATH` and the
/// user's pick, any other in the whole search order.
pub(super) fn tool_env(s: &Session, family: ToolFamily) -> ToolEnv {
    let picks: Vec<_> = load_tool_pick(s.config_dir.as_deref(), family).map(|p| (family, p)).into_iter().collect();
    match &s.allowed_dirs {
        Some(allowed) => ToolEnv::listed_only(s.tool_dirs.clone(), picks, allowed),
        None => ToolEnv::of_this_machine(s.tool_dirs.clone(), picks),
    }
}

/// The export search for connection `id`, for a plain-SQL file when `plain` (Postgres: a
/// `pg_dump` with the `\restrict` fix); `None` for a connection that needs no tool (SQLite) or
/// is gone.
pub(super) fn export_ask(s: &Session, id: ConnectionId, plain: bool) -> Option<Ask> {
    let c = s.state.connection(Which::Id(id))?;
    let family = family_of(c.config.kind)?;
    let server = super::export::server_version(c);
    Some(Ask {
        family,
        need: match family {
            ToolFamily::Postgres if plain => Need::PgPlainExport { server },
            _ => Need::Export { family, server },
        },
        mode: c.config.ssl_mode,
        ca: c.config.ca_file.clone(),
        browse_tls: super::export::has_tls(c.info.tls),
        via: if c.tunnel.is_some() { Via::Ssh } else { Via::Direct },
        env: tool_env(s, family),
        fingerprint: c.browse.tls_fingerprint(),
    })
}

/// What a search gave: the tool a run uses (none when nothing fits or a refusal stands), and the
/// state the dialog draws.
pub(crate) struct Looked {
    pub tool: Option<Found>,
    pub state: ToolState,
}

/// The tool state from `search` for `ask`: the version rules' choice and the refusals.
///
/// One rule beyond `choose`: a Postgres connection in `verify-full` without a CA file needs a
/// libpq of 16 or newer (`sslrootcert=system`). When the chosen set is older and a fitting set of
/// 16 or newer was found, the lowest such set is taken instead (its newest minor); only when none
/// was found does the refusal stand.
pub(crate) fn look(search: &Search, ask: &Ask) -> Looked {
    let needs = ToolNeed { tool: ask.need.tool().into(), at_least: ask.need.at_least() };
    let base = ToolState { family: ask.family.as_str().into(), needs, ..ToolState::default() };
    if search.sandboxed {
        let state = ToolState { sandboxed: true, refusal: Some(sandboxed(ask)), formats: formats(search, ask), ..base };
        return Looked { tool: None, state };
    }
    let verdict = choose(&search.found, &ask.need);
    let (chosen, refusal) = pick(search, ask, &verdict);
    let found = search
        .found
        .iter()
        .zip(&verdict.misfits)
        .map(|(f, m)| ToolFound {
            tool: f.tool.clone(),
            version: f.reported.as_ref().map(|r| r.text.clone()).unwrap_or_default(),
            path: f.path_of(&f.tool).display().to_string(),
            fits: m.is_none(),
            why: m.as_ref().map(misfit_words),
        })
        .collect();
    let tool = chosen.and_then(|i| search.found.get(i)).cloned();
    let install = match &tool {
        Some(_) => None,
        None => {
            let needed = Version::parse(&ask.need.at_least()).unwrap_or(Version { major: 0, minor: 0, patch: 0 });
            Some(install(install_hint(ask.env.os, ask.env.os_release.as_ref(), ask.family, needed, other_installed(search, ask))))
        }
    };
    let mut state = ToolState { chosen: tool.as_ref().map(chosen_of), found, install, refusal: refusal.map(tls_words), ..base };
    let tool = if state.refusal.is_some() { None } else { tool };
    state.tls_note = tool.as_ref().and_then(|t| tls_note(ask, t.reported.as_ref()?.version));
    state.formats = formats(search, ask);
    Looked { tool, state }
}

/// The tool a run for `ask` takes (an index into the search's tools) and the refusal that stands
/// for it: the version rules' choice (`verdict`), then the TLS rules.
fn pick(search: &Search, ask: &Ask, verdict: &Verdict) -> (Option<usize>, Option<TlsRefusal>) {
    let version = |i: usize| search.found.get(i).and_then(|f| f.reported.as_ref()).map(|r| r.version);
    let mut chosen = verdict.chosen;
    let mut refusal = chosen.and_then(version).and_then(|v| tls_of(ask, v).err());
    if refusal == Some(TlsRefusal::VerifyFullWithoutCa) {
        let newer = (0..search.found.len())
            .filter(|i| verdict.misfits.get(*i).is_some_and(Option::is_none))
            .filter_map(|i| Some((i, version(i)?)))
            .filter(|(_, v)| v.major >= LIBPQ_SYSTEM_ROOT)
            .min_by_key(|(_, v)| (v.major, Reverse(*v)));
        if let Some((i, _)) = newer {
            chosen = Some(i);
            refusal = None;
        }
    }
    (chosen, refusal)
}

/// Per file format, whether an export in that format gets a tool that can run, by that format's
/// own choice among everything found (a plain-SQL Postgres export may take another, newer set
/// than the archive's), and what it needs: a Postgres plain-SQL file needs a `pg_dump` with the
/// `\restrict` fix, an archive does not. The MySQL-family tools write plain SQL only.
fn formats(search: &Search, ask: &Ask) -> Vec<FormatFit> {
    let needs: Vec<(&str, Need)> = match ask.need {
        Need::Export { family: ToolFamily::Postgres, server } | Need::PgPlainExport { server } => {
            vec![("archive", Need::Export { family: ToolFamily::Postgres, server }), ("sql", Need::PgPlainExport { server })]
        }
        Need::Export { .. } => vec![("sql", ask.need)],
        Need::PgImport { .. } => Vec::new(),
    };
    needs
        .into_iter()
        .map(|(format, need)| {
            let ask = Ask { need, ..ask.clone() };
            let (chosen, refusal) = pick(search, &ask, &choose(&search.found, &need));
            let fits = !search.sandboxed && chosen.is_some() && refusal.is_none();
            let major = chosen.and_then(|i| search.found.get(i)).and_then(|f| f.reported.as_ref()).map(|r| r.version.major);
            // pg_dump 17 and newer write what older pg_restore and psql cannot read.
            let restore_needs = (fits && ask.family == ToolFamily::Postgres && major.is_some_and(|m| m >= 17))
                .then(|| ToolNeed { tool: if format == "archive" { "pg_restore" } else { "psql" }.into(), at_least: "17".into() });
            FormatFit { format: format.into(), fits, needs: ToolNeed { tool: need.tool().into(), at_least: need.at_least() }, restore_needs }
        })
        .collect()
}

/// The TLS decision for a tool of `version`, as the run would take it.
fn tls_of(ask: &Ask, version: Version) -> Result<ToolTls, TlsRefusal> {
    let input = TlsInput {
        family: ask.family,
        tool: version,
        mode: ask.mode,
        ca: ask.ca.clone(),
        browse_tls: ask.browse_tls,
        via: ask.via,
        allow_public_key: false,
        fingerprint: ask.fingerprint,
    };
    tls_plan(&input)
}

/// What a MySQL-family tool of `version` checks otherwise than dbee's own connection, in the
/// dialog's words.
fn tls_note(ask: &Ask, version: Version) -> Option<Words> {
    match tls_of(ask, version) {
        Ok(ToolTls::My(t)) => t.note.map(|n| Words::new(n.code(), n.sentence())),
        _ => None,
    }
}

/// The other MySQL-family client, installed by the package manager (in `/usr/bin`): a package
/// of this family would replace it.
fn other_installed(search: &Search, ask: &Ask) -> bool {
    let other = match ask.family {
        ToolFamily::Postgres => return false,
        ToolFamily::Mysql => ToolFamily::Mariadb,
        ToolFamily::Mariadb => ToolFamily::Mysql,
    };
    let packaged = [ask.env.root.join("usr/bin"), PathBuf::from("/usr/bin")];
    search.found.iter().any(|f| packaged.contains(&f.folder) && f.reported.as_ref().is_some_and(|r| r.family == other))
}

/// `toolMissing`'s first line; `to` is what the tool is needed for ("export this database").
pub(super) fn missing_message(needs: &ToolNeed, to: &str) -> String {
    format!("No {} {} or newer was found; it is needed to {to}.", needs.tool, needs.at_least)
}

/// Why a search that chose no tool ends the command: its refusal (`toolRefused`), else
/// `toolMissing`, the tool needed to `to` ([`missing_message`]).
pub(super) fn no_tool(state: ToolState, to: &str) -> crate::EngineError {
    match state.refusal.clone() {
        Some(r) => {
            let message = r.why.message.clone();
            super::DatabaseError::ToolRefused(r).into_error(message)
        }
        None => {
            let message = missing_message(&state.needs, to);
            super::DatabaseError::ToolMissing(Box::new(state)).into_error(message)
        }
    }
}

/// `toolRefused`'s words for a TLS refusal.
pub(super) fn tls_words(r: TlsRefusal) -> Refusal {
    Refusal { why: Words::new(r.code(), r.why()), what_to_do: Words::new(r.what_code(), r.what_to_do()) }
}

/// The Flatpak build's refusal: the sandbox hides the machine's tools, and dbee does not start
/// programs outside it.
fn sandboxed(ask: &Ask) -> Refusal {
    let product = dbee_dump::tools::product(ask.family);
    Refusal {
        why: Words::new("sandboxed", format!("This build of dbee runs in a sandbox, where it cannot run {}.", ask.need.tool())),
        what_to_do: Words::new(
            "useAnotherBuild",
            format!("Exporting and importing a {product} database needs the .deb, .rpm or AppImage build of dbee."),
        ),
    }
}

/// The tool chosen, as `ToolState.chosen` and an export's result give it: the program found, by
/// the name it was found under (`mysqldump` may be MariaDB's, a pick may be `mysqldump-8.4`).
pub(super) fn chosen_of(tool: &Found) -> ToolChosen {
    ToolChosen {
        tool: tool.tool.clone(),
        version: tool.reported.as_ref().map(|r| r.text.clone()).unwrap_or_default(),
        path: tool.path_of(&tool.tool).display().to_string(),
        picked: tool.picked,
    }
}

/// Why a found tool does not fit, as `ToolFound.why` says it.
pub(crate) fn misfit_words(m: &Misfit) -> Words {
    Words::new(misfit_code(m), m.why())
}

/// The word code of a misfit.
fn misfit_code(m: &Misfit) -> &'static str {
    match m {
        Misfit::WrongFamily { .. } => "otherFamily",
        Misfit::NoVersion => "noVersion",
        Misfit::NoAnswer => "notAnswered",
        Misfit::NotTrusted(_) => "notTrusted",
        Misfit::OlderThan(_) | Misfit::CannotReadArchive(_) => "tooOld",
    }
}

/// The table's hint as the engine answers it.
pub(crate) fn install(hint: Hint) -> InstallHint {
    InstallHint {
        os: hint.os,
        os_version: hint.os_version,
        line: hint.line,
        repository: hint.repository.map(|r| Repository { name: r.name, needed: r.needed }),
        distro_gives: hint.distro_gives,
        conflicts: hint.conflicts,
    }
}

/// The file a pick of `family` names in its folder: a Postgres set by its `pg_dump`.
pub(super) fn pick_name(family: ToolFamily) -> &'static str {
    match family {
        ToolFamily::Postgres => "pg_dump",
        ToolFamily::Mysql => "mysqldump",
        ToolFamily::Mariadb => "mariadb-dump",
    }
}

/// `env` searching only `pick`: no `PATH`, `DBEE_TOOLS_PATH` or OS folders.
pub(super) fn only_the_pick(env: &ToolEnv, family: ToolFamily, pick: &std::path::Path) -> ToolEnv {
    ToolEnv {
        path: Vec::new(),
        tools_path: Vec::new(),
        program_files: None,
        root: PathBuf::new(),
        picks: vec![(family, pick.to_path_buf())],
        ..env.clone()
    }
}

/// Why the tool state of a search of `folder` alone leaves nothing to use, in the dialog's words
/// (`/opt/x/pg_dump is 14.25, older than 18.`); `None` when its tool is chosen.
pub(super) fn pick_unfit(state: &ToolState, folder: &std::path::Path, ask: &Ask) -> Option<Refusal> {
    if state.chosen.as_ref().is_some_and(|c| c.picked) && state.refusal.is_none() {
        return None;
    }
    let tool = ask.need.tool();
    let message = match state.found.first() {
        None => format!("{} has no {tool} that dbee can run.", folder.display()),
        Some(f) => {
            let why = f.why.as_ref().map_or_else(|| "not usable here".to_owned(), |w| w.message.clone());
            if f.version.is_empty() { format!("{} {why}.", f.path) } else { format!("{} is {}, {why}.", f.path, f.version) }
        }
    };
    let message = match (&state.refusal, state.found.first().is_some_and(|f| f.fits)) {
        (Some(r), true) => r.why.message.clone(),
        _ => message,
    };
    Some(Refusal {
        why: Words::new("pickUnfit", message),
        what_to_do: Words::new("pickAnother", format!("Choose a folder with {tool} {} or newer.", ask.need.at_least())),
    })
}
