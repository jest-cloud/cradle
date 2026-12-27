//! Where the engine keeps its disk. Everything else in Cradle reads and writes
//! `<state>/engine`. Once someone chooses another folder, that path is a link
//! to it. A move copies first and then swaps the two in one step, so a crash
//! leaves either the old engine or the new one, never half of each.
use crate::project::{atomic, private_dir};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::CString,
    fs::{self, File, Metadata},
    io::ErrorKind,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, FileTypeExt, MetadataExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    time::{Duration, Instant, SystemTime},
};

const ENGINE: &str = "engine";
/// The new copy during a move, and the old one after it.
const PREVIOUS: &str = "engine-previous";
/// Marks a copy that a move has not finished.
const UNFINISHED: &str = ".cradle-unfinished";
/// Ties a copied disk to the one that saved identities refer to.
const MOVED: &str = "moved.json";
/// What Cradle creates inside the folder that someone chooses.
const FOLDER: &str = "Cradle";
const DISK: &str = "data.img";
/// Left free on the new drive, so the engine can start there.
const SPARE: u64 = 2 << 30;
const CHUNK: usize = 8 << 20;

#[derive(Serialize, Deserialize)]
struct Moved {
    ino: u64,
    created: SystemTime,
    original: (u64, SystemTime),
}

/// The inode and creation time that identify a disk. Copying it to another
/// drive changes both, so a move records which disk the copy stands for. That
/// record is worthless for any other file.
pub fn identity(engine: &Path, image: &Metadata) -> Result<(u64, SystemTime)> {
    let actual = (image.ino(), image.created()?);
    let path = engine.join(MOVED);
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(actual),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file() && meta.len() < 4096,
        "Invalid engine disk record"
    );
    let moved: Moved = serde_json::from_slice(&fs::read(path)?)?;
    Ok(if (moved.ino, moved.created) == actual {
        moved.original
    } else {
        actual
    })
}

fn exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The real folder behind the engine or its previous copy.
fn target(path: &Path) -> PathBuf {
    fs::read_link(path).unwrap_or_else(|_| path.to_owned())
}

/// What to call the place that holds an engine folder.
fn place(engine: &Path) -> String {
    engine.parent().unwrap_or(engine).display().to_string()
}

fn drive(path: &Path) -> Option<String> {
    let name = path.strip_prefix("/Volumes").ok()?.components().next()?;
    Some(name.as_os_str().to_string_lossy().into_owned())
}

/// Never start an empty engine because the drive with the real one is missing.
pub fn check(state: &Path) -> Result<()> {
    let engine = state.join(ENGINE);
    if let Ok(folder) = fs::read_link(&engine)
        && !engine.is_dir()
    {
        match drive(&folder) {
            Some(name) => bail!(
                "Connect the drive “{name}” first. It holds Cradle’s data, in {}.",
                place(&folder)
            ),
            None => bail!(
                "Cradle’s data is missing from {}. Put that folder back first.",
                place(&folder)
            ),
        }
    }
    Ok(())
}

/// Whether the engine lost its disk with an unplugged drive. The drive can be
/// back by now, but a running engine always holds the lock in its folder.
pub fn detached(state: &Path) -> bool {
    let engine = state.join(ENGINE);
    if !engine.is_symlink() {
        return false;
    }
    if check(state).is_err() {
        return true;
    }
    cradle_engine::machine::Machine::active(&engine).is_ok_and(|active| !active)
        && File::open(engine.join("daemon.lock"))
            .is_ok_and(|lock| lock.try_lock().is_ok() && lock.unlock().is_ok())
}

/// The engine's folder, ready for a start.
pub fn prepare(state: &Path) -> Result<PathBuf> {
    check(state)?;
    let engine = state.join(ENGINE);
    if engine.is_symlink() {
        private_dir(&target(&engine))?;
    } else {
        private_dir(&engine)?;
    }
    Ok(engine)
}

fn volume(path: &Path) -> Result<libc::statfs> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the path ends with NUL and statfs only fills this zeroed struct.
    let (code, info) = unsafe {
        let mut info: libc::statfs = std::mem::zeroed();
        (libc::statfs(path.as_ptr(), &mut info), info)
    };
    ensure!(code == 0, std::io::Error::last_os_error());
    Ok(info)
}

fn free(info: &libc::statfs) -> u64 {
    info.f_bavail.saturating_mul(u64::from(info.f_bsize))
}

fn stored(engine: &Path) -> Option<u64> {
    Some(engine.join(DISK).symlink_metadata().ok()?.blocks() * 512)
}

pub fn info(state: &Path) -> Value {
    let engine = state.join(ENGINE);
    let folder = target(&engine);
    let near = folder.ancestors().find(|p| p.is_dir());
    let previous = state.join(PREVIOUS);
    let old = exists(&previous).unwrap_or(false) && !previous.join(UNFINISHED).exists();
    json!({
        "folder":place(&folder),
        "default":!engine.is_symlink(),
        "available":check(state).is_ok(),
        "used_bytes":stored(&engine).unwrap_or(0),
        "free_bytes":near.and_then(|p| volume(p).ok()).map(|v| free(&v)),
        "previous":old.then(|| {
            let folder = target(&previous);
            json!({"folder":place(&folder),"available":previous.is_dir(),"bytes":stored(&previous)})
        })
    })
}

/// A move that someone confirmed. Other threads read its progress.
pub struct Move {
    /// The engine folder that this move creates.
    pub to: PathBuf,
    /// Nothing is copied to the default place through a link.
    linked: bool,
    pub total: u64,
    pub done: AtomicU64,
    pub cancel: AtomicBool,
}

fn total(folder: &Path) -> Result<u64> {
    let mut sum = 0;
    for entry in entries(folder)? {
        let meta = entry.symlink_metadata()?;
        sum += if meta.is_dir() {
            total(&entry)?
        } else {
            meta.blocks() * 512
        };
    }
    Ok(sum)
}

/// What a stopped engine needs again. Sockets, launchers and the record of its
/// last process belong to a run that is over.
fn entries(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type()?.is_socket()
            || name.starts_with("cradle-pilot-")
            || matches!(name.as_ref(), "run" | MOVED | UNFINISHED | ".DS_Store")
        {
            continue;
        }
        found.push(entry.path());
    }
    Ok(found)
}

impl Move {
    /// Check a choice before anything stops. `None` is the default place.
    pub fn plan(state: &Path, choice: Option<&Path>) -> Result<Self> {
        check(state)?;
        let engine = state.join(ENGINE);
        let from = target(&engine);
        let previous = state.join(PREVIOUS);
        if exists(&previous)? && !previous.join(UNFINISHED).exists() {
            bail!(
                "Delete the old copy in {} before moving Cradle’s data again.",
                place(&target(&previous))
            );
        }
        let to = match choice {
            None => {
                ensure!(engine.is_symlink(), "Cradle’s data is already there.");
                engine.clone()
            }
            Some(folder) => {
                let folder = folder
                    .canonicalize()
                    .context("Could not open that folder.")?;
                ensure!(folder.is_dir(), "Choose a folder or a drive.");
                ensure!(
                    !folder.starts_with(state.canonicalize()?),
                    "Choose a folder outside Cradle’s own one."
                );
                let base = if folder.file_name().is_some_and(|name| name == FOLDER) {
                    folder
                } else {
                    folder.join(FOLDER)
                };
                base.join(ENGINE)
            }
        };
        ensure!(to != from, "Cradle’s data is already there.");
        ensure!(
            !to.starts_with(&from),
            "Choose a folder outside Cradle’s own one."
        );
        let near = to
            .ancestors()
            .skip(1)
            .find(|p| p.is_dir())
            .context("Could not open that folder.")?;
        let info = volume(near)?;
        // The disk is a sparse file that only its owner may read, next to sockets.
        let kind: Vec<u8> = info
            .f_fstypename
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        ensure!(
            kind == b"apfs" && info.f_flags & libc::MNT_LOCAL as u32 != 0,
            "Choose a drive that is formatted as APFS. Disk Utility can format it, which erases what is on it."
        );
        ensure!(
            info.f_flags & libc::MNT_RDONLY as u32 == 0,
            "That drive is read-only."
        );
        if choice.is_some() && exists(&to)? && !to.join(UNFINISHED).exists() {
            bail!(
                "{} already holds data from Cradle. Choose another folder.",
                place(&to)
            );
        }
        let bytes = if engine.is_dir() { total(&engine)? } else { 0 };
        let same = engine.is_dir() && engine.metadata()?.dev() == near.metadata()?.dev();
        let room = free(&info);
        if !same && room < bytes + SPARE {
            bail!(
                "That drive has {} GB free. Cradle needs {} GB.",
                room / 1_000_000_000,
                (bytes + SPARE).div_ceil(1_000_000_000)
            );
        }
        // Find out now whether macOS lets this process write there.
        tempfile::tempfile_in(near).with_context(|| {
            format!(
                "Cradle can’t write to {}. Check its permissions, and Cradle’s access under System Settings → Privacy & Security → Files and Folders.",
                near.display()
            )
        })?;
        Ok(Self {
            to,
            linked: choice.is_some(),
            total: bytes,
            done: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
        })
    }

    pub fn status(&self) -> Value {
        json!({"folder":place(&self.to),"done":self.done.load(SeqCst),"total":self.total})
    }

    /// Copy the stopped engine and switch to the copy. The old one stays until
    /// someone deletes it. A failure leaves only the old one.
    pub fn run(&self, state: &Path) -> Result<()> {
        let engine = state.join(ENGINE);
        let _held = stopped(&engine)?;
        // What an interrupted move left behind.
        tidy(state)?;
        if self.linked && self.to.join(UNFINISHED).exists() {
            fs::remove_dir_all(&self.to)?;
        }
        let copied = self.copy(state, &engine);
        if copied.is_err()
            && let Err(error) = tidy(state)
        {
            eprintln!("Could not remove an unfinished copy: {error:#}");
        }
        copied
    }

    fn copy(&self, state: &Path, engine: &Path) -> Result<()> {
        let next = state.join(PREVIOUS);
        if self.linked {
            let base = self.to.parent().context("Missing folder")?;
            fs::create_dir_all(base)?;
            fs::create_dir(&self.to)?;
            fs::write(self.to.join(UNFINISHED), "")?;
            symlink(&self.to, &next)?;
        } else {
            fs::create_dir(&next)?;
            fs::write(next.join(UNFINISHED), "")?;
        }
        fs::set_permissions(&next, fs::Permissions::from_mode(0o700))?;
        let present = engine.is_dir();
        if present {
            self.tree(engine, &next)?;
        }
        let image = next.join(DISK);
        if exists(&image)? {
            let (old, new) = (
                engine.join(DISK).symlink_metadata()?,
                image.symlink_metadata()?,
            );
            ensure!(
                old.len() == new.len(),
                "The copy of the engine disk is incomplete."
            );
            let moved = Moved {
                ino: new.ino(),
                created: new.created()?,
                original: identity(engine, &old)?,
            };
            atomic(&next.join(MOVED), &serde_json::to_vec(&moved)?)?;
        }
        self.proceed()?;
        fs::remove_file(next.join(UNFINISHED))?;
        File::open(&next)?.sync_all()?;
        if present {
            swap(&next, engine)?;
        } else {
            fs::rename(&next, engine)?;
        }
        File::open(state)?.sync_all()?;
        // Nobody needs an old copy without a disk.
        if present && !exists(&next.join(DISK))? {
            discard(state)?;
        }
        Ok(())
    }

    fn proceed(&self) -> Result<()> {
        ensure!(!self.cancel.load(SeqCst), "The move was cancelled.");
        Ok(())
    }

    fn tree(&self, from: &Path, to: &Path) -> Result<()> {
        for path in entries(from)? {
            let copy = to.join(path.file_name().context("Unnamed file")?);
            let meta = path.symlink_metadata()?;
            if meta.is_dir() {
                fs::create_dir(&copy)?;
                self.tree(&path, &copy)?;
            } else {
                ensure!(meta.is_file(), "Unexpected file in the engine folder");
                self.file(&path, &copy, &meta)
                    .with_context(|| format!("Could not copy {}.", path.display()))?;
            }
            fs::set_permissions(&copy, meta.permissions())?;
        }
        Ok(())
    }

    fn file(&self, from: &Path, to: &Path, meta: &Metadata) -> Result<()> {
        self.proceed()?;
        if meta.dev() == to.parent().context("Missing folder")?.metadata()?.dev() {
            // On the same drive this shares the blocks and takes no time.
            fs::copy(from, to)?;
            self.done.fetch_add(meta.blocks() * 512, SeqCst);
            return Ok(());
        }
        self.stored(from, to, meta.len())
    }

    /// Copy only what is stored. Most of the engine's disk is empty.
    fn stored(&self, from: &Path, to: &Path, size: u64) -> Result<()> {
        use std::os::fd::AsRawFd;
        let source = File::open(from)?;
        let copy = File::options().write(true).create_new(true).open(to)?;
        for file in [&source, &copy] {
            // SAFETY: the descriptor is open. Without this, a large copy
            // pushes everything else out of the Mac's file cache.
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) };
        }
        copy.set_len(size)?;
        let mut buffer = vec![0; CHUNK];
        let mut at = 0;
        while let Some(start) = seek(&source, at, libc::SEEK_DATA)? {
            let end = seek(&source, start, libc::SEEK_HOLE)?.unwrap_or(size);
            at = start;
            while at < end {
                self.proceed()?;
                let n = usize::try_from(end - at).map_or(CHUNK, |left| left.min(CHUNK));
                source.read_exact_at(&mut buffer[..n], at)?;
                copy.write_all_at(&buffer[..n], at)?;
                at += n as u64;
                self.done.fetch_add(n as u64, SeqCst);
            }
        }
        copy.sync_all()?;
        Ok(())
    }
}

/// The next data or hole at or after an offset. There is none past the end.
fn seek(file: &File, at: u64, what: libc::c_int) -> Result<Option<u64>> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open, and reads here never use its position.
    let found = unsafe { libc::lseek(file.as_raw_fd(), i64::try_from(at)?, what) };
    if found >= 0 {
        return Ok(Some(found as u64));
    }
    let error = std::io::Error::last_os_error();
    ensure!(error.raw_os_error() == Some(libc::ENXIO), error);
    Ok(None)
}

fn swap(a: &Path, b: &Path) -> Result<()> {
    let (a, b) = (
        CString::new(a.as_os_str().as_bytes())?,
        CString::new(b.as_os_str().as_bytes())?,
    );
    // SAFETY: both paths end with NUL and outlive the call.
    let code = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
    ensure!(code == 0, std::io::Error::last_os_error());
    Ok(())
}

/// Wait for the engine to let go of its disk, and keep it from coming back.
fn stopped(engine: &Path) -> Result<Option<File>> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let lock = match File::open(engine.join("daemon.lock")) {
        Ok(file) => Some(file),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    while cradle_engine::machine::Machine::active(engine)?
        || lock.as_ref().is_some_and(|lock| lock.try_lock().is_err())
    {
        ensure!(Instant::now() < deadline, "The engine is still running.");
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(lock)
}

/// Remove what an interrupted move copied. Finished copies always stay.
pub fn tidy(state: &Path) -> Result<()> {
    let previous = state.join(PREVIOUS);
    if previous.join(UNFINISHED).exists() {
        remove(&previous)?;
    }
    Ok(())
}

/// Delete the copy that a move left behind.
pub fn discard(state: &Path) -> Result<()> {
    let previous = state.join(PREVIOUS);
    ensure!(exists(&previous)?, "There is no old copy.");
    ensure!(
        !previous.join(UNFINISHED).exists(),
        "Wait for the move to finish."
    );
    // Its drive may be gone for good. Then there is only a link to forget.
    if previous.is_dir() {
        check(state)?;
        ensure!(
            previous.canonicalize()? != state.join(ENGINE).canonicalize()?,
            "That copy is in use."
        );
    }
    remove(&previous)
}

/// Delete the data in a folder that someone chose. The rest of Cradle's data
/// goes with its state folder.
pub fn erase(state: &Path) -> Result<()> {
    for name in [ENGINE, PREVIOUS] {
        let path = state.join(name);
        if path.is_symlink() && path.is_dir() {
            remove(&path)?;
        }
    }
    Ok(())
}

fn remove(path: &Path) -> Result<()> {
    if !path.is_symlink() {
        return Ok(fs::remove_dir_all(path)?);
    }
    let folder = target(path);
    if folder.is_dir() {
        fs::remove_dir_all(&folder)?;
        // Only when it is empty. It can hold someone's own files.
        if let Some(base) = folder.parent().filter(|base| base.ends_with(FOLDER)) {
            let _ = fs::remove_dir(base);
        }
    }
    Ok(fs::remove_file(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let (state, drive) = (root.join("state"), root.join("drive"));
        private_dir(&state.join("engine/guest"))?;
        fs::create_dir(&drive)?;
        let engine = state.join(ENGINE);
        atomic(&engine.join(DISK), b"disk")?;
        atomic(&engine.join("config.json"), b"{}")?;
        atomic(&engine.join("daemon.lock"), b"")?;
        atomic(&engine.join("guest/manifest.json"), b"guest")?;
        fs::create_dir(engine.join("run"))?;
        fs::create_dir(engine.join("cradle-pilot-old"))?;
        Ok((dir, state, drive))
    }
    fn named(state: &Path) -> Result<(u64, SystemTime)> {
        let engine = state.join(ENGINE);
        identity(&engine, &engine.join(DISK).symlink_metadata()?)
    }

    #[test]
    fn a_move_keeps_the_disk_identity_and_the_old_copy_until_it_is_deleted() -> Result<()> {
        let (_dir, state, drive) = fixture()?;
        let engine = state.join(ENGINE);
        let first = named(&state)?;
        assert!(Move::plan(&state, None).is_err());
        assert!(Move::plan(&state, Some(&state)).is_err());
        Move::plan(&state, Some(&drive))?.run(&state)?;
        let moved = drive.join("Cradle/engine");
        assert_eq!(fs::read_link(&engine)?, moved);
        assert_eq!(fs::read(engine.join(DISK))?, b"disk");
        assert_eq!(fs::read(engine.join("guest/manifest.json"))?, b"guest");
        assert!(!moved.join("run").exists() && !moved.join("cradle-pilot-old").exists());
        assert!(!moved.join(UNFINISHED).exists());
        assert_eq!(moved.metadata()?.mode() & 0o777, 0o700);
        assert_eq!(moved.join(DISK).metadata()?.mode() & 0o777, 0o600);
        assert_ne!(
            moved.join(DISK).metadata()?.ino(),
            first.0,
            "a copy is another file"
        );
        assert_eq!(named(&state)?, first);
        assert_eq!(prepare(&state)?, engine);
        let old = state.join(PREVIOUS);
        assert_eq!(fs::read(old.join(DISK))?, b"disk");
        assert_eq!(info(&state)["previous"]["available"], true);
        // Another move would have to overwrite the old copy.
        assert!(Move::plan(&state, None).is_err());
        tidy(&state)?;
        assert!(old.is_dir());
        discard(&state)?;
        assert!(!old.exists() && engine.join(DISK).exists());

        Move::plan(&state, None)?.run(&state)?;
        assert!(!engine.is_symlink());
        assert_eq!(named(&state)?, first);
        assert!(moved.join(DISK).exists());
        discard(&state)?;
        assert!(!drive.join("Cradle").exists() && drive.exists());
        assert_eq!(fs::read(engine.join(DISK))?, b"disk");
        // The record of a move says nothing about a disk put there later.
        fs::rename(engine.join(DISK), state.join("original"))?;
        atomic(&engine.join(DISK), b"disk")?;
        assert_ne!(named(&state)?, first);
        Ok(())
    }

    #[test]
    fn a_cancelled_or_interrupted_move_changes_nothing() -> Result<()> {
        let (_dir, state, drive) = fixture()?;
        let engine = state.join(ENGINE);
        let plan = Move::plan(&state, Some(&drive))?;
        plan.cancel.store(true, SeqCst);
        assert!(plan.run(&state).is_err());
        assert!(!engine.is_symlink() && engine.join(DISK).exists());
        assert!(!state.join(PREVIOUS).is_symlink() && !drive.join("Cradle").exists());
        // What a crash halfway leaves, with someone's own file next to it.
        let half = drive.join("Cradle/engine");
        fs::create_dir_all(&half)?;
        fs::write(half.join(UNFINISHED), "")?;
        fs::write(drive.join("Cradle/mine"), "keep")?;
        symlink(&half, state.join(PREVIOUS))?;
        assert!(info(&state)["previous"].is_null());
        assert!(discard(&state).is_err());
        tidy(&state)?;
        assert!(!half.exists());
        assert_eq!(fs::read(drive.join("Cradle/mine"))?, b"keep");
        // Never write into an engine that belongs to another Mac or account.
        fs::create_dir(&half)?;
        fs::write(half.join(DISK), "theirs")?;
        assert!(Move::plan(&state, Some(&drive)).is_err());
        assert_eq!(fs::read(half.join(DISK))?, b"theirs");
        Ok(())
    }

    #[test]
    fn a_missing_drive_never_starts_an_empty_engine() -> Result<()> {
        let (_dir, state, drive) = fixture()?;
        Move::plan(&state, Some(&drive))?.run(&state)?;
        discard(&state)?;
        let away = drive.with_file_name("away");
        fs::rename(&drive, &away)?;
        assert!(prepare(&state).is_err() && Move::plan(&state, None).is_err());
        assert!(!drive.exists());
        assert_eq!(info(&state)["available"], false);
        fs::rename(&away, &drive)?;
        prepare(&state)?;
        erase(&state)?;
        assert!(drive.exists() && !drive.join("Cradle").exists());
        let folder = Path::new("/Volumes/Some Drive/Cradle/engine");
        assert_eq!(drive_name(folder), "Some Drive");
        Ok(())
    }
    fn drive_name(folder: &Path) -> String {
        super::drive(folder).unwrap()
    }

    #[test]
    fn an_engine_that_was_never_started_needs_no_copy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let (state, drive) = (root.join("state"), root.join("drive"));
        fs::create_dir(&state)?;
        fs::create_dir(&drive)?;
        Move::plan(&state, Some(&drive))?.run(&state)?;
        assert!(state.join(ENGINE).is_symlink() && !state.join(PREVIOUS).exists());
        prepare(&state)?;
        Ok(())
    }

    #[test]
    fn copies_what_is_stored_and_leaves_the_rest_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        let source = File::create(&from)?;
        let size = 1 << 30;
        source.set_len(size)?;
        let blocks = [(0, 1u8), (300 << 20, 2), (size - 4096, 3)];
        for (at, byte) in blocks {
            source.write_all_at(&[byte; 4096], at)?;
        }
        source.sync_all()?;
        let plan = Move {
            to: to.clone(),
            linked: true,
            total: 0,
            done: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
        };
        plan.stored(&from, &to, size)?;
        let copy = File::open(&to)?;
        assert_eq!(copy.metadata()?.len(), size);
        assert!(copy.metadata()?.blocks() * 512 < 256 << 20);
        for (at, byte) in blocks {
            let mut read = [0; 4096];
            copy.read_exact_at(&mut read, at)?;
            assert_eq!(read, [byte; 4096]);
        }
        let mut empty = [1; 4096];
        copy.read_exact_at(&mut empty, 600 << 20)?;
        assert_eq!(empty, [0; 4096]);
        Ok(())
    }
}
