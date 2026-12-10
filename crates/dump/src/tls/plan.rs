//! `tls_plan`: for each family, each of the saved connection's TLS modes, direct or through the
//! SSH forward, and whether dbee's own browse connection got TLS, what the export tool is told
//! (each cell measured with the real tools against the test servers). Every tool connects itself:
//! to the configured host, or through SSH to the loopback forward on `127.0.0.1`.
//!
//! | family | mode | what the tool gets |
//! |---|---|---|
//! | Postgres | disable | `sslmode=disable` |
//! | | prefer, browse got TLS | `sslmode=require`: libpq's `prefer` falls back to plain silently |
//! | | prefer, browse got none | `sslmode=disable`: libpq's `prefer` would retry a failed TLS login on a second connection |
//! | | require | `sslmode=require`, `sslrootcert=<ca>` when one is set (libpq then checks the chain) |
//! | | verify-ca | `sslmode=verify-ca sslrootcert=<ca>` |
//! | | verify-full | `sslmode=verify-full sslrootcert=<ca>`, without a CA `sslrootcert=system` on libpq 16 or newer, refused on older |
//! | MySQL | disable; prefer, browse got none | `--ssl-mode=DISABLED`, and `--get-server-public-key` where dbee's driver would use the server's RSA key |
//! | | require; prefer, browse got TLS | `--ssl-mode=REQUIRED` |
//! | | require with a CA file; verify-ca | `--ssl-mode=VERIFY_CA --ssl-ca=<ca>` |
//! | | verify-full | `--ssl-mode=VERIFY_IDENTITY --ssl-ca=<ca>`; through SSH `--ssl-mode=VERIFY_CA --ssl-ca=<ca>`, said by [`TlsNote::NameUnchecked`]; refused without a CA file |
//! | MariaDB | disable; prefer, browse got none | `--skip-ssl` |
//! | | require; prefer, browse got TLS | `--ssl --skip-ssl-verify-server-cert` |
//! | | require with a CA file; verify-ca | `--ssl --ssl-verify-server-cert --ssl-fp=<fp>` |
//! | | verify-full | directly with a CA file `--ssl --ssl-verify-server-cert --ssl-ca=<ca>`; otherwise `--ssl --ssl-verify-server-cert --ssl-fp=<fp>`, through SSH said by [`TlsNote::CertificatePinned`] |
//!
//! `verify-ca` without a CA file is refused for every family, as dbee's driver refuses it. `prefer`
//! checks no certificate, as dbee's own connection does not: a CA file left in the settings is not
//! given then.
//!
//! Through SSH the tool reaches `127.0.0.1`, a name a server's certificate does not hold. MySQL's
//! tool then checks the chain alone (`VERIFY_CA`). MariaDB's tool has no chain-only mode: given a
//! CA it checks the name too, whatever `--skip-ssl-verify-server-cert` says, and on a loopback host
//! without a CA it checks nothing. So where it would check a chain without the name, or the name
//! through SSH, or against the system's certificates, it is given `<fp>`: the SHA-256 of the
//! certificate dbee's own connection accepted under the saved mode (dbee's driver checks the
//! configured host's name through SSH too), written `AA:BB:…`, and it accepts no other.
//! Only a tool whose own help lists `--ssl-fp` takes it ([`TlsInput::ssl_fp`], asked of the tool
//! only in those cells: [`pins`]); another is refused there. MySQL's tool reads no system store without `--ssl-ca`, so it cannot run `verify-full`
//! without a CA file.
//!
//! Never produced, because they were measured to end up plain against a server without TLS: MySQL
//! `PREFERRED`, libpq `prefer`. MariaDB's
//! `--skip-ssl-verify-server-cert` may as well; it is given only where no certificate is checked,
//! so whoever could strip TLS could as well answer it.
//!
//! Every libpq certificate parameter is set (`sslrootcert`, `sslcert`, `sslkey`, `sslcrl`,
//! `sslcrldir`, and `sslcertmode=disable` on libpq 16 or newer), so `~/.postgresql/` is never read;
//! the command builder ([`crate::command::pg`]) writes them.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use dbee_config::SslMode;

use crate::tools::{ToolFamily, Version};

/// How the tool reaches the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// Straight to the configured host and port.
    Direct,
    /// Through the loopback forward of the connection's SSH tunnel (`Tunnel::forward`).
    Ssh,
}

/// What [`tls_plan`] decides from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsInput {
    pub family: ToolFamily,
    /// The tool's version: for Postgres the libpq it brings (the set's major).
    pub tool: Version,
    /// The saved connection's mode.
    pub mode: SslMode,
    /// The saved connection's CA file.
    pub ca: Option<PathBuf>,
    /// The browse connection got TLS.
    pub browse_tls: bool,
    pub via: Via,
    /// MySQL's `allowPublicKey` option is on for the connection.
    pub allow_public_key: bool,
    /// The SHA-256 of the certificate the browse connection accepted (MySQL and MariaDB); `None`
    /// without TLS.
    pub fingerprint: Option<[u8; 32]>,
    /// The MariaDB tool that runs lists `--ssl-fp` in its help. Read only where it is given the
    /// fingerprint ([`pins`]), so a caller asks the tool only there.
    pub ssl_fp: bool,
}

/// What the tool is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolTls {
    /// Postgres: libpq end to end, directly or through the plain forward.
    Libpq(LibpqTls),
    /// MySQL and MariaDB: the tool's own TLS options, directly or through the plain forward.
    My(MyTls),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibpqTls {
    pub sslmode: &'static str,
    pub root: Root,
    /// libpq 16 or newer: `sslcertmode=disable` is given too.
    pub cert_mode: bool,
    pub via: Via,
}

/// libpq's `sslrootcert`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Root {
    /// The saved CA file.
    Ca(PathBuf),
    /// `system`: OpenSSL's store (libpq 16 or newer).
    System,
    /// A path in the run's folder that never exists, so no file is read and nothing is checked.
    Unused,
}

/// A MySQL-family tool's TLS arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MyTls {
    /// In the order given.
    pub args: Vec<OsString>,
    /// What the tool checks otherwise than dbee's own connection, said beside the tool.
    pub note: Option<TlsNote>,
}

/// What a MySQL-family tool checks otherwise than dbee's own connection: through SSH, under
/// `verify-full`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsNote {
    /// MySQL's tool checks the chain against the CA file, not the server's name (`VERIFY_CA`).
    NameUnchecked,
    /// MariaDB's tool accepts only the certificate dbee's connection accepted (`--ssl-fp`).
    CertificatePinned,
}

impl TlsNote {
    /// The stable code (`ToolState.tlsNote.code`).
    pub fn code(self) -> &'static str {
        match self {
            TlsNote::NameUnchecked => "nameUnchecked",
            TlsNote::CertificatePinned => "certificatePinned",
        }
    }

    /// The sentence, as the dialog shows it, naming `tool`, the program that runs (`mysqldump`,
    /// the import's `mariadb`).
    pub fn sentence(self, tool: &str) -> String {
        match self {
            TlsNote::NameUnchecked => format!("Through SSH, {tool} checks the certificate against the CA but cannot check the server's name."),
            TlsNote::CertificatePinned => format!("Through SSH, {tool} accepts only the certificate dbee checked when it connected."),
        }
    }
}

/// A run refused before it starts, from the connection's settings and the tool alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsRefusal {
    /// `verify-full` without a CA file, and the libpq is older than 16 (no `sslrootcert=system`).
    VerifyFullWithoutCa,
    /// `verify-ca` without a CA file: dbee's driver refuses it too.
    VerifyCaWithoutCa,
    /// `verify-full` without a CA file for MySQL's tool, which reads no system store without one.
    MyVerifyFullWithoutCa,
    /// MariaDB's tool would be given the certificate the browse connection accepted, and that
    /// connection kept none.
    NoFingerprint,
    /// MariaDB's tool would be given the certificate the browse connection accepted, and its help
    /// lists no `--ssl-fp`. Only the cells that need the fingerprint: such a tool runs every other.
    FingerprintNeedsNewerTool,
}

impl TlsRefusal {
    /// The stable code (`ToolState.refusal.why.code`).
    pub fn code(self) -> &'static str {
        match self {
            TlsRefusal::VerifyFullWithoutCa | TlsRefusal::MyVerifyFullWithoutCa => "verifyFullWithoutCa",
            TlsRefusal::VerifyCaWithoutCa => "verifyCaWithoutCa",
            TlsRefusal::NoFingerprint => "certificateUnknown",
            TlsRefusal::FingerprintNeedsNewerTool => "toolTooOldForTls",
        }
    }

    /// The first line, as the dialog shows it, naming `tool`, the program that would run
    /// (`pg_dump`, `mariadb-dump`, the import's `mariadb`).
    pub fn why(self, tool: &str) -> String {
        match self {
            TlsRefusal::VerifyFullWithoutCa => format!(
                "This connection checks the server's certificate against the system's certificates, which {tool} can do only from version 16 on."
            ),
            TlsRefusal::VerifyCaWithoutCa => "SSL mode verify-ca needs a CA file to check the server's certificate against.".to_owned(),
            TlsRefusal::MyVerifyFullWithoutCa => {
                format!("{tool} checks the server's certificate only against a CA file, and this connection has none.")
            }
            TlsRefusal::NoFingerprint => format!("dbee's connection to this server kept no certificate for {tool} to accept."),
            TlsRefusal::FingerprintNeedsNewerTool => format!("This {tool} cannot be told which certificate to accept: it has no --ssl-fp."),
        }
    }

    /// The second line: what the user can do about it.
    pub fn what_to_do(self) -> &'static str {
        match self {
            TlsRefusal::VerifyFullWithoutCa => "Install the PostgreSQL 16 or newer client tools, or set a CA file in the connection's settings.",
            TlsRefusal::VerifyCaWithoutCa => "Set a CA file in the connection's settings, or use verify-full.",
            TlsRefusal::MyVerifyFullWithoutCa => {
                "Set a CA file in the connection's settings; for a certificate from a public CA, the system's bundle, such as /etc/ssl/certs/ca-certificates.crt."
            }
            TlsRefusal::NoFingerprint => "Connect again, then export.",
            TlsRefusal::FingerprintNeedsNewerTool => {
                "Install newer MariaDB client tools; or, for a connection without SSH, set SSL mode to verify-full with a CA file; or set SSL mode to require and clear the CA file, which checks no certificate."
            }
        }
    }

    /// The code of the second line (`ToolState.refusal.whatToDo.code`).
    pub fn what_code(self) -> &'static str {
        match self {
            TlsRefusal::VerifyFullWithoutCa | TlsRefusal::VerifyCaWithoutCa | TlsRefusal::MyVerifyFullWithoutCa => "setCaFile",
            TlsRefusal::NoFingerprint => "reconnect",
            TlsRefusal::FingerprintNeedsNewerTool => "installNewer",
        }
    }
}

/// The first libpq with `sslrootcert=system` and `sslcertmode`.
const LIBPQ_SYSTEM_ROOT: u32 = 16;

/// What the tool is told, or why the run is refused before it starts. Pure: reads nothing. The
/// table is in the module's doc.
pub fn tls_plan(input: &TlsInput) -> Result<ToolTls, TlsRefusal> {
    use SslMode::*;
    if input.mode == VerifyCa && input.ca.is_none() {
        return Err(TlsRefusal::VerifyCaWithoutCa);
    }
    // `prefer` after a browse connection with TLS is `require`: no attacker on the path can then
    // talk the tool out of TLS.
    let mode = match input.mode {
        Prefer if input.browse_tls => Require,
        mode => mode,
    };
    // `prefer` checks no certificate, as dbee's own connection does not: a CA file left in the
    // settings is not used.
    let ca = if input.mode == Prefer { None } else { input.ca.as_deref() };
    match input.family {
        ToolFamily::Postgres => Ok(ToolTls::Libpq(libpq(input, mode)?)),
        ToolFamily::Mysql => Ok(ToolTls::My(mysql(input, mode, ca)?)),
        ToolFamily::Mariadb => Ok(ToolTls::My(mariadb(input, mode, ca)?)),
    }
}

/// Whether [`tls_plan`] gives the tool of `input` the certificate's fingerprint (`--ssl-fp`): the
/// only cells where it reads [`TlsInput::ssl_fp`]. Pure, as `tls_plan` is.
pub fn pins(input: &TlsInput) -> bool {
    let asked = TlsInput { ssl_fp: false, fingerprint: None, ..input.clone() };
    tls_plan(&asked) == Err(TlsRefusal::FingerprintNeedsNewerTool)
}

fn libpq(input: &TlsInput, mode: SslMode) -> Result<LibpqTls, TlsRefusal> {
    use SslMode::*;
    let new = input.tool.major >= LIBPQ_SYSTEM_ROOT;
    let given = || input.ca.clone().map_or(Root::Unused, Root::Ca);
    let (sslmode, root) = match (input.mode, mode) {
        (Disable, _) => ("disable", Root::Unused),
        // `prefer` never checks a certificate, as dbee's own connection does not.
        (Prefer, Require) => ("require", Root::Unused),
        (Prefer, _) => ("disable", Root::Unused),
        (Require, _) => ("require", given()),
        (VerifyCa, _) => ("verify-ca", given()),
        (VerifyFull, _) => match (&input.ca, new) {
            (Some(ca), _) => ("verify-full", Root::Ca(ca.clone())),
            (None, true) => ("verify-full", Root::System),
            (None, false) => return Err(TlsRefusal::VerifyFullWithoutCa),
        },
    };
    Ok(LibpqTls { sslmode, root, cert_mode: new, via: input.via })
}

/// MySQL's tool in `mode` (`prefer` already made `require` when the browse connection got TLS)
/// with the CA file `ca` it is given.
fn mysql(input: &TlsInput, mode: SslMode, ca: Option<&Path>) -> Result<MyTls, TlsRefusal> {
    use SslMode::*;
    let ssh = input.via == Via::Ssh;
    Ok(match (mode, ca) {
        (Disable | Prefer, _) => {
            // dbee's driver lets the server's RSA key protect the password only when no
            // encryption was chosen, through the tunnel, or with the option on.
            let public_key = ssh || input.mode == Disable || input.allow_public_key;
            let args: &[&str] = if public_key { &["--ssl-mode=DISABLED", "--get-server-public-key"] } else { &["--ssl-mode=DISABLED"] };
            my_tls(args, None, None)
        }
        (Require, None) => my_tls(&["--ssl-mode=REQUIRED"], None, None),
        (Require | VerifyCa, Some(ca)) => my_tls(&["--ssl-mode=VERIFY_CA"], Some(ca), None),
        (VerifyCa, None) => return Err(TlsRefusal::VerifyCaWithoutCa),
        (VerifyFull, None) => return Err(TlsRefusal::MyVerifyFullWithoutCa),
        // The tool reaches the forward's `127.0.0.1`, which the server's certificate does not name.
        (VerifyFull, Some(ca)) if ssh => my_tls(&["--ssl-mode=VERIFY_CA"], Some(ca), Some(TlsNote::NameUnchecked)),
        (VerifyFull, Some(ca)) => my_tls(&["--ssl-mode=VERIFY_IDENTITY"], Some(ca), None),
    })
}

/// MariaDB's tool in `mode` (`prefer` already made `require` when the browse connection got TLS)
/// with the CA file `ca` it is given.
fn mariadb(input: &TlsInput, mode: SslMode, ca: Option<&Path>) -> Result<MyTls, TlsRefusal> {
    use SslMode::*;
    let ssh = input.via == Via::Ssh;
    // Only the certificate the browse connection accepted.
    let pinned = |note: Option<TlsNote>| -> Result<MyTls, TlsRefusal> {
        if !input.ssl_fp {
            return Err(TlsRefusal::FingerprintNeedsNewerTool);
        }
        let fingerprint = input.fingerprint.ok_or(TlsRefusal::NoFingerprint)?;
        let hex: Vec<String> = fingerprint.iter().map(|b| format!("{b:02X}")).collect();
        let mut tls = my_tls(&["--ssl", "--ssl-verify-server-cert"], None, note);
        tls.args.push(format!("--ssl-fp={}", hex.join(":")).into());
        Ok(tls)
    };
    match (mode, ca) {
        (Disable | Prefer, _) => Ok(my_tls(&["--skip-ssl"], None, None)),
        (Require, None) => Ok(my_tls(&["--ssl", "--skip-ssl-verify-server-cert"], None, None)),
        (VerifyCa, None) => Err(TlsRefusal::VerifyCaWithoutCa),
        // With a CA the tool would check the name too.
        (Require | VerifyCa, Some(_)) => pinned(None),
        (VerifyFull, Some(ca)) if !ssh => Ok(my_tls(&["--ssl", "--ssl-verify-server-cert"], Some(ca), None)),
        // Through SSH the tool reaches `127.0.0.1`; without a CA it would check nothing there, and
        // directly only against the system's store, which dbee's connection may not have used.
        (VerifyFull, _) => pinned(ssh.then_some(TlsNote::CertificatePinned)),
    }
}

/// `args`, then `--ssl-ca=<ca>` when given.
fn my_tls(args: &[&str], ca: Option<&Path>, note: Option<TlsNote>) -> MyTls {
    let mut args: Vec<OsString> = args.iter().map(OsString::from).collect();
    if let Some(ca) = ca {
        let mut a = OsString::from("--ssl-ca=");
        a.push(ca);
        args.push(a);
    }
    MyTls { args, note }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_MODES: [SslMode; 5] = [SslMode::Disable, SslMode::Prefer, SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull];

    /// The fingerprint every MySQL-family input carries, and as `--ssl-fp` writes it.
    const FP: [u8; 32] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31];
    const SSL_FP: &str = "--ssl-fp=00:01:02:03:04:05:06:07:08:09:0A:0B:0C:0D:0E:0F:10:11:12:13:14:15:16:17:18:19:1A:1B:1C:1D:1E:1F";

    fn input(family: ToolFamily, major: u32, mode: SslMode, ca: bool, browse_tls: bool, via: Via) -> TlsInput {
        TlsInput {
            family,
            tool: Version { major, minor: 0, patch: 0 },
            mode,
            ca: ca.then(|| PathBuf::from("/ca.pem")),
            browse_tls,
            via,
            allow_public_key: false,
            fingerprint: browse_tls.then_some(FP),
            ssl_fp: true,
        }
    }

    fn libpq(sslmode: &'static str, root: Root, cert_mode: bool, via: Via) -> Result<ToolTls, TlsRefusal> {
        Ok(ToolTls::Libpq(LibpqTls { sslmode, root, cert_mode, via }))
    }

    fn ca() -> Root {
        Root::Ca(PathBuf::from("/ca.pem"))
    }

    /// The Postgres half: every mode × CA or none × browse TLS or none × direct or SSH, at libpq
    /// 14 and 18. Each expected cell is the mapping measured with the real tools.
    #[test]
    fn tls_plan_table_postgres() {
        use SslMode::*;
        for via in [Via::Direct, Via::Ssh] {
            for major in [14, 18] {
                let new = major >= 16;
                for browse in [false, true] {
                    for has_ca in [false, true] {
                        let root = if has_ca { ca() } else { Root::Unused };
                        let pg = |mode| tls_plan(&input(ToolFamily::Postgres, major, mode, has_ca, browse, via));
                        assert_eq!(pg(Disable), libpq("disable", Root::Unused, new, via));
                        // prefer never checks (dbee's driver: `checks(Prefer, _) == false`), but
                        // after a browse connection with TLS it never lets libpq fall back; after
                        // one without, libpq does not try TLS either, so it connects once.
                        assert_eq!(pg(Prefer), libpq(if browse { "require" } else { "disable" }, Root::Unused, new, via));
                        assert_eq!(pg(Require), libpq("require", root.clone(), new, via));
                        assert_eq!(pg(VerifyCa), if has_ca { libpq("verify-ca", ca(), new, via) } else { Err(TlsRefusal::VerifyCaWithoutCa) });
                        let full = match (has_ca, new) {
                            (true, _) => libpq("verify-full", ca(), new, via),
                            (false, true) => libpq("verify-full", Root::System, new, via),
                            (false, false) => Err(TlsRefusal::VerifyFullWithoutCa),
                        };
                        assert_eq!(pg(VerifyFull), full);
                    }
                }
            }
        }
    }

    /// A MySQL-family cell: `family`'s tool 13.0 (newer than every floor), `mode`, a CA file or
    /// none, the browse connection's TLS (with [`FP`]) or none, `via`: the arguments and the note.
    fn my(family: ToolFamily, mode: SslMode, ca: bool, browse: bool, via: Via) -> Result<(Vec<String>, Option<TlsNote>), TlsRefusal> {
        my_of(&input(family, 13, mode, ca, browse, via))
    }

    fn my_of(input: &TlsInput) -> Result<(Vec<String>, Option<TlsNote>), TlsRefusal> {
        match tls_plan(input)? {
            ToolTls::My(t) => Ok((t.args.iter().map(|a| a.to_string_lossy().into_owned()).collect(), t.note)),
            other => panic!("{other:?}"),
        }
    }

    fn says(args: &[&str], note: Option<TlsNote>) -> Result<(Vec<String>, Option<TlsNote>), TlsRefusal> {
        Ok((args.iter().map(|a| (*a).to_owned()).collect(), note))
    }

    use super::Via::{Direct, Ssh};
    use crate::tools::ToolFamily::{Mariadb, Mysql};

    /// Row 1: `disable`, and `prefer` when the browse connection got no TLS: no TLS. A CA file set
    /// changes nothing. MySQL's tool may ask for the server's RSA key where dbee's driver would
    /// use it: no encryption chosen, the tunnel, or the option on.
    #[test]
    fn row_disable_and_prefer_without_tls() {
        use SslMode::*;
        for ca in [false, true] {
            assert_eq!(my(Mysql, Disable, ca, false, Direct), says(&["--ssl-mode=DISABLED", "--get-server-public-key"], None));
            assert_eq!(my(Mysql, Disable, ca, false, Ssh), says(&["--ssl-mode=DISABLED", "--get-server-public-key"], None));
            assert_eq!(my(Mysql, Prefer, ca, false, Direct), says(&["--ssl-mode=DISABLED"], None));
            assert_eq!(my(Mysql, Prefer, ca, false, Ssh), says(&["--ssl-mode=DISABLED", "--get-server-public-key"], None));
            let allowed = TlsInput { allow_public_key: true, ..input(Mysql, 13, Prefer, ca, false, Direct) };
            assert_eq!(my_of(&allowed), says(&["--ssl-mode=DISABLED", "--get-server-public-key"], None));
            for (mode, via) in [(Disable, Direct), (Disable, Ssh), (Prefer, Direct), (Prefer, Ssh)] {
                assert_eq!(my(Mariadb, mode, ca, false, via), says(&["--skip-ssl"], None), "{mode:?} {via:?}");
            }
        }
        // `disable` stays plain whatever the browse connection got.
        assert_eq!(my(Mariadb, Disable, false, true, Direct), says(&["--skip-ssl"], None));
    }

    /// Row 2: `require` without a CA file, and `prefer` when the browse connection got TLS (a CA
    /// file set is not given): TLS, no certificate check.
    #[test]
    fn row_require_and_prefer_with_tls() {
        use SslMode::*;
        for via in [Direct, Ssh] {
            assert_eq!(my(Mysql, Require, false, true, via), says(&["--ssl-mode=REQUIRED"], None));
            assert_eq!(my(Mariadb, Require, false, true, via), says(&["--ssl", "--skip-ssl-verify-server-cert"], None));
            for ca in [false, true] {
                assert_eq!(my(Mysql, Prefer, ca, true, via), says(&["--ssl-mode=REQUIRED"], None));
                assert_eq!(my(Mariadb, Prefer, ca, true, via), says(&["--ssl", "--skip-ssl-verify-server-cert"], None));
            }
        }
    }

    /// Row 3: `require` with a CA file, and `verify-ca`: the chain. MySQL's tool against the CA
    /// file, directly and through SSH; MariaDB's, which cannot check a chain without the name,
    /// only the certificate the browse connection accepted. `verify-ca` without a CA file is
    /// refused.
    #[test]
    fn row_require_with_a_ca_and_verify_ca() {
        use SslMode::*;
        for mode in [Require, VerifyCa] {
            for via in [Direct, Ssh] {
                assert_eq!(my(Mysql, mode, true, true, via), says(&["--ssl-mode=VERIFY_CA", "--ssl-ca=/ca.pem"], None));
                assert_eq!(my(Mariadb, mode, true, true, via), says(&["--ssl", "--ssl-verify-server-cert", SSL_FP], None));
            }
        }
        for family in [Mysql, Mariadb] {
            for via in [Direct, Ssh] {
                assert_eq!(my(family, VerifyCa, false, true, via), Err(TlsRefusal::VerifyCaWithoutCa));
            }
        }
    }

    /// Row 4: `verify-full` with a CA file. Directly both tools check the chain and the name;
    /// through SSH MySQL's checks the chain and says so, MariaDB's takes only the certificate the
    /// browse connection accepted, name and all, and says so.
    #[test]
    fn row_verify_full_with_a_ca() {
        use SslMode::*;
        assert_eq!(my(Mysql, VerifyFull, true, true, Direct), says(&["--ssl-mode=VERIFY_IDENTITY", "--ssl-ca=/ca.pem"], None));
        assert_eq!(my(Mysql, VerifyFull, true, true, Ssh), says(&["--ssl-mode=VERIFY_CA", "--ssl-ca=/ca.pem"], Some(TlsNote::NameUnchecked)));
        assert_eq!(my(Mariadb, VerifyFull, true, true, Direct), says(&["--ssl", "--ssl-verify-server-cert", "--ssl-ca=/ca.pem"], None));
        assert_eq!(my(Mariadb, VerifyFull, true, true, Ssh), says(&["--ssl", "--ssl-verify-server-cert", SSL_FP], Some(TlsNote::CertificatePinned)));
    }

    /// Row 5: `verify-full` without a CA file (dbee's connection used the system's certificates).
    /// MySQL's tool reads no system store without `--ssl-ca`: refused. MariaDB's takes only the
    /// certificate the browse connection accepted.
    #[test]
    fn row_verify_full_without_a_ca() {
        use SslMode::*;
        for via in [Direct, Ssh] {
            assert_eq!(my(Mysql, VerifyFull, false, true, via), Err(TlsRefusal::MyVerifyFullWithoutCa));
        }
        assert_eq!(TlsRefusal::MyVerifyFullWithoutCa.code(), "verifyFullWithoutCa");
        assert!(TlsRefusal::MyVerifyFullWithoutCa.what_to_do().contains("/etc/ssl/certs/ca-certificates.crt"));
        assert_eq!(my(Mariadb, VerifyFull, false, true, Direct), says(&["--ssl", "--ssl-verify-server-cert", SSL_FP], None));
        assert_eq!(my(Mariadb, VerifyFull, false, true, Ssh), says(&["--ssl", "--ssl-verify-server-cert", SSL_FP], Some(TlsNote::CertificatePinned)));
    }

    /// Where MariaDB's tool would be given the fingerprint ([`pins`]): none kept is refused, and so
    /// is a tool whose help lists no `--ssl-fp`, whatever its version; the cells without it run on
    /// such a tool, and only there is the tool's help not read.
    #[test]
    fn mariadb_needs_the_fingerprint_and_a_tool_that_takes_it() {
        use SslMode::*;
        let cell = |ssl_fp, mode, ca, via, fingerprint| TlsInput { ssl_fp, fingerprint, ..input(Mariadb, 13, mode, ca, true, via) };
        for (mode, ca, via) in
            [(Require, true, Ssh), (VerifyCa, true, Direct), (VerifyCa, true, Ssh), (VerifyFull, true, Ssh), (VerifyFull, false, Direct)]
        {
            assert!(pins(&cell(false, mode, ca, via, Some(FP))), "{mode:?} {via:?}");
            assert_eq!(tls_plan(&cell(true, mode, ca, via, None)).map(|_| ()), Err(TlsRefusal::NoFingerprint), "{mode:?}");
            assert_eq!(tls_plan(&cell(false, mode, ca, via, Some(FP))).map(|_| ()), Err(TlsRefusal::FingerprintNeedsNewerTool), "{mode:?}");
            assert_eq!(tls_plan(&cell(true, mode, ca, via, Some(FP))).map(|_| ()), Ok(()), "{mode:?}");
        }
        for (mode, ca, via) in [(Disable, false, Ssh), (Prefer, true, Ssh), (Require, false, Ssh), (VerifyFull, true, Direct)] {
            assert!(!pins(&cell(false, mode, ca, via, Some(FP))), "{mode:?} {via:?}");
            assert!(tls_plan(&cell(false, mode, ca, via, None)).is_ok(), "{mode:?} {via:?}");
        }
        for family in [Mysql, ToolFamily::Postgres] {
            for mode in ALL_MODES {
                assert!(!pins(&TlsInput { ssl_fp: false, ..input(family, 13, mode, true, true, Ssh) }), "{family:?} {mode:?}");
            }
        }
        // A tool without `--ssl-fp` runs what its own options can do: verify-full directly with a
        // CA file checks chain and name together.
        let direct = cell(false, VerifyFull, true, Direct, Some(FP));
        assert_eq!(my_of(&direct), says(&["--ssl", "--ssl-verify-server-cert", "--ssl-ca=/ca.pem"], None));
        // The refusal names the tool and no version, and says what to do: newer tools, or a mode
        // such a tool can run.
        let why = TlsRefusal::FingerprintNeedsNewerTool.why("mariadb");
        assert_eq!(why, "This mariadb cannot be told which certificate to accept: it has no --ssl-fp.");
        let what = TlsRefusal::FingerprintNeedsNewerTool.what_to_do();
        assert!(
            what.starts_with("Install newer MariaDB client tools;")
                && what.contains("verify-full with a CA file")
                && what.contains("require")
                && what.contains("clear the CA file"),
            "{what}"
        );
        assert!(!format!("{why} {what}").chars().any(|c| c.is_ascii_digit()), "no version is named: {why} {what}");
    }

    /// The mappings measured to end up plain against a server without TLS are never produced, and
    /// every mode that checks a certificate (`require` with a CA file, `verify-ca`, `verify-full`)
    /// gives the tool a check.
    #[test]
    fn no_cell_downgrades_silently() {
        for family in ToolFamily::ALL {
            for mode in ALL_MODES {
                for (browse, has_ca, via, major) in [false, true]
                    .into_iter()
                    .flat_map(|b| [false, true].into_iter().flat_map(move |c| [(b, c, Via::Direct, 14), (b, c, Via::Ssh, 18)]))
                {
                    let Ok(plan) = tls_plan(&input(family, major, mode, has_ca, browse, via)) else { continue };
                    let checks = matches!(mode, SslMode::VerifyCa | SslMode::VerifyFull) || (mode == SslMode::Require && has_ca);
                    match plan {
                        ToolTls::Libpq(l) => assert!(!(browse && l.sslmode == "prefer"), "{mode:?}"),
                        ToolTls::My(t) => {
                            let args: Vec<String> = t.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
                            assert!(!args.iter().any(|a| a.contains("PREFERRED")), "{args:?}");
                            let check = ["--ssl-mode=VERIFY_CA", "--ssl-mode=VERIFY_IDENTITY", "--ssl-verify-server-cert"];
                            assert_eq!(args.iter().any(|a| check.contains(&a.as_str())), checks, "{family:?} {mode:?} {args:?}");
                            assert!(!(checks && args.iter().any(|a| a.contains("skip-ssl"))), "{args:?}");
                        }
                    }
                }
            }
        }
    }

    /// The refusals come from the settings, the tool and the browse connection alone, before
    /// anything runs.
    #[test]
    fn refusals_are_known_before_the_run() {
        let full = |major, ca| tls_plan(&input(ToolFamily::Postgres, major, SslMode::VerifyFull, ca, true, Via::Direct));
        assert_eq!(full(15, false), Err(TlsRefusal::VerifyFullWithoutCa));
        assert!(full(16, false).is_ok());
        assert!(full(15, true).is_ok());
        for family in ToolFamily::ALL {
            assert_eq!(tls_plan(&input(family, 18, SslMode::VerifyCa, false, true, Via::Ssh)), Err(TlsRefusal::VerifyCaWithoutCa));
        }
        for r in [
            TlsRefusal::VerifyFullWithoutCa,
            TlsRefusal::VerifyCaWithoutCa,
            TlsRefusal::MyVerifyFullWithoutCa,
            TlsRefusal::NoFingerprint,
            TlsRefusal::FingerprintNeedsNewerTool,
        ] {
            assert!(!r.code().is_empty() && !r.what_code().is_empty() && r.why("mariadb-dump").ends_with('.') && r.what_to_do().ends_with('.'));
        }
        assert_eq!(TlsRefusal::VerifyFullWithoutCa.code(), "verifyFullWithoutCa");
        for n in [TlsNote::NameUnchecked, TlsNote::CertificatePinned] {
            let sentence = n.sentence("mariadb");
            assert!(!n.code().is_empty() && sentence.starts_with("Through SSH, mariadb ") && sentence.ends_with('.'), "{sentence}");
        }
    }
}
