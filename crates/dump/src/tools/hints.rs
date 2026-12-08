//! What to install when no found tool fits: one sentence naming the family's client tools, the
//! version needed and the tool, and the other way, the tool's folder chosen with the dialog's
//! CHOOSE TOOL…. No package, command or repository is named: they differ by system and change with
//! each release.

use super::{Need, product};

/// The sentence shown when no found tool fits `need` (the engine's `InstallHint.line`).
pub fn install_hint(need: &Need) -> String {
    format!(
        "Install the {} client tools {} or newer, or choose the folder {} is in with CHOOSE TOOL…",
        product(need.family()),
        need.at_least(),
        need.tool()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ArchiveFormat, ToolFamily, Version};

    #[test]
    fn the_hint_names_the_family_the_version_and_the_tool() {
        let server = |major, minor| Version { major, minor, patch: 0 };
        let pg = Need::Export { family: ToolFamily::Postgres, server: server(17, 2) };
        assert_eq!(
            install_hint(&pg),
            "Install the PostgreSQL client tools 17 or newer, or choose the folder pg_dump is in with CHOOSE TOOL…"
        );
        let mysql = Need::Export { family: ToolFamily::Mysql, server: server(8, 4) };
        assert!(install_hint(&mysql).starts_with("Install the MySQL client tools 8.4"), "{}", install_hint(&mysql));
        assert!(install_hint(&mysql).contains("the folder mysqldump is in"));
        let mariadb = Need::Import { family: ToolFamily::Mariadb, server: server(11, 8) };
        assert!(install_hint(&mariadb).starts_with("Install the MariaDB client tools 11.8"), "{}", install_hint(&mariadb));
        assert!(install_hint(&mariadb).contains("the folder mariadb is in"));
        let archive = Need::PgImport { archive: ArchiveFormat { major: 1, minor: 16 } };
        assert!(install_hint(&archive).starts_with("Install the PostgreSQL client tools"), "{}", install_hint(&archive));
        assert!(install_hint(&archive).contains("the folder pg_restore is in"));
    }
}
