//! `tls_plan`: for each family, each of the saved connection's TLS modes, direct or through the
//! SSH forward, and whether dbee's own browse connection got TLS, what the export tool is told
//! (each cell measured with the real tools against the test servers).
//!
//! | family | mode | what the tool gets |
//! |---|---|---|
//! | Postgres | disable | `sslmode=disable` |
//! | | prefer, browse got TLS | `sslmode=require`: libpq's `prefer` falls back to plain silently |
//! | | prefer, browse got none | `sslmode=prefer` |
//! | | require | `sslmode=require`, `sslrootcert=<ca>` when one is set (libpq then checks the chain) |
//! | | verify-ca | `sslmode=verify-ca sslrootcert=<ca>`; refused without a CA file, as dbee's driver refuses it |
//! | | verify-full | `sslmode=verify-full sslrootcert=<ca>`, without a CA `sslrootcert=system` on libpq 16 or newer, refused on older |
//! | MySQL, MariaDB | disable, or prefer when browse got none | the bridge relays plain bytes; MySQL `--ssl-mode=DISABLED` (`--get-server-public-key` where dbee's driver would use the server's RSA key), MariaDB `--skip-ssl` |
//! | | prefer, browse got TLS | the bridge, upstream `require` without the saved CA: `prefer` checks no certificate |
//! | | require, verify-ca, verify-full | the bridge, upstream the saved mode and CA; verify-ca refused without a CA file |
//!
//! Through the bridge the tool is always told to verify it, against the bridge's one-run CA: MySQL
//! `--ssl-mode=VERIFY_IDENTITY --ssl-ca=<ca>`, MariaDB `--ssl --ssl-verify-server-cert
//! --ssl-ca=<ca>`. Never produced, because they were measured to end up
//! plain against a server without TLS: MySQL `PREFERRED`, MariaDB `--ssl
//! --skip-ssl-verify-server-cert`, libpq `prefer` after a browse connection with TLS.
//!
//! Every libpq certificate parameter is set (`sslrootcert`, `sslcert`, `sslkey`, `sslcrl`,
//! `sslcrldir`, and `sslcertmode=disable` on libpq 16 or newer), so `~/.postgresql/` is never read;
//! the command builder ([`crate::command::pg`]) writes them.

use std::path::PathBuf;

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
}

/// What the tool is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolTls {
    /// Postgres: libpq end to end, directly or through the plain forward.
    Libpq(LibpqTls),
    /// MySQL and MariaDB: through dbee's bridge ([`crate::tls::bridge`]), TLS on both sides or plain on both.
    Bridge(BridgeTls),
}

/// libpq's TLS parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibpqTls {
    /// libpq's `sslmode` value.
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

/// The bridge's two sides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeTls {
    /// TLS to the server with dbee's own verifier, in this mode with this CA; `None`: plain relay.
    pub upstream: Option<(SslMode, Option<PathBuf>)>,
    pub tool: ToolSide,
}

/// What the tool is told about the bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSide {
    /// TLS, verifying the bridge against its one-run CA.
    Verify,
    /// No TLS; `public_key`: a MySQL tool may ask for the server's RSA key
    /// (`--get-server-public-key`).
    Plain { public_key: bool },
}

impl ToolSide {
    /// The tool's TLS arguments, `ca` being the bridge's CA file in the run's folder.
    pub fn args(self, family: ToolFamily, ca: &std::path::Path) -> Vec<std::ffi::OsString> {
        let ca = || {
            let mut a = std::ffi::OsString::from("--ssl-ca=");
            a.push(ca);
            a
        };
        match (self, family) {
            (ToolSide::Verify, ToolFamily::Mariadb) => vec!["--ssl".into(), "--ssl-verify-server-cert".into(), ca()],
            (ToolSide::Verify, _) => vec!["--ssl-mode=VERIFY_IDENTITY".into(), ca()],
            (ToolSide::Plain { .. }, ToolFamily::Mariadb) => vec!["--skip-ssl".into()],
            (ToolSide::Plain { public_key: true }, _) => vec!["--ssl-mode=DISABLED".into(), "--get-server-public-key".into()],
            (ToolSide::Plain { public_key: false }, _) => vec!["--ssl-mode=DISABLED".into()],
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
}

impl TlsRefusal {
    /// The stable code (`ToolState.refusal.code`).
    pub fn code(self) -> &'static str {
        match self {
            TlsRefusal::VerifyFullWithoutCa => "verifyFullWithoutCa",
            TlsRefusal::VerifyCaWithoutCa => "verifyCaWithoutCa",
        }
    }

    /// The first line, as the dialog shows it.
    pub fn why(self) -> &'static str {
        match self {
            TlsRefusal::VerifyFullWithoutCa => {
                "This connection checks the server's certificate against the system's certificates, which pg_dump can do only from version 16 on."
            }
            TlsRefusal::VerifyCaWithoutCa => "SSL mode verify-ca needs a CA file to check the server's certificate against.",
        }
    }

    /// The second line: what the user can do about it.
    pub fn what_to_do(self) -> &'static str {
        match self {
            TlsRefusal::VerifyFullWithoutCa => "Install the PostgreSQL 16 or newer client tools, or set a CA file in the connection's settings.",
            TlsRefusal::VerifyCaWithoutCa => "Set a CA file in the connection's settings, or use verify-full.",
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
    if input.family != ToolFamily::Postgres {
        let tool_tls = matches!(mode, Require | VerifyCa | VerifyFull);
        // `prefer` checks no certificate, as dbee's own connection does not: a CA file left in
        // the settings is not used.
        let ca = if input.mode == Prefer { None } else { input.ca.clone() };
        return Ok(ToolTls::Bridge(if tool_tls {
            BridgeTls { upstream: Some((mode, ca)), tool: ToolSide::Verify }
        } else {
            // dbee's driver lets the server's RSA key protect the password only when no
            // encryption was chosen, through the tunnel, or with the option on.
            let public_key = input.via == Via::Ssh || input.mode == Disable || input.allow_public_key;
            BridgeTls { upstream: None, tool: ToolSide::Plain { public_key } }
        }));
    }
    let new = input.tool.major >= LIBPQ_SYSTEM_ROOT;
    let given = || input.ca.clone().map_or(Root::Unused, Root::Ca);
    let (sslmode, root) = match (input.mode, mode) {
        (Disable, _) => ("disable", Root::Unused),
        // `prefer` never checks a certificate, as dbee's own connection does not.
        (Prefer, Require) => ("require", Root::Unused),
        (Prefer, _) => ("prefer", Root::Unused),
        (Require, _) => ("require", given()),
        (VerifyCa, _) => ("verify-ca", given()),
        (VerifyFull, _) => match (&input.ca, new) {
            (Some(ca), _) => ("verify-full", Root::Ca(ca.clone())),
            (None, true) => ("verify-full", Root::System),
            (None, false) => return Err(TlsRefusal::VerifyFullWithoutCa),
        },
    };
    Ok(ToolTls::Libpq(LibpqTls { sslmode, root, cert_mode: new, via: input.via }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const ALL_MODES: [SslMode; 5] = [SslMode::Disable, SslMode::Prefer, SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull];

    fn input(family: ToolFamily, major: u32, mode: SslMode, ca: bool, browse_tls: bool, via: Via) -> TlsInput {
        TlsInput {
            family,
            tool: Version { major, minor: 0, patch: 0 },
            mode,
            ca: ca.then(|| PathBuf::from("/ca.pem")),
            browse_tls,
            via,
            allow_public_key: false,
        }
    }

    fn libpq(sslmode: &'static str, root: Root, cert_mode: bool, via: Via) -> Result<ToolTls, TlsRefusal> {
        Ok(ToolTls::Libpq(LibpqTls { sslmode, root, cert_mode, via }))
    }

    fn ca() -> Root {
        Root::Ca(PathBuf::from("/ca.pem"))
    }

    /// The whole table: every family × mode × CA or none × browse TLS or none × direct or SSH,
    /// with Postgres at libpq 14 and 18. Each expected cell is the mapping measured with the real tools.
    #[test]
    fn tls_plan_table() {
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
                        // after a browse connection with TLS it never lets libpq fall back.
                        assert_eq!(pg(Prefer), libpq(if browse { "require" } else { "prefer" }, Root::Unused, new, via));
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
        for family in [ToolFamily::Mysql, ToolFamily::Mariadb] {
            for via in [Via::Direct, Via::Ssh] {
                for browse in [false, true] {
                    for has_ca in [false, true] {
                        for allow in [false, true] {
                            let my = |mode| {
                                let mut i = input(family, 8, mode, has_ca, browse, via);
                                i.allow_public_key = allow;
                                tls_plan(&i)
                            };
                            let saved_ca = has_ca.then(|| PathBuf::from("/ca.pem"));
                            let bridge = |upstream: Option<SslMode>, tool| {
                                Ok(ToolTls::Bridge(BridgeTls { upstream: upstream.map(|m| (m, saved_ca.clone())), tool }))
                            };
                            // The RSA key where dbee's driver would use it: no encryption chosen,
                            // the tunnel, or the option (crates/mysql/src/connect.rs `server_key`).
                            let key = |mode| ToolSide::Plain { public_key: via == Via::Ssh || mode == Disable || allow };
                            assert_eq!(my(Disable), bridge(None, key(Disable)));
                            // `prefer` checks no certificate, as dbee's own connection does not
                            // (`(Prefer, _)` is `NoVerify` in the driver): a saved CA file is not used.
                            let prefer_tls = Ok(ToolTls::Bridge(BridgeTls { upstream: Some((Require, None)), tool: ToolSide::Verify }));
                            assert_eq!(my(Prefer), if browse { prefer_tls } else { bridge(None, key(Prefer)) });
                            assert_eq!(my(Require), bridge(Some(Require), ToolSide::Verify));
                            assert_eq!(
                                my(VerifyCa),
                                if has_ca { bridge(Some(VerifyCa), ToolSide::Verify) } else { Err(TlsRefusal::VerifyCaWithoutCa) }
                            );
                            assert_eq!(my(VerifyFull), bridge(Some(VerifyFull), ToolSide::Verify));
                        }
                    }
                }
            }
        }
    }

    /// The mappings measured to end up plain against a server without TLS are never produced.
    #[test]
    fn no_cell_downgrades_silently() {
        let ca = Path::new("/run/bridge-ca.pem");
        for family in ToolFamily::ALL {
            for mode in ALL_MODES {
                for (browse, has_ca, via, major) in [false, true]
                    .into_iter()
                    .flat_map(|b| [false, true].into_iter().flat_map(move |c| [(b, c, Via::Direct, 14), (b, c, Via::Ssh, 18)]))
                {
                    let Ok(plan) = tls_plan(&input(family, major, mode, has_ca, browse, via)) else { continue };
                    match plan {
                        ToolTls::Libpq(l) => assert!(!(browse && l.sslmode == "prefer"), "{mode:?}"),
                        ToolTls::Bridge(b) => {
                            let args: Vec<String> = b.tool.args(family, ca).iter().map(|a| a.to_string_lossy().into_owned()).collect();
                            assert!(!args.iter().any(|a| a.contains("PREFERRED") || a.contains("skip-ssl-verify")), "{args:?}");
                            // TLS toward the tool exactly when the bridge has TLS upstream.
                            assert_eq!(b.upstream.is_some(), b.tool == ToolSide::Verify);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tool_side_args() {
        let ca = Path::new("/r/bridge-ca.pem");
        let s = |side: ToolSide, f| side.args(f, ca).into_iter().map(|a| a.into_string().unwrap()).collect::<Vec<_>>();
        assert_eq!(s(ToolSide::Verify, ToolFamily::Mysql), ["--ssl-mode=VERIFY_IDENTITY", "--ssl-ca=/r/bridge-ca.pem"]);
        assert_eq!(s(ToolSide::Verify, ToolFamily::Mariadb), ["--ssl", "--ssl-verify-server-cert", "--ssl-ca=/r/bridge-ca.pem"]);
        assert_eq!(s(ToolSide::Plain { public_key: true }, ToolFamily::Mysql), ["--ssl-mode=DISABLED", "--get-server-public-key"]);
        assert_eq!(s(ToolSide::Plain { public_key: false }, ToolFamily::Mysql), ["--ssl-mode=DISABLED"]);
        assert_eq!(s(ToolSide::Plain { public_key: true }, ToolFamily::Mariadb), ["--skip-ssl"]);
    }

    /// The refusals come from the settings and the tool alone, before anything runs.
    #[test]
    fn refusals_are_known_before_the_run() {
        let full = |major, ca| tls_plan(&input(ToolFamily::Postgres, major, SslMode::VerifyFull, ca, true, Via::Direct));
        assert_eq!(full(15, false), Err(TlsRefusal::VerifyFullWithoutCa));
        assert!(full(16, false).is_ok());
        assert!(full(15, true).is_ok());
        for family in ToolFamily::ALL {
            assert_eq!(tls_plan(&input(family, 18, SslMode::VerifyCa, false, true, Via::Ssh)), Err(TlsRefusal::VerifyCaWithoutCa));
        }
        for r in [TlsRefusal::VerifyFullWithoutCa, TlsRefusal::VerifyCaWithoutCa] {
            assert!(!r.code().is_empty() && r.why().ends_with('.') && r.what_to_do().ends_with('.'));
        }
        assert_eq!(TlsRefusal::VerifyFullWithoutCa.code(), "verifyFullWithoutCa");
    }
}
