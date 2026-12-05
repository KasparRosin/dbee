//! Finding the database tools and picking the one a run needs (arch §5.1).
//!
//! [`ToolEnv`] holds everything read from the machine; [`search`] lists the candidates of a
//! family in the search order, each run once with `--version`; [`parse_version_line`] reads what
//! it says; [`choose`] applies the version rules to what was found; [`install_hint`] says what to
//! install when nothing fits.

mod env;
mod hints;
mod rules;
mod search;
mod version;

pub use dbee_config::settings::ToolFamily;
pub use env::{Os, OsRelease, ToolEnv};
pub use hints::{Hint, Repository, install_hint};
pub use rules::{ArchiveFormat, Misfit, Need, Verdict, choose};
pub use search::{Found, MAX_CANDIDATES, PROBE_LIMIT, Search, found_major, search};
pub use version::{Reported, Version, parse_version_line};
