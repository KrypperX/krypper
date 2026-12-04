//! Descriptor-relative copying for a disposable Linux runner workspace.

use crate::runner_contract::WORKSPACE_TMPFS_BYTES;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RawDir, Stat, StatxFlags};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd};

const PROFILE_LIMITS: Limits = Limits {
    file_bytes: 32 * 1024 * 1024,
    total_bytes: 128 * 1024 * 1024,
    entries: 8_192,
    depth: 32,
};
const LINK_BYTES: usize = 4096;

/// Copy from the runner's pinned, read-only lower mount to its empty private
/// workspace tmpfs, then return a pinned directory for the requested cwd.
///
/// The trusted caller must supply disjoint mounts and dispose of the entire
/// destination on error; partial output is not reusable. This is a checked
/// copy, not a filesystem transaction or an atomic source snapshot. The
/// kernel's mount size must independently enforce [`WORKSPACE_TMPFS_BYTES`].
#[doc(hidden)]
pub fn copy_bounded_workspace(lower: &File, workspace: &File, cwd: &str) -> io::Result<File> {
    if fs::fstatfs(workspace)?.f_type != libc::TMPFS_MAGIC {
        return Err(invalid("destination is not a workspace tmpfs"));
    }
    let target = fs::fstatvfs(workspace)?;
    if target.f_blocks.checked_mul(target.f_frsize) != Some(WORKSPACE_TMPFS_BYTES)
        || target.f_flag.contains(fs::StatVfsMountFlags::RDONLY)
    {
        return Err(invalid("unexpected workspace tmpfs capacity or flags"));
    }
    if !fs::fstatvfs(lower)?
        .f_flag
        .contains(fs::StatVfsMountFlags::RDONLY)
    {
        return Err(invalid("workspace source mount is not read-only"));
    }
    if stat(lower)?.0.st_dev == stat(workspace)?.0.st_dev {
        return Err(invalid(
            "workspace tmpfs must be separate from the source mount",
        ));
    }
    copy_workspace(lower, workspace, cwd, PROFILE_LIMITS)
}

#[derive(Clone, Copy)]
struct Limits {
    file_bytes: u64,
    total_bytes: u64,
    entries: usize,
    depth: usize,
}

struct Budget {
    limits: Limits,
    entries: usize,
    bytes: u64,
}

impl Budget {
    fn charge(&mut self, length: u64) -> io::Result<()> {
        if length > self.limits.file_bytes {
            return Err(invalid("workspace file exceeds snapshot limit"));
        }
        self.bytes = self
            .bytes
            .checked_add(length)
            .filter(|bytes| *bytes <= self.limits.total_bytes)
            .ok_or_else(|| invalid("workspace snapshot exceeds byte limit"))?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Stamp(Stat, u64);

impl Stamp {
    fn kind(&self) -> FileType {
        FileType::from_raw_mode(self.0.st_mode)
    }

    fn matches(&self, other: &Self) -> bool {
        let (a, b) = (&self.0, &other.0);
        self.1 == other.1
            && a.st_dev == b.st_dev
            && a.st_ino == b.st_ino
            && a.st_mode == b.st_mode
            && a.st_nlink == b.st_nlink
            && a.st_uid == b.st_uid
            && a.st_gid == b.st_gid
            && a.st_size == b.st_size
            && a.st_mtime == b.st_mtime
            && a.st_mtime_nsec == b.st_mtime_nsec
            && a.st_ctime == b.st_ctime
            && a.st_ctime_nsec == b.st_ctime_nsec
    }

    fn check_same_mount(&self, parent: &Self) -> io::Result<()> {
        if self.1 == parent.1 && self.0.st_dev == parent.0.st_dev {
            Ok(())
        } else {
            Err(invalid("workspace snapshot crosses a mount boundary"))
        }
    }

    fn check(&self, actual: Self) -> io::Result<()> {
        if !self.matches(&actual) {
            return Err(invalid("workspace changed during snapshot"));
        }
        Ok(())
    }
}

struct Directory {
    stamp: Stamp,
    entries: BTreeMap<CString, Entry>,
}

struct Entry {
    stamp: Stamp,
    children: Option<Directory>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn directory_at<F: AsFd>(parent: F, path: &CStr) -> io::Result<File> {
    Ok(File::from(fs::openat(
        parent,
        path,
        dir_flags(),
        Mode::empty(),
    )?))
}

fn stat<F: AsFd>(fd: F) -> io::Result<Stamp> {
    let fd = fd.as_fd();
    let metadata = fs::fstat(fd)?;
    let identity = fs::statx(fd, c"", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if identity.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(invalid("workspace snapshot cannot verify mount identity"));
    }
    Ok(Stamp(metadata, identity.stx_mnt_id))
}

fn pin_path(src: &File, name: &CStr) -> io::Result<File> {
    // O_PATH pins the entry without opening special-file content or following links.
    Ok(File::from(fs::openat(
        src,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

fn names(dir: &File, limit: usize) -> io::Result<BTreeMap<CString, Stamp>> {
    // Reopen "." to get a fresh directory offset on each validation pass.
    let scan = directory_at(dir, c".")?;
    let mut buffer = [MaybeUninit::<u8>::uninit(); 4096];
    let mut stream = RawDir::new(&scan, &mut buffer);
    let mut found = BTreeMap::new();
    while let Some(entry) = stream.next() {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        if found.len() >= limit {
            return Err(invalid("workspace snapshot exceeds entry limit"));
        }
        let observed = stat(pin_path(dir, name)?)?;
        if entry.ino() != observed.0.st_ino || found.insert(name.to_owned(), observed).is_some() {
            return Err(invalid("workspace directory entry changed during snapshot"));
        }
    }
    Ok(found)
}

fn copy_workspace(lower: &File, workspace: &File, cwd: &str, limits: Limits) -> io::Result<File> {
    if !crate::runner_contract::is_valid_workspace_relative_path(cwd) {
        return Err(invalid("invalid snapshot working directory"));
    }
    let source = stat(lower)?;
    let target = stat(workspace)?;
    if source.kind() != FileType::Directory
        || target.kind() != FileType::Directory
        || (source.0.st_dev == target.0.st_dev && source.0.st_ino == target.0.st_ino)
    {
        return Err(invalid("invalid workspace snapshot roots"));
    }
    names(workspace, 0)?;
    let mut budget = Budget {
        limits,
        entries: 0,
        bytes: 0,
    };
    let manifest = copy_directory(lower, workspace, source, 0, &mut budget)?;
    verify_directory(lower, &manifest)?;
    let mut current = directory_at(workspace, c".")?;
    if cwd != "." {
        for component in cwd.split('/') {
            let name = CString::new(component)
                .map_err(|_| invalid("invalid snapshot working directory"))?;
            current = directory_at(&current, &name)?;
        }
    }
    Ok(current)
}

fn copy_directory(
    src: &File,
    dst: &File,
    stamp: Stamp,
    depth: usize,
    budget: &mut Budget,
) -> io::Result<Directory> {
    stamp.check(stat(src)?)?;
    let listing = names(src, budget.limits.entries - budget.entries)?;
    if depth >= budget.limits.depth && !listing.is_empty() {
        return Err(invalid("workspace snapshot exceeds directory depth limit"));
    }
    budget.entries += listing.len();
    let mut entries = BTreeMap::new();
    for (name, entry) in listing {
        entry.check_same_mount(&stamp)?;
        let children = match entry.kind() {
            FileType::Directory => {
                let source = directory_at(src, &name)?;
                entry.check(stat(&source)?)?;
                fs::mkdirat(dst, &name, Mode::from_raw_mode(0o700))?;
                let target = directory_at(dst, &name)?;
                // Copy only data and safe execution bits, never ownership or privilege metadata.
                fs::fchmod(&target, Mode::from_raw_mode(0o700))?;
                Some(copy_directory(&source, &target, entry, depth + 1, budget)?)
            }
            FileType::RegularFile => {
                copy_regular(src, dst, &name, &entry, budget)?;
                None
            }
            FileType::Symlink => {
                copy_link(src, dst, &name, &entry, budget)?;
                None
            }
            _ => return Err(invalid("workspace snapshot rejects special files")),
        };
        entry.check(stat(pin_path(src, &name)?)?)?;
        entries.insert(
            name,
            Entry {
                stamp: entry,
                children,
            },
        );
    }
    stamp.check(stat(src)?)?;
    Ok(Directory { stamp, entries })
}

fn pin_entry(src: &File, name: &CStr, stamp: &Stamp) -> io::Result<File> {
    // O_PATH does not open devices or follow a substituted symlink. Confirm
    // metadata on the pinned object before attempting data access.
    let fd = pin_path(src, name)?;
    stamp.check(stat(&fd)?)?;
    Ok(fd)
}

fn copy_regular(
    src: &File,
    dst: &File,
    name: &CStr,
    expected: &Stamp,
    budget: &mut Budget,
) -> io::Result<()> {
    let length =
        u64::try_from(expected.0.st_size).map_err(|_| invalid("invalid workspace file size"))?;
    budget.charge(length)?;
    let pinned = pin_entry(src, name, expected)?;
    // The runner's /proc is its own read-only kernel proc mount. Reopen the
    // verified descriptor, not the mutable lower directory entry.
    let proc_fd = format!("/proc/self/fd/{}", pinned.as_raw_fd());
    let mut input = File::from(fs::open(
        proc_fd.as_str(),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    expected.check(stat(&input)?)?;
    let mut output = File::from(fs::openat(
        dst,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let copied = io::copy(&mut (&mut input).take(length), &mut output)?;
    if copied != length || input.read(&mut [0_u8; 1])? != 0 {
        return Err(invalid("workspace file size changed during snapshot"));
    }
    expected.check(stat(&input)?)?;
    fs::fchmod(
        &output,
        Mode::from_raw_mode(0o600 | (expected.0.st_mode & 0o111)),
    )?;
    Ok(())
}

fn copy_link(
    src: &File,
    dst: &File,
    name: &CStr,
    expected: &Stamp,
    budget: &mut Budget,
) -> io::Result<()> {
    let pinned = pin_entry(src, name, expected)?;
    let mut target = [0_u8; LINK_BYTES];
    let length = fs::readlinkat_raw(&pinned, c"", &mut target[..])?;
    if length == target.len() || u64::try_from(expected.0.st_size).ok() != Some(length as u64) {
        return Err(invalid("workspace link changed or exceeds snapshot limit"));
    }
    budget.charge(length as u64)?;
    let target =
        CString::new(&target[..length]).map_err(|_| invalid("invalid workspace link entry"))?;
    expected.check(stat(&pinned)?)?;
    fs::symlinkat(&target, dst, name)?;
    Ok(())
}

fn verify_directory(src: &File, expected: &Directory) -> io::Result<()> {
    expected.stamp.check(stat(src)?)?;
    let actual = names(src, expected.entries.len())?;
    if actual.len() != expected.entries.len() {
        return Err(invalid("workspace directory changed during snapshot"));
    }
    for (name, entry) in &expected.entries {
        let stamp = actual
            .get(name)
            .ok_or_else(|| invalid("workspace entry was replaced during snapshot"))?;
        if !entry.stamp.matches(stamp) {
            return Err(invalid("workspace entry changed during snapshot"));
        }
        if let Some(children) = &entry.children {
            verify_directory(&directory_at(src, name)?, children)?;
        }
    }
    expected.stamp.check(stat(src)?)
}

#[cfg(test)]
mod tests;
