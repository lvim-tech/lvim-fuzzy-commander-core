//! File operations, in Rust (no shell): copy, move, delete (to the trash or for good), make a directory,
//! rename. The long ones (copy, move across file systems, delete of a tree) run as a JOB on a worker
//! thread: it reports its progress, can be cancelled, and asks the UI what to do when a target exists.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;

/// What to do with a target that exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    Overwrite,
    Skip,
    /// Keep both: the new one gets a free name (`a (2).txt`).
    Rename,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Copy,
    Move,
    Trash,
    Delete,
    /// An external program (an archiver).
    Extract,
    Compress,
}

/// How to take an operation back (Ctrl-z).
#[derive(Clone, Debug)]
pub enum Undo {
    /// `from` was moved / renamed to `to`: move it back.
    Moved { from: PathBuf, to: PathBuf },
    /// Put back from the trash.
    Trashed(crate::trash::Item),
    /// A copy or a new directory: undone by trashing it (never deleted for good).
    Created(PathBuf),
}

impl JobKind {
    pub fn label(self) -> &'static str {
        match self {
            JobKind::Copy => "Copy",
            JobKind::Move => "Move",
            JobKind::Trash => "Trash",
            JobKind::Delete => "Delete",
            JobKind::Extract => "Extract",
            JobKind::Compress => "Compress",
        }
    }
}

/// From the worker to the UI.
pub enum Report {
    /// Bytes done / total, and the file being worked on.
    Progress { done: u64, total: u64, file: String },
    /// A top-level target exists: the UI answers through `answer` (and may set "for all").
    Ask {
        target: PathBuf,
        answer: Sender<(Conflict, bool)>,
    },
    /// Finished: how many items were done, the errors met, and how to undo it.
    Done {
        count: usize,
        errors: Vec<String>,
        undo: Vec<Undo>,
    },
}

pub struct Job {
    pub kind: JobKind,
    pub rx: Receiver<Report>,
    pub cancel: Arc<AtomicBool>,
}

/// The total size of `p` (a tree is summed; symlinks count as themselves).
pub fn tree_size(p: &Path) -> u64 {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if m.is_dir() {
        std::fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| tree_size(&e.path())).sum())
            .unwrap_or(0)
    } else {
        m.len()
    }
}

/// A free name next to `p`: `name (2).ext`, `name (3).ext`, ...
pub fn free_name(p: &Path) -> PathBuf {
    let parent = p.parent().unwrap_or(Path::new("."));
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    for n in 2.. {
        let c = parent.join(format!("{stem} ({n}){ext}"));
        if c.symlink_metadata().is_err() {
            return c;
        }
    }
    unreachable!()
}

/// Copy `src` to `dst` (a tree recursively; symlinks as symlinks; permissions and modification
/// times kept). `progress(bytes)` is called as data is written; returning false cancels. A file that is not a regular
/// one (a FIFO, a socket, a device) is not read — reading it could wait for ever — and is reported as an error for that
/// entry, while the rest of the tree is copied.
pub fn copy_tree(src: &Path, dst: &Path, progress: &mut dyn FnMut(u64) -> bool) -> std::io::Result<()> {
    copy_tree_opts(src, dst, progress, false)
}

/// [`copy_tree`] for a copy whose source is going to be deleted (a move between file systems): every file is written to disk (and its
/// directory entry too) before this returns, so the source is never removed while the only other copy is still in the page cache.
pub fn copy_tree_synced(src: &Path, dst: &Path, progress: &mut dyn FnMut(u64) -> bool) -> std::io::Result<()> {
    let r = copy_tree_opts(src, dst, progress, true);
    // the entry's own place in its directory, once (the directories inside the tree were synced as they were finished)
    if let Some(parent) = dst.parent() {
        sync_dir(parent);
    }
    r
}

fn copy_tree_opts(src: &Path, dst: &Path, progress: &mut dyn FnMut(u64) -> bool, sync: bool) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(src)?;
    let ft = m.file_type();
    if ft.is_symlink() {
        let t = std::fs::read_link(src)?;
        if dst.symlink_metadata().is_ok() {
            remove_tree(dst)?;
        }
        std::os::unix::fs::symlink(t, dst)?;
    } else if ft.is_dir() {
        // into itself would never end
        if let (Ok(s), Ok(d)) = (std::fs::canonicalize(src), std::path::absolute(dst))
            && d.starts_with(&s)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("cannot copy {} into itself", src.display()),
            ));
        }
        std::fs::create_dir_all(dst)?;
        let mut skipped: Option<std::io::Error> = None;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            match copy_tree_opts(&e.path(), &dst.join(e.file_name()), progress, sync) {
                Ok(()) => {}
                // a special file: said once at the end, the rest is copied
                Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                    skipped.get_or_insert(err);
                }
                Err(err) => return Err(err),
            }
        }
        let _ = std::fs::set_permissions(dst, m.permissions());
        set_mtime(dst, &m);
        if sync {
            sync_dir(dst);
        }
        if let Some(err) = skipped {
            return Err(err);
        }
    } else if ft.is_file() {
        copy_file(src, dst, &m, progress, sync)?;
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("{}: not a regular file (skipped)", src.display()),
        ));
    }
    Ok(())
}

fn set_mtime(p: &Path, m: &std::fs::Metadata) {
    if let (Ok(f), Ok(t)) = (std::fs::File::open(p), m.modified()) {
        let _ = f.set_modified(t);
    }
}

/// Write a directory's entries to disk (best effort: some systems refuse to sync a directory).
fn sync_dir(p: &Path) {
    #[cfg(test)]
    SYNC_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Ok(d) = std::fs::File::open(p) {
        let _ = d.sync_all();
    }
}

/// How many times data was forced to disk (the tests look at it).
#[cfg(test)]
static SYNC_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `ioctl(FICLONE)`: the same data blocks, shared (instant on btrfs / xfs). False when the file system cannot.
fn reflink(from: &std::fs::File, to: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // FICLONE = _IOW(0x94, 9, int)
    const FICLONE: libc::c_ulong = 0x4004_9409;
    // SAFETY: both descriptors are open files of ours; FICLONE reads no memory
    unsafe { libc::ioctl(to.as_raw_fd(), FICLONE as _, from.as_raw_fd()) == 0 }
}

/// Copy the data of `from` into `to` from their current offsets: a reflink when the file system can, else `copy_file_range` in
/// chunks (the kernel moves the data, nothing goes through this process), else a buffer. `progress` is called between chunks.
fn copy_data(from: &mut std::fs::File, to: &mut std::fs::File, len: u64, progress: &mut dyn FnMut(u64) -> bool) -> std::io::Result<bool> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    let cancelled = |ok: bool| !ok;
    if len > 0 && reflink(from, to) {
        return Ok(cancelled(progress(len)));
    }
    const CHUNK: usize = 8 << 20;
    let mut use_kernel = true;
    let mut copied = 0u64;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        if use_kernel {
            // SAFETY: offsets are null (the files' own), the descriptors are open files of ours
            let n = unsafe { libc::copy_file_range(from.as_raw_fd(), std::ptr::null_mut(), to.as_raw_fd(), std::ptr::null_mut(), CHUNK, 0) };
            if n > 0 {
                copied += n as u64;
                if cancelled(progress(n as u64)) {
                    return Ok(true);
                }
                continue;
            }
            if n == 0 {
                // nothing at all from the kernel for a file that says it has data (a /proc file reports no size): the buffer reads it
                if copied == 0 && len > 0 {
                    use_kernel = false;
                    continue;
                }
                return Ok(false);
            }
            match std::io::Error::last_os_error().raw_os_error() {
                // not for this pair of files: the buffer does it from where the kernel stopped
                Some(libc::ENOSYS | libc::EXDEV | libc::EINVAL | libc::EOPNOTSUPP | libc::EBADF | libc::EPERM | libc::ETXTBSY) => use_kernel = false,
                _ => return Err(std::io::Error::last_os_error()),
            }
        }
        if buf.is_empty() {
            buf = vec![0u8; 1 << 20];
        }
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok(false);
        }
        to.write_all(&buf[..n])?;
        if cancelled(progress(n as u64)) {
            return Ok(true);
        }
    }
}

fn copy_file(
    src: &Path,
    dst: &Path,
    m: &std::fs::Metadata,
    progress: &mut dyn FnMut(u64) -> bool,
    sync: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut from = std::fs::File::open(src)?;
    // a partial copy is written next to the target and renamed over it at the end: a cancelled or
    // failed copy never leaves a truncated file under the real name. It is private (0600) while it is written:
    // the source's own mode is put on it only when it is whole.
    let tmp = dst.with_file_name(format!(
        ".{}.lvc-part",
        dst.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
    ));
    let open = |p: &Path| std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(p);
    let mut to = match open(&tmp) {
        Ok(f) => f,
        // the leftover of an earlier copy that was killed: it is ours to replace
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(&tmp)?;
            open(&tmp)?
        }
        Err(e) => return Err(e),
    };
    // whatever goes wrong from here, the partial file goes with it
    let result = (|| {
        if copy_data(&mut from, &mut to, m.len(), progress)? {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
        }
        to.flush()?;
        let _ = to.set_permissions(m.permissions());
        if let Ok(t) = m.modified() {
            let _ = to.set_modified(t);
        }
        if sync {
            #[cfg(test)]
            SYNC_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // a file system that cannot sync (some FUSE ones) is not a failed copy
            match to.sync_all() {
                Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)) => {}
                r => r?,
            }
        }
        Ok(())
    })();
    drop(to);
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if dst.symlink_metadata().is_ok_and(|d| d.is_dir()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} is a directory", dst.display()),
        ));
    }
    if let Err(e) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Remove `p` for good (a tree recursively; a symlink itself, never what it points to).
pub fn remove_tree(p: &Path) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(p)?;
    if m.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    }
}

/// Move `src` to `dst`: a rename on the same file system, else copy + remove.
pub fn move_path(src: &Path, dst: &Path, progress: &mut dyn FnMut(u64) -> bool) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            copy_tree_synced(src, dst, progress)?;
            remove_tree(src)
        }
        // renaming a directory over an existing one: merge by copy (rename refuses non-empty ones)
        Err(e) if dst.is_dir() && src.is_dir() && e.raw_os_error() == Some(libc::ENOTEMPTY) => {
            copy_tree_synced(src, dst, progress)?;
            remove_tree(src)
        }
        Err(e) => Err(e),
    }
}

/// The new name of `name` under a rename mask (`*.md`, `old_**`): `*` is the name without its last extension,
/// `**` the whole name.
pub fn apply_mask(mask: &str, name: &str) -> String {
    let stem = match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    };
    mask.replace("**", "\u{0}").replace('*', stem).replace('\u{0}', name)
}

/// Start a job over `sources`. For Copy / Move, `dest` is the directory they go into (or, for ONE
/// source, a full new path when it does not name an existing directory); with a `mask` every source
/// goes into the directory `dest` under its masked name.
pub fn start(kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>, mask: Option<String>) -> Job {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || run(kind, sources, dest, mask, tx, c));
    Job { kind, rx, cancel }
}

fn run(kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>, mask: Option<String>, tx: Sender<Report>, cancel: Arc<AtomicBool>) {
    let total: u64 = match kind {
        JobKind::Copy | JobKind::Move => sources.iter().map(|s| tree_size(s)).sum(),
        _ => sources.len() as u64,
    };
    let mut done = 0u64;
    let mut count = 0usize;
    let mut errors = Vec::new();
    let mut undo = Vec::new();
    let mut policy: Option<Conflict> = None;
    // a destination that is not there is made: a folder for several things (or a name that ends with `/`, or a rename mask), the parent
    // folders of a new full path for one thing — a copy to a new place needs no `mkdir` first
    if matches!(kind, JobKind::Copy | JobKind::Move)
        && let Some(d) = &dest
        && !d.exists()
    {
        let as_dir = mask.is_some() || sources.len() > 1 || d.to_string_lossy().ends_with('/');
        let make = if as_dir { Some(d.as_path()) } else { d.parent() };
        if let Some(m) = make
            && let Err(e) = std::fs::create_dir_all(m)
        {
            errors.push(format!("{}: {e}", m.display()));
        }
    }
    for src in &sources {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let file = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let _ = tx.send(Report::Progress {
            done,
            total,
            file: file.clone(),
        });
        let result = match kind {
            JobKind::Trash => crate::trash::trash(src).map(|it| undo.push(Undo::Trashed(it))),
            JobKind::Delete => remove_tree(src),
            JobKind::Extract | JobKind::Compress => Ok(()),
            JobKind::Copy | JobKind::Move => {
                let Some(dest) = &dest else { break };
                // into an existing directory, or (one source) to a new full path
                let mut target = if let Some(m) = &mask {
                    dest.join(apply_mask(m, &file))
                } else if dest.is_dir() {
                    dest.join(&file)
                } else {
                    dest.clone()
                };
                if std::fs::canonicalize(src).ok() == std::fs::canonicalize(&target).ok()
                    && target.symlink_metadata().is_ok()
                {
                    if kind == JobKind::Copy {
                        target = free_name(&target); // a copy onto itself: a copy next to it
                    } else {
                        continue; // moving onto itself: nothing to do
                    }
                }
                if target.symlink_metadata().is_ok() {
                    let choice = match policy {
                        Some(p) => p,
                        None => {
                            let (atx, arx) = channel();
                            let _ = tx.send(Report::Ask {
                                target: target.clone(),
                                answer: atx,
                            });
                            let (c, all) = arx.recv().unwrap_or((Conflict::Cancel, false));
                            if all {
                                policy = Some(c);
                            }
                            c
                        }
                    };
                    match choice {
                        Conflict::Cancel => break,
                        Conflict::Skip => {
                            done += tree_size(src);
                            continue;
                        }
                        Conflict::Rename => target = free_name(&target),
                        Conflict::Overwrite => {
                            // a file over a directory (or the reverse) cannot be merged: replace it
                            if target.is_dir() != src.is_dir()
                                && let Err(e) = remove_tree(&target) {
                                    errors.push(format!("{}: {e}", target.display()));
                                    continue;
                                }
                        }
                    }
                }
                let cancel2 = cancel.clone();
                let tx2 = tx.clone();
                let f2 = file.clone();
                let mut acc = done;
                let mut progress = |n: u64| {
                    acc += n;
                    let _ = tx2.send(Report::Progress {
                        done: acc,
                        total,
                        file: f2.clone(),
                    });
                    !cancel2.load(Ordering::Relaxed)
                };
                let r = if kind == JobKind::Copy {
                    copy_tree(src, &target, &mut progress)
                } else {
                    move_path(src, &target, &mut progress)
                };
                done = acc;
                if r.is_ok() {
                    undo.push(if kind == JobKind::Copy {
                        Undo::Created(target.clone())
                    } else {
                        Undo::Moved {
                            from: src.clone(),
                            to: target.clone(),
                        }
                    });
                }
                r
            }
        };
        match result {
            Ok(()) => count += 1,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => break,
            Err(e) => errors.push(format!("{}: {e}", src.display())),
        }
        if matches!(kind, JobKind::Trash | JobKind::Delete) {
            done += 1;
        }
    }
    let _ = tx.send(Report::Done { count, errors, undo });
}

/// Run an external program (an archiver) as a job: done when it exits; its error output is the
/// error. `made` is what it creates (for undo).
/// Read what a child writes to its standard error on a thread of its own, keeping the first 64 KiB (the rest is read and dropped):
/// a child that writes more than a pipe holds would otherwise wait for ever for someone to read it.
fn drain_stderr(e: std::process::ChildStderr) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        use std::io::Read;
        let mut kept: Vec<u8> = Vec::new();
        let mut e = e;
        let mut buf = [0u8; 8192];
        while let Ok(n) = e.read(&mut buf) {
            if n == 0 {
                break;
            }
            if kept.len() < 64 << 10 {
                kept.extend_from_slice(&buf[..n.min((64 << 10) - kept.len())]);
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    })
}

pub fn start_command(kind: JobKind, mut cmd: std::process::Command, label: String, made: Option<PathBuf>) -> Job {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        let _ = tx.send(Report::Progress {
            done: 0,
            total: 1,
            file: label.clone(),
        });
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let child = cmd.spawn();
        let mut child = match child {
            Ok(ch) => ch,
            Err(e) => {
                let _ = tx.send(Report::Done {
                    count: 0,
                    errors: vec![format!("{label}: {e}")],
                    undo: Vec::new(),
                });
                return;
            }
        };
        let stderr = child.stderr.take().map(drain_stderr);
        // poll, so Esc can stop it
        let status = loop {
            if c.load(Ordering::Relaxed) {
                let _ = child.kill();
            }
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
                Err(_) => break None,
            }
        };
        let err = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
        let ok = status.is_some_and(|s| s.success());
        let _ = tx.send(Report::Done {
            count: ok as usize,
            errors: if ok {
                Vec::new()
            } else {
                let mut v: Vec<String> = err.lines().map(str::to_string).filter(|l| !l.is_empty()).collect();
                if v.is_empty() {
                    v.push(format!("{label}: failed"));
                }
                v
            },
            undo: if ok { made.into_iter().map(Undo::Created).collect() } else { Vec::new() },
        });
    });
    Job { kind, rx, cancel }
}

/// Run a shell line of `xfer` verbs (see the remote plugin) as a job: the progress is read from what it prints (JSON lines), an
/// `{"error":…}` line is an error of the job; stopping it kills the whole process group.
pub fn start_remote(kind: JobKind, line: String, env: Vec<(String, String)>, label: String) -> Job {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        let _ = tx.send(Report::Progress { done: 0, total: 0, file: label.clone() });
        let mut cmd = std::process::Command::new("sh");
        // the settings (and passwords) are in the environment, not in the line that `ps` shows
        cmd.arg("-c").arg(&line).envs(env).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).process_group(0);
        let mut child = match cmd.spawn() {
            Ok(ch) => ch,
            Err(e) => {
                let _ = tx.send(Report::Done { count: 0, errors: vec![format!("{label}: {e}")], undo: Vec::new() });
                return;
            }
        };
        let stderr = child.stderr.take().map(drain_stderr);
        let (ltx, lrx) = channel::<String>();
        let reader = child.stdout.take().map(|out| {
            std::thread::spawn(move || {
                for l in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                    if ltx.send(l).is_err() {
                        break;
                    }
                }
            })
        });
        let mut errors: Vec<String> = Vec::new();
        let status = loop {
            if c.load(Ordering::Relaxed) {
                // SAFETY: a signal to the process group this job started
                unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
            }
            // the lines as they come (a wait that ends at once when one does), not on a fixed sleep
            while let Ok(l) = lrx.recv_timeout(std::time::Duration::from_millis(40)) {
                // (a stream of lines faster than the wait must not hide a cancel)
                if c.load(Ordering::Relaxed) {
                    // SAFETY: a signal to the process group this job started
                    unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
                }
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) else { continue };
                if let Some(p) = v.get("progress") {
                    let _ = tx.send(Report::Progress { done: p[0].as_u64().unwrap_or(0), total: p[1].as_u64().unwrap_or(0), file: label.clone() });
                } else if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
                    errors.push(e.to_string());
                }
            }
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    // the output is closed but the process lives on: no busy loop
                    if matches!(lrx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)) {
                        std::thread::sleep(std::time::Duration::from_millis(40));
                    }
                }
                Err(_) => break None,
            }
        };
        // what the reader had not handed over yet: it ends when the pipe closes, so wait for it
        if let Some(r) = reader {
            let _ = r.join();
        }
        while let Ok(l) = lrx.try_recv() {
            if let Some(e) = serde_json::from_str::<serde_json::Value>(&l).ok().and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string)) {
                errors.push(e);
            }
        }
        let ok = status.is_some_and(|s| s.success()) && errors.is_empty();
        // what the commands themselves said (a failed `mv`, a crash), when the plugin gave no error of its own
        if !ok && errors.is_empty() && let Some(h) = stderr {
            let err = h.join().unwrap_or_default();
            errors.extend(err.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).take(6));
        }
        if !ok && errors.is_empty() {
            errors.push(if c.load(Ordering::Relaxed) { format!("{label}: cancelled") } else { format!("{label}: failed") });
        }
        let _ = tx.send(Report::Done { count: ok as usize, errors: if ok { Vec::new() } else { errors }, undo: Vec::new() });
    });
    Job { kind, rx, cancel }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> lvim_fuzzy_plugin::testutil::TempDir {
        lvim_fuzzy_plugin::testutil::TempDir::new("lvc-ops", tag)
    }

    fn finish(job: Job, answer: Conflict) -> (usize, Vec<String>) {
        loop {
            match job.rx.recv().unwrap() {
                Report::Ask { answer: a, .. } => a.send((answer, true)).unwrap(),
                Report::Done { count, errors, .. } => return (count, errors),
                Report::Progress { .. } => {}
            }
        }
    }

    #[test]
    fn copies_a_tree_and_resolves_conflicts() {
        let d = tmp("copy");
        std::fs::create_dir_all(d.join("src/sub")).unwrap();
        std::fs::write(d.join("src/sub/a.txt"), "new").unwrap();
        std::fs::write(d.join("src/b.txt"), "b").unwrap();
        std::os::unix::fs::symlink("b.txt", d.join("src/link")).unwrap();
        std::fs::create_dir_all(d.join("dst/src/sub")).unwrap();
        std::fs::write(d.join("dst/src/sub/a.txt"), "old").unwrap();

        // skip: the existing tree stays as it was
        let (n, e) = finish(start(JobKind::Copy, vec![d.join("src")], Some(d.join("dst")), None), Conflict::Skip);
        assert_eq!((n, e.len()), (0, 0));
        assert_eq!(std::fs::read_to_string(d.join("dst/src/sub/a.txt")).unwrap(), "old");

        // overwrite: merged, the file replaced, the symlink kept a symlink
        let (n, e) = finish(start(JobKind::Copy, vec![d.join("src")], Some(d.join("dst")), None), Conflict::Overwrite);
        assert_eq!((n, e.len()), (1, 0), "{e:?}");
        assert_eq!(std::fs::read_to_string(d.join("dst/src/sub/a.txt")).unwrap(), "new");
        assert!(std::fs::symlink_metadata(d.join("dst/src/link")).unwrap().file_type().is_symlink());

        // rename: a second copy next to it
        let (n, _) = finish(start(JobKind::Copy, vec![d.join("src/b.txt")], Some(d.join("src")), None), Conflict::Rename);
        assert_eq!(n, 1);
        assert!(d.join("src/b (2).txt").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_destination_that_is_not_there_is_made() {
        let d = tmp("mkdest");
        std::fs::write(d.join("a.txt"), "a").unwrap();
        std::fs::write(d.join("b.txt"), "b").unwrap();
        // several files to a folder that does not exist: made, and they go into it
        let (n, e) = finish(start(JobKind::Copy, vec![d.join("a.txt"), d.join("b.txt")], Some(d.join("new/deep")), None), Conflict::Overwrite);
        assert_eq!((n, e.len()), (2, 0), "{e:?}");
        assert!(d.join("new/deep/a.txt").exists() && d.join("new/deep/b.txt").exists());
        // one file to a name ending with `/`: a folder, made
        let (n, e) = finish(start(JobKind::Copy, vec![d.join("a.txt")], Some(PathBuf::from(format!("{}/other/", d.display()))), None), Conflict::Overwrite);
        assert_eq!((n, e.len()), (1, 0), "{e:?}");
        assert!(d.join("other/a.txt").exists());
        // one file to a new full path in a folder that is not there: the parents are made, the name is the file's new name
        let (n, e) = finish(start(JobKind::Copy, vec![d.join("a.txt")], Some(d.join("p/q/renamed.txt")), None), Conflict::Overwrite);
        assert_eq!((n, e.len()), (1, 0), "{e:?}");
        assert!(d.join("p/q/renamed.txt").is_file());
        // a move too
        let (n, e) = finish(start(JobKind::Move, vec![d.join("b.txt")], Some(d.join("moved/")), None), Conflict::Overwrite);
        assert_eq!((n, e.len()), (1, 0), "{e:?}");
        assert!(d.join("moved/b.txt").exists() && !d.join("b.txt").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn moves_and_deletes() {
        let d = tmp("move");
        std::fs::create_dir_all(d.join("a")).unwrap();
        std::fs::write(d.join("a/f"), "x").unwrap();
        std::fs::create_dir_all(d.join("to")).unwrap();
        let (n, _) = finish(start(JobKind::Move, vec![d.join("a")], Some(d.join("to")), None), Conflict::Cancel);
        assert_eq!(n, 1);
        assert!(d.join("to/a/f").exists() && !d.join("a").exists());
        // one source to a new full path = rename
        let (n, _) = finish(start(JobKind::Move, vec![d.join("to/a")], Some(d.join("to/b")), None), Conflict::Cancel);
        assert_eq!(n, 1);
        assert!(d.join("to/b/f").exists());
        let (n, _) = finish(start(JobKind::Delete, vec![d.join("to")], None, None), Conflict::Cancel);
        assert_eq!(n, 1);
        assert!(!d.join("to").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn refuses_to_copy_into_itself() {
        let d = tmp("self");
        std::fs::create_dir_all(d.join("a")).unwrap();
        let (n, e) = finish(start(JobKind::Copy, vec![d.join("a")], Some(d.join("a")), None), Conflict::Cancel);
        assert_eq!(n, 0);
        assert_eq!(e.len(), 1, "{e:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_remote_job_reports_progress_and_errors() {
        let (n, e) = finish(start_remote(JobKind::Copy, "printf '{\"progress\":[1,2]}\\n{\"ok\":true}\\n'".into(), Vec::new(), "x".into()), Conflict::Cancel);
        assert_eq!((n, e.len()), (1, 0));
        let (n, e) = finish(start_remote(JobKind::Copy, "printf '{\"error\":\"no route\"}\\n'; exit 1".into(), Vec::new(), "x".into()), Conflict::Cancel);
        assert_eq!(n, 0);
        assert_eq!(e, vec!["no route".to_string()]);
    }

    fn tmpdir(n: &str) -> lvim_fuzzy_plugin::testutil::TempDir {
        let d = lvim_fuzzy_plugin::testutil::TempDir::new("lvc-core", n);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A FIFO inside a tree is reported as skipped, never read (it would hang), and the rest of the tree is copied.
    #[test]
    fn a_fifo_is_skipped_not_read() {
        let d = tmpdir("fifo");
        std::fs::create_dir_all(d.join("s")).unwrap();
        std::fs::write(d.join("s/a"), b"x").unwrap();
        let c = std::ffi::CString::new(d.join("s/pipe").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let (s, t) = (d.join("s"), d.join("t"));
        std::thread::spawn(move || tx.send(copy_tree(&s, &t, &mut |_| true)).unwrap());
        let r = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the copy hung on the FIFO");
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(std::fs::read(d.join("t/a")).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The partial file is private while it is written and gone when the copy is cancelled.
    #[test]
    fn the_partial_file_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmpdir("part");
        std::fs::write(d.join("a"), vec![1u8; 100]).unwrap();
        std::fs::set_permissions(d.join("a"), std::fs::Permissions::from_mode(0o644)).unwrap();
        let part = d.join(".b.lvc-part");
        let mut mode = 0;
        let r = copy_tree(&d.join("a"), &d.join("b"), &mut |_| {
            mode = std::fs::metadata(&part).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
            false
        });
        assert!(r.is_err());
        assert_eq!(mode, 0o600);
        assert!(!part.exists() && !d.join("b").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A move across file systems writes the copy to disk before the source is removed (the plain copy does not).
    #[test]
    fn a_synced_copy_syncs() {
        use std::sync::atomic::Ordering::SeqCst;
        let d = tmpdir("sync");
        std::fs::write(d.join("a"), b"data").unwrap();
        let before = SYNC_CALLS.load(SeqCst);
        copy_tree(&d.join("a"), &d.join("b"), &mut |_| true).unwrap();
        let plain = SYNC_CALLS.load(SeqCst) - before;
        copy_tree_synced(&d.join("a"), &d.join("c"), &mut |_| true).unwrap();
        let synced = SYNC_CALLS.load(SeqCst) - before - plain;
        assert!(synced >= 2, "file + directory: {synced}");
        assert_eq!(std::fs::read(d.join("c")).unwrap(), b"data");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A command that writes more to stderr than a pipe holds is not left waiting for a reader.
    #[test]
    fn a_noisy_stderr_does_not_stall() {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg("head -c 300000 /dev/zero | tr '\\0' x >&2; exit 1");
        let t = std::time::Instant::now();
        let (n, e) = finish(start_command(JobKind::Copy, c, "x".into(), None), Conflict::Cancel);
        assert_eq!(n, 0);
        assert!(!e.is_empty());
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "{:?}", t.elapsed());
    }

    /// What the plugin says the job needs (its settings, with the passwords) reaches it through the ENVIRONMENT, not the line `ps` shows.
    #[test]
    fn a_remote_job_gets_its_environment() {
        let line = "[ \"$LVC_TEST_SECRET\" = \"$(printf 's3%s' cret)\" ] && printf '{\"ok\":true}\\n' || { printf '{\"error\":\"no env\"}\\n'; exit 1; }";
        let (n, e) = finish(start_remote(JobKind::Copy, line.into(), vec![("LVC_TEST_SECRET".into(), "s3cret".into())], "x".into()), Conflict::Cancel);
        assert_eq!((n, e.len()), (1, 0), "{e:?}");
        assert!(!line.contains("s3cret"), "the secret is not in the line");
    }

    #[test]
    fn a_mask_renames() {
        assert_eq!(apply_mask("*.md", "notes.txt"), "notes.md");
        assert_eq!(apply_mask("old_**", "a.tar.gz"), "old_a.tar.gz");
        assert_eq!(apply_mask("*", "Makefile"), "Makefile");
        assert_eq!(apply_mask("**.bak", ".profile"), ".profile.bak");
    }
}
