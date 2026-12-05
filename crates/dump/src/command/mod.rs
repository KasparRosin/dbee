//! A tool's command line and environment, built so that what dbee decided is what runs (arch §5.4,
//! §6.1).
//!
//! - **Arguments are a list**, never a shell. Every value goes in one argument with its option
//!   (`--table=<name>`), so it can never become an option itself; positional names (a MySQL
//!   database and its tables) come after `--` ([`ToolCommand::names`]): a table named `--xml`
//!   stays a name (correctness I17).
//! - **The environment is built, not inherited**: the tool gets `LC_ALL=C` (its messages in
//!   English, for [`crate::run`]'s matcher), the password file's variables its family needs, and
//!   on Windows the few variables a program cannot start its networking without. Nothing of dbee's
//!   own environment reaches it, so no `PG*` or `MYSQL*` variable can redirect it.
//! - **The working folder** is the run's private folder.

pub mod mysql;
pub mod pg;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::secrets::RunDir;

/// Why a command could not be built.
#[derive(Debug)]
pub enum CommandError {
    /// A value or name holds a NUL character, which no argument can carry.
    Nul,
    /// A name is empty.
    EmptyName,
    /// The first argument had to be the option file's, and another came first.
    NotFirst,
    /// A path dbee hands the tool inside a text (libpq's conninfo) is not UTF-8.
    NotUtf8,
    Secret(crate::secrets::SecretError),
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandError::Nul => f.write_str("a name or setting holds a NUL character, which cannot be handed to the tool"),
            CommandError::EmptyName => f.write_str("an empty name cannot be handed to the tool"),
            CommandError::NotFirst => f.write_str("the tool's option file must be its first argument"),
            CommandError::NotUtf8 => f.write_str("a file's path is not UTF-8, so it cannot be handed to the tool"),
            CommandError::Secret(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for CommandError {}

impl From<crate::secrets::SecretError> for CommandError {
    fn from(e: crate::secrets::SecretError) -> Self {
        CommandError::Secret(e)
    }
}

/// A tool to start: [`crate::run::start`] takes it. Its `Debug` leaves [`ToolCommand::hide`] out.
#[derive(Clone)]
pub struct ToolCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// The tool's whole environment.
    pub env: Vec<(OsString, OsString)>,
    /// The run's folder.
    pub cwd: PathBuf,
    /// The tool reads its standard input from dbee (`pg_restore -f -`); else it gets none.
    pub stdin: bool,
    /// dbee reads the tool's standard output (a dump to stdout); else it goes nowhere.
    pub stdout: bool,
    /// Text cut from every line of the tool's output before it is kept or shown: the password.
    pub hide: Vec<String>,
}

impl std::fmt::Debug for ToolCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCommand")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &self.env)
            .field("cwd", &self.cwd)
            .field("stdin", &self.stdin)
            .field("stdout", &self.stdout)
            .field("hide", &self.hide.len())
            .finish()
    }
}

impl ToolCommand {
    /// `program` with no arguments, the base environment, working in `run`'s folder, reading
    /// nothing and writing its standard output to dbee.
    pub fn new(program: impl Into<PathBuf>, run: &RunDir) -> ToolCommand {
        #[cfg_attr(not(windows), expect(unused_mut))]
        let mut env = vec![(OsString::from("LC_ALL"), OsString::from("C")), (OsString::from("LANG"), OsString::from("C"))];
        // Windows cannot start a program's networking without these.
        #[cfg(windows)]
        for name in ["SystemRoot", "SystemDrive", "windir", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                env.push((OsString::from(name), value));
            }
        }
        ToolCommand { program: program.into(), args: Vec::new(), env, cwd: run.path().to_path_buf(), stdin: false, stdout: true, hide: Vec::new() }
    }

    /// `--<option>`, a flag without a value.
    pub fn flag(&mut self, option: &str) -> &mut Self {
        self.args.push(OsString::from(option));
        self
    }

    /// `<option>=<value>` in one argument (`--table=--xml`).
    pub fn option(&mut self, option: &str, value: impl AsRef<OsStr>) -> Result<&mut Self, CommandError> {
        let value = value.as_ref();
        if has_nul(value) {
            return Err(CommandError::Nul);
        }
        let mut arg = OsString::from(option);
        arg.push("=");
        arg.push(value);
        self.args.push(arg);
        Ok(self)
    }

    /// `--` and then `names`, each its own argument; none empty or with a NUL.
    pub fn names<S: AsRef<str>>(&mut self, names: &[S]) -> Result<&mut Self, CommandError> {
        for name in names {
            let name = name.as_ref();
            if name.is_empty() {
                return Err(CommandError::EmptyName);
            }
            if name.contains('\0') {
                return Err(CommandError::Nul);
            }
        }
        self.args.push(OsString::from("--"));
        self.args.extend(names.iter().map(|n| OsString::from(n.as_ref())));
        Ok(self)
    }

    /// Sets one variable of the tool's environment.
    pub fn env(&mut self, name: &str, value: impl AsRef<OsStr>) -> &mut Self {
        self.env.retain(|(n, _)| n != name);
        self.env.push((OsString::from(name), value.as_ref().to_owned()));
        self
    }

    /// The command line as the log may show it: the program and its arguments, which hold names
    /// and paths only, never the password.
    pub fn shown(&self) -> String {
        let mut s = self.program.display().to_string();
        for a in &self.args {
            s.push(' ');
            s.push_str(&a.to_string_lossy());
        }
        s
    }
}

/// `true` when `value` has a NUL.
fn has_nul(value: &OsStr) -> bool {
    value.as_encoded_bytes().contains(&0)
}

/// `<option>=<path>` in one argument.
fn os(option: &str, path: &Path) -> OsString {
    let mut arg = OsString::from(option);
    arg.push("=");
    arg.push(path);
    arg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_dir() -> RunDir {
        let base = crate::secrets::test_base();
        RunDir::create(&base).unwrap()
    }

    #[test]
    fn values_stay_in_their_option_and_names_follow_double_dash() {
        let run = run_dir();
        let mut c = ToolCommand::new("/bin/tool", &run);
        c.option("--table", "--xml").unwrap();
        c.names(&["--help", "-e", "shop"]).unwrap();
        let args: Vec<&str> = c.args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args, ["--table=--xml", "--", "--help", "-e", "shop"]);
        assert!(matches!(c.option("--table", "a\0b"), Err(CommandError::Nul)));
        assert!(matches!(c.names(&["a\0b"]), Err(CommandError::Nul)));
        assert!(matches!(c.names(&[""]), Err(CommandError::EmptyName)));
    }

    #[test]
    fn debug_never_shows_the_hidden_text() {
        let run = run_dir();
        let mut c = ToolCommand::new("/bin/tool", &run);
        c.hide.push("s3cr3t-pw".into());
        assert!(!format!("{c:?}").contains("s3cr3t"));
    }

    #[test]
    fn base_environment_is_built_not_inherited() {
        let run = run_dir();
        let c = ToolCommand::new("/bin/tool", &run);
        assert_eq!(c.cwd, run.path());
        let names: Vec<&str> = c.env.iter().map(|(n, _)| n.to_str().unwrap()).collect();
        assert!(names.contains(&"LC_ALL"));
        assert!(names.iter().all(|n| !n.starts_with("PG") && !n.starts_with("MYSQL") && *n != "HOME" && *n != "PATH"), "{names:?}");
    }
}
