//! The settings file beside the connections file:
//! `{"version": 1, "theme": "dark", "checkForUpdates": false}`.

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::store::{private_dir, replace_private_file};

pub const SETTINGS_FILE: &str = "settings.json";
pub const SETTINGS_VERSION: u32 = 1;
const MAX_SETTINGS: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::System, Self::Light, Self::Dark].into_iter().find(|t| t.as_str() == text)
    }
}

/// The file's JSON object; `None` when it is missing, too large or not an object.
fn read_object(dir: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut bytes = Vec::new();
    std::fs::File::open(dir.join(SETTINGS_FILE)).ok()?.take(MAX_SETTINGS + 1).read_to_end(&mut bytes).ok()?;
    if u64::try_from(bytes.len()).ok()? > MAX_SETTINGS {
        return None;
    }
    match serde_json::from_slice(&bytes).ok()? {
        serde_json::Value::Object(map) => Some(map),
        _ => None,
    }
}

/// The theme saved in `dir`. Anything missing or unreadable means System. `None` means System.
pub fn load_theme(dir: Option<&Path>) -> ThemeChoice {
    let Some(map) = dir.and_then(read_object) else { return ThemeChoice::System };
    map.get("theme").and_then(|v| v.as_str()).and_then(ThemeChoice::parse).unwrap_or_default()
}

/// Why a choice wasn't saved; each names the settings file.
#[derive(Debug)]
pub enum SaveError {
    /// A newer dbee wrote the file, which is left as it is.
    Newer(PathBuf),
    /// The file, or the folder it goes in, couldn't be written.
    Io(PathBuf, std::io::Error),
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Newer(file) => write!(f, "a newer dbee wrote {}, so it isn't changed", file.display()),
            Self::Io(file, e) => write!(f, "could not write {}: {e}", file.display()),
        }
    }
}

impl std::error::Error for SaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Newer(_) => None,
            Self::Io(_, e) => Some(e),
        }
    }
}

/// Saves it, keeping the file's other fields. `None` writes nothing. A newer dbee's file, or one
/// whose version isn't a whole number, is left alone, and is an error.
pub fn save_theme(dir: Option<&Path>, theme: ThemeChoice) -> Result<(), SaveError> {
    save_field(dir, "theme", theme.as_str().into())
}

/// The field of the automatic update check.
const CHECK_FOR_UPDATES: &str = "checkForUpdates";

/// Whether the settings in `dir` leave the automatic update check on: off only when the file says
/// `"checkForUpdates": false`. Anything missing or unreadable, and `None`, mean on.
pub fn load_update_check(dir: Option<&Path>) -> bool {
    dir.and_then(read_object).and_then(|map| map.get(CHECK_FOR_UPDATES).and_then(serde_json::Value::as_bool)).unwrap_or(true)
}

/// Saves whether the automatic update check is on, as [`save_theme`] saves the theme.
pub fn save_update_check(dir: Option<&Path>, on: bool) -> Result<(), SaveError> {
    save_field(dir, CHECK_FOR_UPDATES, on.into())
}

/// dbee 0.3.1 to 0.4.0 kept the last update check's answer in this file of the settings folder;
/// nothing reads it.
const UPDATE_CHECK_FILE: &str = "update-check.json";

/// Removes [`UPDATE_CHECK_FILE`] from the settings folder `dir`; a file that is not there is no
/// error.
pub fn remove_update_check_file(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(UPDATE_CHECK_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// A folder a transfer dialog opens in: the one its last run used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Folder {
    /// Where the last export (of a table, tables, a result or a database) wrote.
    Export,
    /// Where the last import (into a table or a database) read from.
    Import,
}

impl Folder {
    fn key(self) -> &'static str {
        match self {
            Self::Export => "exportFolder",
            Self::Import => "importFolder",
        }
    }
}

/// The folder kept for `which`: an absolute path, else `None`.
pub fn load_folder(dir: Option<&Path>, which: Folder) -> Option<PathBuf> {
    let map = dir.and_then(read_object)?;
    Some(PathBuf::from(map.get(which.key())?.as_str()?)).filter(|p| p.is_absolute())
}

/// Keeps `folder` for `which`, as [`save_theme`] saves the theme. A folder that is not absolute,
/// or whose name is not UTF-8, is not kept (`Ok`, nothing written).
pub fn save_folder(dir: Option<&Path>, which: Folder, folder: &Path) -> Result<(), SaveError> {
    match folder.to_str() {
        Some(text) if folder.is_absolute() => save_field(dir, which.key(), text.into()),
        _ => Ok(()),
    }
}

/// The export dialog's last choices, kept as `"exportOptions": {format, header,
/// delimiter}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportOptions {
    /// `csv`, `json`, `jsonl` or `sql`.
    pub format: String,
    pub header: bool,
    /// `,`, `;` or a tab.
    pub delimiter: String,
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions { format: "csv".into(), header: true, delimiter: ",".into() }
    }
}

impl ExportOptions {
    pub const FORMATS: &'static [&'static str] = &["csv", "json", "jsonl", "sql"];
    pub const DELIMITERS: &'static [&'static str] = &[",", ";", "\t"];
}

const EXPORT_OPTIONS: &str = "exportOptions";

/// The export options kept in `dir`; each one missing or not among the choices is its default.
pub fn load_export_options(dir: Option<&Path>) -> ExportOptions {
    let mut o = ExportOptions::default();
    let Some(map) = dir.and_then(read_object) else { return o };
    let Some(kept) = map.get(EXPORT_OPTIONS).and_then(serde_json::Value::as_object) else { return o };
    let choice = |key: &str, among: &[&str]| kept.get(key).and_then(serde_json::Value::as_str).filter(|v| among.contains(v)).map(str::to_owned);
    if let Some(format) = choice("format", ExportOptions::FORMATS) {
        o.format = format;
    }
    if let Some(delimiter) = choice("delimiter", ExportOptions::DELIMITERS) {
        o.delimiter = delimiter;
    }
    if let Some(header) = kept.get("header").and_then(serde_json::Value::as_bool) {
        o.header = header;
    }
    o
}

/// Keeps the export options, as [`save_theme`] saves the theme.
pub fn save_export_options(dir: Option<&Path>, o: &ExportOptions) -> Result<(), SaveError> {
    save_field(dir, EXPORT_OPTIONS, serde_json::json!({ "format": o.format, "header": o.header, "delimiter": o.delimiter }))
}

/// A family of database tools: a tool of one family works with its servers only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolFamily {
    Postgres,
    Mysql,
    Mariadb,
}

impl ToolFamily {
    pub const ALL: [ToolFamily; 3] = [Self::Postgres, Self::Mysql, Self::Mariadb];

    /// `postgres`, `mysql` or `mariadb`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Mariadb => "mariadb",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == text)
    }
}

const TOOL_PICKS: &str = "toolPicks";

/// The tool the user picked for `family` (CHOOSE TOOL…, `database.setTool`): an absolute path,
/// else `None`.
pub fn load_tool_pick(dir: Option<&Path>, family: ToolFamily) -> Option<PathBuf> {
    let map = dir.and_then(read_object)?;
    let path = map.get(TOOL_PICKS)?.as_object()?.get(family.as_str())?.as_str()?;
    Some(PathBuf::from(path)).filter(|p| p.is_absolute())
}

/// Keeps `tool` as the pick for `family`, or with `None` forgets it; the other families' picks
/// stay. A path that is not absolute, or whose name is not UTF-8, is not kept (`Ok`, nothing
/// written).
pub fn save_tool_pick(dir: Option<&Path>, family: ToolFamily, tool: Option<&Path>) -> Result<(), SaveError> {
    let value = match tool {
        None => serde_json::Value::Null,
        Some(path) => match path.to_str() {
            Some(text) if path.is_absolute() => text.into(),
            _ => return Ok(()),
        },
    };
    let mut picks = dir.and_then(read_object).and_then(|map| map.get(TOOL_PICKS)?.as_object().cloned()).unwrap_or_default();
    if value.is_null() {
        picks.remove(family.as_str());
    } else {
        picks.insert(family.as_str().into(), value);
    }
    save_field(dir, TOOL_PICKS, picks.into())
}

/// Sets one field of the file, keeping the others.
fn save_field(dir: Option<&Path>, key: &str, value: serde_json::Value) -> Result<(), SaveError> {
    let Some(dir) = dir else { return Ok(()) };
    let file = dir.join(SETTINGS_FILE);
    let mut map = read_object(dir).unwrap_or_default();
    if map.get("version").is_some_and(|v| v.as_u64().is_none_or(|n| n > u64::from(SETTINGS_VERSION))) {
        return Err(SaveError::Newer(file));
    }
    map.insert("version".into(), SETTINGS_VERSION.into());
    map.insert(key.into(), value);
    let written = serde_json::to_vec_pretty(&map).map_err(std::io::Error::other).and_then(|mut bytes| {
        bytes.push(b'\n');
        private_dir(dir)?;
        replace_private_file(&file, &bytes)
    });
    written.map_err(|e| SaveError::Io(file, e))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn write(dir: &Path, text: &str) {
        std::fs::write(dir.join(SETTINGS_FILE), text).unwrap();
    }

    fn read(dir: &Path) -> String {
        std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap()
    }

    #[test]
    fn no_file_means_system() {
        let th = dbee_testkit::temp_home(None, None);
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::System);
    }

    #[test]
    fn no_folder_keeps_nothing() {
        save_theme(None, ThemeChoice::Dark).unwrap();
        assert_eq!(load_theme(None), ThemeChoice::System);
    }

    #[test]
    fn the_choice_comes_back() {
        let th = dbee_testkit::temp_home(None, None);
        let dir = th.home.join("config");
        for t in [ThemeChoice::Dark, ThemeChoice::Light, ThemeChoice::System] {
            save_theme(Some(&dir), t).unwrap();
            assert_eq!(load_theme(Some(&dir)), t);
        }
    }

    #[test]
    fn a_broken_file_means_system() {
        let th = dbee_testkit::temp_home(None, None);
        let big = " ".repeat(65 * 1024);
        for text in ["garbage{", "[]", r#"{"theme": 3}"#, r#"{"theme": "sepia"}"#, big.as_str()] {
            write(&th.home, text);
            assert_eq!(load_theme(Some(&th.home)), ThemeChoice::System, "{text:.20}");
        }
        write(&th.home, &format!(r#"{{"theme": "dark"{}}}"#, " ".repeat(65 * 1024)));
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::System);
    }

    #[test]
    fn a_broken_file_is_replaced_by_a_save() {
        let th = dbee_testkit::temp_home(None, None);
        write(&th.home, "garbage{");
        save_theme(Some(&th.home), ThemeChoice::Light).unwrap();
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::Light);
        assert!(read(&th.home).contains(r#""version": 1"#));
    }

    #[test]
    fn other_fields_are_kept() {
        let th = dbee_testkit::temp_home(None, None);
        write(&th.home, r#"{"version":1,"later":{"a":1}}"#);
        save_theme(Some(&th.home), ThemeChoice::Dark).unwrap();
        let v: serde_json::Value = serde_json::from_str(&read(&th.home)).unwrap();
        assert_eq!(v["later"]["a"], 1);
        assert_eq!(v["theme"], "dark");
    }

    #[test]
    fn a_newer_file_is_read_and_not_written() {
        let th = dbee_testkit::temp_home(None, None);
        let text = r#"{"version":2,"theme":"dark"}"#;
        write(&th.home, text);
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::Dark);
        let err = save_theme(Some(&th.home), ThemeChoice::Light).unwrap_err();
        assert!(matches!(&err, SaveError::Newer(file) if *file == th.home.join(SETTINGS_FILE)), "{err:?}");
        assert_eq!(read(&th.home), text);
    }

    #[test]
    fn a_version_that_is_no_whole_number_counts_as_newer() {
        let th = dbee_testkit::temp_home(None, None);
        for text in [r#"{"version":"2","theme":"dark"}"#, r#"{"version":2.0}"#, r#"{"version":1.5}"#, r#"{"version":-1}"#, r#"{"version":null}"#] {
            write(&th.home, text);
            assert!(matches!(save_theme(Some(&th.home), ThemeChoice::Light), Err(SaveError::Newer(_))), "{text}");
            assert_eq!(read(&th.home), text, "left as it is");
        }
        write(&th.home, r#"{"version":1}"#);
        save_theme(Some(&th.home), ThemeChoice::Light).unwrap();
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::Light);
    }

    #[test]
    fn the_update_check_is_on_unless_the_file_says_off() {
        let th = dbee_testkit::temp_home(None, None);
        assert!(load_update_check(None));
        assert!(load_update_check(Some(&th.home)));
        for text in [
            "garbage{",
            "[]",
            r#"{"checkForUpdates": "no"}"#,
            r#"{"checkForUpdates": 0}"#,
            r#"{"checkForUpdates": null}"#,
            r#"{"checkForUpdates": true}"#,
        ] {
            write(&th.home, text);
            assert!(load_update_check(Some(&th.home)), "{text}");
        }
        write(&th.home, r#"{"version":1,"theme":"dark","checkForUpdates":false}"#);
        assert!(!load_update_check(Some(&th.home)));
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::Dark);
    }

    #[test]
    fn the_update_check_and_the_theme_keep_each_other() {
        let th = dbee_testkit::temp_home(None, None);
        save_update_check(None, false).unwrap();
        save_theme(Some(&th.home), ThemeChoice::Dark).unwrap();
        save_update_check(Some(&th.home), false).unwrap();
        assert!(!load_update_check(Some(&th.home)));
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::Dark);
        save_theme(Some(&th.home), ThemeChoice::Light).unwrap();
        assert!(!load_update_check(Some(&th.home)));
        save_update_check(Some(&th.home), true).unwrap();
        assert!(load_update_check(Some(&th.home)));
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::Light);
        write(&th.home, r#"{"version":2}"#);
        assert!(matches!(save_update_check(Some(&th.home), false), Err(SaveError::Newer(_))));
    }

    #[test]
    fn the_update_check_file_is_removed_and_nothing_else() {
        let th = dbee_testkit::temp_home(None, None);
        let dir = th.home.join("config");
        remove_update_check_file(&dir).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        remove_update_check_file(&dir).unwrap();
        std::fs::write(dir.join(UPDATE_CHECK_FILE), "{}").unwrap();
        save_theme(Some(&dir), ThemeChoice::Dark).unwrap();
        remove_update_check_file(&dir).unwrap();
        assert!(!dir.join(UPDATE_CHECK_FILE).exists());
        assert_eq!(load_theme(Some(&dir)), ThemeChoice::Dark, "the settings stay");
        // A folder of that name is not a file dbee wrote: it stays, and the caller hears of it.
        std::fs::create_dir(dir.join(UPDATE_CHECK_FILE)).unwrap();
        assert!(remove_update_check_file(&dir).is_err());
        assert!(dir.join(UPDATE_CHECK_FILE).is_dir());
    }

    #[test]
    fn transfer_folders_come_back_and_keep_the_other_fields() {
        let th = dbee_testkit::temp_home(None, None);
        let (export, import) = (th.home.join("out"), th.home.join("in"));
        assert_eq!(load_folder(Some(&th.home), Folder::Export), None);
        save_theme(Some(&th.home), ThemeChoice::Dark).unwrap();
        save_folder(Some(&th.home), Folder::Export, &export).unwrap();
        save_folder(Some(&th.home), Folder::Import, &import).unwrap();
        assert_eq!(load_folder(Some(&th.home), Folder::Export), Some(export.clone()));
        assert_eq!(load_folder(Some(&th.home), Folder::Import), Some(import));
        assert_eq!(load_theme(Some(&th.home)), ThemeChoice::Dark);
        // A relative folder is not kept, and one in the file is not taken.
        save_folder(Some(&th.home), Folder::Export, Path::new("relative")).unwrap();
        assert_eq!(load_folder(Some(&th.home), Folder::Export), Some(export));
        write(&th.home, r#"{"version":1,"exportFolder":"relative","importFolder":7}"#);
        assert_eq!(load_folder(Some(&th.home), Folder::Export), None);
        assert_eq!(load_folder(Some(&th.home), Folder::Import), None);
        assert_eq!(load_folder(None, Folder::Export), None);
    }

    #[test]
    fn export_options_come_back_and_odd_values_are_defaults() {
        let th = dbee_testkit::temp_home(None, None);
        assert_eq!(load_export_options(Some(&th.home)), ExportOptions::default());
        let o = ExportOptions { format: "jsonl".into(), header: false, delimiter: "\t".into() };
        save_export_options(Some(&th.home), &o).unwrap();
        assert_eq!(load_export_options(Some(&th.home)), o);
        write(&th.home, r#"{"version":1,"exportOptions":{"format":"xlsx","header":"no","delimiter":";"}}"#);
        assert_eq!(load_export_options(Some(&th.home)), ExportOptions { delimiter: ";".into(), ..ExportOptions::default() });
        write(&th.home, r#"{"version":1,"exportOptions":[]}"#);
        assert_eq!(load_export_options(Some(&th.home)), ExportOptions::default());
    }

    #[test]
    fn tool_picks_are_kept_per_family_and_cleared() {
        let th = dbee_testkit::temp_home(None, None);
        let pg = th.home.join("pg").join("pg_dump");
        let my = th.home.join("my").join("mysqldump");
        save_tool_pick(Some(&th.home), ToolFamily::Postgres, Some(&pg)).unwrap();
        save_tool_pick(Some(&th.home), ToolFamily::Mysql, Some(&my)).unwrap();
        assert_eq!(load_tool_pick(Some(&th.home), ToolFamily::Postgres), Some(pg));
        assert_eq!(load_tool_pick(Some(&th.home), ToolFamily::Mysql), Some(my.clone()));
        assert_eq!(load_tool_pick(Some(&th.home), ToolFamily::Mariadb), None);
        save_tool_pick(Some(&th.home), ToolFamily::Postgres, None).unwrap();
        assert_eq!(load_tool_pick(Some(&th.home), ToolFamily::Postgres), None);
        assert_eq!(load_tool_pick(Some(&th.home), ToolFamily::Mysql), Some(my));
        for f in ToolFamily::ALL {
            assert_eq!(ToolFamily::parse(f.as_str()), Some(f));
        }
        assert_eq!(ToolFamily::parse("sqlite"), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let th = dbee_testkit::temp_home(None, None);
        save_theme(Some(&th.home), ThemeChoice::Dark).unwrap();
        let mode = std::fs::metadata(th.home.join(SETTINGS_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
