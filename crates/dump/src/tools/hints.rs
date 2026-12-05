//! What to install when no found tool fits: a pure table from the
//! system, the family, the version needed, what the distribution's package gives, and whether the
//! other MySQL-family client is installed through the package manager.
//!
//! The rule: a line is given only where dbee knows it to be true. The distribution's own package
//! is offered only when it gives at least the version needed; otherwise the vendor's package, with
//! the vendor's repository named as needed. Where dbee does not know the system, or the version
//! needed is beyond what its rows know, the hint is a sentence saying what is needed, never a
//! guessed command; a sentence ends with a full stop, a command never does.
//!
//! Sources, row by row:
//! - Ubuntu 26.04 and 24.04, Debian 13 and 12, the distribution packages and their versions:
//!   **measured** 2026-12-05 with `apt-cache policy` in throwaway `ubuntu:26.04`, `ubuntu:24.04`,
//!   `debian:13` and `debian:12` containers. That `mariadb-client` and `mysql-client`(`-core`)
//!   conflict: measured there too (`apt-cache show`: each lists the other's `Conflicts`).
//! - PGDG's `postgresql-client-<major>` and the MariaDB repository's `mariadb-client`: measured
//!   on Ubuntu 26.04 by the development image's build.
//! - The MySQL APT Repository's `mysql-community-client` and its conflict with `mariadb-client`:
//!   MySQL's documentation of the repository; **untested** here. Its setup package installs the
//!   8.4 LTS series unless another is chosen in its dialog; MariaDB's `mariadb_repo_setup` sets
//!   up the 11.8 LTS series unless given `--mariadb-server-version`: each vendor's documentation,
//!   **untested**. A need above that series gets a sentence naming the series to choose.
//! - macOS (Homebrew), Windows and FreeBSD (pkg): each vendor's and packager's documentation;
//!   **untested**: dbee has never run on those systems.

use super::{Os, OsRelease, ToolFamily, Version, product};

/// What to install, as the dialog shows it (the engine's `InstallHint`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hint {
    /// The system as the dialog names it: `Ubuntu`, `Debian`, `macOS`, `Windows`, `FreeBSD`, or an
    /// unknown system's `os-release` id; empty when nothing names it.
    pub os: String,
    /// `26.04`; empty where dbee does not read it (macOS, Windows).
    pub os_version: String,
    /// The command to copy, or, where dbee knows no command, a sentence (ending in `.`).
    pub line: String,
    /// The vendor's repository the line's package comes from.
    pub repository: Option<Repository>,
    /// The distribution's package and the version it gives (`mysql-client 8.4`), where the
    /// distribution has one.
    pub distro_gives: Option<String>,
    /// The package the line's package replaces (`mariadb-client`): the two cannot be installed
    /// together.
    pub conflicts: Option<String>,
}

/// A vendor's package repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Repository {
    pub name: String,
    /// The distribution's own package is too old (or there is none): this repository is needed.
    pub needed: bool,
}

/// A Debian-like distribution's client package for a family, and the version it gives.
struct Distro {
    id: &'static str,
    version_id: &'static str,
    family: ToolFamily,
    package: &'static str,
    gives: (u32, u32),
}

/// The distribution packages dbee knows (measured, see the module's doc). A family missing for a
/// release (MySQL on Debian) has no distribution package there.
const DISTROS: &[Distro] = &[
    Distro { id: "ubuntu", version_id: "26.04", family: ToolFamily::Postgres, package: "postgresql-client", gives: (18, 0) },
    Distro { id: "ubuntu", version_id: "26.04", family: ToolFamily::Mysql, package: "mysql-client", gives: (8, 4) },
    Distro { id: "ubuntu", version_id: "26.04", family: ToolFamily::Mariadb, package: "mariadb-client", gives: (11, 8) },
    Distro { id: "ubuntu", version_id: "24.04", family: ToolFamily::Postgres, package: "postgresql-client", gives: (16, 0) },
    Distro { id: "ubuntu", version_id: "24.04", family: ToolFamily::Mysql, package: "mysql-client", gives: (8, 0) },
    Distro { id: "ubuntu", version_id: "24.04", family: ToolFamily::Mariadb, package: "mariadb-client", gives: (10, 11) },
    Distro { id: "debian", version_id: "13", family: ToolFamily::Postgres, package: "postgresql-client", gives: (17, 0) },
    Distro { id: "debian", version_id: "13", family: ToolFamily::Mariadb, package: "mariadb-client", gives: (11, 8) },
    Distro { id: "debian", version_id: "12", family: ToolFamily::Postgres, package: "postgresql-client", gives: (15, 0) },
    Distro { id: "debian", version_id: "12", family: ToolFamily::Mariadb, package: "mariadb-client", gives: (10, 11) },
];

/// The newest Postgres major whose packages the macOS and FreeBSD rows name (`postgresql@18`,
/// `postgresql18-client`), and the oldest those package managers still carry. An older need gets
/// the oldest carried, which dumps older servers too; a newer need gets the sentence.
const PG_NEWEST_PACKAGED: u32 = 18;
const PG_OLDEST_PACKAGED: u32 = 14;

/// The series each vendor's APT repository sets up by default (see the module's doc).
const MYSQL_REPO_DEFAULT: (u32, u32) = (8, 4);
const MARIADB_REPO_DEFAULT: (u32, u32) = (11, 8);

/// FreeBSD's MySQL-family client packages (FreshPorts), by the version they give.
const FREEBSD_MYSQL: &[((u32, u32), &str)] = &[((8, 0), "mysql80-client"), ((8, 4), "mysql84-client")];
const FREEBSD_MARIADB: &[((u32, u32), &str)] = &[((10, 11), "mariadb1011-client"), ((11, 4), "mariadb114-client")];

/// The hint for a `family` tool of at least `needed` (Postgres: its major counts; MySQL and
/// MariaDB: major.minor) on `os` with `release`. `other_installed`: the other MySQL-family client
/// is installed by the package manager (found in `/usr/bin`), so a package that conflicts with it
/// says so.
pub fn install_hint(os: Os, release: Option<&OsRelease>, family: ToolFamily, needed: Version, other_installed: bool) -> Hint {
    match os {
        Os::Linux => release.and_then(|r| debian_like(r, family, needed, other_installed)).unwrap_or_else(|| sentence(release, family, needed)),
        Os::Macos => macos(family, needed),
        Os::Windows => windows(family, needed),
        Os::Freebsd => freebsd(release, family, needed),
        Os::Other => sentence(release, family, needed),
    }
}

/// The version needed as the dialog writes it: Postgres's major, MySQL's and MariaDB's major.minor.
fn shown(family: ToolFamily, v: Version) -> String {
    match family {
        ToolFamily::Postgres => v.major.to_string(),
        _ => format!("{}.{}", v.major, v.minor),
    }
}

/// Whether a package giving `gives` is at least `needed`.
fn fits(family: ToolFamily, gives: (u32, u32), needed: Version) -> bool {
    match family {
        ToolFamily::Postgres => gives.0 >= needed.major,
        _ => gives >= (needed.major, needed.minor),
    }
}

/// What is needed, said plainly: no command.
fn sentence(release: Option<&OsRelease>, family: ToolFamily, needed: Version) -> Hint {
    Hint {
        os: release.map(|r| r.id.clone()).unwrap_or_default(),
        os_version: release.map(|r| r.version_id.clone()).unwrap_or_default(),
        line: format!("Install the {} {} client tools.", product(family), shown(family, needed)),
        ..Hint::default()
    }
}

/// Ubuntu and Debian releases of [`DISTROS`]; `None` for any other.
fn debian_like(release: &OsRelease, family: ToolFamily, needed: Version, other_installed: bool) -> Option<Hint> {
    let os = match release.id.as_str() {
        "ubuntu" => "Ubuntu",
        "debian" => "Debian",
        _ => return None,
    };
    if !DISTROS.iter().any(|d| d.id == release.id && d.version_id == release.version_id) {
        return None;
    }
    let distro = DISTROS.iter().find(|d| d.id == release.id && d.version_id == release.version_id && d.family == family);
    let distro_gives = distro.map(|d| format!("{} {}", d.package, shown(family, Version { major: d.gives.0, minor: d.gives.1, patch: 0 })));
    let mut hint = Hint { os: os.into(), os_version: release.version_id.clone(), distro_gives, ..Hint::default() };
    match distro.filter(|d| fits(family, d.gives, needed)) {
        Some(d) => hint.line = format!("sudo apt install {}", d.package),
        None => {
            let (package, repository, default) = match family {
                ToolFamily::Postgres => (format!("postgresql-client-{}", needed.major), "PostgreSQL Apt Repository", None),
                ToolFamily::Mysql => ("mysql-community-client".to_owned(), "MySQL APT Repository", Some(MYSQL_REPO_DEFAULT)),
                ToolFamily::Mariadb => ("mariadb-client".to_owned(), "MariaDB Package Repository", Some(MARIADB_REPO_DEFAULT)),
            };
            // PGDG names the major in the package; the MySQL-family repositories serve one series,
            // chosen when the repository is set up.
            let name = match default {
                None => repository.to_owned(),
                Some((major, minor)) if fits(family, (major, minor), needed) => format!("{repository}, {major}.{minor} series"),
                Some(_) => format!("{repository}, {} series", shown(family, needed)),
            };
            hint.line = match default {
                Some(default) if !fits(family, default, needed) => format!(
                    "Install the {} {} client tools from the {name}: set the repository up for that series, not its default.",
                    product(family),
                    shown(family, needed)
                ),
                _ => format!("sudo apt install {package}"),
            };
            hint.repository = Some(Repository { name, needed: true });
        }
    }
    // `mariadb-client` and MySQL's client packages, the distribution's and the vendor's, each
    // conflict with the other family's (measured, see the module's doc).
    if other_installed {
        hint.conflicts = match family {
            ToolFamily::Postgres => None,
            ToolFamily::Mysql => Some("mariadb-client".into()),
            ToolFamily::Mariadb
                if DISTROS.iter().any(|d| d.id == release.id && d.version_id == release.version_id && d.family == ToolFamily::Mysql) =>
            {
                Some("mysql-client".into())
            }
            ToolFamily::Mariadb => Some("mysql-community-client".into()),
        };
    }
    Some(hint)
}

/// Homebrew (untested): `postgresql@<major>`, whose name carries its major, and lands in a folder
/// the search reads. Its MySQL and MariaDB formulas follow the vendor's newest release, whose
/// version dbee does not know, so those get the sentence.
fn macos(family: ToolFamily, needed: Version) -> Hint {
    let line = match family {
        ToolFamily::Postgres if needed.major <= PG_NEWEST_PACKAGED => format!("brew install postgresql@{}", needed.major.max(PG_OLDEST_PACKAGED)),
        _ => return Hint { os: "macOS".into(), ..sentence(None, family, needed) },
    };
    Hint { os: "macOS".into(), line, ..Hint::default() }
}

/// Windows (untested): no package manager dbee can count on, so a sentence naming the folder the
/// search reads under `%ProgramFiles%`.
fn windows(family: ToolFamily, needed: Version) -> Hint {
    let folder = match family {
        ToolFamily::Postgres => r"PostgreSQL\<version>\bin",
        ToolFamily::Mysql => r"MySQL\MySQL Server <version>\bin",
        ToolFamily::Mariadb => r"MariaDB <version>\bin",
    };
    let line = format!("Install the {} {} client tools; dbee looks for them in %ProgramFiles%\\{folder}.", product(family), shown(family, needed));
    Hint { os: "Windows".into(), line, ..Hint::default() }
}

/// FreeBSD's packages (untested): `postgresql<major>-client`, and the lowest MySQL or MariaDB
/// client package that gives at least the version needed. `pkg install` needs root, and FreeBSD
/// has no `sudo` until it is installed: the line asks `su` for root.
fn freebsd(release: Option<&OsRelease>, family: ToolFamily, needed: Version) -> Hint {
    let package = match family {
        ToolFamily::Postgres => (needed.major <= PG_NEWEST_PACKAGED).then(|| format!("postgresql{}-client", needed.major.max(PG_OLDEST_PACKAGED))),
        ToolFamily::Mysql => FREEBSD_MYSQL.iter().find(|(gives, _)| fits(family, *gives, needed)).map(|(_, p)| (*p).to_owned()),
        ToolFamily::Mariadb => FREEBSD_MARIADB.iter().find(|(gives, _)| fits(family, *gives, needed)).map(|(_, p)| (*p).to_owned()),
    };
    let os_version = release.map(|r| r.version_id.clone()).unwrap_or_default();
    match package {
        Some(package) => Hint { os: "FreeBSD".into(), os_version, line: format!("su root -c 'pkg install {package}'"), ..Hint::default() },
        None => Hint { os: "FreeBSD".into(), os_version, ..sentence(None, family, needed) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(id: &str, version_id: &str) -> OsRelease {
        OsRelease { id: id.into(), version_id: version_id.into() }
    }

    fn v(major: u32, minor: u32) -> Version {
        Version { major, minor, patch: 0 }
    }

    fn linux(id: &str, version_id: &str, family: ToolFamily, needed: Version, other: bool) -> Hint {
        install_hint(Os::Linux, Some(&release(id, version_id)), family, needed, other)
    }

    fn repo(name: &str) -> Option<Repository> {
        Some(Repository { name: name.into(), needed: true })
    }

    /// Measured: Ubuntu 26.04's `mysql-client` gives 8.4, too old for MySQL 26.10; the MySQL
    /// repository's default series (8.4) is too: its 26.10 series is named, and its package
    /// replaces an installed `mariadb-client`.
    #[test]
    fn ubuntu_2604_mysql_2610_needs_the_mysql_repository_and_replaces_mariadb_client() {
        let hint = linux("ubuntu", "26.04", ToolFamily::Mysql, v(26, 10), true);
        assert_eq!(
            hint,
            Hint {
                os: "Ubuntu".into(),
                os_version: "26.04".into(),
                line: "Install the MySQL 26.10 client tools from the MySQL APT Repository, 26.10 series: set the repository up for that series, not its default.".into(),
                repository: repo("MySQL APT Repository, 26.10 series"),
                distro_gives: Some("mysql-client 8.4".into()),
                conflicts: Some("mariadb-client".into()),
            }
        );
        // No MariaDB client installed: nothing to replace.
        assert_eq!(linux("ubuntu", "26.04", ToolFamily::Mysql, v(26, 10), false).conflicts, None);
    }

    /// Measured: Ubuntu 26.04's `mariadb-client` gives 11.8, too old for MariaDB 13.0.
    #[test]
    fn ubuntu_2604_mariadb_130_needs_the_mariadb_repository() {
        let hint = linux("ubuntu", "26.04", ToolFamily::Mariadb, v(13, 0), true);
        assert_eq!(
            hint,
            Hint {
                os: "Ubuntu".into(),
                os_version: "26.04".into(),
                line: "Install the MariaDB 13.0 client tools from the MariaDB Package Repository, 13.0 series: set the repository up for that series, not its default.".into(),
                repository: repo("MariaDB Package Repository, 13.0 series"),
                distro_gives: Some("mariadb-client 11.8".into()),
                conflicts: Some("mysql-client".into()),
            }
        );
    }

    /// The distribution's package fits: its plain line, no repository; MySQL 8.4 on Ubuntu 26.04
    /// still replaces an installed `mariadb-client`, and the line says so.
    #[test]
    fn ubuntu_2604_mysql_84_and_postgres_18_fit_the_distribution_package() {
        let mysql = linux("ubuntu", "26.04", ToolFamily::Mysql, v(8, 4), true);
        assert_eq!((mysql.line.as_str(), &mysql.repository), ("sudo apt install mysql-client", &None));
        assert_eq!((mysql.distro_gives.as_deref(), mysql.conflicts.as_deref()), (Some("mysql-client 8.4"), Some("mariadb-client")));
        // An older server fits a newer client.
        assert_eq!(linux("ubuntu", "26.04", ToolFamily::Mysql, v(5, 7), false).line, "sudo apt install mysql-client");
        let pg = linux("ubuntu", "26.04", ToolFamily::Postgres, v(18, 7), true);
        assert_eq!(
            pg,
            Hint {
                os: "Ubuntu".into(),
                os_version: "26.04".into(),
                line: "sudo apt install postgresql-client".into(),
                distro_gives: Some("postgresql-client 18".into()),
                ..Hint::default()
            }
        );
        assert_eq!(linux("ubuntu", "26.04", ToolFamily::Postgres, v(14, 25), false).line, "sudo apt install postgresql-client");
    }

    /// Measured: Debian 13's `postgresql-client` gives 17: a Postgres 18 server needs PGDG's
    /// `postgresql-client-18`.
    #[test]
    fn debian_13_postgres_18_needs_pgdg() {
        assert_eq!(
            linux("debian", "13", ToolFamily::Postgres, v(18, 1), false),
            Hint {
                os: "Debian".into(),
                os_version: "13".into(),
                line: "sudo apt install postgresql-client-18".into(),
                repository: repo("PostgreSQL Apt Repository"),
                distro_gives: Some("postgresql-client 17".into()),
                conflicts: None,
            }
        );
        assert_eq!(linux("debian", "13", ToolFamily::Postgres, v(17, 0), false).line, "sudo apt install postgresql-client");
    }

    /// Measured: Debian has no MySQL client package (its `default-mysql-client` is MariaDB's):
    /// MySQL's repository, whatever the version; MariaDB's own package where it fits.
    #[test]
    fn debian_mysql_has_no_distribution_package() {
        let hint = linux("debian", "12", ToolFamily::Mysql, v(8, 0), true);
        assert_eq!(
            (hint.line.as_str(), &hint.repository, &hint.distro_gives),
            ("sudo apt install mysql-community-client", &repo("MySQL APT Repository, 8.4 series"), &None)
        );
        assert_eq!(hint.conflicts.as_deref(), Some("mariadb-client"));
        let maria = linux("debian", "12", ToolFamily::Mariadb, v(10, 11), true);
        assert_eq!((maria.line.as_str(), maria.distro_gives.as_deref()), ("sudo apt install mariadb-client", Some("mariadb-client 10.11")));
        assert_eq!(maria.conflicts.as_deref(), Some("mysql-community-client"), "Debian's only MySQL client is the vendor's");
        assert_eq!(linux("debian", "12", ToolFamily::Mariadb, v(11, 4), false).repository, repo("MariaDB Package Repository, 11.8 series"));
    }

    /// Every row of the distribution table: its package fits a need of exactly what it gives, and
    /// one minor (MySQL, MariaDB) or major (Postgres) more needs the vendor's repository.
    #[test]
    fn each_distribution_row_fits_up_to_what_it_gives() {
        for d in DISTROS {
            let (major, minor) = d.gives;
            let same = linux(d.id, d.version_id, d.family, v(major, minor), false);
            assert_eq!((same.line.clone(), same.repository), (format!("sudo apt install {}", d.package), None), "{} {}", d.id, d.version_id);
            let more = if d.family == ToolFamily::Postgres { v(major + 1, 0) } else { v(major, minor + 1) };
            let newer = linux(d.id, d.version_id, d.family, more, false);
            assert_eq!(newer.repository.map(|r| r.needed), Some(true), "{} {} {:?}", d.id, d.version_id, d.family);
            let beyond_the_repository = match d.family {
                ToolFamily::Postgres => false,
                ToolFamily::Mysql => (more.major, more.minor) > MYSQL_REPO_DEFAULT,
                ToolFamily::Mariadb => (more.major, more.minor) > MARIADB_REPO_DEFAULT,
            };
            assert_eq!(newer.line.ends_with('.'), beyond_the_repository, "a sentence only beyond the repository's series: {}", newer.line);
        }
    }

    /// A system dbee does not know, or a release of a known one it has no row for: what is needed,
    /// in a sentence, never a guessed command.
    #[test]
    fn unknown_system_gets_a_sentence_never_a_command() {
        let arch = linux("arch", "", ToolFamily::Postgres, v(18, 0), false);
        assert_eq!(arch, Hint { os: "arch".into(), line: "Install the PostgreSQL 18 client tools.".into(), ..Hint::default() });
        assert_eq!(linux("ubuntu", "22.04", ToolFamily::Mysql, v(26, 10), true).line, "Install the MySQL 26.10 client tools.");
        assert_eq!(install_hint(Os::Linux, None, ToolFamily::Mariadb, v(13, 0), false).line, "Install the MariaDB 13.0 client tools.");
        assert_eq!(install_hint(Os::Other, None, ToolFamily::Postgres, v(9, 6), false).line, "Install the PostgreSQL 9 client tools.");
    }

    /// From Homebrew's documentation; untested on macOS.
    #[test]
    fn macos_homebrew_lines() {
        let mac = |family, needed| install_hint(Os::Macos, None, family, needed, true);
        assert_eq!(mac(ToolFamily::Postgres, v(18, 1)), Hint { os: "macOS".into(), line: "brew install postgresql@18".into(), ..Hint::default() });
        assert_eq!(mac(ToolFamily::Postgres, v(9, 6)).line, "brew install postgresql@14");
        assert_eq!(mac(ToolFamily::Postgres, v(19, 0)).line, "Install the PostgreSQL 19 client tools.");
        // The formulas' versions are not known: what is needed, in a sentence.
        assert_eq!(mac(ToolFamily::Mysql, v(26, 10)).line, "Install the MySQL 26.10 client tools.");
        assert_eq!(mac(ToolFamily::Mariadb, v(13, 0)).line, "Install the MariaDB 13.0 client tools.");
    }

    /// Windows: a sentence with the folder the search reads; untested on Windows.
    #[test]
    fn windows_says_what_is_needed_and_where_dbee_looks() {
        let hint = install_hint(Os::Windows, None, ToolFamily::Postgres, v(18, 0), false);
        assert_eq!(
            hint,
            Hint {
                os: "Windows".into(),
                line: r"Install the PostgreSQL 18 client tools; dbee looks for them in %ProgramFiles%\PostgreSQL\<version>\bin.".into(),
                ..Hint::default()
            }
        );
        assert!(
            install_hint(Os::Windows, None, ToolFamily::Mysql, v(8, 0), false).line.ends_with(r"%ProgramFiles%\MySQL\MySQL Server <version>\bin.")
        );
    }

    /// FreeBSD's packages, from FreshPorts; untested on FreeBSD.
    #[test]
    fn freebsd_pkg_lines() {
        let bsd = |family, needed| install_hint(Os::Freebsd, Some(&release("freebsd", "15.0")), family, needed, false);
        assert_eq!(
            bsd(ToolFamily::Postgres, v(18, 0)),
            Hint { os: "FreeBSD".into(), os_version: "15.0".into(), line: "su root -c 'pkg install postgresql18-client'".into(), ..Hint::default() }
        );
        assert_eq!(bsd(ToolFamily::Mysql, v(8, 0)).line, "su root -c 'pkg install mysql80-client'");
        assert_eq!(bsd(ToolFamily::Mysql, v(8, 1)).line, "su root -c 'pkg install mysql84-client'");
        assert_eq!(bsd(ToolFamily::Mysql, v(26, 10)).line, "Install the MySQL 26.10 client tools.");
        assert_eq!(bsd(ToolFamily::Mariadb, v(10, 11)).line, "su root -c 'pkg install mariadb1011-client'");
        assert_eq!(bsd(ToolFamily::Mariadb, v(13, 0)).line, "Install the MariaDB 13.0 client tools.");
    }
}
