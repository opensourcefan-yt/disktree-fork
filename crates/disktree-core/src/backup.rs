//! Copying marked paths to a backup destination, safely.
//!
//! The sources are judged by [`removal::plan`], the same guards that decide
//! what may be removed: a backup only reads them, but the tree the user was
//! looking at is still the only thing they consented to act on, and the root,
//! home, system trees, mount points and paths reached through a link are
//! refused here too.
//!
//! The destination is judged by [`check_destination`]. Its rules differ from
//! removal's on purpose: a mounted disk is exactly where a backup should go,
//! so mount points are allowed, while the filesystem root, the home directory
//! itself, system trees and anything inside a source are refused.
//!
//! Nothing at the destination is ever overwritten: a name that is taken gets
//! a numbered sibling, `notes (2).txt`, and every entry is created exclusively.
//! Links are copied as links and never followed, so a copy cannot reach
//! outside what was marked.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::removal::{Plan, normalize};

/// Trees the operating system owns: nothing is written into them. The same
/// places [`crate::removal`] refuses, minus what may hold a mounted disk.
/// Unix spellings only; on Windows none of them can match.
const SYSTEM_TREES: [&str; 23] = [
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib64",
    "/lib32",
    "/libx32",
    "/nix/store",
    "/gnu/store",
    "/proc",
    "/run",
    "/sbin",
    "/sys",
    "/usr",
    "/var/lib",
    "/efi",
    "/home/linuxbrew/.linuxbrew",
    "/System",
    "/Library",
    "/private/etc",
    "/private/var/db",
    "/opt/homebrew",
];

/// Where removable disks are mounted under `/run`: udisks puts them there.
const MEDIA: &str = "/run/media";

/// Why a destination was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The path is empty or relative.
    NotAbsolute,
    Missing,
    NotDirectory,
    FilesystemRoot,
    Home,
    ContainsHome,
    /// Inside the system tree named.
    System(String),
    /// Inside, or equal to, the marked path named.
    InsideSource(PathBuf),
    /// Nothing could be written there; the error says why.
    NotWritable(String),
    NoSpace {
        needed: u64,
        available: u64,
    },
}

/// A destination [`check_destination`] accepted: the real path, links
/// resolved. Only that function builds one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination(PathBuf);

impl Destination {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// Judge `destination` for copying `plan`'s targets into it.
///
/// Links are resolved first, so a link to a protected directory is judged
/// as that directory.
pub fn check_destination(
    destination: &Path,
    plan: &Plan,
) -> Result<Destination, Refusal> {
    if !destination.is_absolute() {
        return Err(Refusal::NotAbsolute);
    }
    let real = match fs::canonicalize(normalize(destination)) {
        Ok(real) => real,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Refusal::Missing);
        }
        Err(error) => return Err(Refusal::NotWritable(error.to_string())),
    };
    if !real.is_dir() {
        return Err(Refusal::NotDirectory);
    }
    if real.parent().is_none() {
        return Err(Refusal::FilesystemRoot);
    }
    if let Some(home) = std::env::home_dir().map(|home| real_path(&home)) {
        if real == home {
            return Err(Refusal::Home);
        }
        if home.starts_with(&real) {
            return Err(Refusal::ContainsHome);
        }
    }
    if let Some(tree) = SYSTEM_TREES.iter().find(|tree| {
        real.starts_with(tree) && !(**tree == "/run" && real.starts_with(MEDIA))
    }) {
        return Err(Refusal::System((*tree).to_string()));
    }
    // Copying a directory into itself would never finish.
    if let Some(source) = plan
        .targets
        .iter()
        .find(|target| real.starts_with(real_path(&target.path)))
    {
        return Err(Refusal::InsideSource(source.path.clone()));
    }
    writable(&real).map_err(|error| Refusal::NotWritable(error.to_string()))?;
    if let Ok(space) = crate::space::space_info(&real)
        && space.available < plan.bytes()
    {
        return Err(Refusal::NoSpace {
            needed: plan.bytes(),
            available: space.available,
        });
    }
    Ok(Destination(real))
}

/// `path` with links resolved, or as written when it cannot be.
fn real_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| normalize(path))
}

/// Whether a file can be created in `dir`: by trying, since permissions,
/// read-only mounts and ACLs all have a say.
fn writable(dir: &Path) -> io::Result<()> {
    let probe =
        dir.join(format!(".disktree-write-check-{}", std::process::id()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    fs::remove_file(probe)
}

/// One marked path, copied or not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopiedItem {
    pub source: PathBuf,
    /// Where the copy was made; `None` when nothing could be created.
    pub copy: Option<PathBuf>,
    /// The name was taken at the destination, so the copy got a number.
    pub renamed: bool,
    pub bytes: u64,
    /// What could not be copied, one line per entry.
    pub errors: Vec<String>,
}

/// What a finished backup did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupSummary {
    pub total: usize,
    /// Marked paths copied whole.
    pub copied: usize,
    pub renamed: usize,
    pub bytes: u64,
    /// Marked paths with at least one entry not copied.
    pub failed: usize,
    pub cancelled: bool,
}

/// What a running backup reports.
#[derive(Clone, Debug)]
pub enum BackupEvent {
    Start {
        total: usize,
        bytes: u64,
    },
    /// Bytes copied so far, sent now and then while a path is copied.
    Progress {
        bytes: u64,
    },
    Item(CopiedItem),
    Done(BackupSummary),
}

/// A backup running on its own thread.
#[derive(Debug)]
pub struct BackupHandle {
    events: Receiver<BackupEvent>,
    cancel: Arc<AtomicBool>,
}

impl BackupHandle {
    /// Take the next event, if one has arrived.
    pub fn poll(&self) -> Option<BackupEvent> {
        self.events.try_recv().ok()
    }

    /// Stop after the file being copied.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Start copying the plan's targets into `destination` on a worker thread.
pub fn spawn(plan: Plan, destination: Destination) -> BackupHandle {
    let (sender, events) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let worker = thread::Builder::new()
        .name("disktree-backup".into())
        .spawn({
            let sender = sender.clone();
            move || run(&plan, &destination, &worker_cancel, &sender)
        });
    if let Err(error) = worker {
        let _ = sender.send(BackupEvent::Item(CopiedItem {
            source: PathBuf::new(),
            copy: None,
            renamed: false,
            bytes: 0,
            errors: vec![format!("could not start the backup worker: {error}")],
        }));
        let _ = sender.send(BackupEvent::Done(BackupSummary {
            failed: 1,
            ..BackupSummary::default()
        }));
    }
    BackupHandle { events, cancel }
}

fn run(
    plan: &Plan,
    destination: &Destination,
    cancel: &AtomicBool,
    sender: &Sender<BackupEvent>,
) {
    let _ = sender.send(BackupEvent::Start {
        total: plan.targets.len(),
        bytes: plan.bytes(),
    });
    let mut copier = Copier {
        cancel,
        sender,
        bytes: 0,
        reported: Instant::now(),
    };
    let mut summary = BackupSummary {
        total: plan.targets.len(),
        ..BackupSummary::default()
    };
    for target in &plan.targets {
        if copier.cancelled() {
            break;
        }
        let before = copier.bytes;
        let item = copier.copy_target(&target.path, destination.path());
        if item.errors.is_empty() {
            summary.copied += 1;
        } else {
            summary.failed += 1;
        }
        summary.renamed += usize::from(item.renamed);
        let _ = sender.send(BackupEvent::Item(CopiedItem {
            bytes: copier.bytes - before,
            ..item
        }));
    }
    summary.bytes = copier.bytes;
    summary.cancelled = copier.cancelled();
    let _ = sender.send(BackupEvent::Done(summary));
}

/// How often progress is reported while a path is copied.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

struct Copier<'a> {
    cancel: &'a AtomicBool,
    sender: &'a Sender<BackupEvent>,
    bytes: u64,
    reported: Instant,
}

impl Copier<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Copy one marked path into `dir` under the first free name.
    fn copy_target(&mut self, source: &Path, dir: &Path) -> CopiedItem {
        let mut item = CopiedItem {
            source: source.to_path_buf(),
            copy: None,
            renamed: false,
            bytes: 0,
            errors: Vec::new(),
        };
        let (Some(name), Ok(meta)) =
            (source.file_name(), fs::symlink_metadata(source))
        else {
            item.errors
                .push(format!("{}: cannot be read", source.display()));
            return item;
        };
        for number in 1.. {
            let copy = dir.join(numbered(name, number, meta.is_dir()));
            match self.create(source, &meta, &copy) {
                Ok(()) => {
                    item.renamed = number > 1;
                    item.copy = Some(copy);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    item.errors.push(format!("{}: {error}", source.display()));
                    return item;
                }
            }
        }
        if let Some(copy) = item.copy.clone().filter(|_| meta.is_dir()) {
            item.errors = self.copy_contents(source, &copy);
        }
        item
    }

    /// Copy everything below the directory `source` into `copy`, which is
    /// new and empty. A stack rather than recursion: depth is the tree's.
    fn copy_contents(&mut self, source: &Path, copy: &Path) -> Vec<String> {
        let mut errors = Vec::new();
        let mut pending = vec![(source.to_path_buf(), copy.to_path_buf())];
        while let Some((from, to)) = pending.pop() {
            let entries = match fs::read_dir(&from) {
                Ok(entries) => entries,
                Err(error) => {
                    errors.push(format!("{}: {error}", from.display()));
                    continue;
                }
            };
            for entry in entries {
                if self.cancelled() {
                    errors.push("stopped before it was complete".into());
                    return errors;
                }
                let path = match entry {
                    Ok(entry) => entry.path(),
                    Err(error) => {
                        errors.push(format!("{}: {error}", from.display()));
                        continue;
                    }
                };
                let Some(name) = path.file_name() else {
                    continue;
                };
                let target = to.join(name);
                let made = fs::symlink_metadata(&path).and_then(|meta| {
                    self.create(&path, &meta, &target).map(|()| meta)
                });
                match made {
                    Ok(meta) if meta.is_dir() => pending.push((path, target)),
                    Ok(_) => {}
                    Err(error) => {
                        errors.push(format!("{}: {error}", path.display()));
                    }
                }
            }
        }
        errors
    }

    /// Create `copy` as a copy of the entry `source`, failing with
    /// `AlreadyExists` rather than replacing anything. A directory is created
    /// empty; its contents are the caller's.
    fn create(
        &mut self,
        source: &Path,
        meta: &Metadata,
        copy: &Path,
    ) -> io::Result<()> {
        let kind = meta.file_type();
        if kind.is_dir() {
            fs::create_dir(copy)
        } else if kind.is_file() {
            self.copy_file(source, meta, copy)
        } else if kind.is_symlink() {
            copy_link(source, copy)
        } else {
            Err(io::Error::other("not a file, directory or link: skipped"))
        }
    }

    fn copy_file(
        &mut self,
        source: &Path,
        meta: &Metadata,
        copy: &Path,
    ) -> io::Result<()> {
        let mut from = File::open(source)?;
        let mut to =
            OpenOptions::new().write(true).create_new(true).open(copy)?;
        let copied = io::copy(&mut from, &mut to)
            .and_then(|bytes| {
                to.set_permissions(meta.permissions())?;
                to.set_modified(meta.modified()?)?;
                Ok(bytes)
            })
            .inspect_err(|_| {
                // Only what this run created; never something that was there.
                let _ = fs::remove_file(copy);
            })?;
        self.bytes += copied;
        if self.reported.elapsed() >= PROGRESS_EVERY {
            self.reported = Instant::now();
            let _ = self
                .sender
                .send(BackupEvent::Progress { bytes: self.bytes });
        }
        Ok(())
    }
}

/// A link is copied as a link: followed, it could lead the copy anywhere.
#[cfg(unix)]
fn copy_link(source: &Path, copy: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(source)?, copy)
}

/// Windows needs privileges to create links, and a junction would be
/// followed by tools that read the backup: skipped and reported instead.
#[cfg(not(unix))]
fn copy_link(_source: &Path, _copy: &Path) -> io::Result<()> {
    Err(io::Error::other("a link: skipped"))
}

/// The name a copy takes on its `number`-th try: the name itself first,
/// then `name (2).ext` for a file with an extension and `name (2)` otherwise,
/// so the extension still opens it.
pub fn numbered(name: &OsStr, number: usize, is_dir: bool) -> OsString {
    if number <= 1 {
        return name.to_os_string();
    }
    let path = Path::new(name);
    let extension = path.extension().filter(|_| !is_dir);
    let mut out = match (extension, path.file_stem()) {
        (Some(_), Some(stem)) => stem.to_os_string(),
        _ => name.to_os_string(),
    };
    out.push(format!(" ({number})"));
    if let Some(extension) = extension {
        out.push(".");
        out.push(extension);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::removal::{Target, plan};

    fn target(path: &Path) -> Target {
        Target {
            path: path.to_path_buf(),
            bytes: 1,
            is_dir: path.is_dir(),
            hidden: false,
        }
    }

    /// root/docs/a.txt, root/docs/deep/b.txt, root/notes.txt and an empty
    /// destination beside the root.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let root = temp.path().join("root");
        let destination = temp.path().join("backup");
        fs::create_dir_all(root.join("docs/deep")).expect("mkdir");
        fs::create_dir(&destination).expect("mkdir");
        fs::write(root.join("docs/a.txt"), "alpha").expect("write");
        fs::write(root.join("docs/deep/b.txt"), "beta").expect("write");
        fs::write(root.join("notes.txt"), "notes").expect("write");
        (temp, root, destination)
    }

    fn finish(handle: &BackupHandle) -> (Vec<CopiedItem>, BackupSummary) {
        let mut items = Vec::new();
        for _ in 0..2000 {
            while let Some(event) = handle.poll() {
                match event {
                    BackupEvent::Item(item) => items.push(item),
                    BackupEvent::Done(summary) => return (items, summary),
                    BackupEvent::Start { .. }
                    | BackupEvent::Progress { .. } => {}
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("the backup did not finish");
    }

    fn backup(
        paths: &[PathBuf],
        root: &Path,
        destination: &Path,
    ) -> (Vec<CopiedItem>, BackupSummary) {
        let targets: Vec<Target> =
            paths.iter().map(|path| target(path)).collect();
        let plan = plan(&targets, root);
        let destination =
            check_destination(destination, &plan).expect("a destination");
        finish(&spawn(plan, destination))
    }

    #[test]
    fn files_and_nested_directories_are_copied_whole() {
        let (_temp, root, destination) = fixture();
        let (items, summary) = backup(
            &[root.join("docs"), root.join("notes.txt")],
            &root,
            &destination,
        );
        assert_eq!(summary.copied, 2, "{summary:?}");
        assert_eq!(summary.failed, 0, "{items:?}");
        assert_eq!(summary.renamed, 0);
        assert_eq!(summary.bytes, 14, "alpha + beta + notes");
        let read = |path: &str| {
            fs::read_to_string(destination.join(path)).expect("copied")
        };
        assert_eq!(read("docs/a.txt"), "alpha");
        assert_eq!(read("docs/deep/b.txt"), "beta");
        assert_eq!(read("notes.txt"), "notes");
        assert!(root.join("docs/a.txt").exists(), "the source stays");
    }

    #[test]
    fn a_taken_name_gets_a_number_and_nothing_is_overwritten() {
        let (_temp, root, destination) = fixture();
        fs::write(destination.join("notes.txt"), "mine").expect("write");
        fs::create_dir(destination.join("docs")).expect("mkdir");
        let paths = [root.join("docs"), root.join("notes.txt")];

        let (items, summary) = backup(&paths, &root, &destination);
        assert_eq!(summary.renamed, 2, "{items:?}");
        assert_eq!(summary.copied, 2);
        assert!(items.iter().all(|item| item.renamed));
        assert_eq!(
            fs::read_to_string(destination.join("notes.txt")).expect("kept"),
            "mine",
            "the file already there is untouched"
        );
        assert_eq!(
            fs::read_dir(destination.join("docs"))
                .expect("kept")
                .count(),
            0,
            "the directory already there stays empty"
        );
        assert_eq!(
            fs::read_to_string(destination.join("notes (2).txt"))
                .expect("renamed"),
            "notes"
        );
        assert!(destination.join("docs (2)/deep/b.txt").exists());

        // Again: the next free number.
        let (_, summary) = backup(&paths, &root, &destination);
        assert_eq!(summary.renamed, 2);
        assert!(destination.join("notes (3).txt").exists());
        assert!(destination.join("docs (3)/a.txt").exists());
    }

    #[test]
    fn numbered_names_keep_the_extension_of_files_only() {
        let name = |name: &str, number, is_dir| {
            numbered(OsStr::new(name), number, is_dir)
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(name("notes.txt", 1, false), "notes.txt");
        assert_eq!(name("notes.txt", 2, false), "notes (2).txt");
        assert_eq!(name("archive.tar.gz", 3, false), "archive.tar (3).gz");
        assert_eq!(name("README", 2, false), "README (2)");
        assert_eq!(name(".bashrc", 2, false), ".bashrc (2)");
        assert_eq!(name("conf.d", 2, true), "conf.d (2)");
    }

    #[test]
    fn what_the_removal_guards_refuse_is_never_copied() {
        let (temp, root, destination) = fixture();
        let outside = temp.path().join("outside.txt");
        fs::write(&outside, "outside").expect("write");
        let plan = plan(&[target(&root), target(&outside)], &root);
        assert!(plan.targets.is_empty(), "{plan:?}");
        assert_eq!(plan.blocked.len(), 2, "the root and a path outside it");

        let destination =
            check_destination(&destination, &plan).expect("a destination");
        let (items, summary) = finish(&spawn(plan, destination.clone()));
        assert!(items.is_empty());
        assert_eq!(summary, BackupSummary::default());
        assert_eq!(fs::read_dir(destination.path()).expect("dir").count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_copied_as_links_and_never_followed() {
        let (temp, root, destination) = fixture();
        let secret = temp.path().join("secret");
        fs::create_dir(&secret).expect("mkdir");
        fs::write(secret.join("key"), "key").expect("write");
        std::os::unix::fs::symlink(&secret, root.join("docs/link"))
            .expect("link");

        let (_, summary) = backup(&[root.join("docs")], &root, &destination);
        assert_eq!(summary.failed, 0);
        let link = destination.join("docs/link");
        let kind = fs::symlink_metadata(&link).expect("copied").file_type();
        assert!(kind.is_symlink(), "the link itself, not a directory");
        assert_eq!(fs::read_link(&link).expect("a link"), secret);
        assert_eq!(summary.bytes, 9, "the linked file was not copied");

        // Marked through a link that leads out of the root: refused.
        std::os::unix::fs::symlink(&secret, root.join("away")).expect("link");
        let plan = plan(&[target(&root.join("away/key"))], &root);
        assert!(plan.targets.is_empty(), "{plan:?}");
        assert_eq!(plan.blocked.len(), 1);
    }

    #[test]
    fn unsafe_destinations_are_refused() {
        let (_temp, root, destination) = fixture();
        let plan = plan(&[target(&root.join("docs"))], &root);
        let check = |path: &Path| check_destination(path, &plan);

        assert_eq!(check(Path::new("relative")), Err(Refusal::NotAbsolute));
        assert_eq!(check(&destination.join("nope")), Err(Refusal::Missing));
        assert_eq!(check(&root.join("notes.txt")), Err(Refusal::NotDirectory));
        let docs = root.join("docs");
        assert_eq!(
            check(&docs.join("deep")),
            Err(Refusal::InsideSource(docs.clone()))
        );
        assert_eq!(check(&docs), Err(Refusal::InsideSource(docs.clone())));
        assert!(check(&destination).is_ok());
        assert!(check(&root).is_ok(), "beside the marked path is fine");
        if let Some(home) = std::env::home_dir().filter(|home| home.is_dir()) {
            assert!(matches!(
                check(&home),
                Err(Refusal::Home | Refusal::FilesystemRoot)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_root_system_trees_and_links_to_them_are_refused() {
        let (_temp, root, destination) = fixture();
        let plan = plan(&[target(&root.join("docs"))], &root);
        let check = |path: &Path| check_destination(path, &plan);

        assert_eq!(check(Path::new("/")), Err(Refusal::FilesystemRoot));
        assert_eq!(
            check(Path::new("/usr")),
            Err(Refusal::System("/usr".into()))
        );
        assert_eq!(
            check(Path::new("/etc")),
            Err(Refusal::System("/etc".into()))
        );
        // A link is judged by where it leads.
        let link = destination.join("to-docs");
        std::os::unix::fs::symlink(root.join("docs"), &link).expect("link");
        assert_eq!(check(&link), Err(Refusal::InsideSource(root.join("docs"))));
        let link = destination.join("to-usr");
        std::os::unix::fs::symlink("/usr", &link).expect("link");
        assert_eq!(check(&link), Err(Refusal::System("/usr".into())));
    }

    #[test]
    fn a_destination_too_small_is_refused() {
        let (_temp, root, destination) = fixture();
        let mut plan = plan(&[target(&root.join("docs"))], &root);
        plan.targets[0].bytes = u64::MAX;
        assert!(matches!(
            check_destination(&destination, &plan),
            Err(Refusal::NoSpace {
                needed: u64::MAX,
                ..
            })
        ));
    }

    #[test]
    fn a_cancelled_backup_copies_nothing_more() {
        let (_temp, root, destination) = fixture();
        let plan = plan(
            &[target(&root.join("docs")), target(&root.join("notes.txt"))],
            &root,
        );
        let destination =
            check_destination(&destination, &plan).expect("a destination");
        let (sender, events) = mpsc::channel();
        let cancel = AtomicBool::new(true);
        run(&plan, &destination, &cancel, &sender);

        let summary = events
            .try_iter()
            .find_map(|event| match event {
                BackupEvent::Done(summary) => Some(summary),
                _ => None,
            })
            .expect("done");
        assert!(summary.cancelled);
        assert_eq!(summary.copied, 0);
        assert_eq!(fs::read_dir(destination.path()).expect("dir").count(), 0);

        // Stopped inside a directory, the item says it is incomplete.
        let copy = destination.path().join("half");
        fs::create_dir(&copy).expect("mkdir");
        let mut copier = Copier {
            cancel: &cancel,
            sender: &sender,
            bytes: 0,
            reported: Instant::now(),
        };
        let errors = copier.copy_contents(&root.join("docs"), &copy);
        assert_eq!(errors, ["stopped before it was complete"]);
        assert_eq!(fs::read_dir(&copy).expect("dir").count(), 0);
    }

    #[test]
    fn the_handle_cancels_its_worker() {
        let (_temp, root, destination) = fixture();
        let plan = plan(&[target(&root.join("notes.txt"))], &root);
        let destination =
            check_destination(&destination, &plan).expect("a destination");
        let handle = spawn(plan, destination);
        handle.cancel();
        let (_, summary) = finish(&handle);
        assert_eq!(summary.total, 1);
        assert_eq!(summary.copied + usize::from(summary.cancelled), 1);
    }
}
