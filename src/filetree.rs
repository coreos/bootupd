/*
 * Copyright (C) 2020 Red Hat, Inc.
 *
 * SPDX-License-Identifier: Apache-2.0
 */

#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
use crate::freezethaw::fsfreeze_thaw_cycle;
use anyhow::Result;
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
use anyhow::{bail, Context};
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
use camino::{Utf8Path, Utf8PathBuf};
use cap_std::fs::Dir;
use cap_std_ext::dirext::CapStdExtDirExt;
use openssl::hash::{Hasher, MessageDigest};
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
use rustix::fd::BorrowedFd;
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Display;
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
use std::os::unix::io::AsRawFd;

/// The prefix we apply to our temporary files.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
pub(crate) const TMP_PREFIX: &str = ".btmp.";

/// The name by which the ESP's FAT file system finds `path`. Like Linux's
/// vfat, it ignores ASCII case and trailing dots.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
pub(crate) fn fat_key(path: &std::path::Path) -> Vec<u8> {
    let mut key = Vec::new();
    for (i, part) in path.iter().enumerate() {
        if i > 0 {
            key.push(b'/');
        }
        let bytes = part.as_encoded_bytes();
        let end = bytes.iter().rposition(|b| *b != b'.').map_or(0, |i| i + 1);
        key.extend(bytes[..end].iter().map(u8::to_ascii_lowercase));
    }
    key
}

/// Whether `name` starts with [`TMP_PREFIX`], in any case, since the ESP's
/// FAT file system ignores case.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
fn is_tmp_name(name: &str) -> bool {
    let (name, prefix) = (name.as_bytes(), TMP_PREFIX.as_bytes());
    name.len() >= prefix.len() && name[..prefix.len()].eq_ignore_ascii_case(prefix)
}

// This module doesn't handle modes right now, because
// we're only targeting FAT filesystems for UEFI.
// In FAT there are no unix permission bits, usually
// they're set by mount options.
// See also https://github.com/coreos/fedora-coreos-config/commit/8863c2b34095a2ae5eae6fbbd121768a5f592091
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
const DEFAULT_FILE_MODE: u32 = 0o700;

use crate::sha512string::SHA512String;

/// Metadata for a single file
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct FileMetadata {
    /// File source path
    pub(crate) source: Option<String>,
    /// File size in bytes
    pub(crate) size: u64,
    /// Content checksum; chose SHA-512 because there are not a lot of files here
    /// and it's ok if the checksum is large.
    pub(crate) sha512: SHA512String,
}

impl PartialEq for FileMetadata {
    fn eq(&self, other: &Self) -> bool {
        // Skip the source
        self.size == other.size && self.sha512 == other.sha512
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct FileTree {
    pub(crate) children: BTreeMap<String, FileMetadata>,
}

impl FileTree {
    /// Compare trees by file content only. `FileMetadata` equality ignores
    /// the `source` path, and `new_from_dir` keys children by ESP
    /// destination path (`shim/<version>/EFI/fedora/x.efi` becomes
    /// `fedora/x.efi`), so trees recorded from different directory layouts
    /// compare equal when they hold the same files.
    pub(crate) fn is_content_eq(&self, other: &Self) -> bool {
        self.children == other.children
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FileTreeDiff {
    pub(crate) additions: HashSet<String>,
    pub(crate) removals: HashSet<String>,
    pub(crate) changes: HashSet<String>,
}

impl Display for FileTreeDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::result::Result<(), std::fmt::Error> {
        write!(
            f,
            "additions: {} removals: {} changes: {}",
            self.additions.len(),
            self.removals.len(),
            self.changes.len()
        )
    }
}

#[cfg(test)]
impl FileTreeDiff {
    pub(crate) fn count(&self) -> usize {
        self.additions.len() + self.removals.len() + self.changes.len()
    }
}

impl FileMetadata {
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "powerpc64",
    ))]
    pub(crate) fn new_from_path<P: AsRef<std::path::Path>>(
        dir: &Dir,
        name: P,
    ) -> Result<FileMetadata> {
        let mut r = dir.open(name)?;
        let meta = r.metadata()?;
        let mut hasher =
            Hasher::new(MessageDigest::sha512()).expect("openssl sha512 hasher creation failed");
        let _ = std::io::copy(&mut r, &mut hasher)?;
        let digest = SHA512String::from_hasher(&mut hasher);
        Ok(FileMetadata {
            source: None,
            size: meta.len(),
            sha512: digest,
        })
    }
}

impl FileTree {
    // Internal helper to generate the sub-tree at `prefix`, sorted by path
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    ))]
    fn files_from_dir(
        dir: &Dir,
        prefix: &str,
        dirs_to_skip: &[&str],
    ) -> Result<BTreeMap<String, FileMetadata>> {
        let mut ret = BTreeMap::new();
        for entry in dir.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                bail!(
                    "File {prefix}{} has a name that is not UTF-8",
                    name.to_string_lossy()
                );
            };
            let path = format!("{prefix}{name}");
            if is_tmp_name(name) {
                bail!("File {path} contains our temporary prefix!");
            }
            if dirs_to_skip.contains(&name) {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_file() {
                ret.insert(path, FileMetadata::new_from_path(dir, name)?);
            } else if file_type.is_dir() {
                let child = dir.open_dir(name)?;
                ret.extend(Self::files_from_dir(
                    &child,
                    &format!("{path}/"),
                    dirs_to_skip,
                )?);
            } else if file_type.is_symlink() {
                bail!("Unsupported symbolic link {path}")
            } else {
                bail!("Unsupported non-file/directory {path}")
            }
        }
        Ok(ret)
    }

    /// Create a FileTree from the target directory.
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    ))]
    pub(crate) fn new_from_dir(dir: &Dir, dirs_to_skip: Option<Vec<&str>>) -> Result<Self> {
        let mut children = BTreeMap::new();
        let dirs_to_skip = dirs_to_skip.unwrap_or([].into());

        // In sorted order, so that the first of several copies of one file in
        // different components is kept every time
        for (k, mut v) in Self::files_from_dir(dir, "", &dirs_to_skip)? {
            let k_path = get_dest_efi_path(Utf8Path::new(&k)).to_string();
            v.source = Some(k);
            match children.entry(k_path) {
                std::collections::btree_map::Entry::Vacant(vacant) => {
                    vacant.insert(v);
                }
                std::collections::btree_map::Entry::Occupied(first) => {
                    // Copied one over another, so they must be the same file.
                    // The comparison skips the source.
                    if *first.get() != v {
                        bail!(
                            "{} and {} would both be installed as {}, with different contents",
                            first.get().source.as_deref().unwrap_or_default(),
                            v.source.as_deref().unwrap_or_default(),
                            first.key()
                        );
                    }
                }
            }
        }

        Ok(Self { children })
    }

    /// Determine the changes *from* self to the updated tree
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    ))]
    pub(crate) fn diff(&self, updated: &Self) -> Result<FileTreeDiff> {
        self.diff_impl(updated, true)
    }

    /// Determine any changes only using the files tracked in self as
    /// a reference.  In other words, this will ignore any unknown
    /// files and not count them as additions.
    #[cfg(test)]
    pub(crate) fn changes(&self, current: &Self) -> Result<FileTreeDiff> {
        self.diff_impl(current, false)
    }

    /// The inverse of `changes` - determine if there are any files
    /// changed or added in `current` compared to self.
    #[cfg(test)]
    pub(crate) fn updates(&self, current: &Self) -> Result<FileTreeDiff> {
        current.diff_impl(self, false)
    }

    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    ))]
    fn diff_impl(&self, updated: &Self, check_additions: bool) -> Result<FileTreeDiff> {
        let mut additions = HashSet::new();
        let mut removals = HashSet::new();
        let mut changes = HashSet::new();

        for (k, v1) in self.children.iter() {
            if let Some(v2) = updated.children.get(k) {
                if v1 != v2 {
                    // Save the source path for changes
                    changes.insert(v2.source.as_ref().unwrap_or(k).clone());
                }
            } else {
                removals.insert(k.clone());
            }
        }
        if check_additions {
            for (k, v) in updated.children.iter() {
                if self.children.contains_key(k) {
                    continue;
                }
                // Save the source path for additions
                additions.insert(v.source.as_ref().unwrap_or(k).clone());
            }
        }
        Ok(FileTreeDiff {
            additions,
            removals,
            changes,
        })
    }

    /// Create a diff from a target directory.  This will ignore
    /// any files or directories that are not part of the original tree.
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    ))]
    pub(crate) fn relative_diff_to(&self, dir: &Dir) -> Result<FileTreeDiff> {
        let mut removals = HashSet::new();
        let mut changes = HashSet::new();

        for (path, info) in self.children.iter() {
            assert!(!path.starts_with('/'));

            if let Ok(meta) = dir.metadata(path) {
                let file_type = meta.file_type();
                if file_type.is_file() {
                    let target_info = FileMetadata::new_from_path(dir, path)?;
                    if info != &target_info {
                        // Save the source path for changes
                        changes.insert(info.source.as_ref().unwrap_or(path).clone());
                    }
                } else {
                    // If a file became a directory
                    changes.insert(info.source.as_ref().unwrap_or(path).clone());
                }
            } else {
                removals.insert(path.clone());
            }
        }
        Ok(FileTreeDiff {
            additions: HashSet::new(),
            removals,
            changes,
        })
    }
}

// Recursively remove all files/dirs in the directory that start with our TMP_PREFIX
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
fn cleanup_tmp(dir: &Dir) -> Result<()> {
    for entry in dir.entries_utf8()? {
        let entry = entry?;
        let name = entry.file_name().context("Getting file name")?;

        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if name.starts_with(TMP_PREFIX) {
                dir.remove_dir_all(name)?;
                continue;
            } else {
                let child = dir.open_dir(name)?;
                cleanup_tmp(&child)?;
            }
        } else if file_type.is_file() {
            if name.starts_with(TMP_PREFIX) {
                dir.remove_file(name)?;
            }
        }
    }
    Ok(())
}

#[derive(Default, Clone)]
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
pub(crate) struct ApplyUpdateOptions {
    pub(crate) skip_removals: bool,
    pub(crate) skip_sync: bool,
}

/// Copy from src to dst at root dir with default option '-a'
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
pub(crate) fn copy_dir(root: &Dir, src: &str, dst: &str) -> Result<()> {
    copy_dir_with_args(root, src, dst, ["-a"])
}

/// Copy from src to dst at root dir with args
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
pub(crate) fn copy_dir_with_args<I, S>(root: &Dir, src: &str, dst: &str, args: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    use bootc_internal_utils::CommandRunExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let rootfd = unsafe { BorrowedFd::borrow_raw(root.as_raw_fd()) };
    unsafe {
        Command::new("cp")
            .args(args)
            .arg(src)
            .arg(dst)
            .pre_exec(move || rustix::process::fchdir(rootfd).map_err(Into::into))
            .run_inherited()?
    };
    log::debug!("Copy {src} to {dst}");
    Ok(())
}

/// Get first sub dir and tmp sub dir for the path
/// "fedora/foo/bar" -> ("fedora", ".btmp.fedora")
/// "foo" -> ("foo", ".btmp.foo")
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
fn get_first_dir(path: &Utf8Path) -> Result<(Utf8PathBuf, String)> {
    let first = path
        .iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Invalid path: {path}"))?;
    let mut tmp = first.to_owned();
    tmp.insert_str(0, TMP_PREFIX);
    Ok((first.into(), tmp))
}

/// Get dest efi path "shim/<ver>/EFI/fedora/shim.efi" -> "fedora/shim.efi"
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
fn get_dest_efi_path(path: &Utf8Path) -> Utf8PathBuf {
    let parts: Vec<_> = path.iter().collect();
    if parts.get(2).map(|c| *c == "EFI").unwrap_or(false) {
        return parts.iter().skip(3).collect();
    }
    path.to_path_buf()
}

/// Errors when an entry of `destdir` has the name of a temporary entry
/// that [`apply_diff`] stages `diff` under, in another spelling. cleanup_tmp
/// removes only entries with the exact prefix. The ESP's FAT file system
/// sees .BTMP.fedora as the same entry as .btmp.fedora, so staging would
/// reuse it rather than create it. Other entries are not in the way,
/// whatever their names.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
fn ensure_staging_names_free(
    destdir: &Dir,
    diff: &FileTreeDiff,
    opts: &ApplyUpdateOptions,
) -> Result<()> {
    let mut staging = HashSet::new();
    let staged = diff.changes.iter().chain(diff.additions.iter());
    for path in staged.map(|path| get_dest_efi_path(Utf8Path::new(path))) {
        staging.insert(fat_key(std::path::Path::new(&get_first_dir(&path)?.1)));
    }
    if !opts.skip_removals {
        for path in diff.removals.iter().map(Utf8Path::new) {
            let (first_dir, first_dir_tmp) = get_first_dir(path)?;
            if first_dir != path {
                staging.insert(fat_key(std::path::Path::new(&first_dir_tmp)));
            }
        }
    }
    for entry in destdir.entries()? {
        let name = entry?.file_name();
        if staging.contains(&fat_key(std::path::Path::new(&name))) {
            anyhow::bail!(
                "{} has the name of a temporary entry that bootupd needs to apply these changes",
                name.to_string_lossy()
            );
        }
    }
    Ok(())
}

/// Errors when `diff` writes a file where `destdir` has a directory.
/// Staging cannot replace a directory with a file, and fails only after it
/// has removed files directly below `destdir`. The file trees miss
/// directories that removals left behind, and on the ESP's FAT file system
/// a file's name can find a directory through its short name.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
fn ensure_no_directory_replaced(
    destdir: &Dir,
    diff: &FileTreeDiff,
    opts: &ApplyUpdateOptions,
) -> Result<()> {
    let removal_keys = diff
        .removals
        .iter()
        .map(|path| fat_key(std::path::Path::new(path)))
        .collect::<HashSet<_>>();
    for path in diff.changes.iter().chain(diff.additions.iter()) {
        let path = get_dest_efi_path(Utf8Path::new(path));
        let meta = match destdir.symlink_metadata_optional(path.as_std_path()) {
            Ok(meta) => meta,
            // A file where the path needs a directory. Staging removes it
            // before it creates the directory if the diff removes that very
            // file, under any spelling of its name.
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory && !opts.skip_removals => {
                let blocker = blocking_file(destdir, &path)
                    .with_context(|| format!("checking for {path}"))?;
                if !blocker.is_some_and(|file| removal_keys.contains(&fat_key(file.as_std_path())))
                {
                    return Err(e).with_context(|| format!("checking for {path}"));
                }
                None
            }
            Err(e) => return Err(e).with_context(|| format!("checking for {path}")),
        };
        if meta.is_some_and(|meta| meta.is_dir()) {
            anyhow::bail!("{path} is a directory, which these changes would replace with a file");
        }
    }
    Ok(())
}

/// The file on `destdir` that stands where `path` needs a directory, the
/// outermost of its ancestors that exists and is not a directory
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
fn blocking_file(destdir: &Dir, path: &Utf8Path) -> std::io::Result<Option<Utf8PathBuf>> {
    let mut dirs = path
        .ancestors()
        .skip(1)
        .filter(|dir| !dir.as_str().is_empty())
        .collect::<Vec<_>>();
    dirs.reverse();
    for dir in dirs {
        match destdir.symlink_metadata_optional(dir.as_std_path())? {
            Some(meta) if meta.is_dir() => {}
            Some(_) => return Ok(Some(dir.to_owned())),
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// Given two directories, apply a diff generated from srcdir to destdir
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
pub(crate) fn apply_diff(
    srcdir: &Dir,
    destdir: &Dir,
    diff: &FileTreeDiff,
    opts: Option<&ApplyUpdateOptions>,
) -> Result<()> {
    let default_opts = ApplyUpdateOptions {
        ..Default::default()
    };
    let opts = opts.unwrap_or(&default_opts);
    cleanup_tmp(destdir).context("cleaning up temporary files")?;
    ensure_staging_names_free(destdir, diff, opts)?;
    ensure_no_directory_replaced(destdir, diff, opts)?;

    let mut updates = HashMap::new();
    // Handle removals in temp dir, or remove directly if file not in dir
    if !opts.skip_removals {
        for pathstr in diff.removals.iter() {
            let path = Utf8Path::new(pathstr);
            let (first_dir, first_dir_tmp) = get_first_dir(path)?;
            let path_tmp;
            if first_dir != path {
                path_tmp = Utf8Path::new(&first_dir_tmp).join(path.strip_prefix(&first_dir)?);
                // copy to temp dir and remember
                // skip copying if dir not existed in dest
                if !destdir.exists(&first_dir_tmp) && destdir.exists(first_dir.as_std_path()) {
                    copy_dir(destdir, first_dir.as_str(), &first_dir_tmp).with_context(|| {
                        format!("copy {first_dir} to {first_dir_tmp} before removing {pathstr}")
                    })?;
                    updates.insert(first_dir, first_dir_tmp);
                }
            } else {
                path_tmp = path.to_path_buf();
            }
            destdir
                .remove_file_optional(path_tmp.as_std_path())
                .with_context(|| format!("removing {:?}", path_tmp))?;
        }
    }
    // Write changed or new files to temp dir or temp file
    for pathstr in diff.changes.iter().chain(diff.additions.iter()) {
        let src_path = Utf8Path::new(pathstr);
        let path = get_dest_efi_path(src_path);
        let (first_dir, first_dir_tmp) = get_first_dir(&path)?;
        let mut path_tmp = Utf8PathBuf::from(&first_dir_tmp);
        if first_dir != path {
            if !destdir.exists(&first_dir_tmp) && destdir.exists(first_dir.as_std_path()) {
                // copy to temp dir if not exists
                copy_dir(destdir, first_dir.as_str(), &first_dir_tmp).with_context(|| {
                    format!("copy {first_dir} to {first_dir_tmp} before updating {pathstr}")
                })?;
            }
            path_tmp = path_tmp.join(path.strip_prefix(&first_dir)?);
            // ensure new additions dir exists
            if let Some(parent) = path_tmp.parent() {
                use cap_std::fs::{DirBuilder, DirBuilderExt};

                let mut dir_opts = DirBuilder::new();
                dir_opts.recursive(true).mode(DEFAULT_FILE_MODE);
                destdir.create_dir_with(parent.as_std_path(), &dir_opts)?;
            }
            // remove changed file before copying
            destdir
                .remove_file_optional(path_tmp.as_std_path())
                .with_context(|| format!("removing {path_tmp} before copying"))?;
        }
        updates.insert(first_dir, first_dir_tmp);
        srcdir
            .copy(src_path.as_std_path(), destdir, path_tmp.as_std_path())
            .with_context(|| format!("copying {:?} to {:?}", src_path, path_tmp))?;
    }

    // do local exchange or rename
    for (dst, tmp) in updates.iter() {
        let dst = dst.as_std_path();
        log::trace!("doing local exchange for {} and {:?}", tmp, dst);
        if destdir.exists(dst) {
            use rustix::fs::{renameat_with, RenameFlags};

            renameat_with(&destdir, tmp, &destdir, dst, RenameFlags::EXCHANGE)
                .with_context(|| format!("exchange for {} and {:?}", tmp, dst))?;
        } else {
            destdir
                .rename(tmp, destdir, dst)
                .with_context(|| format!("rename for {} and {:?}", tmp, dst))?;
        }
        crate::try_fail_point!("update::exchange");
    }
    // Ensure all of the updates & changes are written persistently to disk
    if !opts.skip_sync {
        rustix::fs::syncfs(destdir.reopen_as_ownedfd()?)?;
    }

    // finally remove the temp dir
    for (_, tmp) in updates.iter() {
        log::trace!("cleanup: {}", tmp);
        // [`remove_all`] from openat is essentially [`remove_all_optional`]
        destdir.remove_all_optional(tmp).context("clean up temp")?;
    }
    // A second full filesystem sync to narrow any races rather than
    // waiting for writeback to kick in.
    if !opts.skip_sync {
        fsfreeze_thaw_cycle(destdir.reopen_as_ownedfd()?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use cap_std::ambient_authority;

    use cap_std::fs::{DirBuilder, DirBuilderExt, Permissions, PermissionsExt};

    use super::*;
    use std::fs;
    use std::path::Path;

    fn run_diff(a: &Dir, b: &Dir) -> Result<FileTreeDiff> {
        let ta = FileTree::new_from_dir(a, None)?;
        let tb = FileTree::new_from_dir(b, None)?;
        let diff = ta.diff(&tb)?;
        Ok(diff)
    }

    fn test_one_apply<AP: AsRef<Path>, BP: AsRef<Path>>(
        a: AP,
        b: BP,
        opts: Option<&ApplyUpdateOptions>,
    ) -> Result<()> {
        let a = a.as_ref();
        let b = b.as_ref();
        let t = tempfile::tempdir()?;
        let c = t.path().join("c");
        let r = std::process::Command::new("cp")
            .arg("-rp")
            .args([a, &c])
            .status()?;
        if !r.success() {
            bail!("failed to cp");
        };
        let c = Dir::open_ambient_dir(&c, ambient_authority())?;
        let da = Dir::open_ambient_dir(a, ambient_authority())?;
        let db = Dir::open_ambient_dir(b, ambient_authority())?;
        let ta = FileTree::new_from_dir(&da, None)?;
        let tb = FileTree::new_from_dir(&db, None)?;
        let diff = ta.diff(&tb)?;
        let rdiff = tb.diff(&ta)?;
        assert_eq!(diff.count(), rdiff.count());
        assert_eq!(diff.additions.len(), rdiff.removals.len());
        assert_eq!(diff.changes.len(), rdiff.changes.len());
        apply_diff(&db, &c, &diff, opts)?;
        let tc = FileTree::new_from_dir(&c, None)?;
        let newdiff = tb.diff(&tc)?;
        let skip_removals = opts.map(|o| o.skip_removals).unwrap_or(false);
        if skip_removals {
            let n = newdiff.count();
            if n != 0 {
                assert_eq!(n, diff.removals.len());
            }
            for f in diff.removals.iter() {
                assert!(c.exists(f));
                assert!(da.exists(f));
            }
        } else {
            assert_eq!(newdiff.count(), 0);
        }
        Ok(())
    }

    fn test_apply<AP: AsRef<Path>, BP: AsRef<Path>>(a: AP, b: BP) -> Result<()> {
        let a = a.as_ref();
        let b = b.as_ref();
        let skip_removals = ApplyUpdateOptions {
            skip_removals: true,
            ..Default::default()
        };
        test_one_apply(a, b, None).context("testing apply (with removals)")?;
        test_one_apply(a, b, Some(&skip_removals)).context("testing apply (skipping removals)")?;
        Ok(())
    }

    #[test]
    fn test_filetree() -> Result<()> {
        let tmpd = tempfile::tempdir()?;
        let p = tmpd.path();
        let pa = p.join("a");
        let pb = p.join("b");
        std::fs::create_dir(&pa)?;
        std::fs::create_dir(&pb)?;
        let a = Dir::open_ambient_dir(&pa, ambient_authority())?;
        let b = Dir::open_ambient_dir(&pb, ambient_authority())?;
        let diff = run_diff(&a, &b)?;
        assert_eq!(diff.count(), 0);
        let mut dir_builder = DirBuilder::new();
        dir_builder.recursive(true).mode(0o755);
        a.create_dir_with("foo", &dir_builder)?;
        let diff = run_diff(&a, &b)?;
        assert_eq!(diff.count(), 0);
        {
            a.atomic_write_with_perms(
                "foo/bar",
                "foobarcontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;
        }
        let diff = run_diff(&a, &b)?;
        assert_eq!(diff.count(), 1);
        assert_eq!(diff.removals.len(), 1);
        let ta = FileTree::new_from_dir(&a, None)?;
        let tb = FileTree::new_from_dir(&b, None)?;
        let cdiff = ta.changes(&tb)?;
        assert_eq!(cdiff.count(), 1);
        assert_eq!(cdiff.removals.len(), 1);
        let udiff = ta.updates(&tb)?;
        assert_eq!(udiff.count(), 0);
        test_apply(&pa, &pb).context("testing apply 1")?;
        let rdiff = ta.relative_diff_to(&b)?;
        assert_eq!(rdiff.removals.len(), cdiff.removals.len());

        b.create_dir_with("foo", &dir_builder)?;
        {
            b.atomic_write_with_perms(
                "foo/bar",
                "foobarcontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;
        }
        let diff = run_diff(&a, &b)?;
        assert_eq!(diff.count(), 0);
        test_apply(&pa, &pb).context("testing apply 2")?;
        {
            b.atomic_write_with_perms(
                "foo/bar",
                "foobarcontents2".as_bytes(),
                Permissions::from_mode(0o644),
            )?;
        }
        let diff = run_diff(&a, &b)?;
        assert_eq!(diff.count(), 1);
        assert_eq!(diff.changes.len(), 1);
        let ta = FileTree::new_from_dir(&a, None)?;
        let rdiff = ta.relative_diff_to(&b)?;
        assert_eq!(rdiff.count(), diff.count());
        assert_eq!(rdiff.changes.len(), diff.changes.len());
        test_apply(&pa, &pb).context("testing apply 3")?;
        Ok(())
    }

    #[test]
    fn test_filetree2() -> Result<()> {
        let tmpd = tempfile::tempdir()?;
        let tmpdp = tmpd.path();
        let relp = "EFI/fedora";
        let a = tmpdp.join("a");
        let b = tmpdp.join("b");
        for d in &[&a, &b] {
            let efidir = d.join(relp);
            fs::create_dir_all(&efidir)?;
            let shimdata = "shim data";
            fs::write(efidir.join("shim.x64"), shimdata)?;
            let grubdata = "grub data";
            fs::write(efidir.join("grub.x64"), grubdata)?;
        }
        fs::write(b.join(relp).join("grub.x64"), "grub data 2")?;
        let newsubp = Path::new(relp).join("subdir");
        fs::create_dir_all(b.join(&newsubp))?;
        fs::write(b.join(&newsubp).join("newgrub.x64"), "newgrub data")?;
        fs::remove_file(b.join(relp).join("shim.x64"))?;
        {
            let a = Dir::open_ambient_dir(&a, ambient_authority())?;
            let b = Dir::open_ambient_dir(&b, ambient_authority())?;
            let ta = FileTree::new_from_dir(&a, None)?;
            let tb = FileTree::new_from_dir(&b, None)?;
            let diff = ta.diff(&tb)?;
            assert_eq!(diff.changes.len(), 1);
            assert_eq!(diff.additions.len(), 1);
            assert_eq!(diff.count(), 3);
            super::apply_diff(&b, &a, &diff, None)?;
        }
        assert_eq!(
            String::from_utf8(std::fs::read(a.join(relp).join("grub.x64"))?)?,
            "grub data 2"
        );
        assert_eq!(
            String::from_utf8(std::fs::read(a.join(&newsubp).join("newgrub.x64"))?)?,
            "newgrub data"
        );
        assert!(!a.join(relp).join("shim.x64").exists());
        // test apply from foo/1.0 and bar/2.0
        {
            let c = tmpdp.join("c");
            let foo = "foo/1.0/EFI/fedora";
            let bar = "bar/2.0/EFI/new";
            for p in [foo, bar] {
                fs::create_dir_all(c.join(p))?;
            }
            // change: "foo/1.0/EFI/fedora/grub.x64"
            fs::write(c.join(foo).join("grub.x64"), "grub data 3")?;
            // addition: "bar/2.0/EFI/new/newfile"
            fs::write(c.join(bar).join("newfile"), "filedata")?;
            let a = Dir::open_ambient_dir(&a.join("EFI"), ambient_authority())?;
            let c = Dir::open_ambient_dir(&c, ambient_authority())?;
            let ta = FileTree::new_from_dir(&a, None)?;
            let tc = FileTree::new_from_dir(&c, None)?;
            let diff = ta.diff(&tc)?;
            assert_eq!(diff.changes.len(), 1);
            assert_eq!(diff.additions.len(), 1);
            assert_eq!(diff.count(), 3);
            super::apply_diff(&c, &a, &diff, None)?;
        }
        assert_eq!(
            String::from_utf8(std::fs::read(a.join(relp).join("grub.x64"))?)?,
            "grub data 3"
        );
        assert_eq!(
            String::from_utf8(std::fs::read(a.join("EFI/new").join("newfile"))?)?,
            "filedata"
        );
        assert!(!a.join(newsubp).join("newgrub.x64").exists());
        Ok(())
    }
    #[test]
    fn test_get_first_dir() -> Result<()> {
        // test path
        let path = Utf8Path::new("foo/subdir/bar");
        let (tp, tp_tmp) = get_first_dir(path)?;
        assert_eq!(tp, Utf8Path::new("foo"));
        assert_eq!(tp_tmp, ".btmp.foo");
        // test file
        let path = Utf8Path::new("testfile");
        let (tp, tp_tmp) = get_first_dir(path)?;
        assert_eq!(tp, Utf8Path::new("testfile"));
        assert_eq!(tp_tmp, ".btmp.testfile");
        Ok(())
    }
    #[test]
    fn test_get_dest_efi_path() -> Result<()> {
        let test_cases = [
            ("foo/1.0/EFI/vendor/test.efi", "vendor/test.efi"),
            ("vendor/test.efi", "vendor/test.efi"),
            ("EFI/vendor/test.efi", "EFI/vendor/test.efi"),
            (
                "bar/foo/1.0/EFI/vendor/test.efi",
                "bar/foo/1.0/EFI/vendor/test.efi",
            ),
        ];

        for (input, expected) in test_cases {
            let path = Utf8Path::new(input);
            assert_eq!(get_dest_efi_path(path), Utf8Path::new(expected));
        }
        Ok(())
    }

    #[test]
    fn test_new_from_dir_skips_excluded_dirs() -> Result<()> {
        let tmpd = tempfile::tempdir()?;
        let p = tmpd.path();
        std::fs::create_dir_all(p.join("grub2"))?;
        std::fs::create_dir_all(p.join("systemd-boot/sub"))?;
        // A symlink inside the excluded directory must not be validated
        std::os::unix::fs::symlink("target", p.join("systemd-boot/sub/link"))?;
        // A regular file inside the excluded directory must not be hashed
        // into the tree
        std::fs::write(p.join("systemd-boot/sub/file"), "excluded")?;
        std::fs::write(p.join("grub2/bootloader"), "payload")?;

        let d = Dir::open_ambient_dir(p, ambient_authority())?;
        let tree = FileTree::new_from_dir(&d, Some(vec!["systemd-boot"]))?;
        assert_eq!(tree.children.len(), 1);
        assert!(tree.children.contains_key("grub2/bootloader"));

        // A symlink outside the excluded directories is still refused
        std::os::unix::fs::symlink("target", p.join("grub2/link"))?;
        let err = FileTree::new_from_dir(&d, Some(vec!["systemd-boot"]))
            .expect_err("symlink in an included directory must fail");
        assert!(err.to_string().contains("symbolic link"));
        Ok(())
    }

    #[test]
    fn test_cleanup_tmp() -> Result<()> {
        let tmpd = tempfile::tempdir()?;
        let p = tmpd.path();
        let pa = p.join("a/.btmp.a");
        let pb = p.join(".btmp.b/b");
        std::fs::create_dir_all(&pa)?;
        std::fs::create_dir_all(&pb)?;
        let dp = Dir::open_ambient_dir(p, ambient_authority())?;
        {
            dp.atomic_write_with_perms(
                "a/foo",
                "foocontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;

            dp.atomic_write_with_perms(
                "a/.btmp.foo",
                "foocontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;

            dp.atomic_write_with_perms(
                ".btmp.b/foo",
                "foocontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;
        }
        assert!(dp.exists("a/.btmp.a"));
        assert!(dp.exists("a/foo"));
        assert!(dp.exists("a/.btmp.foo"));
        assert!(dp.exists("a/.btmp.a"));
        assert!(dp.exists(".btmp.b/b"));
        assert!(dp.exists(".btmp.b/foo"));
        cleanup_tmp(&dp)?;
        assert!(!dp.exists("a/.btmp.a"));
        assert!(dp.exists("a/foo"));
        assert!(!dp.exists("a/.btmp.foo"));
        assert!(!dp.exists(".btmp.b"));
        Ok(())
    }
    // Waiting on https://github.com/rust-lang/rust/pull/125692
    #[cfg(not(target_env = "musl"))]
    #[test]
    fn test_apply_with_file() -> Result<()> {
        let tmpd = tempfile::tempdir()?;
        let p = tmpd.path();
        let pa = p.join("a");
        let pb = p.join("b");
        std::fs::create_dir(&pa)?;
        std::fs::create_dir(&pb)?;
        let a = Dir::open_ambient_dir(&pa, ambient_authority())?;
        let b = Dir::open_ambient_dir(&pb, ambient_authority())?;

        let mut dir_builder = DirBuilder::new();
        dir_builder.recursive(true).mode(0o755);

        a.create_dir_with("foo", &dir_builder)?;
        a.create_dir_with("bar", &dir_builder)?;

        let foo = Path::new("foo/bar");
        let bar = Path::new("bar/foo");
        let testfile = "testfile";
        {
            a.atomic_write_with_perms(
                foo,
                "foocontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;

            a.atomic_write_with_perms(
                bar,
                "barcontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;

            a.atomic_write_with_perms(
                testfile,
                "testfilecontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;
        }

        let diff = run_diff(&a, &b)?;
        assert_eq!(diff.count(), 3);
        b.create_dir_with("foo", &dir_builder)?;
        {
            b.atomic_write_with_perms(
                foo,
                "foocontents".as_bytes(),
                Permissions::from_mode(0o644),
            )?;
        }
        let b_btime_foo = fs::metadata(pb.join(foo))?.created()?;

        {
            let diff = run_diff(&b, &a)?;
            assert_eq!(diff.count(), 2);
            apply_diff(&a, &b, &diff, None).context("test additional files")?;
            assert_eq!(
                String::from_utf8(std::fs::read(pb.join(testfile))?)?,
                "testfilecontents"
            );
            assert_eq!(
                String::from_utf8(std::fs::read(pb.join(bar))?)?,
                "barcontents"
            );
            // creation time is not changed for unchanged file
            let b_btime_foo_new = fs::metadata(pb.join(foo))?.created()?;
            assert_eq!(b_btime_foo_new, b_btime_foo);
        }
        {
            fs::write(pa.join(testfile), "newtestfile")?;
            fs::write(pa.join(bar), "newbar")?;
            let diff = run_diff(&b, &a)?;
            assert_eq!(diff.count(), 2);
            apply_diff(&a, &b, &diff, None).context("test changed files")?;
            assert_eq!(
                String::from_utf8(std::fs::read(pb.join(testfile))?)?,
                "newtestfile"
            );
            assert_eq!(String::from_utf8(std::fs::read(pb.join(bar))?)?, "newbar");
            // creation time is not changed for unchanged file
            let b_btime_foo_new = fs::metadata(pb.join(foo))?.created()?;
            assert_eq!(b_btime_foo_new, b_btime_foo);
        }
        {
            b.remove_file(testfile)?;
            let ta = FileTree::new_from_dir(&a, None)?;
            let diff = ta.relative_diff_to(&b)?;
            assert_eq!(diff.count(), 1);
            assert_eq!(diff.removals.len(), 1);
            apply_diff(&a, &b, &diff, None).context("test removed files with relative_diff")?;
            assert_eq!(b.exists(testfile), false);
            // creation time is not changed for unchanged file
            let b_btime_foo_new = fs::metadata(pb.join(foo))?.created()?;
            assert_eq!(b_btime_foo_new, b_btime_foo);
        }
        {
            a.remove_file(bar)?;
            let diff = run_diff(&b, &a)?;
            assert_eq!(diff.count(), 2);
            apply_diff(&a, &b, &diff, None).context("test removed files")?;
            assert_eq!(b.exists(testfile), true);
            assert_eq!(b.exists(bar), false);
            let diff = run_diff(&b, &a)?;
            assert_eq!(diff.count(), 0);
            // creation time is not changed for unchanged file
            let b_btime_foo_new = fs::metadata(pb.join(foo))?.created()?;
            assert_eq!(b_btime_foo_new, b_btime_foo);
        }
        Ok(())
    }

    /// Copies of one file in several components are recorded once. Different
    /// files at one destination are refused, since the copy would keep one of
    /// them, depending on the order.
    #[test]
    fn test_new_from_dir_one_file_per_destination() -> anyhow::Result<()> {
        let td = tempfile::tempdir()?;
        let root = td.path();
        for (component, contents) in [("grub2", "same"), ("shim", "same"), ("aa-extra", "same")] {
            let dir = root.join(component).join("1/EFI/fedora");
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("notes.txt"), contents)?;
        }
        let dir = cap_std::fs::Dir::open_ambient_dir(root, ambient_authority())?;
        let tree = FileTree::new_from_dir(&dir, None)?;
        let notes = &tree.children["fedora/notes.txt"];
        assert_eq!(
            notes.source.as_deref(),
            Some("aa-extra/1/EFI/fedora/notes.txt")
        );
        std::fs::write(root.join("shim/1/EFI/fedora/notes.txt"), "other")?;
        let err = FileTree::new_from_dir(&dir, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "aa-extra/1/EFI/fedora/notes.txt and shim/1/EFI/fedora/notes.txt would both be installed as fedora/notes.txt, with different contents"
        );
        Ok(())
    }

    /// The file tree refuses bootupd's temporary prefix in any case.
    #[test]
    fn test_new_from_dir_refuses_tmp_names() -> anyhow::Result<()> {
        let td = tempfile::tempdir()?;
        std::fs::create_dir_all(td.path().join(".BTMP.tools"))?;
        std::fs::write(td.path().join(".BTMP.tools/note.txt"), "")?;
        let dir = cap_std::fs::Dir::open_ambient_dir(td.path(), ambient_authority())?;
        let err = FileTree::new_from_dir(&dir, None).unwrap_err();
        assert!(err.to_string().contains("temporary prefix"), "{err}");
        Ok(())
    }

    /// `apply_diff` refuses to stage into a directory that only differs from
    /// its temporary name in case, which it would reuse on the ESP, and leaves
    /// alone other names that look like temporary ones.
    #[test]
    fn test_apply_diff_refuses_tmp_name_in_another_case() -> anyhow::Result<()> {
        let td = tempfile::tempdir()?;
        let (src, dst) = (td.path().join("src"), td.path().join("dst"));
        std::fs::create_dir_all(src.join("fedora"))?;
        std::fs::write(src.join("fedora/new.efi"), "new")?;
        std::fs::create_dir_all(dst.join(".BTMP.fedora"))?;
        let srcd = cap_std::fs::Dir::open_ambient_dir(&src, ambient_authority())?;
        let dstd = cap_std::fs::Dir::open_ambient_dir(&dst, ambient_authority())?;
        let diff = FileTreeDiff {
            additions: ["fedora/new.efi".to_string()].into(),
            removals: Default::default(),
            changes: Default::default(),
        };
        let opts = ApplyUpdateOptions {
            skip_sync: true,
            ..Default::default()
        };
        let err = apply_diff(&srcd, &dstd, &diff, Some(&opts)).unwrap_err();
        assert_eq!(
            err.to_string(),
            ".BTMP.fedora has the name of a temporary entry that bootupd needs to apply these changes"
        );
        assert!(!dst.join("fedora").exists());
        // Another such name is not in the way, and stays as it is.
        std::fs::rename(dst.join(".BTMP.fedora"), dst.join(".BTMP.tools"))?;
        std::fs::write(dst.join(".BTMP.tools/note.txt"), "kept")?;
        apply_diff(&srcd, &dstd, &diff, Some(&opts))?;
        assert_eq!(std::fs::read_to_string(dst.join("fedora/new.efi"))?, "new");
        assert_eq!(
            std::fs::read_to_string(dst.join(".BTMP.tools/note.txt"))?,
            "kept"
        );
        Ok(())
    }

    /// A directory that an earlier update emptied stays, but is not in the
    /// file tree, so only apply_diff can refuse to replace it with a file.
    #[test]
    fn test_apply_diff_refuses_file_over_directory() -> anyhow::Result<()> {
        let td = tempfile::tempdir()?;
        let (src, dst) = (td.path().join("src"), td.path().join("dst"));
        std::fs::create_dir_all(src.join("fedora"))?;
        std::fs::write(src.join("fedora/assets"), "now a file")?;
        std::fs::create_dir_all(dst.join("fedora/assets"))?;
        std::fs::write(dst.join("obsolete.txt"), "obsolete")?;
        let srcd = cap_std::fs::Dir::open_ambient_dir(&src, ambient_authority())?;
        let dstd = cap_std::fs::Dir::open_ambient_dir(&dst, ambient_authority())?;
        let diff = FileTreeDiff {
            additions: ["fedora/assets".to_string()].into(),
            removals: ["obsolete.txt".to_string()].into(),
            changes: Default::default(),
        };
        let opts = ApplyUpdateOptions {
            skip_sync: true,
            ..Default::default()
        };
        let err = apply_diff(&srcd, &dstd, &diff, Some(&opts)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "fedora/assets is a directory, which these changes would replace with a file"
        );
        // Nothing was removed or staged.
        assert!(dst.join("obsolete.txt").exists());
        assert!(dst.join("fedora/assets").is_dir());
        assert!(!dst.join(".btmp.fedora").exists());
        Ok(())
    }

    /// The check for a directory where a file goes must not refuse a file
    /// that becomes a directory, which staging applies by removing it first.
    #[test]
    fn test_apply_diff_file_to_directory() -> anyhow::Result<()> {
        let td = tempfile::tempdir()?;
        let (src, dst) = (td.path().join("src"), td.path().join("dst"));
        std::fs::create_dir_all(src.join("fedora/assets"))?;
        std::fs::write(src.join("fedora/assets/new.txt"), "new")?;
        std::fs::create_dir_all(dst.join("fedora"))?;
        std::fs::write(dst.join("fedora/assets"), "was a file")?;
        let srcd = cap_std::fs::Dir::open_ambient_dir(&src, ambient_authority())?;
        let dstd = cap_std::fs::Dir::open_ambient_dir(&dst, ambient_authority())?;
        let diff = FileTreeDiff {
            additions: ["fedora/assets/new.txt".to_string()].into(),
            removals: ["fedora/assets".to_string()].into(),
            changes: Default::default(),
        };
        let opts = ApplyUpdateOptions {
            skip_sync: true,
            ..Default::default()
        };
        apply_diff(&srcd, &dstd, &diff, Some(&opts))?;
        assert_eq!(
            std::fs::read_to_string(dst.join("fedora/assets/new.txt"))?,
            "new"
        );
        Ok(())
    }

    /// A removal of another ancestor does not clear the file that is in the
    /// way, which staging could not remove.
    #[test]
    fn test_apply_diff_refuses_file_it_does_not_remove() -> anyhow::Result<()> {
        let td = tempfile::tempdir()?;
        let (src, dst) = (td.path().join("src"), td.path().join("dst"));
        std::fs::create_dir_all(src.join("fedora/assets/notes"))?;
        std::fs::write(src.join("fedora/assets/notes/new.txt"), "new")?;
        std::fs::create_dir_all(dst.join("fedora"))?;
        std::fs::write(dst.join("fedora/assets"), "a file")?;
        std::fs::write(dst.join("obsolete.txt"), "obsolete")?;
        let srcd = cap_std::fs::Dir::open_ambient_dir(&src, ambient_authority())?;
        let dstd = cap_std::fs::Dir::open_ambient_dir(&dst, ambient_authority())?;
        let diff = FileTreeDiff {
            additions: ["fedora/assets/notes/new.txt".to_string()].into(),
            removals: [
                "fedora/assets/notes".to_string(),
                "obsolete.txt".to_string(),
            ]
            .into(),
            changes: Default::default(),
        };
        let opts = ApplyUpdateOptions {
            skip_sync: true,
            ..Default::default()
        };
        let err = apply_diff(&srcd, &dstd, &diff, Some(&opts)).unwrap_err();
        assert_eq!(err.to_string(), "checking for fedora/assets/notes/new.txt");
        // Nothing was removed or staged.
        assert!(dst.join("obsolete.txt").exists());
        assert!(dst.join("fedora/assets").is_file());
        assert!(!dst.join(".btmp.fedora").exists());
        Ok(())
    }

    #[test]
    fn test_fat_key() {
        let key = |path: &str| fat_key(std::path::Path::new(path));
        assert_eq!(key("Fedora/GRUBX64.EFI"), b"fedora/grubx64.efi");
        assert_eq!(key("fedora./grubx64.efi.."), key("FEDORA/GRUBX64.EFI"));
        assert_ne!(key("fedora/a.b"), key("fedora/ab"));
        assert_eq!(key("..."), b"");
    }

    /// The file tree names the file it refuses by its path.
    #[test]
    fn test_new_from_dir_names_what_it_refuses() -> anyhow::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let td = tempfile::tempdir()?;
        let dir = td.path().join("shim/1/EFI/fedora");
        std::fs::create_dir_all(&dir)?;
        let not_utf8 = std::ffi::OsStr::from_bytes(b"notes-\xff.txt");
        std::fs::write(dir.join(not_utf8), "")?;
        let root = cap_std::fs::Dir::open_ambient_dir(td.path(), ambient_authority())?;
        let err = FileTree::new_from_dir(&root, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "File shim/1/EFI/fedora/notes-\u{FFFD}.txt has a name that is not UTF-8"
        );
        std::fs::remove_file(dir.join(not_utf8))?;
        std::os::unix::fs::symlink("shimx64.efi", dir.join("alias.efi"))?;
        let err = FileTree::new_from_dir(&root, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Unsupported symbolic link shim/1/EFI/fedora/alias.efi"
        );
        Ok(())
    }

    /// A removal alone also stages under a temporary name, which another
    /// spelling on the ESP must not take.
    #[test]
    fn test_apply_diff_refuses_tmp_name_for_a_removal() -> anyhow::Result<()> {
        let td = tempfile::tempdir()?;
        let (src, dst) = (td.path().join("src"), td.path().join("dst"));
        std::fs::create_dir_all(&src)?;
        std::fs::create_dir_all(dst.join("fedora"))?;
        std::fs::write(dst.join("fedora/old.txt"), "old")?;
        std::fs::create_dir_all(dst.join(".BTMP.fedora"))?;
        let srcd = cap_std::fs::Dir::open_ambient_dir(&src, ambient_authority())?;
        let dstd = cap_std::fs::Dir::open_ambient_dir(&dst, ambient_authority())?;
        let diff = FileTreeDiff {
            additions: Default::default(),
            removals: ["fedora/old.txt".to_string()].into(),
            changes: Default::default(),
        };
        let opts = ApplyUpdateOptions {
            skip_sync: true,
            ..Default::default()
        };
        let err = apply_diff(&srcd, &dstd, &diff, Some(&opts)).unwrap_err();
        assert_eq!(
            err.to_string(),
            ".BTMP.fedora has the name of a temporary entry that bootupd needs to apply these changes"
        );
        assert!(dst.join("fedora/old.txt").exists());
        Ok(())
    }

    /// A file where a new file needs a directory, which the diff does not
    /// remove, is refused before anything changes.
    #[test]
    fn test_apply_diff_refuses_file_in_the_way() -> anyhow::Result<()> {
        let td = tempfile::tempdir()?;
        let (src, dst) = (td.path().join("src"), td.path().join("dst"));
        std::fs::create_dir_all(src.join("fedora/assets"))?;
        std::fs::write(src.join("fedora/assets/new.txt"), "new")?;
        std::fs::create_dir_all(dst.join("fedora"))?;
        std::fs::write(dst.join("fedora/assets"), "a file")?;
        std::fs::write(dst.join("obsolete.txt"), "obsolete")?;
        let srcd = cap_std::fs::Dir::open_ambient_dir(&src, ambient_authority())?;
        let dstd = cap_std::fs::Dir::open_ambient_dir(&dst, ambient_authority())?;
        let removals = [
            ["obsolete.txt".to_string()].into(),
            ["obsolete.txt".to_string(), "fedora/assets".to_string()].into(),
        ];
        // Without removing the file, or while skipping removals
        for (removals, skip_removals) in removals.into_iter().zip([false, true]) {
            let diff = FileTreeDiff {
                additions: ["fedora/assets/new.txt".to_string()].into(),
                removals,
                changes: Default::default(),
            };
            let opts = ApplyUpdateOptions {
                skip_sync: true,
                skip_removals,
            };
            let err = apply_diff(&srcd, &dstd, &diff, Some(&opts)).unwrap_err();
            assert_eq!(err.to_string(), "checking for fedora/assets/new.txt");
            assert!(dst.join("obsolete.txt").exists());
            assert!(dst.join("fedora/assets").is_file());
            assert!(!dst.join(".btmp.fedora").exists());
        }
        Ok(())
    }
}
