//! The connection part of a MySQL-family program's command line (`mysqldump`, `mariadb-dump`, and
//! the `mysql` or `mariadb` client): the option file with the password first, `--user`, the
//! server's address (the configured host and port, or the SSH forward's on `127.0.0.1`), TCP, and
//! the TLS arguments of [`crate::tls::tls_plan`]. For the client that imports a dump, the rest of
//! its command line ([`client_args`]) and its input ([`feed`]).

use std::io::{BufReader, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{CommandError, ToolCommand, os};
use crate::secrets::RunDir;
use crate::tls::MyTls;
use crate::tools::ToolFamily;

/// Where and as whom the program connects.
#[derive(Clone, Copy, Debug)]
pub struct MyTarget<'a> {
    /// The configured host: the name `--ssl-mode=VERIFY_IDENTITY` checks.
    pub host: &'a str,
    /// The configured port.
    pub port: u16,
    /// The SSH forward's port on `127.0.0.1`: then `--host=127.0.0.1` and this port.
    pub forward: Option<u16>,
    pub user: &'a str,
}

/// How many connections a MySQL-family program opens through an SSH forward: the dump tools and
/// the clients open one.
pub const FORWARD_ACCEPTS: usize = 1;

/// Starts `cmd`'s arguments: `--defaults-file=<my.cnf>` (written now; MySQL reads it only as the
/// first argument), `--user=<user>`, `--host`, `--port`, `--protocol=TCP` (so `localhost` is not
/// the server's socket), the TLS arguments; and `MYSQL_TEST_LOGIN_FILE=<empty file>` in its
/// environment. `cmd` must have no arguments yet. The database and table names come after,
/// through [`ToolCommand::names`].
pub fn connect(cmd: &mut ToolCommand, run: &RunDir, target: &MyTarget<'_>, password: &str, tls: &MyTls) -> Result<(), CommandError> {
    if !cmd.args.is_empty() {
        return Err(CommandError::NotFirst);
    }
    let my_cnf = run.my_cnf(password)?;
    let login = run.empty_login_file()?;
    cmd.args.push(os("--defaults-file", &my_cnf));
    cmd.option("--user", target.user)?;
    match target.forward {
        Some(port) => cmd.flag("--host=127.0.0.1").option("--port", port.to_string())?,
        None => cmd.option("--host", target.host)?.option("--port", target.port.to_string())?,
    };
    cmd.flag("--protocol=TCP");
    cmd.args.extend(tls.args.iter().cloned());
    cmd.env("MYSQL_TEST_LOGIN_FILE", login);
    cmd.hide.push(password.to_owned());
    Ok(())
}

/// The rest of an import client's command after [`connect`]'s: the switches that turn off the
/// client's own commands (`system`, `\!`, `source`, `tee`, `connect`) and its reading of local
/// files (`LOAD DATA LOCAL`), for `mysql` `--binary-mode --commands=OFF --system-command=OFF
/// --local-infile=0`, for `mariadb` (`family`) `--sandbox --binary-mode --local-infile=0`
/// (`--binary-mode` is what stops its `connect`); then `--max-allowed-packet=1G` (the most the
/// clients take, as the export's tool is given: a statement of a larger cell than the client's own
/// 16 MiB fails otherwise), `--default-character-set=utf8mb4` and `--database=<database>`. The
/// dump comes on its standard input ([`feed`]); what it prints goes nowhere, its errors to dbee.
pub fn client_args(cmd: &mut ToolCommand, family: ToolFamily, database: &str) -> Result<(), CommandError> {
    if database.is_empty() {
        return Err(CommandError::EmptyName);
    }
    let switches: &[&str] = match family {
        ToolFamily::Mariadb => &["--sandbox", "--binary-mode", "--local-infile=0"],
        ToolFamily::Mysql | ToolFamily::Postgres => &["--binary-mode", "--commands=OFF", "--system-command=OFF", "--local-infile=0"],
    };
    for switch in switches {
        cmd.flag(switch);
    }
    cmd.flag("--max-allowed-packet=1G").flag("--default-character-set=utf8mb4").option("--database", database)?;
    cmd.stdin = true;
    cmd.stdout = false;
    Ok(())
}

/// Why [`feed`] stopped before the end of the file.
#[derive(Debug)]
pub enum FeedError {
    /// The file could not be read or unpacked: the client must not take what it got for the
    /// whole file.
    Read(std::io::Error),
    /// The client stopped reading its input: it has ended, and its exit says why.
    Write(std::io::Error),
}

/// Writes the dump at `path` to `to`, an import client's standard input, as it is, unpacked when
/// it is gzip (`gzip`), and adds what is read of the file (packed bytes for gzip) to `read`.
pub fn feed(path: &Path, gzip: bool, to: &mut impl Write, read: &AtomicU64) -> Result<(), FeedError> {
    let file = std::fs::File::open(path).map_err(FeedError::Read)?;
    let counted = Counted { inner: file, read };
    let mut from: Box<dyn Read + '_> =
        if gzip { Box::new(flate2::read::MultiGzDecoder::new(BufReader::new(counted))) } else { Box::new(counted) };
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match from.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(FeedError::Read(e)),
        };
        to.write_all(chunk.get(..n).unwrap_or_default()).map_err(FeedError::Write)?;
    }
    to.flush().map_err(FeedError::Write)
}

/// A reader that adds what it reads to a count.
struct Counted<'a, R> {
    inner: R,
    read: &'a AtomicU64,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(forward: Option<u16>) -> MyTarget<'static> {
        MyTarget { host: "db.example.org", port: 3307, forward, user: "-root" }
    }

    fn plain() -> MyTls {
        MyTls { args: vec!["--ssl-mode=DISABLED".into()], note: None }
    }

    /// The MySQL-family tools ask for a password only when `-p`/`--password` comes without a
    /// value; dbee never passes either, and the option file holds a `password=` line always, an
    /// empty one too, so the tool never falls back to another source or a prompt.
    #[test]
    fn mysql_family_args_can_never_prompt() {
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        for password in ["", "pw"] {
            let run = RunDir::create(run.path().parent().unwrap()).unwrap();
            let mut cmd = ToolCommand::new("/usr/bin/mysqldump", &run);
            connect(&mut cmd, &run, &target(None), password, &plain()).unwrap();
            for a in &cmd.args {
                let a = a.to_string_lossy();
                assert!(!(a == "-p" || a.starts_with("--password") || (a.starts_with("-p") && !a.starts_with("--"))), "{a}");
            }
            let my_cnf = std::fs::read_to_string(run.path().join("my.cnf")).unwrap();
            assert_eq!(my_cnf, format!("[client]\npassword=\"{password}\"\n"));
        }
    }

    /// Directly the configured host and port; through SSH the forward's port on `127.0.0.1`; the
    /// TLS arguments as planned, then `--` and the names.
    #[test]
    fn mysql_args_have_user_target_tls_login_file_and_double_dash() {
        let base = RunDir::create(&crate::secrets::test_base()).unwrap();
        let tls = MyTls { args: vec!["--ssl-mode=VERIFY_CA".into(), "--ssl-ca=/etc/db/ca.pem".into()], note: None };
        for (forward, host, port) in [(None, "db.example.org", "3307"), (Some(40002), "127.0.0.1", "40002")] {
            // A run folder each: the option file is made once per run and never written over.
            let run = RunDir::create(base.path().parent().unwrap()).unwrap();
            let mut cmd = ToolCommand::new("/usr/bin/mysqldump", &run);
            connect(&mut cmd, &run, &target(forward), "pa\"ss", &tls).unwrap();
            cmd.names(&["--xml", "orders"]).unwrap();
            let args: Vec<String> = cmd.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let my_cnf = run.path().join("my.cnf");
            assert_eq!(
                args,
                [
                    format!("--defaults-file={}", my_cnf.display()),
                    "--user=-root".into(),
                    format!("--host={host}"),
                    format!("--port={port}"),
                    "--protocol=TCP".into(),
                    "--ssl-mode=VERIFY_CA".into(),
                    "--ssl-ca=/etc/db/ca.pem".into(),
                    "--".into(),
                    "--xml".into(),
                    "orders".into(),
                ]
            );
            assert_eq!(std::fs::read_to_string(&my_cnf).unwrap(), "[client]\npassword=\"pa\\\"ss\"\n");
            let login = cmd.env.iter().find(|(n, _)| n == "MYSQL_TEST_LOGIN_FILE").map(|(_, v)| std::path::PathBuf::from(v)).unwrap();
            assert_eq!(std::fs::read(&login).unwrap(), b"");
            assert!(!format!("{:?} {:?}", cmd.args, cmd.env).contains("pa\\\"ss") && !format!("{:?}", cmd.env).contains("MYSQL_PWD"));
            assert_eq!(cmd.hide, ["pa\"ss"]);
        }

        let mut late = ToolCommand::new("/usr/bin/mariadb-dump", &base);
        late.flag("--no-data");
        assert!(matches!(connect(&mut late, &base, &target(None), "p", &tls), Err(CommandError::NotFirst)));
    }

    /// The import clients' command: the connection, then each family's switches that turn its own
    /// commands and its reading of local files off, the packet size, the character set and the new
    /// database in one argument (a name that reads as an option stays a name); input from dbee,
    /// output to nowhere.
    #[test]
    fn client_args_turn_the_clients_own_commands_off() {
        let base = RunDir::create(&crate::secrets::test_base()).unwrap();
        let switches: [(ToolFamily, &[&str]); 2] = [
            (ToolFamily::Mysql, &["--binary-mode", "--commands=OFF", "--system-command=OFF", "--local-infile=0"]),
            (ToolFamily::Mariadb, &["--sandbox", "--binary-mode", "--local-infile=0"]),
        ];
        for (family, switches) in switches {
            let run = RunDir::create(base.path().parent().unwrap()).unwrap();
            let mut cmd = ToolCommand::new("/usr/bin/mysql", &run);
            connect(&mut cmd, &run, &target(None), "pw", &plain()).unwrap();
            client_args(&mut cmd, family, "--new db").unwrap();
            let args: Vec<String> = cmd.args.iter().skip(6).map(|a| a.to_string_lossy().into_owned()).collect();
            let mut want: Vec<String> = switches.iter().map(|s| (*s).to_owned()).collect();
            want.extend(["--max-allowed-packet=1G", "--default-character-set=utf8mb4", "--database=--new db"].map(String::from));
            assert_eq!(args, want, "{family:?}");
            assert!(cmd.args.first().is_some_and(|a| a.to_string_lossy().starts_with("--defaults-file=")));
            assert!((cmd.stdin, cmd.stdout) == (true, false), "{family:?}");
        }
        let mut cmd = ToolCommand::new("/usr/bin/mysql", &base);
        assert!(matches!(client_args(&mut cmd, ToolFamily::Mysql, ""), Err(CommandError::EmptyName)));
        assert!(matches!(client_args(&mut cmd, ToolFamily::Mysql, "a\0b"), Err(CommandError::Nul)));
    }

    /// The file goes to the client byte for byte, unpacked when gzip (several members too), and the
    /// progress counts the file's own bytes; a file that cannot be read or unpacked (damaged gzip)
    /// is a read failure, a client that stopped reading a write failure.
    #[test]
    fn feed_writes_the_file_as_it_is() {
        use std::io::Write as _;
        let run = RunDir::create(&crate::secrets::test_base()).unwrap();
        let text: Vec<u8> = (0..=255u8).chain(b"DELIMITER ;;\r\nSELECT 1 ;;\r\n".iter().copied()).cycle().take(300_000).collect();
        let plain = run.path().join("d.sql");
        std::fs::write(&plain, &text).unwrap();
        let gz = run.path().join("d.sql.gz");
        let mut packed = Vec::new();
        for half in text.chunks(150_000) {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(half).unwrap();
            packed.extend(e.finish().unwrap());
        }
        std::fs::write(&gz, &packed).unwrap();
        for (path, gzip, size) in [(&plain, false, text.len()), (&gz, true, packed.len())] {
            let (mut out, read) = (Vec::new(), AtomicU64::new(0));
            feed(path, gzip, &mut out, &read).unwrap();
            assert!(out == text, "{}", path.display());
            assert_eq!(read.load(Ordering::Relaxed), size as u64, "{}", path.display());
        }
        let damaged = run.path().join("damaged.sql.gz");
        let mut bad = packed.clone();
        bad.iter_mut().skip(40).take(64).for_each(|b| *b ^= 0x5a);
        std::fs::write(&damaged, &bad).unwrap();
        assert!(matches!(feed(&damaged, true, &mut Vec::new(), &AtomicU64::new(0)), Err(FeedError::Read(_))));
        assert!(matches!(feed(&run.path().join("none.sql"), false, &mut Vec::new(), &AtomicU64::new(0)), Err(FeedError::Read(_))));
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(matches!(feed(&plain, false, &mut Closed, &AtomicU64::new(0)), Err(FeedError::Write(_))));
    }
}
