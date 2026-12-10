//! What a file driver checks of its file inside its open, before it opens anything: that the path
//! names a plain file ([`plain_file`]), and in an isolated run that it lies in the run's folders
//! ([`crate::Target::allowed_dirs`], [`allowed_file`]). And the [`PartFile`] guard every export
//! writes its file through, with the same checks.
//!
//! For the folders, the file and the folders are resolved first: links followed, `.` and `..`
//! gone. A file that is not there yet (not even as a link) is resolved by its folder. A path that
//! cannot be resolved is refused.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::DbError;

/// The path to open for `file` when it lies in one of the `allowed` folders, both resolved; else
/// [`DbError::NotAllowed`] naming `file` as given.
pub fn allowed_file(allowed: &[PathBuf], file: &Path) -> Result<PathBuf, DbError> {
    if let Some(path) = resolve(file)
        && allowed.iter().filter_map(|dir| std::fs::canonicalize(dir).ok()).any(|dir| path.starts_with(dir))
    {
        return Ok(path);
    }
    Err(DbError::NotAllowed(format!("this isolated run may only open files in its own folders; {} is not in them", file.display())))
}

/// `path` can be opened as a database file: a regular file, or nothing yet, and not ending in a
/// separator. A trailing separator names a folder, which a file library may drop and then open, or
/// make, the file before it.
pub fn plain_file(path: &Path) -> bool {
    let names_a_folder = path.as_os_str().as_encoded_bytes().last().is_some_and(|b| std::path::is_separator(char::from(*b)));
    !names_a_folder && !std::fs::metadata(path).is_ok_and(|m| !m.is_file())
}

/// `path` with its links followed and `.` and `..` gone; a path that is not there, by its folder.
fn resolve(path: &Path) -> Option<PathBuf> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => std::fs::canonicalize(path).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let name = path.file_name()?;
            let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            Some(std::fs::canonicalize(folder).ok()?.join(name))
        }
        Err(_) => None,
    }
}

/// A file written beside its destination and renamed onto it only when complete: a
/// cancelled or failed export leaves no file, and a file it may replace stays as it was until then.
///
/// - [`PartFile::create`] checks the destination: in an isolated run it must lie in the run's
///   folders ([`allowed_file`]); it must not be a folder; without `force` nothing may be there yet
///   ([`PartError::Exists`], which the engine asks about as `overwriteFile`). It then makes a new
///   file beside it, `.dbee-<unique>.dbee-part`, never one that is there already, so two guards
///   for one name write two files.
/// - Write through [`std::io::Write`] (buffered), or let a tool write to [`PartFile::part_path`].
/// - [`PartFile::finish`] flushes, syncs and moves it onto the destination. Without `force` it
///   refuses a file that appeared there meanwhile, and keeps that file.
/// - With `force`, a file it replaces keeps its permissions: the part file takes them when made.
///   A new file gets the process's default.
/// - Dropped without `finish`, on an error, a cancel or a panic that unwinds, it deletes its file.
///   Only a crash, or a removal the system refuses, leaves it, under that name.
#[derive(Debug)]
pub struct PartFile {
    dest: PathBuf,
    part: PathBuf,
    force: bool,
    /// `None` once finished.
    out: Option<BufWriter<File>>,
}

/// The ending of a part file's name: `.dbee-<unique>.dbee-part`.
pub const PART_SUFFIX: &str = ".dbee-part";

/// Why a [`PartFile`] could not be made or finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartError {
    /// A file is at the destination and `force` was not given.
    Exists(PathBuf),
    /// An isolated run may not write there: the message names the destination.
    NotAllowed(String),
    /// The destination is a folder or another thing that is not a file; it is never replaced.
    NotAFile(PathBuf),
    /// The system refused: `path` is the destination, `os` what the system said.
    Io { path: PathBuf, os: String },
}

impl std::fmt::Display for PartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PartError::Exists(path) => write!(f, "{} is there already", path.display()),
            PartError::NotAllowed(message) => f.write_str(message),
            PartError::NotAFile(path) => write!(f, "{} is not a file", path.display()),
            PartError::Io { path, os } => write!(f, "{} cannot be written: {os}", path.display()),
        }
    }
}

impl std::error::Error for PartError {}

/// A new file at `part`, created with the permissions `keep` of a file it will replace (on Unix
/// the mode is given at the create, so the file is never wider than that one, not even before
/// the permissions are set again exactly).
fn open_new(part: &Path, keep: Option<&std::fs::Permissions>) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(keep) = keep {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(keep.mode() & 0o777);
    }
    #[cfg(not(unix))]
    let _ = keep;
    options.open(part)
}

impl PartFile {
    /// A part file for `dest` (see the type's docs); `allowed` are an isolated run's folders.
    pub fn create(dest: &Path, force: bool, allowed: Option<&[PathBuf]>) -> Result<PartFile, PartError> {
        let dest = match allowed {
            Some(allowed) => allowed_file(allowed, dest).map_err(|e| PartError::NotAllowed(e.to_string()))?,
            None => dest.to_owned(),
        };
        let io = |e: std::io::Error| PartError::Io { path: dest.clone(), os: e.to_string() };
        dest.file_name().ok_or_else(|| PartError::NotAFile(dest.clone()))?;
        if !plain_file(&dest) {
            return Err(PartError::NotAFile(dest));
        }
        if !force && std::fs::symlink_metadata(&dest).is_ok() {
            return Err(PartError::Exists(dest));
        }
        // A file it replaces keeps its permissions, from the start: a 0600 file's rows are never
        // readable by others, not even while they are written.
        let keep = if force { std::fs::metadata(&dest).ok().filter(std::fs::Metadata::is_file).map(|m| m.permissions()) } else { None };
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut tries = 0u32;
        loop {
            // Short and apart from the destination's name: a name at the file system's limit
            // still has a part file.
            let part = dest.with_file_name(format!(".dbee-{}-{}{PART_SUFFIX}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            match open_new(&part, keep.as_ref()) {
                Ok(file) => {
                    let part = PartFile { dest, part, force, out: Some(BufWriter::with_capacity(BUFFER, file)) };
                    if let (Some(permissions), Some(out)) = (keep, part.out.as_ref()) {
                        // Dropped on an error, the part file is deleted.
                        out.get_ref().set_permissions(permissions).map_err(|e| PartError::Io { path: part.dest.clone(), os: e.to_string() })?;
                    }
                    return Ok(part);
                }
                // Left by a crashed run of a process with the same id: take the next name.
                Err(e) if e.kind() == ErrorKind::AlreadyExists && tries < 16 => tries += 1,
                Err(e) => return Err(io(e)),
            }
        }
    }

    /// The file being written, beside the destination: for a tool that writes it itself.
    pub fn part_path(&self) -> &Path {
        &self.part
    }

    /// Where it goes when finished (resolved in an isolated run).
    pub fn destination(&self) -> &Path {
        &self.dest
    }

    /// Flushes, syncs and closes the file, which stays a part file until [`PartFile::finish`] (or
    /// is deleted as it is dropped): an export of several files closes each as it is written and
    /// moves them all into place at the end, holding no open file or buffer meanwhile.
    pub fn close(&mut self) -> Result<(), PartError> {
        if let Some(out) = self.out.take() {
            let io = |e: std::io::Error| PartError::Io { path: self.dest.clone(), os: e.to_string() };
            let file = out.into_inner().map_err(|e| io(e.into_error()))?;
            file.sync_all().map_err(io)?;
        }
        Ok(())
    }

    /// Flushes and syncs the file and moves it onto the destination; returns the destination.
    /// On an error the part file is deleted and the destination is as it was.
    pub fn finish(mut self) -> Result<PathBuf, PartError> {
        let io = |e: std::io::Error| PartError::Io { path: self.dest.clone(), os: e.to_string() };
        if let Some(out) = self.out.take() {
            let file = out.into_inner().map_err(|e| io(e.into_error()))?;
            file.sync_all().map_err(io)?;
        }
        if self.force {
            std::fs::rename(&self.part, &self.dest).map_err(io)?;
        } else {
            // A link fails where a file appeared meanwhile, where a check and a rename would not.
            match std::fs::hard_link(&self.part, &self.dest) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&self.part);
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(PartError::Exists(self.dest.clone())),
                // A file system without links: the check and the rename.
                Err(_) if std::fs::symlink_metadata(&self.dest).is_ok() => return Err(PartError::Exists(self.dest.clone())),
                Err(_) => std::fs::rename(&self.part, &self.dest).map_err(io)?,
            }
        }
        self.part = PathBuf::new();
        Ok(self.dest.clone())
    }
}

/// What a part file holds in memory before it writes.
const BUFFER: usize = 256 * 1024;

impl Write for PartFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.out.as_mut().ok_or_else(|| std::io::Error::other("the part file is finished"))?.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.as_mut().map_or(Ok(()), |out| out.flush())
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        // Unwritten bytes go with the file, unflushed.
        if let Some(out) = self.out.take() {
            drop(out.into_parts());
        }
        if !self.part.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The part file of a forced export is created with the mode of the file it replaces: it is
    /// never readable by others before its permissions are set again.
    #[cfg(unix)]
    #[test]
    fn a_forced_part_file_is_never_wider_than_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("part_mode");
        let dest = folder.0.join("rows.csv");
        std::fs::write(&dest, "old").unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600)).unwrap();
        let keep = std::fs::metadata(&dest).unwrap().permissions();
        let part = folder.0.join("rows.csv.part");
        let file = open_new(&part, Some(&keep)).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600, "as created, before any change");
        drop(file);
        let mut p = PartFile::create(&dest, true, None).unwrap();
        assert_eq!(std::fs::metadata(p.part_path()).unwrap().permissions().mode() & 0o777, 0o600);
        p.close().unwrap();
    }

    /// A folder of its own under `target/`, removed when dropped.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let path = dbee_testkit::repo_root().join("target").join("testkit").join("allowed").join(dbee_testkit::unique(name));
            std::fs::create_dir_all(&path).unwrap();
            Folder(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_plain_file_is_a_file_or_nothing_yet_without_a_trailing_separator() {
        let folder = Folder::new("plain");
        let file = folder.0.join("a.sqlite");
        std::fs::write(&file, "").unwrap();
        let slashed = |p: &Path| PathBuf::from(format!("{}/", p.display()));
        assert!(plain_file(&file) && plain_file(&folder.0.join("missing.sqlite")));
        for path in [folder.0.clone(), slashed(&file), slashed(&folder.0.join("missing.sqlite")), slashed(&folder.0)] {
            assert!(!plain_file(&path), "{}", path.display());
        }
        #[cfg(unix)]
        assert!(!plain_file(Path::new("/dev/null")), "a device");
    }

    #[test]
    fn files_must_lie_in_the_allowed_folders_once_resolved() {
        let (allowed, outside) = (Folder::new("in"), Folder::new("out"));
        let inside = allowed.0.join("in.sqlite");
        let out = outside.0.join("out.sqlite");
        std::fs::write(&inside, "").unwrap();
        std::fs::write(&out, "").unwrap();
        let dirs = vec![allowed.0.clone()];
        let check = |path: &Path| allowed_file(&dirs, path);
        let resolved = std::fs::canonicalize(&inside).unwrap();
        assert_eq!(check(&inside), Ok(resolved.clone()));
        // A file not there yet is resolved by its folder; `..` that stays inside is fine.
        assert_eq!(check(&allowed.0.join("new.sqlite")), Ok(resolved.with_file_name("new.sqlite")));
        let round = allowed.0.join("..").join(allowed.0.file_name().unwrap()).join("in.sqlite");
        assert_eq!(check(&round), Ok(resolved.clone()));
        let back_out = allowed.0.join("..").join(outside.0.file_name().unwrap()).join("out.sqlite");
        let mut refused =
            vec![out.clone(), outside.0.join("new.sqlite"), PathBuf::from("/etc/hosts"), back_out, allowed.0.join("gone").join("x.sqlite")];
        #[cfg(unix)]
        {
            // A link out of the folder is refused, whether or not what it names is there; a link to
            // a file inside opens that file, and a folder may be given through a link.
            use std::os::unix::fs::symlink;
            symlink("/etc/hosts", allowed.0.join("hosts.sqlite")).unwrap();
            symlink(outside.0.join("missing.sqlite"), allowed.0.join("dangling.sqlite")).unwrap();
            symlink(&inside, allowed.0.join("alias.sqlite")).unwrap();
            refused.extend([allowed.0.join("hosts.sqlite"), allowed.0.join("dangling.sqlite")]);
            assert_eq!(check(&allowed.0.join("alias.sqlite")), Ok(resolved.clone()));
            symlink(&allowed.0, outside.0.join("to-allowed")).unwrap();
            assert_eq!(allowed_file(&[outside.0.join("to-allowed")], &inside), Ok(resolved));
        }
        for path in &refused {
            let e = check(path).unwrap_err();
            assert_eq!(e.code(), "config", "{}: {e}", path.display());
            assert_eq!(e.to_string(), format!("this isolated run may only open files in its own folders; {} is not in them", path.display()));
        }
        // An empty list allows nothing.
        assert!(allowed_file(&[], &inside).is_err());
    }

    /// The names in `folder`, sorted.
    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn part_file_renames_on_finish() {
        use std::io::Write;
        let folder = Folder::new("finish");
        let dest = folder.0.join("out.csv");
        let mut part = PartFile::create(&dest, false, None).unwrap();
        part.write_all(b"a,b\n1,2\n").unwrap();
        // Written beside the destination, under another name; the destination is not there yet.
        assert_eq!(part.part_path().parent(), Some(folder.0.as_path()));
        assert_ne!(part.part_path(), dest);
        assert!(!dest.exists());
        assert_eq!(names(&folder.0).len(), 1);
        assert_eq!(part.finish(), Ok(dest.clone()));
        assert_eq!(read(&dest), "a,b\n1,2\n");
        assert_eq!(names(&folder.0), ["out.csv"]);
    }

    /// Closed, it is whole on disk under its part name, finishes as before, and is deleted when
    /// dropped instead.
    #[test]
    fn part_file_closed_finishes_later_or_is_deleted() {
        use std::io::Write;
        let folder = Folder::new("close");
        let dest = folder.0.join("a.csv");
        let mut part = PartFile::create(&dest, false, None).unwrap();
        part.write_all(b"x\n").unwrap();
        part.close().unwrap();
        assert_eq!(read(part.part_path()), "x\n", "flushed when closed");
        assert!(part.write_all(b"y\n").is_err(), "nothing more is written");
        assert_eq!(part.finish(), Ok(dest.clone()));
        assert_eq!((read(&dest), names(&folder.0)), ("x\n".to_owned(), vec!["a.csv".to_owned()]));
        let mut part = PartFile::create(&folder.0.join("b.csv"), false, None).unwrap();
        part.write_all(b"z\n").unwrap();
        part.close().unwrap();
        drop(part);
        assert_eq!(names(&folder.0), ["a.csv"]);
    }

    /// A file replaced with `force` keeps its permissions, from the part file's start: a 0600
    /// file's rows are never readable by others, not even while they are written.
    #[cfg(unix)]
    #[test]
    fn overwrite_keeps_the_replaced_files_mode() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("mode");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for kept in [0o600, 0o640, 0o604] {
            let dest = folder.0.join("secret.csv");
            std::fs::write(&dest, "old").unwrap();
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(kept)).unwrap();
            let mut part = PartFile::create(&dest, true, None).unwrap();
            assert_eq!(mode(part.part_path()), kept, "the part file while it is written");
            part.write_all(b"new").unwrap();
            assert_eq!(part.finish(), Ok(dest.clone()));
            assert_eq!((read(&dest), mode(&dest)), ("new".to_owned(), kept));
        }
        // A new file gets the process's default.
        let fresh = folder.0.join("fresh.csv");
        let part = PartFile::create(&fresh, false, None).unwrap();
        let default = mode(part.part_path());
        part.finish().unwrap();
        assert_eq!(mode(&fresh), default);
    }

    #[test]
    fn part_file_is_deleted_on_drop() {
        use std::io::Write;
        let folder = Folder::new("drop");
        let dest = folder.0.join("out.csv");
        let mut part = PartFile::create(&dest, false, None).unwrap();
        part.write_all(&[b'x'; 100_000]).unwrap();
        drop(part);
        assert!(names(&folder.0).is_empty(), "{:?}", names(&folder.0));
    }

    /// An export that fails halfway with its own error (`?`) leaves nothing; over a file it was
    /// allowed to replace, that file stays as it was.
    #[test]
    fn part_file_leaves_nothing_after_an_error_mid_write() {
        use std::io::Write;
        fn export(dest: &Path, force: bool) -> Result<PathBuf, String> {
            let mut part = PartFile::create(dest, force, None).map_err(|e| e.to_string())?;
            part.write_all(b"half of it").map_err(|e| e.to_string())?;
            Err::<(), _>("the writer failed".to_owned())?;
            part.finish().map_err(|e| e.to_string())
        }
        let folder = Folder::new("midway");
        let dest = folder.0.join("out.csv");
        assert_eq!(export(&dest, false), Err("the writer failed".to_owned()));
        assert!(names(&folder.0).is_empty(), "{:?}", names(&folder.0));
        std::fs::write(&dest, "the old file").unwrap();
        assert_eq!(export(&dest, true), Err("the writer failed".to_owned()));
        assert_eq!(names(&folder.0), ["out.csv"]);
        assert_eq!(read(&dest), "the old file");
    }

    #[test]
    fn part_file_refuses_an_existing_file_unless_forced() {
        use std::io::Write;
        let folder = Folder::new("exists");
        let dest = folder.0.join("out.csv");
        std::fs::write(&dest, "the old file").unwrap();
        assert_eq!(PartFile::create(&dest, false, None).err(), Some(PartError::Exists(dest.clone())));
        assert_eq!(names(&folder.0), ["out.csv"]);
        assert_eq!(read(&dest), "the old file");
        let mut part = PartFile::create(&dest, true, None).unwrap();
        part.write_all(b"the new file").unwrap();
        // Until the new one is complete, the old one is there.
        assert_eq!(read(&dest), "the old file");
        assert_eq!(part.finish(), Ok(dest.clone()));
        assert_eq!(read(&dest), "the new file");
        assert_eq!(names(&folder.0), ["out.csv"]);
        // A folder is never replaced, forced or not.
        let sub = folder.0.join("sub");
        std::fs::create_dir(&sub).unwrap();
        for force in [false, true] {
            assert_eq!(PartFile::create(&sub, force, None).err(), Some(PartError::NotAFile(sub.clone())), "force {force}");
        }
        assert_eq!(names(&folder.0), ["out.csv", "sub"]);
    }

    /// A file that appears at the destination while the part is written is kept without `force`.
    #[test]
    fn a_file_that_appears_meanwhile_is_kept_unless_forced() {
        use std::io::Write;
        let folder = Folder::new("meanwhile");
        let dest = folder.0.join("out.csv");
        let mut part = PartFile::create(&dest, false, None).unwrap();
        part.write_all(b"mine").unwrap();
        std::fs::write(&dest, "theirs").unwrap();
        assert_eq!(part.finish(), Err(PartError::Exists(dest.clone())));
        assert_eq!(read(&dest), "theirs");
        assert_eq!(names(&folder.0), ["out.csv"]);
    }

    /// Two guards for the same name write two parts; without `force` the first to finish wins and
    /// the second is refused, with `force` the last one wins. Never a mix, never a part left.
    #[test]
    fn two_part_files_for_the_same_name_do_not_meet() {
        use std::io::Write;
        let folder = Folder::new("two");
        let dest = folder.0.join("out.csv");
        for force in [false, true] {
            let _ = std::fs::remove_file(&dest);
            let (mut one, mut two) = (PartFile::create(&dest, force, None).unwrap(), PartFile::create(&dest, force, None).unwrap());
            assert_ne!(one.part_path(), two.part_path());
            one.write_all(b"one").unwrap();
            two.write_all(b"two").unwrap();
            assert_eq!(one.finish(), Ok(dest.clone()));
            if force {
                assert_eq!(two.finish(), Ok(dest.clone()));
                assert_eq!(read(&dest), "two");
            } else {
                assert_eq!(two.finish(), Err(PartError::Exists(dest.clone())));
                assert_eq!(read(&dest), "one");
            }
            assert_eq!(names(&folder.0), ["out.csv"], "force {force}");
        }
    }

    #[test]
    fn part_file_refuses_a_missing_or_unwritable_folder() {
        let folder = Folder::new("folders");
        let missing = folder.0.join("gone").join("out.csv");
        let e = PartFile::create(&missing, true, None).unwrap_err();
        assert!(matches!(&e, PartError::Io { path, .. } if path == &missing), "{e:?}");
        assert!(e.to_string().contains(&missing.display().to_string()), "{e}");
        // A file where a folder should be.
        std::fs::write(folder.0.join("plain"), "").unwrap();
        let under_a_file = folder.0.join("plain").join("out.csv");
        assert!(matches!(PartFile::create(&under_a_file, true, None), Err(PartError::Io { .. })));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = folder.0.join("locked");
            std::fs::create_dir(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
            let e = PartFile::create(&locked.join("out.csv"), true, None).unwrap_err();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(matches!(&e, PartError::Io { .. }), "{e:?}");
            assert!(names(&locked).is_empty());
        }
        assert_eq!(names(&folder.0), ["locked", "plain"].into_iter().filter(|n| cfg!(unix) || *n != "locked").collect::<Vec<_>>());
    }

    #[test]
    fn part_file_refuses_a_folder_outside_allowed_dirs() {
        use std::io::Write;
        let (allowed, outside) = (Folder::new("allowed"), Folder::new("outside"));
        let dirs = vec![allowed.0.clone()];
        for dest in [outside.0.join("out.csv"), allowed.0.join("..").join(outside.0.file_name().unwrap()).join("out.csv")] {
            let e = PartFile::create(&dest, true, Some(&dirs)).unwrap_err();
            assert!(matches!(&e, PartError::NotAllowed(m) if m.contains("isolated run")), "{e:?}");
        }
        assert!(names(&outside.0).is_empty());
        let mut part = PartFile::create(&allowed.0.join("out.csv"), false, Some(&dirs)).unwrap();
        part.write_all(b"in").unwrap();
        part.finish().unwrap();
        assert_eq!(names(&allowed.0), ["out.csv"]);
    }
}
