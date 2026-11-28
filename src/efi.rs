/*
 * Copyright (C) 2020 Red Hat, Inc.
 *
 * SPDX-License-Identifier: Apache-2.0
 */

use std::cell::RefCell;
use std::collections::{hash_map, HashMap};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use bootc_internal_mount::tempmount::TempMount;
use bootc_internal_utils::CommandRunExt;
use camino::{Utf8Path, Utf8PathBuf};
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use cap_std_ext::cap_std;
use cap_std_ext::dirext::CapStdExtDirExt;
use fn_error_context::context;
use os_release::OsRelease;
use rustix::mount::MountFlags;
use rustix::path::Arg;
use rustix::{fd::AsFd, fd::BorrowedFd, fs::StatVfsMountFlags};
use walkdir::WalkDir;

use bootc_internal_blockdev::Device;

use crate::bootloader::{get_bootloader, Bootloader};
use crate::bootupd::{PayloadBootloaders, RootContext, Sysroot};
use crate::freezethaw::fsfreeze_thaw_cycle;
use crate::model::*;
use crate::ostreeutil;
use crate::util;
use crate::util::get_metadata_timestamp;
use crate::{component::*, packagesystem::*};
use crate::{filetree, grubconfigs};

/// Well-known paths to the ESP that may have been mounted external to us.
pub(crate) const ESP_MOUNTS: &[&str] = &["boot/efi", "efi", "boot"];

/// New efi dir under usr/lib
const EFILIB: &str = "usr/lib/efi";

/// The binary to change EFI boot ordering
const EFIBOOTMGR: &str = "efibootmgr";
#[cfg(target_arch = "aarch64")]
pub(crate) const SHIM: &str = "shimaa64.efi";

#[cfg(target_arch = "x86_64")]
pub(crate) const SHIM: &str = "shimx64.efi";

#[cfg(target_arch = "riscv64")]
pub(crate) const SHIM: &str = "shimriscv64.efi";

/// The bootloader binary, which every bootloader names grub<arch>.efi
/// because that name is baked into the shim
#[cfg(target_arch = "x86_64")]
pub(crate) const BOOTLOADER_BIN: &str = "grubx64.efi";

#[cfg(target_arch = "aarch64")]
pub(crate) const BOOTLOADER_BIN: &str = "grubaa64.efi";

#[cfg(target_arch = "riscv64")]
pub(crate) const BOOTLOADER_BIN: &str = "grubriscv64.efi";

/// The mount path for uefi
const EFIVARFS: &str = "/sys/firmware/efi/efivars";

/// Systemd boot loader info EFI variable names
const LOADER_INFO_VAR_STR: &str = "LoaderInfo-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
const STUB_INFO_VAR_STR: &str = "StubInfo-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

/// The options of cp command for installation
const OPTIONS: &[&str] = &["-rp", "--reflink=auto"];

/// Check if the given path is a mount point via statx(MOUNT_ROOT).
fn is_mount_point(path: &Path) -> Result<bool> {
    use rustix::fs::{AtFlags, StatxAttributes, StatxFlags};
    // See https://github.com/coreos/cap-std-ext/blob/5493d689/src/dirext.rs#L514
    // CWD is unused here because callers always pass absolute paths.
    let r = rustix::fs::statx(
        rustix::fs::CWD,
        path,
        AtFlags::NO_AUTOMOUNT | AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::empty(),
    )?;
    if r.stx_attributes_mask.contains(StatxAttributes::MOUNT_ROOT) {
        Ok(r.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
    } else {
        anyhow::bail!(
            "could not determine if {path:?} is a mount point (kernel too old for MOUNT_ROOT)"
        )
    }
}

/// Return `true` if the system is booted via EFI
#[context("Checking if system is EFI booted")]
pub(crate) fn is_efi_booted() -> Result<bool> {
    Path::new("/sys/firmware/efi")
        .try_exists()
        .map_err(Into::into)
}

#[derive(Default, Debug)]
pub(crate) struct Efi {
    mountpoint: RefCell<Option<PathBuf>>,
    /// Guard for ESP mounted at a temporary location
    tempmount_guard: RefCell<Option<TempMount>>,
}

/// Mount flags shared by all ESP mounts: non-executable, no setuid.
const ESP_MOUNT_FLAGS: MountFlags =
    MountFlags::from_bits_retain(MountFlags::NOEXEC.bits() | MountFlags::NOSUID.bits());

/// FAT mount options: owner-only permissions on files (0600) and dirs (0700).
const ESP_MOUNT_DATA: &std::ffi::CStr = c"fmask=0177,dmask=0077";

/// Mount the ESP from the provided device into a temporary directory.
pub(crate) fn mount_esp(device: &str) -> Result<TempMount> {
    TempMount::mount_dev(device, "vfat", ESP_MOUNT_FLAGS, Some(ESP_MOUNT_DATA))
}

impl Efi {
    #[context("Searching common ESP mountpoints")]
    fn search_common_esp_mountpoints(&self, root: &Path) -> Result<Option<PathBuf>> {
        for &mnt in ESP_MOUNTS.iter() {
            let path = root.join(mnt);
            if !path.exists() {
                continue;
            }

            let st = rustix::fs::statfs(&path)?;
            if st.f_type == libc::MSDOS_SUPER_MAGIC {
                // Verify this is actually a mount point, not just a subdirectory
                // on a vfat filesystem. Compare device IDs: a mount point has a
                // different device than its parent. Without this check, a vfat
                // subdirectory (e.g. /boot/efi on a vfat /boot) could be
                // misidentified as a mounted ESP.
                if !is_mount_point(&path)? {
                    // Same device as parent - this is a subdirectory, not a mount point
                    log::debug!("Skipping {path:?}: vfat but not a mount point");
                    continue;
                }
                util::ensure_writable_mount(&path)?;
                return Ok(Some(path));
            }
        }

        Ok(None)
    }

    /// Get mounted point for ESP
    /// NOTE: This function only searches the common ESP mountpoints and returns
    /// the path of the mountpoint, if there is one
    #[context("Getting mounted ESP")]
    pub(crate) fn get_mounted_esp(&self, root: &Path) -> Result<Option<PathBuf>> {
        let Some(mnt) = self.search_common_esp_mountpoints(root)? else {
            return Ok(None);
        };

        // Only borrow mutably if we found a mount point
        log::debug!("Reusing existing mount point {mnt:?}");
        *self.mountpoint.borrow_mut() = Some(mnt.clone());
        Ok(Some(mnt))
    }

    /// Mount the passed esp_device, return mount point
    #[context("Mounting ESP device at {}", root.display())]
    pub(crate) fn mount_esp_device(&self, root: &Path, esp_device: &Path) -> Result<PathBuf> {
        match self.search_common_esp_mountpoints(root)? {
            Some(mnt) => {
                log::debug!("Mounted at {:?}", mnt);
                *self.mountpoint.borrow_mut() = Some(mnt.clone());
                Ok(mnt)
            }
            None => {
                // If the ESP isn't already mounted at /boot, /boot/efi mount it at a temporary point
                // This is so that we don't shadow existing files in the above directories
                let esp_mount = mount_esp(
                    esp_device
                        .as_str()
                        .context("Converting esp_device path to str")?,
                )
                .context("Creating temp ESP mount")?;

                let mnt_path = esp_mount.dir.path().to_path_buf();
                *self.mountpoint.borrow_mut() = Some(mnt_path.clone());
                *self.tempmount_guard.borrow_mut() = Some(esp_mount);

                Ok(mnt_path)
            }
        }
    }

    /// Returns the ESP's mountpoint if present
    pub(crate) fn get_esp_mountpoint(&self) -> std::cell::Ref<'_, Option<PathBuf>> {
        self.mountpoint.borrow()
    }

    /// Checks if we have already mounted the ESP
    /// If not, checks if the ESP is mounted at common mountpoints, i.e. /boot, /boot/efi
    /// Else, mounts the ESP at a temp path
    #[context("Ensuring mounted ESP")]
    pub(crate) fn ensure_mounted_esp(&self, root: &Path, esp_device: &Path) -> Result<PathBuf> {
        if let Some(mountpoint) = self.mountpoint.borrow().as_deref() {
            return Ok(mountpoint.to_owned());
        }
        let destdir = if let Some(destdir) = self.get_mounted_esp(Path::new(root))? {
            destdir
        } else {
            self.mount_esp_device(root, esp_device)?
        };
        Ok(destdir)
    }

    pub(crate) fn unmount(&self) -> Result<()> {
        if let Some(tmpmount) = self.tempmount_guard.borrow_mut().take() {
            drop(tmpmount);
            log::trace!("Dropped tempmount");
        }

        *self.mountpoint.borrow_mut() = None;

        Ok(())
    }

    #[context("Updating EFI firmware variables")]
    fn update_firmware(&self, device: &Device, espdir: &Dir, vendordir: &str) -> Result<()> {
        if !is_efi_booted()? {
            log::debug!("Not booted via EFI, skipping firmware update");
            return Ok(());
        }
        let sysroot = Dir::open_ambient_dir("/", cap_std::ambient_authority())?;
        let efi = sysroot
            .open_dir(EFIVARFS.strip_prefix("/").unwrap())
            .context("Opening efivars dir")?;
        let st = rustix::fs::fstatvfs(efi.as_fd())?;
        // Do nothing if efivars is readonly or empty
        // See https://github.com/coreos/bootupd/issues/972
        if st.f_flag.contains(StatVfsMountFlags::RDONLY)
            || std::fs::read_dir(EFIVARFS)?.next().is_none()
        {
            log::info!("Skipped EFI variables update: efivars not writable or empty");
            return Ok(());
        }

        // Check shim exists and return earlier if not
        let shim_path = format!("EFI/{vendordir}/{SHIM}");
        if !espdir.exists(&shim_path) {
            anyhow::bail!("Failed to find {shim_path}");
        }
        let loader = format!("\\EFI\\{vendordir}\\{SHIM}");

        let product_name = get_product_name(&sysroot)?;
        log::debug!("Get product name: '{product_name}'");
        assert!(product_name.len() > 0);

        // Multi-device is handled by the caller: Efi::install() is called once
        // per device in the loop at bootupd.rs install(), so each device's ESP
        // gets its firmware updated individually.
        let esp_part_num = device.get_esp_partition_number()?;

        // clear all the boot entries that match the target name
        clear_efi_target(&product_name)?;
        let device_path = device.path();
        create_efi_boot_entry(&device_path, esp_part_num.trim(), &loader, &product_name)
    }

    /// Returns the [`Dir`] containing the EFI update payload.
    fn get_update_payload_dir(&self, sysroot: Sysroot<'_>) -> Result<Dir> {
        let rel_path = if payload_in_usr_lib_efi(sysroot.path)?
            && get_efi_component_from_usr(sysroot.path, EFILIB, None)?.is_some()
        {
            PathBuf::from(EFILIB)
        } else {
            // Legacy fallback
            component_updatedirname(self)
        };
        sysroot
            .dir
            .open_dir(&rel_path)
            .with_context(|| format!("opening update dir {}", rel_path.display()))
    }

    /// Errors unless the update payload in `src_root` carries `bootloader`
    /// once, which `install` checks before touching the ESP.
    #[context("Cannot install bootloader '{bootloader}'")]
    fn ensure_carried(&self, src_root: &Utf8Path, bootloader: Bootloader) -> Result<()> {
        let carried = carried_bootloaders(src_root)?;
        let Some((_, versions)) = carried.iter().find(|(b, _)| *b == bootloader) else {
            let carried = carried.iter().map(|(b, _)| *b).collect::<Vec<_>>();
            let carried = if carried.is_empty() {
                "no bootloader".to_string()
            } else {
                format!("only {}", bootloader_names(&carried))
            };
            if payload_in_usr_lib_efi(src_root)? {
                anyhow::bail!(
                    "{EFILIB} has no '{}' component holding {BOOTLOADER_BIN}; the update payload carries {carried}",
                    bootloader.efi_component_name()
                );
            }
            // `install` would copy the legacy update directory as a whole,
            // whichever bootloader was requested, but it only carries GRUB.
            anyhow::bail!(
                "the update payload in {} carries {carried}",
                payload_location(src_root)?.display()
            );
        };
        ensure_one_version(bootloader, versions)
    }

    /// Errors unless the update payload in `src_root` has exactly one shim
    /// binary, which can load `bootloader` once installed, see
    /// [`shim_load_problem`]. After copying the payload, `install` takes the
    /// EFI vendor directory from the shim binaries anywhere in the payload, so
    /// it checks this before touching the ESP.
    ///
    /// Unlike the later vendor lookups, this fails on a payload directory that
    /// cannot be read, since one could hide a shim.
    fn ensure_shim(&self, src_root: &Utf8Path, bootloader: Bootloader) -> Result<String> {
        let shim = ensure_single_shim(self.find_shims(src_root.as_std_path(), false)?)?;
        let vendor = efi_vendor(&shim)?;
        if let Some(problem) = shim_load_problem(src_root, bootloader, &shim)? {
            anyhow::bail!("Cannot install bootloader '{bootloader}': {problem}");
        }
        Ok(vendor)
    }

    /// Checks the update payload in `src_root` before `install` touches the
    /// ESP, see [`Component::check_payload`], and returns the file tree that
    /// `install` records for `bootloader`, and the EFI vendor directory of the
    /// shim it checked.
    fn prepare_install(
        &self,
        src_root: &Utf8Path,
        bootloader: Bootloader,
    ) -> Result<(filetree::FileTree, String)> {
        ensure_payload_within(src_root)?;
        self.ensure_carried(src_root, bootloader)?;
        let vendor = self.ensure_shim(src_root, bootloader)?;
        Ok((install_filetree(src_root, bootloader)?, vendor))
    }

    /// The shim binaries in the EFI update payload under `sysroot`, in
    /// `usr/lib/efi`, or else in the legacy update directory, or else, as a
    /// last resort, anywhere in `sysroot`. A directory that cannot be read
    /// fails this, unless `skip_unreadable`. See [`ensure_single_shim`].
    #[context("Looking for {SHIM} in {}", sysroot.display())]
    fn find_shims(&self, sysroot: &Path, skip_unreadable: bool) -> Result<Vec<PathBuf>> {
        let efi_lib = sysroot.join(EFILIB);
        let updates = sysroot.join(component_updatedirname(self));

        let paths: [&Path; 3] = [&efi_lib, &updates, sysroot];
        let target = paths
            .into_iter()
            .find(|p| p.exists())
            .ok_or_else(|| anyhow::anyhow!("Failed to find valid target path"))?;
        find_file_recursive(target, SHIM, skip_unreadable)
    }
}

/// The `usr/lib/efi` components that `install` copies to the ESP for
/// `bootloader`: all but those of other bootloaders. `None` without
/// `usr/lib/efi`, where it copies the legacy update directory instead.
fn install_components(
    src_root: &Utf8Path,
    bootloader: Bootloader,
) -> Result<Option<Vec<EFIComponent>>> {
    if payload_in_usr_lib_efi(src_root)? {
        get_efi_component_from_usr(src_root, EFILIB, Some(bootloader))
    } else {
        Ok(None)
    }
}

/// The file tree that `install` records for `bootloader`, read from the
/// update payload in `src_root`. All of the bootloaders' binaries are named
/// [`BOOTLOADER_BIN`], the name shim loads, so the tree leaves out the other
/// bootloaders' components.
fn install_filetree(src_root: &Utf8Path, bootloader: Bootloader) -> Result<filetree::FileTree> {
    let src = Dir::open_ambient_dir(src_root, ambient_authority())
        .with_context(|| format!("opening source directory {src_root}"))?;
    // Opened within the source root, so that a symbolic link leading out of
    // it fails
    let location = payload_location(src_root)?;
    let dir = src
        .open_dir(&location)
        .with_context(|| format!("opening update dir {}", location.display()))?;
    filetree::FileTree::new_from_dir(&dir, Some(bootloader.dirs_to_skip()))
}

/// Errors when the update payload's directory in `src_root` leads out of it
/// through a symbolic link, which [`install_filetree`] refuses, so that no
/// other check reads outside the source root first. A missing directory is
/// left to those checks.
fn ensure_payload_within(src_root: &Utf8Path) -> Result<()> {
    let src = Dir::open_ambient_dir(src_root, ambient_authority())
        .with_context(|| format!("opening source directory {src_root}"))?;
    let location = payload_location(src_root)?;
    match src.open_dir(&location) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("opening update dir {}", location.display())),
    }
}

/// A directory that `install` copies as the ESP's EFI directory
struct CopySource {
    /// How to name it in messages
    name: String,
    /// Its component in `usr/lib/efi`, `None` for the legacy update directory
    component: Option<String>,
    /// Whether it carries the bootloader being installed
    carries_bootloader: bool,
    path: PathBuf,
}

/// Why `install` cannot install `bootloader` with `shim`, the one shim binary
/// in the update payload in `src_root`, or `None` if it can. It must copy shim
/// for the bootloader to a vendor directory directly below the ESP's EFI
/// directory, and the bootloader's binary to the path that shim loads, the
/// file named [`BOOTLOADER_BIN`] in its own directory, by their exact names,
/// as bootupd's update checks compare them. In `usr/lib/efi`, shim must be in
/// a 'shim' component, which updates require too. `install` must also be able
/// to copy everything it copies, see [`esp_entries`], and record what it
/// copies, see [`untracked_problem`]. Shim and the bootloader may come from
/// different components. Errors only when the payload cannot be read.
fn shim_load_problem(
    src_root: &Utf8Path,
    bootloader: Bootloader,
    shim: &Path,
) -> Result<Option<String>> {
    let wanted = bootloader.efi_component_name();
    // The directories `install` copies, and how to name those that carry the
    // bootloader
    let (copied, holder) = match install_components(src_root, bootloader)? {
        Some(components) => (
            components
                .into_iter()
                .map(|c| CopySource {
                    name: format!("the '{}' component", c.name),
                    carries_bootloader: c.name == wanted,
                    path: src_root.join(&c.path).into_std_path_buf(),
                    component: Some(c.name),
                })
                .collect::<Vec<_>>(),
            format!("the '{wanted}' component"),
        ),
        None => {
            let updates = payload_location(src_root)?;
            let path = src_root.as_std_path().join(&updates);
            // `cp -r` copies a symbolic link as such, which the ESP cannot hold.
            if file_type_at(&path)?.is_some_and(|t| t.is_symlink()) {
                return Ok(Some(format!(
                    "{} is a symbolic link, which cannot be copied to the ESP",
                    updates.display()
                )));
            }
            let name = updates.display().to_string();
            let source = CopySource {
                name: name.clone(),
                component: None,
                carries_bootloader: true,
                path,
            };
            (vec![source], name)
        }
    };
    let Some((source, installed)) = copied.iter().find_map(|source| {
        let installed = shim.strip_prefix(&source.path).ok()?;
        Some((source, installed))
    }) else {
        let dir = shim.parent().unwrap_or(shim);
        return Ok(Some(format!(
            "the update payload has {SHIM} only in {}, which is not installed with it",
            dir.strip_prefix(src_root).unwrap_or(dir).display()
        )));
    };
    // See ensure_boot_components
    if source.component.as_deref().is_some_and(|c| c != "shim") {
        return Ok(Some(format!(
            "{SHIM} is in {}, not in a 'shim' component, which updates require",
            source.name
        )));
    }
    // bootupd takes the vendor directory's name from shim's directory, and
    // registers EFI/<vendor>/<shim> with the firmware.
    let mut parts = installed.iter();
    let (Some(vendor), Some(_), None) = (parts.next(), parts.next(), parts.next()) else {
        return Ok(Some(format!(
            "{SHIM} would be installed as EFI/{}, not directly in a vendor directory such as EFI/fedora",
            installed.display()
        )));
    };
    let untracked = bootloader.dirs_to_skip();
    let entries = match esp_entries(&copied, &untracked)? {
        Ok(entries) => entries,
        Err(problem) => return Ok(Some(problem)),
    };
    if let Some(problem) = untracked_problem(src_root, &untracked)? {
        return Ok(Some(problem));
    }
    let loader = Path::new(vendor).join(BOOTLOADER_BIN);
    match entries.get(&filetree::fat_key(&loader)) {
        Some(entry) if entry.file.is_some() && entry.from_bootloader => {
            if entry.path != loader {
                return Ok(Some(format!(
                    "{SHIM} would load EFI/{}, which {holder} provides only as EFI/{}, a name bootupd's update checks do not recognize",
                    loader.display(),
                    entry.path.display()
                )));
            }
        }
        _ => {
            return Ok(Some(format!(
                "{SHIM} would load EFI/{}, which {holder} does not provide",
                loader.display()
            )));
        }
    }
    Ok(None)
}

/// An entry that `install` creates below the ESP's EFI directory
struct EspEntry {
    /// Its path below EFI in the first directory that provides it
    path: PathBuf,
    /// The file it is copied from, `None` for a directory
    file: Option<PathBuf>,
    /// The name of that directory, see [`CopySource`]
    source: String,
    /// Whether a directory that carries the bootloader provides it
    from_bootloader: bool,
}

/// The entries that `install` creates below the ESP's EFI directory by
/// copying `copied` one over another, by their [`filetree::fat_key`], or why it cannot.
/// The ESP's FAT file system cannot hold symbolic links, special files, or
/// some names, and entries whose names differ only in case or trailing dots
/// are the same entry there. bootupd's file tree and updates compare names
/// exactly, so entries that share an entry must have the same path, and
/// files the same contents too. Nor can a directory directly below EFI end in
/// a dot, which FAT drops while the tree records it, and updates stage the
/// directory under the recorded name. The file tree also leaves out entries
/// named `untracked`, or starting with its temporary prefix, which `install`
/// would still copy, and cannot record names that are not UTF-8. Errors only
/// when the payload cannot be read.
fn esp_entries(
    copied: &[CopySource],
    untracked: &[&str],
) -> Result<std::result::Result<HashMap<Vec<u8>, EspEntry>, String>> {
    let mut entries = HashMap::<Vec<u8>, EspEntry>::new();
    for source in copied {
        for entry in WalkDir::new(&source.path).min_depth(1).sort_by_file_name() {
            let entry = entry.map_err(|e| walk_error(e, &source.path))?;
            let path = entry.path().strip_prefix(&source.path)?.to_path_buf();
            let file_type = entry.file_type();
            let name = entry.file_name();
            let problem = if fat_refuses(name) {
                Some("a name the ESP's FAT file system cannot hold")
            } else if name.to_str().is_none() {
                Some("a name that is not UTF-8, which bootupd cannot record")
            } else if name.to_str().is_some_and(|n| untracked.contains(&n)) {
                Some("named like another bootloader's component, which bootupd would copy but not record")
            } else if fat_short_name_like(name) {
                Some("a name the ESP's FAT file system may give another entry as its short name")
            } else if entry.depth() == 1 && too_long_to_stage(name) {
                Some("a name too long for bootupd to stage when it updates it")
            } else if entry.depth() == 1
                && file_type.is_dir()
                && name.as_encoded_bytes().ends_with(b".")
            {
                Some("a directory name ending in a dot, which the ESP's FAT file system drops, so that updates naming it without the dot would be refused")
            } else if filetree::is_tmp_name(name) {
                Some("a name bootupd reserves for temporary files")
            } else {
                None
            };
            if let Some(problem) = problem {
                return Ok(Err(format!(
                    "{} has EFI/{}, {problem}",
                    source.name,
                    path.display()
                )));
            }
            if file_type.is_symlink() {
                return Ok(Err(format!(
                    "{} has a symbolic link at EFI/{}, which cannot be copied to the ESP",
                    source.name,
                    path.display()
                )));
            } else if !file_type.is_file() && !file_type.is_dir() {
                return Ok(Err(format!(
                    "{} has EFI/{}, which is neither a file nor a directory and cannot be copied to the ESP",
                    source.name,
                    path.display()
                )));
            }
            // The file tree drops the first three parts of a path whose third
            // part is EFI, as in usr/lib/efi, while the legacy update directory
            // is copied as it is.
            if source.component.is_none()
                && file_type.is_file()
                && path.iter().nth(2).is_some_and(|part| part == "EFI")
            {
                let recorded = path.iter().skip(3).collect::<PathBuf>();
                return Ok(Err(format!(
                    "{} has EFI/{}, which bootupd would record as EFI/{}",
                    source.name,
                    path.display(),
                    recorded.display()
                )));
            }
            // FAT keeps file sizes in 32 bits.
            if file_type.is_file()
                && entry
                    .metadata()
                    .map_err(|e| walk_error(e, &source.path))?
                    .len()
                    > u64::from(u32::MAX)
            {
                return Ok(Err(format!(
                    "{} has EFI/{}, a file too large for the ESP's FAT file system",
                    source.name,
                    path.display()
                )));
            }
            let file = file_type.is_file().then(|| entry.path().to_path_buf());
            match entries.entry(filetree::fat_key(&path)) {
                hash_map::Entry::Vacant(vacant) => {
                    vacant.insert(EspEntry {
                        path,
                        file,
                        source: source.name.clone(),
                        from_bootloader: source.carries_bootloader,
                    });
                }
                hash_map::Entry::Occupied(mut occupied) => {
                    let first = occupied.get_mut();
                    let what = match (&first.file, &file) {
                        (None, None) if first.path != path => {
                            Some("directory on the ESP, under two names")
                        }
                        (None, None) => None,
                        (Some(_), Some(_)) if first.path != path => {
                            Some("file on the ESP, under two names")
                        }
                        (Some(a), Some(b)) => (!same_contents(a, b)?)
                            .then_some("file on the ESP, with different contents"),
                        _ => Some("entry on the ESP, one a directory and the other a file"),
                    };
                    if let Some(what) = what {
                        return Ok(Err(format!(
                            "EFI/{} from {} and EFI/{} from {} would be the same {what}",
                            first.path.display(),
                            first.source,
                            path.display(),
                            source.name
                        )));
                    }
                    first.from_bootloader |= source.carries_bootloader;
                }
            }
        }
    }
    Ok(Ok(entries))
}

/// Whether Linux's vfat refuses to create an entry named `name`, as its
/// `vfat_valid_longname` and `vfat_bad_char` do once it has dropped trailing
/// dots: a name that is then empty, ends in a space, has 256 bytes or more,
/// or has a character vfat does not allow, or one of more than 255 UTF-16
/// code units.
fn fat_refuses(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    let name = &bytes[..bytes.iter().rposition(|b| *b != b'.').map_or(0, |i| i + 1)];
    name.is_empty()
        || name.ends_with(b" ")
        || name.len() >= 256
        || name.iter().any(|b| *b < 0x20 || br#"*?<>|":\"#.contains(b))
        || std::str::from_utf8(name).is_ok_and(|n| n.encode_utf16().count() > 255)
}

/// Whether `name`, of an entry directly below EFI, is too long for FAT once
/// [`filetree::apply_diff`] prefixes it with [`filetree::TMP_PREFIX`] to stage
/// an update of it, see [`fat_refuses`].
fn too_long_to_stage(name: &std::ffi::OsStr) -> bool {
    let prefix = filetree::TMP_PREFIX.len();
    let bytes = name.as_encoded_bytes();
    let len = bytes.iter().rposition(|b| *b != b'.').map_or(0, |i| i + 1);
    len + prefix >= 256
        || std::str::from_utf8(&bytes[..len]).is_ok_and(|n| n.encode_utf16().count() + prefix > 255)
}

/// Whether `name` has the form of a short name that Linux's vfat makes up for
/// a long name, such as `RELEAS~1` for `release-notes`: 8.3, with a `~` before
/// a digit. Another entry could already have it when `install` copies `name`.
fn fat_short_name_like(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    // vfat drops trailing dots when it looks a name up.
    let name = name.trim_end_matches('.');
    let (base, ext) = name.split_once('.').unwrap_or((name, ""));
    // Short names keep a byte for each character, in the ESP's code page.
    (1..=8).contains(&base.chars().count())
        && ext.chars().count() <= 3
        && !ext.contains('.')
        && base
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
}

/// Why the file tree that `install` records from `usr/lib/efi` would hold a
/// file that it does not copy, or `None`. The tree takes in everything in
/// `usr/lib/efi` but the components named `untracked` and entries named so
/// below them, while `install` copies only the components' `EFI` directories,
/// see [`esp_entries`]. Errors only when the payload cannot be read.
fn untracked_problem(src_root: &Utf8Path, untracked: &[&str]) -> Result<Option<String>> {
    if !payload_in_usr_lib_efi(src_root)? {
        return Ok(None);
    }
    let root = src_root.join(EFILIB);
    let mut walk = WalkDir::new(&root)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry) = walk.next() {
        let entry = entry.map_err(|e| walk_error(e, root.as_std_path()))?;
        let file_type = entry.file_type();
        let name = entry.file_name();
        let rel = entry.path().strip_prefix(&root)?;
        if name.to_str().is_some_and(|n| untracked.contains(&n)) {
            // A component's version directory is copied, but the file tree
            // leaves out a directory with such a name wherever it is.
            if entry.depth() == 2 && file_type.is_dir() {
                return Ok(Some(format!(
                    "{EFILIB}/{} is a version directory named like another bootloader's component, which bootupd would copy but not record",
                    rel.display()
                )));
            }
            // Not recorded, and not copied
            if file_type.is_dir() {
                walk.skip_current_dir();
            }
            continue;
        }
        if entry.depth() == 3 && name == "EFI" && file_type.is_dir() {
            // A component's EFI directory, see esp_entries
            walk.skip_current_dir();
            continue;
        }
        if name.to_str().is_none() {
            return Ok(Some(format!(
                "{EFILIB}/{} has a name that is not UTF-8, which bootupd cannot record",
                rel.display()
            )));
        }
        if filetree::is_tmp_name(name) {
            return Ok(Some(format!(
                "{EFILIB}/{} has a name bootupd reserves for temporary files",
                rel.display()
            )));
        }
        if !file_type.is_dir() {
            return Ok(Some(format!(
                "{EFILIB}/{} is not in a component's EFI directory, so bootupd would record it without copying it",
                rel.display()
            )));
        }
    }
    Ok(None)
}

/// Whether the files `a` and `b` have the same contents, compared a block at
/// a time so that large files take little memory
fn same_contents(a: &Path, b: &Path) -> Result<bool> {
    use std::io::Read;
    const BLOCK: u64 = 64 * 1024;
    let open = |path: &Path| -> Result<(std::fs::File, u64)> {
        let context = || format!("Reading {}", path.display());
        let file = std::fs::File::open(path).with_context(context)?;
        let len = file.metadata().with_context(context)?.len();
        Ok((file, len))
    };
    let ((mut a_file, a_len), (mut b_file, b_len)) = (open(a)?, open(b)?);
    if a_len != b_len {
        return Ok(false);
    }
    let mut a_block = Vec::with_capacity(BLOCK as usize);
    let mut b_block = Vec::with_capacity(BLOCK as usize);
    loop {
        for (file, block, path) in [
            (&mut a_file, &mut a_block, a),
            (&mut b_file, &mut b_block, b),
        ] {
            block.clear();
            file.take(BLOCK)
                .read_to_end(block)
                .with_context(|| format!("Reading {}", path.display()))?;
        }
        if a_block != b_block {
            return Ok(false);
        }
        if a_block.is_empty() {
            return Ok(true);
        }
    }
}

/// The type of the file at `path`, not following a symbolic link, as
/// [`holds_file`] sees files, or `None` without one. Other errors are
/// returned.
fn file_type_at(path: &Path) -> Result<Option<std::fs::FileType>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Checking for {}", path.display())),
    }
}

/// Errors when more than one of the `versions` of `bootloader`'s component in
/// `usr/lib/efi` holds its binary, as [`carried_bootloaders`] lists them:
/// `install` would copy them over one another, in no particular order.
fn ensure_one_version(bootloader: Bootloader, versions: &[String]) -> Result<()> {
    if versions.len() > 1 {
        let mut versions = versions.to_vec();
        versions.sort();
        anyhow::bail!(
            "{EFILIB} has several versions of its '{}' component: {}",
            bootloader.efi_component_name(),
            versions.join(", ")
        );
    }
    Ok(())
}

/// The one shim binary in `shims`, as [`Efi::find_shims`] finds them.
/// Errors without exactly one, naming those it found.
fn ensure_single_shim(mut shims: Vec<PathBuf>) -> Result<PathBuf> {
    // Does not support multiple shim for efi
    if shims.len() > 1 {
        shims.sort();
        let found = shims
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!("Found multiple {SHIM} in the image: {found}");
    }
    shims
        .pop()
        .ok_or_else(|| anyhow::anyhow!("Failed to find {SHIM} in the image"))
}

/// The EFI vendor directory of `shim`, the directory it is in
fn efi_vendor(shim: &Path) -> Result<String> {
    let vendor = shim
        .parent()
        .and_then(Path::file_name)
        .ok_or_else(|| anyhow::anyhow!("No file name found"))?;
    Ok(vendor.to_string_lossy().into_owned())
}

/// Helper function to remove ".release.*" from the contents of etc/system-release, leaving just the name
fn get_system_name(contents: impl AsRef<str>) -> String {
    let contents = contents.as_ref();
    match contents.find("release") {
        Some(index) => contents[..index].trim().to_owned(),
        None => contents.trim().to_owned(),
    }
}

#[context("Get product name")]
fn get_product_name(sysroot: &Dir) -> Result<String> {
    let release_path = "etc/system-release";
    if sysroot.exists(release_path) {
        let contents = sysroot.read_to_string(release_path)?;
        return Ok(get_system_name(contents));
    }
    // Read /etc/os-release
    let release: OsRelease = OsRelease::new()?;
    Ok(release.name)
}

/// Convert a nul-terminated UTF-16 byte array to a String.
fn string_from_utf16_bytes(slice: &[u8]) -> String {
    // For some reason, systemd appends 3 nul bytes after the string.
    // Drop the last byte if there's an odd number.
    let size = slice.len() / 2;
    let v: Vec<u16> = (0..size)
        .map(|i| u16::from_ne_bytes([slice[2 * i], slice[2 * i + 1]]))
        .collect();
    let end = v.iter().position(|&c| c == 0).unwrap_or(v.len());
    String::from_utf16_lossy(&v[..end])
}

/// Read a nul-terminated UTF-16 string from an EFI variable.
fn read_efi_var_utf16_string(name: &str) -> Option<String> {
    let efivars = Path::new(EFIVARFS);
    if !efivars.exists() {
        log::trace!("No efivars mount at {:?}", efivars);
        return None;
    }
    let path = efivars.join(name);
    if !path.exists() {
        log::trace!("No EFI variable {name}");
        return None;
    }
    match std::fs::read(&path) {
        Ok(buf) => {
            // Skip the first 4 bytes, those are the EFI variable attributes.
            if buf.len() < 4 {
                log::warn!("Read less than 4 bytes from {:?}", path);
                return None;
            }
            Some(string_from_utf16_bytes(&buf[4..]))
        }
        Err(reason) => {
            log::warn!("Failed reading {:?}: {reason}", path);
            None
        }
    }
}

/// Read the LoaderInfo EFI variable if it exists.
pub(crate) fn get_loader_info() -> Option<String> {
    read_efi_var_utf16_string(LOADER_INFO_VAR_STR)
}

/// Read the StubInfo EFI variable if it exists.
fn get_stub_info() -> Option<String> {
    read_efi_var_utf16_string(STUB_INFO_VAR_STR)
}

/// Whether to skip adoption if a systemd bootloader is found.
fn skip_systemd_bootloaders() -> bool {
    if let Some(loader_info) = get_loader_info() {
        if loader_info.starts_with("systemd") {
            log::trace!("Skipping adoption for {:?}", loader_info);
            return true;
        }
    }
    if let Some(stub_info) = get_stub_info() {
        log::trace!("Skipping adoption for {:?}", stub_info);
        return true;
    }
    false
}

impl Component for Efi {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn name(&self) -> &'static str {
        self.component_type().into()
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Efi
    }

    fn is_bootloader_supported(&self, bootloader: Bootloader) -> bool {
        #[cfg(not(efi_arch))]
        return matches!(bootloader, Bootloader::Grub);

        #[cfg(efi_arch)]
        matches!(
            bootloader,
            Bootloader::Grub | Bootloader::GrubCC | Bootloader::Systemd
        )
    }

    fn payload_bootloaders(&self, src_root: &str) -> Result<Option<PayloadBootloaders>> {
        let src_dir = Dir::open_ambient_dir(src_root, ambient_authority())
            .with_context(|| format!("opening source directory {src_root}"))?;
        let Some(meta) = self.get_component_update(&src_dir, None)? else {
            return Ok(None);
        };
        // The bootloaders the payload carries that pass the checks `install`
        // runs before touching the ESP, see Efi::check_payload
        let src_path = Utf8Path::new(src_root);
        ensure_payload_within(src_path)?;
        let carried = carried_bootloaders(src_path)?;
        if carried.is_empty() {
            log::warn!(
                "The EFI update payload in {} carries no bootloader",
                payload_location(src_path)?.display()
            );
        }
        let mut available = Vec::new();
        for (bootloader, versions) in carried {
            match ensure_one_version(bootloader, &versions) {
                Ok(()) => available.push(bootloader),
                Err(e) => log::warn!("Cannot install bootloader '{bootloader}': {e:#}"),
            }
        }
        // An unreadable payload is an error, so search all of it for shims
        // even without a bootloader to install. Like `install`, require
        // exactly one shim only when there is one. Whether that shim can load
        // a bootloader once installed depends on the bootloader.
        let shims = self.find_shims(src_path.as_std_path(), false)?;
        if !available.is_empty() {
            match ensure_single_shim(shims) {
                Ok(shim) => {
                    let mut loadable = Vec::new();
                    for bootloader in available {
                        // A payload that cannot be read is an error, as in
                        // `install`.
                        match shim_load_problem(src_path, bootloader, &shim)? {
                            Some(problem) => {
                                log::warn!("Cannot install bootloader '{bootloader}': {problem}")
                            }
                            None => {
                                // `install` reads the file tree it records
                                // before touching the ESP, failing if it cannot.
                                install_filetree(src_path, bootloader)?;
                                loadable.push(bootloader);
                            }
                        }
                    }
                    available = loadable;
                }
                Err(e) => {
                    log::warn!("Cannot install {}: {e:#}", bootloader_names(&available));
                    available.clear();
                }
            }
        }
        Ok(Some(PayloadBootloaders {
            available,
            default: meta.default_bootloader,
        }))
    }

    fn query_adopt(&self, devices: &Option<Vec<Device>>) -> Result<Option<Adoptable>> {
        if devices.is_none() {
            log::trace!("No ESP detected");
            return Ok(None);
        };

        // Don't adopt if the system is booted with systemd-boot or
        // systemd-stub since those will be managed with bootctl.
        if skip_systemd_bootloaders() {
            return Ok(None);
        }
        crate::component::query_adopt_state()
    }

    // Backup "/boot/efi/EFI/{vendor}/grub.cfg" to "/boot/efi/EFI/{vendor}/grub.cfg.bak"
    // Replace "/boot/efi/EFI/{vendor}/grub.cfg" with new static "grub.cfg"
    fn migrate_static_grub_config(&self, sysroot_path: &str, dest_efi_dir: &Dir) -> Result<()> {
        let sysroot = Dir::open_ambient_dir(sysroot_path, ambient_authority())
            .with_context(|| format!("Opening {sysroot_path}"))?;
        let Some(vendor) = self.get_efi_vendor(&Path::new(sysroot_path))? else {
            anyhow::bail!("Failed to find efi vendor");
        };

        // destdir is /boot/efi/EFI
        let efidir = dest_efi_dir
            .open_dir(&vendor)
            .with_context(|| format!("Opening EFI/{}", vendor))?;

        if !efidir.exists(grubconfigs::GRUBCONFIG_BACKUP) {
            println!("Creating a backup of the current GRUB config on EFI");
            efidir
                .copy(
                    grubconfigs::GRUBCONFIG,
                    &efidir,
                    grubconfigs::GRUBCONFIG_BACKUP,
                )
                .context("Failed to backup GRUB config")?;
        }

        grubconfigs::install(&sysroot, None, Some(&vendor), true, Some(&efidir))?;
        // Synchronize the filesystem containing /boot/efi/EFI/{vendor} to disk.
        fsfreeze_thaw_cycle(efidir.reopen_as_ownedfd()?)?;

        Ok(())
    }

    /// Given an adoptable system and an update, perform the update.
    fn adopt_update(
        &self,
        rootcxt: &RootContext,
        updatemeta: &ContentMetadata,
        with_static_config: bool,
        bootloader: Bootloader,
    ) -> Result<Option<InstalledContent>> {
        let esp_devices = rootcxt.device.find_colocated_esps()?;
        let Some(meta) = self.query_adopt(&esp_devices)? else {
            return Ok(None);
        };

        ensure_boot_components(&rootcxt.path, bootloader, false)?;

        let updated = self.get_update_payload_dir(rootcxt.as_sysroot())?;
        let updatef = filetree::FileTree::new_from_dir(&updated, Some(bootloader.dirs_to_skip()))
            .context("reading update dir")?;

        let esp_devices = esp_devices.unwrap_or_default();
        ensure_one_spelling(None, &updatef)?;
        for esp in esp_devices {
            let destpath =
                &self.ensure_mounted_esp(rootcxt.path.as_ref(), Path::new(&esp.path()))?;

            let efidir = Dir::open_ambient_dir(&destpath.join("EFI"), ambient_authority())
                .context("opening EFI dir")?;
            validate_esp_fstype(&efidir)?;
            ensure_numbered_short_names(
                &Dir::open_ambient_dir(destpath, ambient_authority())?,
                destpath,
            )?;

            // For adoption, we should only touch files that we know about.
            let diff = updatef.relative_diff_to(&efidir)?;
            log::trace!("applying adoption diff: {}", &diff);
            filetree::apply_diff(&updated, &efidir, &diff, None)
                .context("applying filesystem changes")?;

            // Backup current config and install static config
            if with_static_config {
                // Install the static config if the OSTree bootloader is not set.
                if let Some(bootloader) = crate::ostreeutil::get_ostree_bootloader()? {
                    println!(
                        "ostree repo 'sysroot.bootloader' config option is currently set to: '{bootloader}'",
                    );
                } else {
                    println!("ostree repo 'sysroot.bootloader' config option is not set yet");
                    self.migrate_static_grub_config(rootcxt.path.as_str(), &efidir)?;
                };
            }

            // Do the sync before unmount
            fsfreeze_thaw_cycle(efidir.reopen_as_ownedfd()?)?;
            drop(efidir);
            self.unmount().context("unmount after adopt")?;
        }
        Ok(Some(InstalledContent {
            meta: updatemeta.clone(),
            filetree: Some(updatef),
            adopted_from: Some(meta.version),
        }))
    }

    /// Refuses a payload without the bootloader, or without exactly one shim
    /// that can load it once installed, or that `install` cannot record.
    fn check_payload(&self, src_root: &str, bootloader: Bootloader) -> Result<()> {
        self.prepare_install(Utf8Path::new(src_root), bootloader)?;
        Ok(())
    }

    fn install(
        &self,
        src_root: &str,
        dest_root: &str,
        device: Option<&Device>,
        update_firmware: bool,
        bootloader: Bootloader,
    ) -> Result<InstalledContent> {
        let src_dir = Dir::open_ambient_dir(src_root, ambient_authority())
            .with_context(|| format!("opening source directory {src_root}"))?;
        let Some(meta) = self.get_component_update(&src_dir, Some(bootloader))? else {
            anyhow::bail!("No update metadata for component {} found", self.name());
        };
        log::debug!("Found metadata {}", meta.version);

        // `install` checked this before installing any component, but this
        // can be called directly too.
        let (ft, vendor) = self.prepare_install(Utf8Path::new(src_root), bootloader)?;

        // Determine the destination path for the ESP.
        // If a device is provided, find and mount its ESP partition (unmounting
        // any previously mounted ESP first to target the correct device).
        // If no device is provided, fall back to an already-mounted ESP.
        let destpath = if let Some(dev) = device {
            // Unmount any previously mounted ESP to ensure we install to the
            // correct device. This is important for multi-device installs where
            // each device has its own ESP.
            self.unmount()?;

            let esp_device = dev
                .find_partition_of_esp()
                .with_context(|| format!("Failed to find ESP device on {}", dev.path()))?;
            self.mount_esp_device(Path::new(dest_root), Path::new(&esp_device.path()))?
        } else if let Some(destdir) = self.get_mounted_esp(Path::new(dest_root))? {
            destdir
        } else {
            anyhow::bail!("No device specified and no mounted ESP found");
        };

        let destd = &Dir::open_ambient_dir(&destpath, ambient_authority())
            .with_context(|| format!("opening dest dir {}", destpath.display()))?;
        validate_esp_fstype(destd)?;
        ensure_numbered_short_names(destd, &destpath)?;

        let src_path = Utf8Path::new(src_root);
        let efi_comps = install_components(src_path, bootloader)?;
        let dest = destpath.to_str().with_context(|| {
            format!(
                "Include invalid UTF-8 characters in dest {}",
                destpath.display()
            )
        })?;

        if let Some(efi_components) = efi_comps {
            for efi in efi_components {
                filetree::copy_dir_with_args(&src_dir, efi.path.as_str(), dest, OPTIONS)?;
            }
        } else {
            let updates = component_updatedirname(self);
            let src = updates
                .to_str()
                .context("Include invalid UTF-8 characters in path")?;
            filetree::copy_dir_with_args(&src_dir, src, dest, OPTIONS)?;
        }

        if update_firmware {
            if let Some(dev) = device {
                self.update_firmware(dev, destd, &vendor)?
            }
        }
        Ok(InstalledContent {
            meta,
            filetree: Some(ft),
            adopted_from: None,
        })
    }

    fn run_update(
        &self,
        rootcxt: &RootContext,
        current: &InstalledContent,
    ) -> Result<InstalledContent> {
        let bootloader = get_bootloader()?;

        let currentf = current
            .filetree
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No filetree for installed EFI found!"))?;

        // Whether the installed content includes the shim binary.
        let boots_via_shim = currentf
            .children
            .keys()
            .any(|p| Utf8Path::new(p).file_name() == Some(SHIM));

        // Refuse a payload which does not carry the components the system
        // boots from, since it cannot re-provide them.
        ensure_boot_components(&rootcxt.path, bootloader, boots_via_shim)?;

        let sysroot_dir = &rootcxt.sysroot;
        let updatemeta = self
            .query_update(sysroot_dir, bootloader)?
            .expect("update available");
        let updated = self.get_update_payload_dir(rootcxt.as_sysroot())?;

        let dirs_to_skip = bootloader.dirs_to_skip();

        let updatef = filetree::FileTree::new_from_dir(&updated, Some(dirs_to_skip))
            .context("reading update dir")?;
        let diff = currentf.diff(&updatef)?;

        ensure_boot_binaries(currentf, &updatef, boots_via_shim)?;
        ensure_one_spelling(Some(currentf), &updatef)?;

        let Some(esp_devices) = rootcxt.device.find_colocated_esps()? else {
            anyhow::bail!("Failed to find all esp devices");
        };

        for esp in esp_devices {
            let destpath =
                &self.ensure_mounted_esp(rootcxt.path.as_ref(), Path::new(&esp.path()))?;
            let destdir = Dir::open_ambient_dir(&destpath.join("EFI"), ambient_authority())
                .context("opening EFI dir")?;
            validate_esp_fstype(&destdir)?;
            ensure_numbered_short_names(
                &Dir::open_ambient_dir(destpath, ambient_authority())?,
                destpath,
            )?;
            log::trace!("applying diff: {}", &diff);
            filetree::apply_diff(&updated, &destdir, &diff, None)
                .context("applying filesystem changes")?;

            // Do the sync before unmount
            fsfreeze_thaw_cycle(destdir.reopen_as_ownedfd()?)?;
            drop(destdir);
            self.unmount().context("unmount after update")?;
        }

        let adopted_from = None;
        Ok(InstalledContent {
            meta: updatemeta,
            filetree: Some(updatef),
            adopted_from,
        })
    }

    fn generate_update_metadata(&self, sysroot: &str) -> Result<Option<ContentMetadata>> {
        let sysroot_path = Utf8Path::new(sysroot);
        let sysroot_dir = Dir::open_ambient_dir(sysroot_path, cap_std::ambient_authority())?;

        let ostreeboot = sysroot_dir
            .open_dir_optional(ostreeutil::BOOT_PREFIX)
            .context("Opening usr/lib/ostree-boot")?;

        // Newer images >= F44 have boot entries in /usr/lib/efi, but older images
        // have them in /usr/lib/ostree-boot, which we move to /usr/lib/bootupd/updates/EFI
        let metadata = if payload_in_usr_lib_efi(sysroot_path)? {
            println!("Generating metadata from {EFILIB}");
            generate_meta_from_usr_efi(sysroot_path)?
        } else {
            match &ostreeboot {
                Some(..) => {
                    println!(
                        "Moving {}/efi/EFI to {BOOTUPD_UPDATES_DIR}/EFI",
                        ostreeutil::BOOT_PREFIX
                    );
                    // Transfer usr/lib/ostree-boot/EFI files to usr/lib/bootupd/updates/EFI
                    transfer_ostree_boot_to_bootupd_updates(sysroot_path, self)?
                }

                // If /usr/lib/ostree-boot doesn't exist, assume /usr/lib/efi will
                None => anyhow::bail!("/usr/lib/ostree-boot and /usr/lib/efi not found"),
            }
        };

        if let Some(ostreeboot) = ostreeboot {
            let cruft = ["loader", "grub2"];
            for p in cruft.iter() {
                println!("Removing {p} from {}", ostreeutil::BOOT_PREFIX);
                ostreeboot.remove_all_optional(p)?;
            }

            println!("Removing efi/EFI from {}", ostreeutil::BOOT_PREFIX);
            // Remove usr/lib/ostree-boot/efi/EFI dir (after transfer) or if it is empty
            ostreeboot.remove_all_optional("efi/EFI")?;
        };

        write_update_metadata(
            sysroot_path.as_str(),
            self.component_update_data_name(),
            &metadata,
        )?;

        Ok(Some(metadata))
    }

    fn query_update(
        &self,
        sysroot: &Dir,
        bootloader: Bootloader,
    ) -> Result<Option<ContentMetadata>> {
        self.get_component_update(sysroot, Some(bootloader))
    }

    fn query_requires_update(&self, _sysroot: &Dir) -> Result<()> {
        // Failed as expected if booted with EFI and no update metadata
        if is_efi_booted()? {
            anyhow::bail!("Failed to find EFI update metadata");
        }
        Ok(())
    }

    fn validate(&self, current: &InstalledContent, device: &Device) -> Result<ValidationResult> {
        let esp_devices = device.find_colocated_esps()?;
        if !is_efi_booted()? && esp_devices.is_none() {
            return Ok(ValidationResult::Skip);
        }
        let currentf = current
            .filetree
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No filetree for installed EFI found!"))?;

        let mut errs = Vec::new();
        let esp_devices = esp_devices.unwrap_or_default();
        for esp in esp_devices.iter() {
            let destpath = &self.ensure_mounted_esp(Path::new("/"), Path::new(&esp.path()))?;

            let efidir = Dir::open_ambient_dir(&destpath.join("EFI"), ambient_authority())
                .with_context(|| format!("opening EFI dir {}", destpath.display()))?;
            let diff = currentf.relative_diff_to(&efidir)?;

            for f in diff.changes.iter() {
                errs.push(format!("Changed: {}", f));
            }
            for f in diff.removals.iter() {
                errs.push(format!("Removed: {}", f));
            }
            assert_eq!(diff.additions.len(), 0);
            drop(efidir);
            self.unmount().context("unmount after validate")?;
        }

        if !errs.is_empty() {
            Ok(ValidationResult::Errors(errs))
        } else {
            Ok(ValidationResult::Valid)
        }
    }

    fn get_efi_vendor(&self, sysroot: &Path) -> Result<Option<String>> {
        // Callers look the vendor up after writing to the ESP, so keep
        // skipping unreadable directories as before. Efi::ensure_shim checks
        // them up front.
        let shims = self.find_shims(sysroot, true)?;
        let shim = ensure_single_shim(shims)?;
        efi_vendor(&shim).map(Some)
    }

    fn has_changed_content(
        &self,
        sysroot: Sysroot<'_>,
        current: &InstalledContent,
        bootloader: Bootloader,
    ) -> Result<bool> {
        let update_dir = self.get_update_payload_dir(sysroot)?;
        let dirs_to_skip = bootloader.dirs_to_skip();
        let updated = filetree::FileTree::new_from_dir(&update_dir, Some(dirs_to_skip))
            .context("reading update dir")?;

        // Every EFI install records a filetree, so a missing one means the
        // saved state is corrupt. Error here rather than promising an update
        // that run_update() cannot perform without a filetree to diff against.
        let currentf = current
            .filetree
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No filetree for installed EFI found!"))?;
        Ok(!currentf.is_content_eq(&updated))
    }
}

impl Drop for Efi {
    fn drop(&mut self) {
        log::debug!("Unmounting {:?}", self.mountpoint);
        let _ = self.unmount();
    }
}

/// Whether vfat mount `options`, as findmnt lists them, give long names
/// numbered short names, see [`ensure_numbered_short_names`]
fn numbered_short_names(options: &str) -> bool {
    !options.split(',').any(|option| option == "nonumtail")
}

/// Errors when the ESP whose mount root is `esp`, at `path`, is mounted with
/// `nonumtail`. vfat then gives a long name the short name made of its first
/// characters while no entry has it, so copying a payload can make it another
/// entry's name, depending on the order: CentOS's shim, for one, has
/// `shimaa64.efi` beside `shimaa64-centos.efi`, which could take the short name
/// `SHIMAA64.EFI`. Without `nonumtail`, such short names end in a number, such
/// as `SHIMAA~1.EFI`, and payloads with names of that form are refused.
/// `install`, updates and adoption check this before they copy anything.
fn ensure_numbered_short_names(esp: &Dir, path: &Path) -> Result<()> {
    let fs = crate::filesystem::inspect_filesystem(esp, ".")?;
    if !numbered_short_names(&fs.options) {
        bail!(
            "The ESP at {} is mounted with nonumtail, which can give a file bootupd copies the name of another; remount it without nonumtail",
            path.display()
        );
    }
    Ok(())
}

fn validate_esp_fstype(dir: &Dir) -> Result<()> {
    let dir = unsafe { BorrowedFd::borrow_raw(dir.as_raw_fd()) };
    let stat = rustix::fs::fstatfs(&dir)?;
    if stat.f_type != libc::MSDOS_SUPER_MAGIC {
        bail!(
            "EFI mount is not a msdos filesystem, but is {:?}",
            stat.f_type
        );
    };
    Ok(())
}

#[derive(Debug, PartialEq)]
struct BootEntry {
    id: String,
    name: String,
}

/// Parse boot entries from efibootmgr output
fn parse_boot_entries(output: &str) -> Vec<BootEntry> {
    let mut entries = Vec::new();

    for line in output.lines().filter_map(|line| line.strip_prefix("Boot")) {
        // Need to consider if output only has "Boot0000* UiApp", without additional info
        if line.starts_with('0') {
            let parts = if let Some((parts, _)) = line.split_once('\t') {
                parts
            } else {
                line
            };
            if let Some((id, name)) = parts.split_once(' ') {
                let id = id.trim_end_matches('*').to_string();
                let name = name.trim().to_string();
                entries.push(BootEntry { id, name });
            }
        }
    }
    entries
}

#[context("Clearing EFI boot entries that match target {target}")]
pub(crate) fn clear_efi_target(target: &str) -> Result<()> {
    let target = target.to_lowercase();
    let output = Command::new(EFIBOOTMGR).output()?;
    if !output.status.success() {
        anyhow::bail!("Failed to invoke {EFIBOOTMGR}")
    }

    let output = String::from_utf8(output.stdout)?;
    let boot_entries = parse_boot_entries(&output);
    for entry in boot_entries {
        if entry.name.to_lowercase() == target {
            log::debug!("Deleting matched target {:?}", entry);
            let mut cmd = Command::new(EFIBOOTMGR);
            cmd.args(["-b", entry.id.as_str(), "-B"]);
            println!("Executing: {cmd:?}");
            cmd.run_inherited_with_cmd_context()?;
        }
    }

    anyhow::Ok(())
}

#[context("Adding new EFI boot entry")]
pub(crate) fn create_efi_boot_entry(
    device: &str,
    esp_partition_number: &str,
    loader: &str,
    target: &str,
) -> Result<()> {
    log::debug!("Creating new EFI boot entry using '{target}'");
    let mut cmd = Command::new(EFIBOOTMGR);
    cmd.args([
        "--create",
        "--disk",
        device,
        "--part",
        esp_partition_number,
        "--loader",
        loader,
        "--label",
        target,
    ]);
    println!("Executing: {cmd:?}");
    cmd.run_inherited_with_cmd_context()
}

/// Whether `dir`, or a directory below it, holds a file named `name`. A
/// directory that cannot be read fails this, while a missing `dir` holds
/// nothing.
#[context("Looking for {name} in {}", dir.display())]
fn holds_file(dir: &Path, name: &str) -> Result<bool> {
    for entry in WalkDir::new(dir) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if is_missing_root(&e) => return Ok(false),
            Err(e) => return Err(walk_error(e, dir)),
        };
        if entry.file_type().is_file() && entry.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The files named `target_file` in `dir` and the directories below it. A
/// directory that cannot be read fails this, unless `skip_unreadable`.
#[context("Find target file recursively")]
fn find_file_recursive<P: AsRef<Path>>(
    dir: P,
    target_file: &str,
    skip_unreadable: bool,
) -> Result<Vec<PathBuf>> {
    let dir = dir.as_ref();
    let mut result = Vec::new();

    for entry in WalkDir::new(dir) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) if skip_unreadable => continue,
            Err(e) => return Err(walk_error(e, dir)),
        };
        if entry.file_type().is_file() {
            if let Some(file_name) = entry.file_name().to_str() {
                if file_name == target_file {
                    if let Some(path) = entry.path().to_str() {
                        result.push(path.into());
                    }
                }
            }
        }
    }

    Ok(result)
}

#[context("Generating metadata from usr/lib/efi")]
fn generate_meta_from_usr_efi(sysroot_path: &Utf8Path) -> Result<ContentMetadata> {
    // We DO NOT want to filter while generating metadata
    // We want to have metadata for multiple bootloaders
    // Later on, while installing, we'll filter out the stuff we don't need
    let Some(efi_components) = get_efi_component_from_usr(sysroot_path, EFILIB, None)? else {
        anyhow::bail!("Failed to find EFI components");
    };

    let mut packages = Vec::new();
    let mut modules_vec: Vec<Module> = vec![];
    for efi in efi_components {
        packages.push(format!("{} {}", efi.name, efi.version));
        modules_vec.push(Module {
            name: efi.name,
            evr: efi.version,
        });
    }
    modules_vec.sort_unstable();

    let meta = ContentMetadata {
        timestamp: get_metadata_timestamp()?,
        version: packages.join(","),
        versions: Some(modules_vec),
        #[cfg(efi_arch)]
        default_bootloader: None,
    };

    Ok(meta)
}

/// Whether a walk failed because the directory it started from is missing.
fn is_missing_root(error: &walkdir::Error) -> bool {
    error.depth() == 0
        && error
            .io_error()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Turns a walkdir error into one naming the directory that could not be read.
/// walkdir's message names it, except when reading a directory's entries
/// fails; then this can only say it is below `start`. The message already
/// includes the cause, so the cause is not kept as a separate source.
fn walk_error(error: walkdir::Error, start: &Path) -> anyhow::Error {
    if error.path().is_some() {
        anyhow::anyhow!("{error}")
    } else {
        anyhow::anyhow!("Reading a directory below {}: {error}", start.display())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct EFIComponent {
    pub name: String,
    pub version: String,
    path: Utf8PathBuf,
}

/// Get EFIComponents from e.g. usr/lib/efi, like "usr/lib/efi/<name>/<version>/EFI"
/// Filter the components by Bootloader, if Bootloader is None, no filtering is performed
///
/// Errors if a Bootloader is requested but no component provides it. Install
/// refuses such a payload before touching the ESP already, in `Efi::ensure_carried`.
fn get_efi_component_from_usr<'a>(
    sysroot: &'a Utf8Path,
    usr_path: &'a str,
    bootloader: Option<Bootloader>,
) -> Result<Option<Vec<EFIComponent>>> {
    let efilib_path = sysroot.join(usr_path);
    let skip_count = Utf8Path::new(usr_path).components().count();

    let mut components = WalkDir::new(&efilib_path)
        .min_depth(3) // <name>/<version>/EFI: so 3 levels down
        .max_depth(3)
        .into_iter()
        .filter_map(|entry| {
            let entry = match entry {
                Ok(entry) => entry,
                // Without usr/lib/efi, there are no components.
                Err(e) if is_missing_root(&e) => return None,
                // Skipping a directory that cannot be read would make the
                // components in it look absent.
                Err(e) => return Some(Err(walk_error(e, efilib_path.as_std_path()))),
            };
            if !entry.file_type().is_dir() || entry.file_name() != "EFI" {
                return None;
            }

            let abs_path = entry.path();
            let rel_path = abs_path.strip_prefix(sysroot).ok()?;
            let utf8_rel_path = Utf8PathBuf::from_path_buf(rel_path.to_path_buf()).ok()?;

            let mut components = utf8_rel_path.components();

            let name = components.nth(skip_count)?.to_string();
            let version = components.next()?.to_string();

            Some(Ok(EFIComponent {
                name,
                version,
                path: utf8_rel_path,
            }))
        })
        .collect::<Result<Vec<_>>>()?;

    components.sort_by(|a, b| a.name.cmp(&b.name));

    let Some(bootloader) = bootloader else {
        // Unfiltered discovery: an empty result is how callers learn that the
        // new layout is not in use, so that they can fall back to the legacy
        // update directory. A filtered request cannot fall back that way --
        // the legacy directory is copied wholesale, with no way to honour a
        // bootloader selection -- so it goes on to the check below instead.
        return Ok((!components.is_empty()).then_some(components));
    };

    // Remove all EFI Components not associated with the bootloader
    let to_remove = Bootloader::iter()
        .filter(|b| *b != bootloader)
        .map(|b| b.efi_component_name())
        .collect::<Vec<_>>();

    let found = if components.is_empty() {
        "none".to_string()
    } else {
        components
            .iter()
            .map(|comp| comp.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };

    let efi_comps = components
        .into_iter()
        .filter(|comp| !to_remove.contains(&comp.name.as_str()))
        .collect::<Vec<_>>();

    // Components that belong to no bootloader such as shim are never
    // filtered out, so a non-empty efi_comps therefore does not mean
    // the requested bootloader was found. Check explicitly.
    let wanted = bootloader.efi_component_name();
    if !efi_comps.iter().any(|comp| comp.name == wanted) {
        anyhow::bail!(
            "Bootloader '{bootloader}' was requested, but no '{wanted}' component was found \
             in {usr_path}; expected {usr_path}/{wanted}/<version>/EFI (found: {found})"
        );
    }

    Ok(Some(efi_comps))
}

/// Whether `usr/lib/efi` exists in `sysroot`, even if empty. If it does,
/// `install` and generate-update-metadata take the EFI update payload from
/// there instead of the legacy update directory; update and status also need a
/// component in it. An error checking for it is returned, not treated as
/// missing, and so is a symbolic link there that leads nowhere.
#[context("Checking for {EFILIB} in {sysroot}")]
fn payload_in_usr_lib_efi(sysroot: &Utf8Path) -> Result<bool> {
    let efilib = sysroot.join(EFILIB);
    match efilib.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => match efilib.metadata() {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                anyhow::bail!("a symbolic link to nothing")
            }
            Err(e) => Err(e.into()),
        },
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Where `install` takes the EFI update payload in `src_root` from, see
/// [`payload_in_usr_lib_efi`].
pub(crate) fn payload_location(src_root: &Utf8Path) -> Result<PathBuf> {
    Ok(if payload_in_usr_lib_efi(src_root)? {
        PathBuf::from(EFILIB)
    } else {
        let name: &str = ComponentType::Efi.into();
        Path::new(BOOTUPD_UPDATES_DIR).join(name)
    })
}

/// The bootloaders the EFI update payload in `src_root` carries, as `install`
/// copies it, each with the versions of its `usr/lib/efi` component that
/// hold the bootloader binary.
///
/// With `usr/lib/efi`, a bootloader needs a component of its own there. Only
/// versions holding the binary count, as an upgrade can leave the empty
/// directory of an older version behind. Without `usr/lib/efi`, the legacy
/// update directory, which `install` copies as a whole, can only carry GRUB,
/// if the binary is there. A payload directory that cannot be read fails
/// this instead of hiding a bootloader.
#[context("Listing the bootloaders in the EFI update payload")]
fn carried_bootloaders(src_root: &Utf8Path) -> Result<Vec<(Bootloader, Vec<String>)>> {
    if !payload_in_usr_lib_efi(src_root)? {
        let legacy = src_root.as_std_path().join(payload_location(src_root)?);
        return Ok(if holds_file(&legacy, BOOTLOADER_BIN)? {
            vec![(Bootloader::Grub, Vec::new())]
        } else {
            Vec::new()
        });
    }
    let components = get_efi_component_from_usr(src_root, EFILIB, None)?.unwrap_or_default();
    let mut carried = Vec::new();
    for bootloader in Bootloader::iter() {
        let mut versions = Vec::new();
        for component in &components {
            if component.name == bootloader.efi_component_name()
                && holds_file(src_root.join(&component.path).as_std_path(), BOOTLOADER_BIN)?
            {
                versions.push(component.version.clone());
            }
        }
        if !versions.is_empty() {
            carried.push((bootloader, versions));
        }
    }
    Ok(carried)
}

/// The bootloaders the EFI update payload in `src_root` carries, see
/// [`carried_bootloaders`].
///
/// Unlike the component names in the update metadata, this also works for an
/// image without `usr/lib/efi` whose metadata bootupd 0.4.0 or newer
/// generated, as that names packages.
pub(crate) fn bootloaders_in_payload(src_root: &Utf8Path) -> Result<Vec<Bootloader>> {
    ensure_payload_within(src_root)?;
    Ok(carried_bootloaders(src_root)?
        .into_iter()
        .map(|(bootloader, _)| bootloader)
        .collect())
}

/// The names of `bootloaders`, as `--bootloader` takes them, for messages.
pub(crate) fn bootloader_names(bootloaders: &[Bootloader]) -> String {
    let names = bootloaders
        .iter()
        .map(|b| b.to_string())
        .collect::<Vec<_>>();
    names.join(", ")
}

/// Errors when the update payload uses the `usr/lib/efi` layout but does
/// not carry the component for `bootloader`, or shim when `boots_via_shim`
/// is true.
///
/// The legacy update directory has no per-bootloader components, so it is not checked.
fn ensure_boot_components(
    root: &Utf8Path,
    bootloader: Bootloader,
    boots_via_shim: bool,
) -> Result<()> {
    let Some(components) = get_efi_component_from_usr(root, EFILIB, None)? else {
        // Legacy payload layout, no components to check
        return Ok(());
    };
    let bootloader = bootloader.efi_component_name();
    let required_components = if boots_via_shim {
        vec![bootloader, "shim"]
    } else {
        vec![bootloader]
    };
    for component in required_components {
        if !components.iter().any(|c| c.name == component) {
            let found = components
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!(
                "Update payload has no '{component}' component. Expected \
                 {EFILIB}/{component}/<version>/EFI (found: {found})"
            );
        }
    }
    Ok(())
}

/// Errors when the update payload does not carry the binaries the current
/// system boots from.
///
/// Unlike [`ensure_boot_components`] this inspects the payload file trees,
/// so it also covers the legacy update directory layout.
fn ensure_boot_binaries(
    currentf: &filetree::FileTree,
    updatef: &filetree::FileTree,
    boots_via_shim: bool,
) -> Result<()> {
    let required_binaries = if boots_via_shim {
        vec![BOOTLOADER_BIN, SHIM]
    } else {
        vec![BOOTLOADER_BIN]
    };
    for path in currentf.children.keys() {
        // What is currently installed must remain provided by the
        // payload, since nothing else can re-provide it.
        // The path must match too since shim and the firmware boot entry
        // resolve the binaries by their installed path, so a payload which moves
        // the binary would break the boot chain too.
        let name = Utf8Path::new(path)
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("Invalid filetree key: {path:?}"))?;
        if required_binaries.contains(&name) && !updatef.children.contains_key(path) {
            anyhow::bail!(
                "The update payload does not include '{name}' at '{path}', refusing to remove it from the ESP"
            );
        }
    }
    Ok(())
}

/// Errors when bootupd cannot apply the file tree `update` over `current`,
/// the installed one if there is one, because they name ESP entries in ways
/// that the ESP's FAT file system, which ignores case and trailing dots, sees
/// as one entry, see [`filetree::fat_key`], while [`filetree::apply_diff`] does not:
/// - a directory directly below EFI named two ways across both trees, which
///   `apply_diff` would stage twice, swapping the one directory in twice and
///   so undoing its own changes;
/// - within either tree, an entry named two ways, which bootupd tracks as two
///   files: the copy writes one over the other, and an update removing one
///   name removes the file;
/// - within either tree, an entry that is both a file and a directory, which
///   `apply_diff` cannot stage;
/// - a file in `update` where `current` has a directory, which `apply_diff`
///   cannot stage either, and refuses where the ESP has one that the trees
///   miss;
/// - within either tree, a name that FAT may give another entry as its short
///   name, see [`fat_short_name_like`]: staging copies a directory's entries,
///   and writes and removes them, by names that FAT can resolve to the other
///   entry;
/// - in `update`, a directory directly below EFI whose name ends in a dot:
///   FAT drops the dot, so a later update naming the directory without it
///   would name it another way than this tree.
///
/// Further below, `update` may name an entry another way than `current`:
/// `apply_diff` removes the old name before it writes the new one, in the
/// same staging copy.
fn ensure_one_spelling(
    current: Option<&filetree::FileTree>,
    update: &filetree::FileTree,
) -> Result<()> {
    /// Adds the entry `name`, a file or not, to `seen`, failing on another
    /// spelling or kind of it there
    fn one_entry<'a>(
        seen: &mut HashMap<Vec<u8>, (&'a str, bool)>,
        name: &'a str,
        file: bool,
    ) -> Result<()> {
        match seen.entry(filetree::fat_key(Path::new(name))) {
            hash_map::Entry::Vacant(vacant) => {
                vacant.insert((name, file));
            }
            hash_map::Entry::Occupied(first) => {
                let (first_name, first_file) = *first.get();
                if first_name != name {
                    anyhow::bail!(
                        "One ESP entry would be named both EFI/{first_name} and EFI/{name}, which bootupd cannot apply"
                    );
                }
                if first_file != file {
                    anyhow::bail!(
                        "EFI/{name} would be both a file and a directory on the ESP, which bootupd cannot apply"
                    );
                }
            }
        }
        Ok(())
    }
    /// The entries of `tree`, the directories that lead to its files and the
    /// files, by their FAT names, failing on one that FAT may alias to another
    fn tree_names(tree: &filetree::FileTree) -> Result<HashMap<Vec<u8>, (&str, bool)>> {
        let mut names = HashMap::new();
        for path in tree.children.keys() {
            // Outermost first
            let mut prefixes = Utf8Path::new(path).ancestors().collect::<Vec<_>>();
            prefixes.reverse();
            for prefix in prefixes.into_iter().filter(|p| !p.as_str().is_empty()) {
                one_entry(&mut names, prefix.as_str(), prefix.as_str() == path)?;
            }
        }
        let mut sorted = names.values().map(|(name, _)| *name).collect::<Vec<_>>();
        sorted.sort();
        for name in sorted.into_iter().map(Utf8Path::new) {
            if name
                .file_name()
                .is_some_and(|n| fat_short_name_like(n.as_ref()))
            {
                anyhow::bail!(
                    "EFI/{name} has a name the ESP's FAT file system may give another entry as its short name, which bootupd cannot apply"
                );
            }
        }
        Ok(names)
    }
    let mut update_dirs = update
        .children
        .keys()
        .filter_map(|path| path.split_once('/').map(|(dir, _)| dir))
        .collect::<Vec<_>>();
    update_dirs.sort();
    if let Some(dir) = update_dirs.into_iter().find(|dir| dir.ends_with('.')) {
        anyhow::bail!(
            "EFI/{dir} ends in a dot, which the ESP's FAT file system drops, which bootupd cannot apply"
        );
    }
    let mut dirs = HashMap::new();
    for path in current
        .into_iter()
        .flat_map(|tree| tree.children.keys())
        .chain(update.children.keys())
    {
        if let Some((dir, _)) = path.split_once('/') {
            one_entry(&mut dirs, dir, false)?;
        }
    }
    let current_names = current.map(tree_names).transpose()?;
    let update_names = tree_names(update)?;
    if let Some(current_names) = current_names {
        let mut files = update_names
            .values()
            .filter(|(_, file)| *file)
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();
        files.sort();
        for name in files {
            if let Some((dir, false)) = current_names.get(&filetree::fat_key(Path::new(name))) {
                anyhow::bail!(
                    "The update would replace the directory EFI/{dir} with the file EFI/{name}, which bootupd cannot apply"
                );
            }
        }
    }
    Ok(())
}

/// Copies usr/lib/ostree-boot/EFI to usr/lib/bootupd/updates
fn transfer_ostree_boot_to_bootupd_updates(
    sysroot: &Utf8Path,
    component: &Efi,
) -> Result<ContentMetadata> {
    let ostreebootdir = sysroot.join(ostreeutil::BOOT_PREFIX);

    // move EFI files to updates dir from /usr/lib/ostree-boot
    if !ostreebootdir.exists() {
        anyhow::bail!("Failed to find {ostreebootdir}");
    }

    let efisrc = ostreebootdir.join("efi/EFI");
    if !efisrc.exists() {
        bail!("Failed to find {:?}", &efisrc);
    }

    let dest_efidir = component_updatedir(sysroot.as_str(), component);
    let dest_efidir = Utf8PathBuf::from_path_buf(dest_efidir).expect("Path is invalid UTF-8");

    // Fork off mv() because on overlayfs one can't rename() a lower level
    // directory today, and this will handle the copy fallback.
    Command::new("mv")
        .args([&efisrc, &dest_efidir])
        .run_capture_stderr()?;

    let efidir = Dir::open_ambient_dir(dest_efidir.as_std_path(), ambient_authority())
        .with_context(|| format!("Opening {}", dest_efidir))?;

    let files = crate::util::filenames(&efidir)?.into_iter().map(|mut f| {
        f.insert_str(0, "/boot/efi/EFI");
        f
    });

    let files = files.collect::<Vec<_>>();

    query_files(sysroot.as_str(), files)
}

#[cfg(test)]
mod tests {
    use cap_std_ext::dirext::CapStdExtDirExt;

    use super::*;

    /// ContentMetadata whose only consumer is display code now that updates
    /// are decided by content, so one version string doubles as module EVR.
    fn create_test_meta(version: &str) -> ContentMetadata {
        ContentMetadata {
            timestamp: chrono::Utc::now(),
            version: version.into(),
            versions: Some(vec![Module {
                name: "shim".into(),
                evr: version.into(),
            }]),
            default_bootloader: None,
        }
    }

    #[test]
    fn test_parse_boot_entries() -> Result<()> {
        let output = r"
BootCurrent: 0003
Timeout: 0 seconds
BootOrder: 0003,0001,0000,0002
Boot0000* UiApp	FvVol(7cb8bdc9-f8eb-4f34-aaea-3ee4af6516a1)/FvFile(462caa21-7614-4503-836e-8ab6f4662331)
Boot0001* UEFI Misc Device	PciRoot(0x0)/Pci(0x3,0x0){auto_created_boot_option}
Boot0002* EFI Internal Shell	FvVol(7cb8bdc9-f8eb-4f34-aaea-3ee4af6516a1)/FvFile(7c04a583-9e3e-4f1c-ad65-e05268d0b4d1)
Boot0003* Fedora	HD(2,GPT,94ff4025-5276-4bec-adea-e98da271b64c,0x1000,0x3f800)/\EFI\fedora\shimx64.efi";
        let entries = parse_boot_entries(output);
        assert_eq!(
            entries,
            [
                BootEntry {
                    id: "0000".to_string(),
                    name: "UiApp".to_string()
                },
                BootEntry {
                    id: "0001".to_string(),
                    name: "UEFI Misc Device".to_string()
                },
                BootEntry {
                    id: "0002".to_string(),
                    name: "EFI Internal Shell".to_string()
                },
                BootEntry {
                    id: "0003".to_string(),
                    name: "Fedora".to_string()
                }
            ]
        );
        let output = r"
BootCurrent: 0003
Timeout: 0 seconds
BootOrder: 0003,0001,0000,0002";
        let entries = parse_boot_entries(output);
        assert_eq!(entries, []);

        let output = r"
BootCurrent: 0003
Timeout: 0 seconds
BootOrder: 0003,0001,0000,0002
Boot0000* UiApp
Boot0001* UEFI Misc Device
Boot0002* EFI Internal Shell
Boot0003* test";
        let entries = parse_boot_entries(output);
        assert_eq!(
            entries,
            [
                BootEntry {
                    id: "0000".to_string(),
                    name: "UiApp".to_string()
                },
                BootEntry {
                    id: "0001".to_string(),
                    name: "UEFI Misc Device".to_string()
                },
                BootEntry {
                    id: "0002".to_string(),
                    name: "EFI Internal Shell".to_string()
                },
                BootEntry {
                    id: "0003".to_string(),
                    name: "test".to_string()
                }
            ]
        );
        Ok(())
    }
    #[cfg(test)]
    fn fixture() -> Result<cap_std_ext::cap_tempfile::TempDir> {
        let tempdir = cap_std_ext::cap_tempfile::tempdir(cap_std::ambient_authority())?;
        tempdir.create_dir("etc")?;
        Ok(tempdir)
    }
    #[test]
    fn test_get_product_name() -> Result<()> {
        let tmpd = fixture()?;
        {
            tmpd.atomic_write("etc/system-release", "Fedora release 40 (Forty)")?;
            let name = get_product_name(&tmpd)?;
            assert_eq!("Fedora", name);
        }
        {
            tmpd.atomic_write("etc/system-release", "CentOS Stream release 9")?;
            let name = get_product_name(&tmpd)?;
            assert_eq!("CentOS Stream", name);
        }
        {
            tmpd.atomic_write(
                "etc/system-release",
                "Red Hat Enterprise Linux CoreOS release 4",
            )?;
            let name = get_product_name(&tmpd)?;
            assert_eq!("Red Hat Enterprise Linux CoreOS", name);
        }
        {
            tmpd.atomic_write(
                "etc/system-release",
                "Red Hat Enterprise Linux CoreOS release 4
                ",
            )?;
            let name = get_product_name(&tmpd)?;
            assert_eq!("Red Hat Enterprise Linux CoreOS", name);
        }
        {
            tmpd.remove_file("etc/system-release")?;
            let name = get_product_name(&tmpd)?;
            assert!(name.len() > 0);
        }
        Ok(())
    }

    #[test]
    #[cfg(efi_arch)]
    fn test_get_efi_component_from_usr() -> Result<()> {
        let tmpdir: &tempfile::TempDir = &tempfile::tempdir()?;
        let tpath = tmpdir.path();
        let efi_path = tpath.join("usr/lib/efi");

        // Create realistic directory structure for both bootloaders
        // grub-cc structure
        std::fs::create_dir_all(efi_path.join("grub-cc/1:2.12-59.fc45/EFI/fedora"))?;
        std::fs::File::create(efi_path.join("grub-cc/1:2.12-59.fc45/EFI/fedora/grubx64-cc.efi"))?;

        // grub2 structure
        std::fs::create_dir_all(efi_path.join("grub2/1:2.12-58.fc44/EFI/fedora"))?;
        std::fs::File::create(efi_path.join("grub2/1:2.12-58.fc44/EFI/fedora/grubx64.efi"))?;

        // shim structure
        std::fs::create_dir_all(efi_path.join("shim/16.1-5/EFI/BOOT"))?;
        std::fs::create_dir_all(efi_path.join("shim/16.1-5/EFI/fedora"))?;
        std::fs::File::create(efi_path.join("shim/16.1-5/EFI/BOOT/BOOTX64.EFI"))?;
        std::fs::File::create(efi_path.join("shim/16.1-5/EFI/BOOT/fbx64.efi"))?;
        std::fs::File::create(efi_path.join("shim/16.1-5/EFI/fedora/BOOTX64.CSV"))?;
        std::fs::File::create(efi_path.join("shim/16.1-5/EFI/fedora/mmx64.efi"))?;
        std::fs::File::create(efi_path.join("shim/16.1-5/EFI/fedora/shim.efi"))?;
        std::fs::File::create(efi_path.join("shim/16.1-5/EFI/fedora/shimx64.efi"))?;

        let utf8_tpath =
            Utf8Path::from_path(tpath).ok_or_else(|| anyhow::anyhow!("Path is not valid UTF-8"))?;

        // Test with no filtering - should return all EFI components
        let efi_comps = get_efi_component_from_usr(utf8_tpath, EFILIB, None)?;
        assert_eq!(
            efi_comps,
            Some(vec![
                EFIComponent {
                    name: "grub-cc".to_string(),
                    version: "1:2.12-59.fc45".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/grub-cc/1:2.12-59.fc45/EFI"),
                },
                EFIComponent {
                    name: "grub2".to_string(),
                    version: "1:2.12-58.fc44".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/grub2/1:2.12-58.fc44/EFI"),
                },
                EFIComponent {
                    name: "shim".to_string(),
                    version: "16.1-5".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/shim/16.1-5/EFI"),
                },
            ])
        );

        // Test with filtering for Grub - should only return grub2 and shim
        let efi_comps = get_efi_component_from_usr(utf8_tpath, EFILIB, Some(Bootloader::Grub))?;
        assert_eq!(
            efi_comps,
            Some(vec![
                EFIComponent {
                    name: "grub2".to_string(),
                    version: "1:2.12-58.fc44".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/grub2/1:2.12-58.fc44/EFI"),
                },
                EFIComponent {
                    name: "shim".to_string(),
                    version: "16.1-5".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/shim/16.1-5/EFI"),
                },
            ])
        );

        // Test with filtering for GrubCC - should only return grub-cc and shim
        let efi_comps = get_efi_component_from_usr(utf8_tpath, EFILIB, Some(Bootloader::GrubCC))?;
        assert_eq!(
            efi_comps,
            Some(vec![
                EFIComponent {
                    name: "grub-cc".to_string(),
                    version: "1:2.12-59.fc45".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/grub-cc/1:2.12-59.fc45/EFI"),
                },
                EFIComponent {
                    name: "shim".to_string(),
                    version: "16.1-5".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/shim/16.1-5/EFI"),
                },
            ])
        );

        // Test with filtering for Systemd while no systemd-boot component exists - should
        // error rather than quietly returning shim on its own, which would install a first
        // stage with no second stage behind it.
        let err = get_efi_component_from_usr(utf8_tpath, EFILIB, Some(Bootloader::Systemd))
            .expect_err("missing systemd-boot component should be an error");
        let err = err.to_string();
        assert!(
            err.contains("no 'systemd-boot' component")
                && err.contains("found: grub-cc, grub2, shim"),
            "unexpected error: {err}"
        );

        // systemd-boot structure. Note the binary is named grubx64.efi: that is the second
        // stage filename baked into shim.
        std::fs::create_dir_all(efi_path.join("systemd-boot/261.2-4.fc45/EFI/fedora"))?;
        std::fs::File::create(efi_path.join("systemd-boot/261.2-4.fc45/EFI/fedora/grubx64.efi"))?;

        // Test with filtering for Systemd - should only return shim and systemd-boot
        let efi_comps = get_efi_component_from_usr(utf8_tpath, EFILIB, Some(Bootloader::Systemd))?;
        assert_eq!(
            efi_comps,
            Some(vec![
                EFIComponent {
                    name: "shim".to_string(),
                    version: "16.1-5".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/shim/16.1-5/EFI"),
                },
                EFIComponent {
                    name: "systemd-boot".to_string(),
                    version: "261.2-4.fc45".to_string(),
                    path: Utf8PathBuf::from("usr/lib/efi/systemd-boot/261.2-4.fc45/EFI"),
                },
            ])
        );

        // Test with empty directory - unfiltered discovery returns None, which is
        // how the caller learns to fall back to the legacy update directory.
        std::fs::remove_dir_all(&efi_path)?;
        std::fs::create_dir_all(&efi_path)?;
        let efi_comps = get_efi_component_from_usr(utf8_tpath, EFILIB, None)?;
        assert_eq!(efi_comps, None);

        // ...but a request for a specific bootloader still errors, rather than
        // falling back to a directory that is copied wholesale and so cannot
        // honour the request.
        let err = get_efi_component_from_usr(utf8_tpath, EFILIB, Some(Bootloader::Systemd))
            .expect_err("missing systemd-boot component should be an error");
        let err = err.to_string();
        assert!(
            err.contains("no 'systemd-boot' component") && err.contains("found: none"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    /// The C library's text for `errno`, as error messages include it.
    fn os_error_text(errno: i32) -> String {
        std::io::Error::from_raw_os_error(errno).to_string()
    }

    /// `dir`, padded with "/." to almost PATH_MAX, and a name too long to be
    /// read below it: such a path is longer than PATH_MAX, so reading it fails
    /// with ENAMETOOLONG, for root as well, unlike a file mode.
    fn unreadable_below(dir: &Utf8Path) -> (Utf8PathBuf, String) {
        let mut padded = dir.to_string();
        while padded.len() < 3900 {
            padded.push_str("/.");
        }
        (Utf8PathBuf::from(padded), "x".repeat(255))
    }

    #[test]
    fn test_get_efi_component_from_usr_unreadable() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        // Without usr/lib/efi, there are no components.
        assert_eq!(get_efi_component_from_usr(root, EFILIB, None)?, None);

        // A component directory that cannot be read
        let (padded, long) = unreadable_below(root);
        std::fs::create_dir_all(root.join(EFILIB).join(&long).join("1.0-1/EFI"))?;
        let err = get_efi_component_from_usr(&padded, EFILIB, None)
            .expect_err("an unreadable component must not look absent");
        let enametoolong = os_error_text(libc::ENAMETOOLONG);
        assert!(format!("{err:#}").contains(&enametoolong), "{err:#}");
        Ok(())
    }

    /// A symlink loop fails a walk even for root, which file modes do not.
    #[test]
    fn test_payload_walks_fail_on_symlink_loop() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        let efilib = root.join(EFILIB);
        std::fs::create_dir_all(efilib.parent().unwrap())?;
        std::os::unix::fs::symlink("efi", &efilib)?;
        let err = get_efi_component_from_usr(root, EFILIB, None).unwrap_err();
        assert!(
            format!("{err:#}").contains(&os_error_text(libc::ELOOP)),
            "{err:#}"
        );
        Ok(())
    }

    #[test]
    fn test_holds_file() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        let vendor = root.join("EFI/fedora");
        assert!(!holds_file(vendor.as_std_path(), BOOTLOADER_BIN)?);
        std::fs::create_dir_all(&vendor)?;
        assert!(!holds_file(root.as_std_path(), BOOTLOADER_BIN)?);
        std::fs::write(vendor.join(BOOTLOADER_BIN), "grub")?;
        assert!(holds_file(root.as_std_path(), BOOTLOADER_BIN)?);

        // A symlink loop fails this even for root.
        let looped = root.join("looped");
        std::os::unix::fs::symlink("looped", &looped)?;
        let err = holds_file(looped.as_std_path(), BOOTLOADER_BIN).unwrap_err();
        assert!(
            format!("{err:#}").contains(&os_error_text(libc::ELOOP)),
            "{err:#}"
        );

        // A directory that cannot be read, here with the binary in it
        let (padded, long) = unreadable_below(root);
        let hidden = root.join("hidden").join(&long);
        std::fs::create_dir_all(&hidden)?;
        std::fs::write(hidden.join(BOOTLOADER_BIN), "grub")?;
        let err = holds_file(padded.join("hidden").as_std_path(), BOOTLOADER_BIN)
            .expect_err("an unreadable directory must not hide the binary");
        let enametoolong = os_error_text(libc::ENAMETOOLONG);
        assert!(format!("{err:#}").contains(&enametoolong), "{err:#}");
        Ok(())
    }

    #[test]
    fn test_payload_in_usr_lib_efi() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        assert!(!payload_in_usr_lib_efi(root)?);
        std::fs::create_dir_all(root.join(EFILIB))?;
        assert!(payload_in_usr_lib_efi(root)?);
        // One that cannot be checked does not count as missing,
        std::fs::remove_dir(root.join(EFILIB))?;
        std::os::unix::fs::symlink("efi", root.join(EFILIB))?;
        let err = payload_in_usr_lib_efi(root).unwrap_err();
        assert!(
            format!("{err:#}").contains(&os_error_text(libc::ELOOP)),
            "{err:#}"
        );
        // nor does a symbolic link to nothing, while one to a directory
        // counts.
        std::fs::remove_file(root.join(EFILIB))?;
        std::os::unix::fs::symlink("missing", root.join(EFILIB))?;
        let err = payload_in_usr_lib_efi(root).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!("Checking for {EFILIB} in {root}: a symbolic link to nothing")
        );
        std::fs::create_dir(root.join("usr/lib/missing"))?;
        assert!(payload_in_usr_lib_efi(root)?);
        Ok(())
    }

    #[test]
    fn test_bootloaders_in_payload() -> Result<()> {
        use Bootloader::{Grub, GrubCC, Systemd};
        #[derive(Debug)]
        struct Case {
            /// The components in usr/lib/efi, `None` without that directory.
            /// Each holds the bootloader binary, but shim holds shim.
            usr_lib_efi: Option<&'static [&'static str]>,
            /// Components there, of another version, without any binary
            empty: &'static [&'static str],
            /// A legacy update directory with shim, and whether it has the
            /// GRUB binary as well; `None` without that directory
            legacy_grub: Option<bool>,
            expected: &'static [Bootloader],
        }
        let cases = [
            Case {
                usr_lib_efi: Some(&["grub2", "shim"]),
                empty: &[],
                legacy_grub: None,
                expected: &[Grub],
            },
            Case {
                usr_lib_efi: Some(&["grub2", "shim", "systemd-boot"]),
                empty: &[],
                legacy_grub: None,
                expected: &[Grub, Systemd],
            },
            Case {
                usr_lib_efi: Some(&["grub-cc", "shim"]),
                empty: &[],
                legacy_grub: None,
                expected: &[GrubCC],
            },
            Case {
                usr_lib_efi: Some(&["shim"]),
                empty: &[],
                legacy_grub: None,
                expected: &[],
            },
            // A component without the binary does not count,
            Case {
                usr_lib_efi: Some(&["grub2", "shim"]),
                empty: &["systemd-boot"],
                legacy_grub: None,
                expected: &[Grub],
            },
            // nor does an empty version that an upgrade left behind.
            Case {
                usr_lib_efi: Some(&["grub2", "shim"]),
                empty: &["grub2"],
                legacy_grub: None,
                expected: &[Grub],
            },
            Case {
                usr_lib_efi: Some(&["shim"]),
                empty: &["grub2"],
                legacy_grub: None,
                expected: &[],
            },
            // `install` refuses every bootloader with an empty usr/lib/efi,
            // even next to the legacy update directory.
            Case {
                usr_lib_efi: Some(&[]),
                empty: &[],
                legacy_grub: Some(true),
                expected: &[],
            },
            Case {
                usr_lib_efi: None,
                empty: &[],
                legacy_grub: Some(true),
                expected: &[Grub],
            },
            Case {
                usr_lib_efi: None,
                empty: &[],
                legacy_grub: Some(false),
                expected: &[],
            },
            Case {
                usr_lib_efi: None,
                empty: &[],
                legacy_grub: None,
                expected: &[],
            },
        ];
        for case in &cases {
            let td = tempfile::tempdir()?;
            let root = Utf8Path::from_path(td.path()).unwrap();
            if let Some(components) = case.usr_lib_efi {
                std::fs::create_dir_all(root.join(EFILIB))?;
                for name in components {
                    let vendor = root.join(EFILIB).join(name).join("1.0-1/EFI/fedora");
                    std::fs::create_dir_all(&vendor)?;
                    let binary = if *name == "shim" {
                        SHIM
                    } else {
                        BOOTLOADER_BIN
                    };
                    std::fs::write(vendor.join(binary), "")?;
                }
            }
            for name in case.empty {
                std::fs::create_dir_all(root.join(EFILIB).join(name).join("0.9-1/EFI"))?;
            }
            if let Some(with_grub) = case.legacy_grub {
                let vendor = root.join(BOOTUPD_UPDATES_DIR).join("EFI/centos");
                std::fs::create_dir_all(&vendor)?;
                std::fs::write(vendor.join(SHIM), "shim")?;
                if with_grub {
                    std::fs::write(vendor.join(BOOTLOADER_BIN), "grub")?;
                }
            }
            assert_eq!(bootloaders_in_payload(root)?, case.expected, "{case:?}");
        }

        // A component holding only a binary shim does not load does not
        // count either.
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        for (name, binary) in [
            ("grub2", BOOTLOADER_BIN),
            ("shim", SHIM),
            ("systemd-boot", "systemd-bootx64.efi"),
        ] {
            let vendor = root.join(EFILIB).join(name).join("1.0-1/EFI/fedora");
            std::fs::create_dir_all(&vendor)?;
            std::fs::write(vendor.join(binary), "")?;
        }
        assert_eq!(bootloaders_in_payload(root)?, [Grub]);
        Ok(())
    }

    /// What payload_bootloaders adds to bootloaders_in_payload: the metadata,
    /// its default, and shim
    #[test]
    fn test_payload_bootloaders() -> Result<()> {
        use Bootloader::{Grub, Systemd};
        #[derive(Debug)]
        struct Case {
            /// Module names in the update metadata, `None` without metadata
            metadata: Option<&'static [&'static str]>,
            default: Option<Bootloader>,
            /// The components in usr/lib/efi, `None` without that directory.
            /// The shim component carries the shim binary.
            usr_lib_efi: Option<&'static [&'static str]>,
            /// A legacy update directory with GRUB, and whether it has the
            /// shim binary as well; `None` without that directory
            legacy_shim: Option<bool>,
            expected: Option<&'static [Bootloader]>,
        }
        let cases = [
            Case {
                metadata: None,
                default: None,
                usr_lib_efi: Some(&["grub2", "shim"]),
                legacy_shim: None,
                expected: None,
            },
            Case {
                metadata: Some(&["grub2", "shim", "systemd-boot"]),
                default: Some(Systemd),
                usr_lib_efi: Some(&["grub2", "shim", "systemd-boot"]),
                legacy_shim: None,
                expected: Some(&[Grub, Systemd]),
            },
            // `install` needs shim for any bootloader.
            Case {
                metadata: Some(&["grub2", "systemd-boot"]),
                default: None,
                usr_lib_efi: Some(&["grub2", "systemd-boot"]),
                legacy_shim: None,
                expected: Some(&[]),
            },
            // Metadata not regenerated after removing systemd-boot, which
            // is still the default
            Case {
                metadata: Some(&["grub2", "shim", "systemd-boot"]),
                default: Some(Systemd),
                usr_lib_efi: Some(&["grub2", "shim"]),
                legacy_shim: None,
                expected: Some(&[Grub]),
            },
            // The metadata of the legacy layout names packages.
            Case {
                metadata: Some(&["grub2-efi-x64", "shim-x64"]),
                default: None,
                usr_lib_efi: None,
                legacy_shim: Some(true),
                expected: Some(&[Grub]),
            },
            Case {
                metadata: Some(&["grub2-efi-x64"]),
                default: None,
                usr_lib_efi: None,
                legacy_shim: Some(false),
                expected: Some(&[]),
            },
        ];
        let efi = Efi::default();
        // The answer agrees with `install`, as far as that gets without an ESP.
        let agrees = |root: &Utf8Path| -> Result<()> {
            let available = efi
                .payload_bootloaders(root.as_str())?
                .map(|p| p.available)
                .unwrap_or_default();
            for bootloader in Bootloader::iter() {
                let err = install_without_esp(root, bootloader).unwrap_err();
                let installs = format!("{err:#}").contains("no mounted ESP");
                assert_eq!(
                    available.contains(&bootloader),
                    installs,
                    "{bootloader}: {err:#}"
                );
            }
            Ok(())
        };
        for case in &cases {
            let td = tempfile::tempdir()?;
            let root = Utf8Path::from_path(td.path()).unwrap();
            std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
            if let Some(components) = case.usr_lib_efi {
                std::fs::create_dir_all(root.join(EFILIB))?;
                for name in components {
                    let vendor = root.join(EFILIB).join(name).join("1.0-1/EFI/fedora");
                    std::fs::create_dir_all(&vendor)?;
                    let binary = if *name == "shim" {
                        SHIM
                    } else {
                        BOOTLOADER_BIN
                    };
                    std::fs::write(vendor.join(binary), "")?;
                }
            }
            if let Some(with_shim) = case.legacy_shim {
                let vendor = root.join(BOOTUPD_UPDATES_DIR).join("EFI/fedora");
                std::fs::create_dir_all(&vendor)?;
                std::fs::write(vendor.join(BOOTLOADER_BIN), "")?;
                if with_shim {
                    std::fs::write(vendor.join(SHIM), "")?;
                }
            }
            if let Some(names) = case.metadata {
                let meta = ContentMetadata {
                    timestamp: chrono::Utc::now(),
                    version: names.join(","),
                    versions: Some(
                        names
                            .iter()
                            .map(|name| Module {
                                name: name.to_string(),
                                evr: "1.0-1".into(),
                            })
                            .collect(),
                    ),
                    default_bootloader: case.default,
                };
                write_update_metadata(root.as_str(), efi.component_update_data_name(), &meta)?;
            }
            let expected = case.expected.map(|available| PayloadBootloaders {
                available: available.to_vec(),
                default: case.default,
            });
            assert_eq!(
                efi.payload_bootloaders(root.as_str())?,
                expected,
                "{case:?}"
            );
            agrees(root)?;
        }

        // Two shims, which `install` refuses
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        let grub = root.join(EFILIB).join("grub2/1.0-1/EFI/fedora");
        std::fs::create_dir_all(&grub)?;
        std::fs::write(grub.join(BOOTLOADER_BIN), "")?;
        for version in ["1.0-1", "2.0-1"] {
            let vendor = root
                .join(EFILIB)
                .join("shim")
                .join(version)
                .join("EFI/fedora");
            std::fs::create_dir_all(&vendor)?;
            std::fs::write(vendor.join(SHIM), "")?;
        }
        write_update_metadata(
            root.as_str(),
            efi.component_update_data_name(),
            &create_test_meta("1.0-1"),
        )?;
        let payload = efi.payload_bootloaders(root.as_str())?.unwrap();
        assert!(payload.available.is_empty(), "{payload:?}");
        agrees(root)?;

        // Two versions of grub2, which `install` refuses, next to systemd-boot
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        for component in ["grub2/1.0-1", "grub2/2.0-1", "systemd-boot/1.0-1"] {
            let vendor = root.join(EFILIB).join(component).join("EFI/fedora");
            std::fs::create_dir_all(&vendor)?;
            std::fs::write(vendor.join(BOOTLOADER_BIN), "")?;
        }
        let shim = root.join(EFILIB).join("shim/1.0-1/EFI/fedora");
        std::fs::create_dir_all(&shim)?;
        std::fs::write(shim.join(SHIM), "")?;
        write_update_metadata(
            root.as_str(),
            efi.component_update_data_name(),
            &create_test_meta("1.0-1"),
        )?;
        let payload = efi.payload_bootloaders(root.as_str())?.unwrap();
        assert_eq!(payload.available, [Bootloader::Systemd]);
        agrees(root)?;

        // An older version of grub2 that an upgrade left empty, which does
        // not count, and a systemd-boot component whose binary does not have
        // the name shim loads
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        std::fs::create_dir_all(root.join(EFILIB).join("grub2/1.0-1/EFI"))?;
        for (component, binary) in [
            ("grub2/2.0-1", BOOTLOADER_BIN),
            ("systemd-boot/1.0-1", "systemd-bootx64.efi"),
            ("shim/1.0-1", SHIM),
        ] {
            let vendor = root.join(EFILIB).join(component).join("EFI/fedora");
            std::fs::create_dir_all(&vendor)?;
            std::fs::write(vendor.join(binary), "")?;
        }
        write_update_metadata(
            root.as_str(),
            efi.component_update_data_name(),
            &create_test_meta("1.0-1"),
        )?;
        let payload = efi.payload_bootloaders(root.as_str())?.unwrap();
        assert_eq!(payload.available, [Bootloader::Grub]);
        agrees(root)?;

        // Next to systemd-boot in EFI/fedora: shim only in systemd-boot's
        // component, which a GRUB install does not copy and updates do not
        // accept; shim in a component of its own, with GRUB in another
        // directory, where shim cannot load it; shim and GRUB below a vendor
        // directory; and a shim component that also has a file where shim
        // loads either bootloader from
        const SDBOOT: &str = "systemd-boot/1.0-1/EFI/fedora";
        /// Files in usr/lib/efi besides systemd-boot's, and the bootloaders
        /// that can be installed
        struct Layout {
            files: &'static [(&'static str, &'static str)],
            expected: &'static [Bootloader],
        }
        let layouts = [
            Layout {
                files: &[("grub2/1.0-1/EFI/fedora", BOOTLOADER_BIN), (SDBOOT, SHIM)],
                expected: &[],
            },
            Layout {
                files: &[
                    ("grub2/1.0-1/EFI/redhat", BOOTLOADER_BIN),
                    ("shim/1.0-1/EFI/fedora", SHIM),
                ],
                expected: &[Systemd],
            },
            Layout {
                files: &[
                    ("grub2/1.0-1/EFI/extra/fedora", BOOTLOADER_BIN),
                    ("shim/1.0-1/EFI/extra/fedora", SHIM),
                ],
                expected: &[],
            },
            Layout {
                files: &[
                    ("grub2/1.0-1/EFI/fedora", BOOTLOADER_BIN),
                    ("shim/1.0-1/EFI/fedora", SHIM),
                    ("shim/1.0-1/EFI/fedora", BOOTLOADER_BIN),
                ],
                expected: &[],
            },
            // The ESP's file system ignores case.
            Layout {
                files: &[
                    ("grub2/1.0-1/EFI/fedora", BOOTLOADER_BIN),
                    ("shim/1.0-1/EFI/fedora", SHIM),
                    ("shim/1.0-1/EFI/FEDORA", BOOTLOADER_BIN),
                ],
                expected: &[],
            },
        ];
        for Layout { files, expected } in layouts {
            let td = tempfile::tempdir()?;
            let root = Utf8Path::from_path(td.path()).unwrap();
            std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
            for (dir, name) in files.iter().chain(&[(SDBOOT, BOOTLOADER_BIN)]) {
                // Each a different file, see esp_entries
                let path = root.join(EFILIB).join(dir).join(name);
                std::fs::create_dir_all(path.parent().unwrap())?;
                std::fs::write(&path, path.as_str())?;
            }
            write_update_metadata(
                root.as_str(),
                efi.component_update_data_name(),
                &create_test_meta("1.0-1"),
            )?;
            let payload = efi.payload_bootloaders(root.as_str())?.unwrap();
            assert_eq!(payload.available, expected, "{files:?}");
            agrees(root)?;
        }

        // A legacy update directory that is a symbolic link
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        let updates = root.join(BOOTUPD_UPDATES_DIR);
        let real = updates.join("EFI.real/fedora");
        std::fs::create_dir_all(&real)?;
        std::fs::write(real.join(SHIM), "")?;
        std::fs::write(real.join(BOOTLOADER_BIN), "")?;
        std::os::unix::fs::symlink("EFI.real", updates.join("EFI"))?;
        write_update_metadata(
            root.as_str(),
            efi.component_update_data_name(),
            &create_test_meta("1.0-1"),
        )?;
        let payload = efi.payload_bootloaders(root.as_str())?.unwrap();
        assert!(payload.available.is_empty(), "{payload:?}");
        agrees(root)?;

        // A symbolic link in a copied component, even one that loops, which
        // `install` cannot copy to the ESP
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        for (dir, name) in [
            ("grub2/1.0-1/EFI/fedora", BOOTLOADER_BIN),
            ("shim/1.0-1/EFI/fedora", SHIM),
        ] {
            let dir = root.join(EFILIB).join(dir);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join(name), "")?;
        }
        let extra = root.join(EFILIB).join("extra/1.0-1/EFI");
        std::fs::create_dir_all(&extra)?;
        std::os::unix::fs::symlink("fedora", extra.join("fedora"))?;
        write_update_metadata(
            root.as_str(),
            efi.component_update_data_name(),
            &create_test_meta("1.0-1"),
        )?;
        let payload = efi.payload_bootloaders(root.as_str())?.unwrap();
        assert!(payload.available.is_empty(), "{payload:?}");
        agrees(root)?;

        // A file that the recorded file tree would refuse
        std::fs::remove_file(extra.join("fedora"))?;
        std::fs::write(root.join(EFILIB).join(".btmp.leftover"), "")?;
        let payload = efi.payload_bootloaders(root.as_str())?.unwrap();
        assert!(payload.available.is_empty(), "{payload:?}");
        agrees(root)?;

        // A usr/lib/efi that links out of the source root, which `install`
        // reads the file tree from, is an error, as for `install`.
        std::fs::remove_file(root.join(EFILIB).join(".btmp.leftover"))?;
        let outside = tempfile::tempdir()?;
        std::fs::rename(root.join(EFILIB), outside.path().join("efi"))?;
        std::os::unix::fs::symlink(outside.path().join("efi"), root.join(EFILIB))?;
        // Without shim there, a check that read outside the source root
        // first would answer differently.
        std::fs::remove_file(outside.path().join("efi/shim/1.0-1/EFI/fedora").join(SHIM))?;
        let err = efi.payload_bootloaders(root.as_str()).unwrap_err();
        assert!(format!("{err:#}").contains("opening update dir"), "{err:#}");
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("opening update dir"), "{err:#}");
        Ok(())
    }

    #[test]
    fn test_get_system_name() {
        assert_eq!("Fedora", &get_system_name("Fedora release 44 (Forty Four)"));
        assert_eq!("CentOS Stream", &get_system_name("CentOS Stream release 9"));
        assert_eq!(
            "Red Hat Enterprise Linux",
            &get_system_name("Red Hat Enterprise Linux release 10.2 (Coughlan)")
        );
        assert_eq!("no_change", &get_system_name("no_change"));
        assert_eq!("", &get_system_name(""));
    }

    #[test]
    fn test_string_from_utf16_bytes() {
        assert_eq!(
            "hello",
            string_from_utf16_bytes(&[b'h', 0, b'e', 0, b'l', 0, b'l', 0, b'o', 0]),
        );
        assert_eq!(
            "nul",
            string_from_utf16_bytes(&[b'n', 0, b'u', 0, b'l', 0, 0, 0, b'l', b'0']),
        );
        assert_eq!(
            "SYS",
            string_from_utf16_bytes(&[b'S', 0, b'Y', 0, b'S', 0, 0, 0, 0,]),
        );
        assert_eq!("", string_from_utf16_bytes(&[]));
        assert_eq!("", string_from_utf16_bytes(&[0, 0]));
    }

    #[test]
    fn test_query_updatable_new_content_wins() -> Result<()> {
        use crate::filetree::FileTree;
        use chrono::Utc;

        let sysroot = tempfile::tempdir()?;
        let sysroot_path = sysroot.path();
        let utf8_sysroot = Utf8Path::from_path(sysroot_path)
            .ok_or_else(|| anyhow::anyhow!("Path is not valid UTF-8"))?;

        // The update payload from the target image, with a lower EVR (legacy layout)
        let update_payload = "usr/lib/bootupd/updates/EFI";
        let update_payload_dir = sysroot_path.join(update_payload);
        std::fs::create_dir_all(update_payload_dir.join("fedora"))?;
        std::fs::write(
            update_payload_dir.join("fedora/shimx64.efi"),
            "shim data new",
        )?;

        let update_meta = ContentMetadata {
            timestamp: Utc::now(),
            version: "shim-16.1-7.el9".into(),
            versions: Some(vec![Module {
                name: "shim".into(),
                evr: "16.1-7.el9".into(),
            }]),
            default_bootloader: None,
        };
        write_update_metadata(
            utf8_sysroot.as_str(),
            PathBuf::from("EFI.json"),
            &update_meta,
        )?;

        // The installed shim has a higher EVR than the update
        let installed_meta = ContentMetadata {
            timestamp: Utc::now(),
            version: "shim-16.1-8.el9_6".into(),
            versions: Some(vec![Module {
                name: "shim".into(),
                evr: "16.1-8.el9_6".into(),
            }]),
            default_bootloader: None,
        };

        // Old payload with the content that is currently installed
        let old_payload = tempfile::tempdir()?;
        std::fs::create_dir_all(old_payload.path().join("fedora"))?;
        std::fs::write(
            old_payload.path().join("fedora/shimx64.efi"),
            "shim data old",
        )?;

        let sysroot_dir = Dir::open_ambient_dir(sysroot_path, ambient_authority())?;
        let old_payload_dir = Dir::open_ambient_dir(old_payload.path(), ambient_authority())?;
        let sysroot = Sysroot {
            dir: &sysroot_dir,
            path: utf8_sysroot,
        };
        let dirs_to_skip = Bootloader::Grub.dirs_to_skip();
        let efi = Efi::default();

        let installed = |filetree| InstalledContent {
            meta: installed_meta.clone(),
            filetree,
            adopted_from: None,
        };

        // Content differs, so the update is applied despite the lower EVR
        let inst = installed(Some(FileTree::new_from_dir(
            &old_payload_dir,
            Some(dirs_to_skip.clone()),
        )?));
        let (update, updatable) = efi.query_updatable(sysroot, &inst, Bootloader::Grub)?;
        assert!(update.is_some());
        assert!(matches!(updatable, ComponentUpdatable::Upgradable));

        // Content is identical, so there is no update even though the
        // version strings differ
        let payload_dir = sysroot.dir.open_dir(update_payload)?;
        let inst = installed(Some(FileTree::new_from_dir(
            &payload_dir,
            Some(dirs_to_skip.clone()),
        )?));
        let (update, updatable) = efi.query_updatable(sysroot, &inst, Bootloader::Grub)?;
        assert!(update.is_some());
        assert!(matches!(updatable, ComponentUpdatable::AtLatestVersion));

        // A missing installed filetree is not a valid EFI state
        let inst = installed(None);
        let err = efi
            .query_updatable(sysroot, &inst, Bootloader::Grub)
            .expect_err("missing installed filetree must be an error");
        assert!(err.to_string().contains("No filetree"));

        // No update metadata means no update available
        let empty = tempfile::tempdir()?;
        let empty_dir = Dir::open_ambient_dir(empty.path(), ambient_authority())?;
        let utf8_empty = Utf8Path::from_path(empty.path())
            .ok_or_else(|| anyhow::anyhow!("Path is not valid UTF-8"))?;
        let empty_sysroot = Sysroot {
            dir: &empty_dir,
            path: utf8_empty,
        };
        let (update, updatable) = efi.query_updatable(empty_sysroot, &inst, Bootloader::Grub)?;
        assert!(update.is_none());
        assert!(matches!(updatable, ComponentUpdatable::NoUpdateAvailable));

        Ok(())
    }

    #[test]
    fn test_query_updatable_content_wins_usr_lib_efi() -> Result<()> {
        use crate::filetree::FileTree;

        let sysroot = tempfile::tempdir()?;
        let sysroot_path = sysroot.path();
        let utf8_sysroot = Utf8Path::from_path(sysroot_path)
            .ok_or_else(|| anyhow::anyhow!("Path is not valid UTF-8"))?;

        // The update payload in the new layout, with a lower EVR than the
        // installed shim
        let payload_files = [
            ("shim/16.1-7.el9/EFI/fedora/shimx64.efi", "shim data new"),
            ("grub2/2.12-7.el9/EFI/fedora/grubx64.efi", "grub2 payload"),
            // Same file name as grub2's bootloader, shipped by another bootloader
            (
                "systemd-boot/261.2-4/EFI/fedora/grubx64.efi",
                "systemd-boot payload",
            ),
        ];
        for (path, contents) in payload_files {
            let path = sysroot_path.join("usr/lib/efi").join(path);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, contents)?;
        }

        std::fs::create_dir_all(utf8_sysroot.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            utf8_sysroot.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("shim-16.1-7.el9"),
        )?;

        // A payload with the content that is currently installed
        let old_payload = tempfile::tempdir()?;
        let old_files = [
            ("shim/16.1-8.el9_6/EFI/fedora/shimx64.efi", "shim data old"),
            ("grub2/2.12-8.el9_6/EFI/fedora/grubx64.efi", "grub2 payload"),
        ];
        for (path, contents) in old_files {
            std::fs::create_dir_all(old_payload.path().join(path).parent().unwrap())?;
            std::fs::write(old_payload.path().join(path), contents)?;
        }

        let sysroot_dir = Dir::open_ambient_dir(sysroot_path, ambient_authority())?;
        let old_payload_dir = Dir::open_ambient_dir(old_payload.path(), ambient_authority())?;
        let sysroot = Sysroot {
            dir: &sysroot_dir,
            path: utf8_sysroot,
        };
        let dirs_to_skip = Bootloader::Grub.dirs_to_skip();
        let efi = Efi::default();

        // Changed content wins even though the EVR is lower
        let inst = InstalledContent {
            meta: create_test_meta("shim-16.1-8.el9_6"),
            filetree: Some(FileTree::new_from_dir(
                &old_payload_dir,
                Some(dirs_to_skip.clone()),
            )?),
            adopted_from: None,
        };
        let (update, updatable) = efi.query_updatable(sysroot, &inst, Bootloader::Grub)?;
        assert!(update.is_some());
        assert!(matches!(updatable, ComponentUpdatable::Upgradable));

        // A repackaged shim under a different version directory, but with
        // identical file content, is not an update
        std::fs::write(
            old_payload
                .path()
                .join("shim/16.1-8.el9_6/EFI/fedora/shimx64.efi"),
            "shim data new",
        )?;
        let inst = InstalledContent {
            meta: create_test_meta("shim-16.1-8.el9_6"),
            filetree: Some(FileTree::new_from_dir(
                &old_payload_dir,
                Some(dirs_to_skip),
            )?),
            adopted_from: None,
        };
        let (update, updatable) = efi.query_updatable(sysroot, &inst, Bootloader::Grub)?;
        assert!(update.is_some());
        assert!(matches!(updatable, ComponentUpdatable::AtLatestVersion));

        Ok(())
    }

    #[test]
    fn test_query_updatable_cross_layout() -> Result<()> {
        use crate::filetree::FileTree;

        let sysroot = tempfile::tempdir()?;
        let sysroot_path = sysroot.path();
        let utf8_sysroot = Utf8Path::from_path(sysroot_path)
            .ok_or_else(|| anyhow::anyhow!("Path is not valid UTF-8"))?;

        // The update payload uses the usr/lib/efi layout
        let new_shim = "shim/16.1-7.el9/EFI/fedora/shimx64.efi";
        std::fs::create_dir_all(
            sysroot_path
                .join("usr/lib/efi")
                .join("shim/16.1-7.el9/EFI/fedora"),
        )?;
        std::fs::write(sysroot_path.join("usr/lib/efi").join(new_shim), "shim data")?;

        std::fs::create_dir_all(utf8_sysroot.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            utf8_sysroot.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("shim-16.1-7.el9"),
        )?;

        // The installed filetree was recorded from the legacy layout, which
        // holds the ESP contents directly without versioned directories
        let old_payload = tempfile::tempdir()?;
        std::fs::create_dir_all(old_payload.path().join("fedora"))?;
        std::fs::write(
            old_payload.path().join("fedora/shimx64.efi"),
            "shim data old",
        )?;

        let sysroot_dir = Dir::open_ambient_dir(sysroot_path, ambient_authority())?;
        let old_payload_dir = Dir::open_ambient_dir(old_payload.path(), ambient_authority())?;
        let sysroot = Sysroot {
            dir: &sysroot_dir,
            path: utf8_sysroot,
        };
        let dirs_to_skip = Bootloader::Grub.dirs_to_skip();
        let efi = Efi::default();

        // Changed content is an update even across layouts. Both trees are
        // keyed by ESP destination path, so they are comparable
        let inst = InstalledContent {
            meta: create_test_meta("shim-15.8-4"),
            filetree: Some(FileTree::new_from_dir(
                &old_payload_dir,
                Some(dirs_to_skip.clone()),
            )?),
            adopted_from: None,
        };
        let (update, updatable) = efi.query_updatable(sysroot, &inst, Bootloader::Grub)?;
        assert!(update.is_some());
        assert!(matches!(updatable, ComponentUpdatable::Upgradable));

        // Identical content across layouts is not an update
        std::fs::write(old_payload.path().join("fedora/shimx64.efi"), "shim data")?;
        let inst = InstalledContent {
            meta: create_test_meta("shim-15.8-4"),
            filetree: Some(FileTree::new_from_dir(
                &old_payload_dir,
                Some(dirs_to_skip),
            )?),
            adopted_from: None,
        };
        let (update, updatable) = efi.query_updatable(sysroot, &inst, Bootloader::Grub)?;
        assert!(update.is_some());
        assert!(matches!(updatable, ComponentUpdatable::AtLatestVersion));

        Ok(())
    }

    #[test]
    fn test_get_update_payload_dir() -> Result<()> {
        let tmp_sysroot = tempfile::tempdir()?;
        let utf8_sysroot = Utf8Path::from_path(tmp_sysroot.path()).expect("UTF-8");
        let sysroot_dir = Dir::open_ambient_dir(utf8_sysroot, ambient_authority())?;
        let sysroot = Sysroot {
            dir: &sysroot_dir,
            path: utf8_sysroot,
        };
        let efi = Efi::default();

        // An empty usr/lib/efi falls back to the legacy layout
        std::fs::create_dir_all(utf8_sysroot.join(EFILIB))?;
        let legacy = utf8_sysroot.join(BOOTUPD_UPDATES_DIR).join("EFI");
        std::fs::create_dir_all(&legacy)?;
        std::fs::write(legacy.join("marker"), "legacy")?;
        let payload_dir = efi.get_update_payload_dir(sysroot)?;
        assert!(payload_dir.exists("marker"));

        // A component in usr/lib/efi wins over the legacy layout
        std::fs::create_dir_all(utf8_sysroot.join(EFILIB).join("shim/16.1-7.el9/EFI/fedora"))?;
        std::fs::write(
            utf8_sysroot
                .join(EFILIB)
                .join("shim/16.1-7.el9/EFI/fedora/shimx64.efi"),
            "shim",
        )?;
        let payload_dir = efi.get_update_payload_dir(sysroot)?;
        assert!(payload_dir.exists("shim/16.1-7.el9/EFI/fedora/shimx64.efi"));

        // A usr/lib/efi that cannot be checked does not fall back either
        std::fs::remove_dir_all(utf8_sysroot.join(EFILIB))?;
        std::os::unix::fs::symlink("efi", utf8_sysroot.join(EFILIB))?;
        let err = efi.get_update_payload_dir(sysroot).unwrap_err();
        assert!(
            format!("{err:#}").contains(&os_error_text(libc::ELOOP)),
            "{err:#}"
        );

        Ok(())
    }

    #[test]
    fn test_generate_update_metadata_unreadable_usr_lib_efi() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        let legacy = root.join(ostreeutil::BOOT_PREFIX).join("efi/EFI/fedora");
        std::fs::create_dir_all(&legacy)?;
        std::fs::write(legacy.join("shimx64.efi"), "shim")?;
        std::os::unix::fs::symlink("efi", root.join(EFILIB))?;
        let err = Efi::default()
            .generate_update_metadata(root.as_str())
            .unwrap_err();
        assert!(
            format!("{err:#}").contains(&os_error_text(libc::ELOOP)),
            "{err:#}"
        );
        // The legacy payload stays where it is.
        assert!(legacy.join("shimx64.efi").exists());
        Ok(())
    }

    #[test]
    fn test_ensure_boot_components() -> Result<()> {
        let sysroot = tempfile::tempdir()?;
        let utf8_sysroot = Utf8Path::from_path(sysroot.path()).expect("UTF-8");

        // No usr/lib/efi at all
        ensure_boot_components(utf8_sysroot, Bootloader::Grub, true)?;

        // A payload with only the grub2 component, missing shim
        let grub2 = utf8_sysroot
            .join(EFILIB)
            .join("grub2/2.12-7.el9/EFI/fedora");
        std::fs::create_dir_all(&grub2)?;
        std::fs::write(grub2.join("grubx64.efi"), "grub")?;

        ensure_boot_components(utf8_sysroot, Bootloader::Grub, false)?;
        let err = ensure_boot_components(utf8_sysroot, Bootloader::Grub, true)
            .expect_err("missing shim component must be an error");
        assert!(err.to_string().contains("no 'shim' component"));

        // With shim
        let shim = utf8_sysroot.join(EFILIB).join("shim/16.1-7.el9/EFI/fedora");
        std::fs::create_dir_all(&shim)?;
        std::fs::write(shim.join("shimx64.efi"), "shim")?;
        ensure_boot_components(utf8_sysroot, Bootloader::Grub, true)?;

        // The same payload has no systemd-boot component
        let err = ensure_boot_components(utf8_sysroot, Bootloader::Systemd, true)
            .expect_err("missing component must be an error");
        assert!(err.to_string().contains("no 'systemd-boot' component"));

        Ok(())
    }

    #[test]
    fn test_ensure_one_spelling() -> Result<()> {
        use crate::filetree::FileTree;

        let tree_from = |files: &[String]| -> Result<FileTree> {
            let payload = tempfile::tempdir()?;
            for f in files {
                let p = payload.path().join(f);
                std::fs::create_dir_all(p.parent().unwrap())?;
                std::fs::write(&p, f)?;
            }
            FileTree::new_from_dir(
                &Dir::open_ambient_dir(payload.path(), ambient_authority())?,
                None,
            )
        };
        let current = tree_from(&[format!("fedora/{SHIM}"), format!("fedora/{BOOTLOADER_BIN}")])?;
        let bin_upper = BOOTLOADER_BIN.to_ascii_uppercase();
        // An update that keeps the names, adds new ones, or names a file in
        // the same directory another way, which apply_diff removes before it
        // writes the new name
        for update in [
            vec![format!("fedora/{SHIM}"), format!("fedora/{BOOTLOADER_BIN}")],
            vec![
                format!("fedora/{SHIM}"),
                format!("fedora/{BOOTLOADER_BIN}"),
                "fedora/mmx64.efi".into(),
                "BOOT/fbx64.efi".into(),
            ],
            vec![format!("fedora/{SHIM}"), format!("fedora/{bin_upper}")],
            vec![
                format!("fedora/{SHIM}"),
                format!("fedora/{BOOTLOADER_BIN}."),
            ],
        ] {
            ensure_one_spelling(Some(&current), &tree_from(&update)?)?;
        }
        let refused = |current: Option<&FileTree>, update: &[String], first: &str, second: &str| {
            let err = ensure_one_spelling(current, &tree_from(update)?).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "One ESP entry would be named both EFI/{first} and EFI/{second}, which bootupd cannot apply"
                ),
                "{update:?}"
            );
            anyhow::Ok(())
        };
        // A directory directly below EFI named another way
        refused(
            Some(&current),
            &[
                format!("fedora/{SHIM}"),
                format!("fedora/{BOOTLOADER_BIN}"),
                "FEDORA/extra.efi".into(),
            ],
            "fedora",
            "FEDORA",
        )?;
        refused(
            Some(&current),
            &[format!("FEDORA/{SHIM}"), format!("FEDORA/{BOOTLOADER_BIN}")],
            "fedora",
            "FEDORA",
        )?;
        // An entry named two ways within the update, which adoption checks
        // alone
        let both = [
            format!("fedora/{SHIM}"),
            format!("fedora/{bin_upper}"),
            format!("fedora/{BOOTLOADER_BIN}"),
        ];
        refused(
            Some(&current),
            &both,
            &format!("fedora/{bin_upper}"),
            &format!("fedora/{BOOTLOADER_BIN}"),
        )?;
        refused(
            None,
            &both,
            &format!("fedora/{bin_upper}"),
            &format!("fedora/{BOOTLOADER_BIN}"),
        )?;
        // An installed tree that already names a file two ways, as an older
        // bootupd could record copies of one file: dropping one name would
        // remove the file.
        let aliased = tree_from(&[
            format!("fedora/{SHIM}"),
            format!("fedora/{bin_upper}"),
            format!("fedora/{BOOTLOADER_BIN}"),
        ])?;
        refused(
            Some(&aliased),
            &[format!("fedora/{SHIM}"), format!("fedora/{BOOTLOADER_BIN}")],
            &format!("fedora/{bin_upper}"),
            &format!("fedora/{BOOTLOADER_BIN}"),
        )?;
        // An entry that is both a file and a directory, as components merged
        // into one tree can make one
        let mut merged = tree_from(&[format!("fedora/{SHIM}"), "assets".into()])?;
        merged
            .children
            .extend(tree_from(&["assets/note.txt".into()])?.children);
        let err = ensure_one_spelling(Some(&current), &merged).unwrap_err();
        assert_eq!(
            err.to_string(),
            "EFI/assets would be both a file and a directory on the ESP, which bootupd cannot apply"
        );
        // A directory directly below EFI with a trailing dot, which FAT drops
        let err = ensure_one_spelling(
            Some(&current),
            &tree_from(&[format!("fedora/{SHIM}"), "assets./note.txt".into()])?,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "EFI/assets. ends in a dot, which the ESP's FAT file system drops, which bootupd cannot apply"
        );
        let refused_with = |current: Option<&FileTree>, update: &[String], message: &str| {
            let err = ensure_one_spelling(current, &tree_from(update)?).unwrap_err();
            assert_eq!(err.to_string(), message, "{update:?}");
            anyhow::Ok(())
        };
        let with = |tree: &[String], more: &[&str]| -> Vec<String> {
            tree.iter()
                .cloned()
                .chain(more.iter().map(|m| m.to_string()))
                .collect()
        };
        let base = [format!("fedora/{SHIM}"), format!("fedora/{BOOTLOADER_BIN}")];
        // A file where the installed files have a directory, which apply_diff
        // cannot stage, but not the other way round
        let assets = tree_from(&with(&base, &["fedora/assets/old.txt", "BOOT/old.txt"]))?;
        for (file, dir) in [
            ("fedora/assets", "fedora/assets"),
            ("fedora/ASSETS", "fedora/assets"),
            ("BOOT", "BOOT"),
        ] {
            refused_with(
                Some(&assets),
                &with(&base, &[file]),
                &format!("The update would replace the directory EFI/{dir} with the file EFI/{file}, which bootupd cannot apply"),
            )?;
        }
        let assets_file = tree_from(&with(&base, &["fedora/assets"]))?;
        ensure_one_spelling(
            Some(&assets_file),
            &tree_from(&with(&base, &["fedora/assets/new.txt"]))?,
        )?;
        ensure_one_spelling(None, &tree_from(&with(&base, &["fedora/assets"]))?)?;
        // Names like those vfat makes up for long names, in the update
        for (more, name) in [
            ("fedora/RELEAS~1", "fedora/RELEAS~1"),
            ("fedora/RELEAS~1/notes.txt", "fedora/RELEAS~1"),
        ] {
            let message = format!(
                "EFI/{name} has a name the ESP's FAT file system may give another entry as its short name, which bootupd cannot apply"
            );
            refused_with(Some(&current), &with(&base, &[more]), &message)?;
            refused_with(None, &with(&base, &[more]), &message)?;
        }
        // Also in the installed files, where it may be the short name of
        // another, which dropping it would remove
        let tilde = tree_from(&with(&base, &["fedora/RELEAS~1", "fedora/release-notes"]))?;
        refused_with(
            Some(&tilde),
            &with(&base, &["fedora/release-notes"]),
            "EFI/fedora/RELEAS~1 has a name the ESP's FAT file system may give another entry as its short name, which bootupd cannot apply",
        )?;
        ensure_one_spelling(None, &current)?;
        Ok(())
    }

    #[test]
    fn test_ensure_boot_binaries() -> Result<()> {
        use crate::filetree::FileTree;

        let tree_from = |files: &[&str]| -> Result<FileTree> {
            let payload = tempfile::tempdir()?;
            for f in files {
                let p = payload.path().join(f);
                std::fs::create_dir_all(p.parent().unwrap())?;
                std::fs::write(&p, f)?;
            }
            FileTree::new_from_dir(
                &Dir::open_ambient_dir(payload.path(), ambient_authority())?,
                None,
            )
        };

        let current = tree_from(&[
            &format!("fedora/{SHIM}"),
            &format!("fedora/{BOOTLOADER_BIN}"),
        ])?;

        // A payload which keeps both binaries is accepted
        let update = tree_from(&[
            &format!("fedora/{SHIM}"),
            &format!("fedora/{BOOTLOADER_BIN}"),
        ])?;
        ensure_boot_binaries(&current, &update, true)?;

        // A payload which drops the shim is refused while booting via shim
        let update = tree_from(&[&format!("fedora/{BOOTLOADER_BIN}")])?;
        let err = ensure_boot_binaries(&current, &update, true)
            .expect_err("dropping the shim must be refused");
        assert!(err.to_string().contains(SHIM));

        // The shim is not required when the system does not boot via it
        ensure_boot_binaries(&current, &update, false)?;

        // A payload which drops the bootloader is always refused
        let update = tree_from(&[&format!("fedora/{SHIM}")])?;
        let err = ensure_boot_binaries(&current, &update, true)
            .expect_err("dropping the bootloader must be refused");
        assert!(err.to_string().contains(BOOTLOADER_BIN));

        // A payload which moves the bootloader to another path is
        // refused, since the firmware and shim resolve it by path
        let update = tree_from(&[
            &format!("fedora/{SHIM}"),
            &format!("redhat/{BOOTLOADER_BIN}"),
        ])?;
        let err = ensure_boot_binaries(&current, &update, true)
            .expect_err("moving the bootloader must be refused");
        assert!(err.to_string().contains(BOOTLOADER_BIN));

        Ok(())
    }

    #[test]
    fn test_install_refuses_payload_missing_bootloader() -> Result<()> {
        let sysroot = tempfile::tempdir()?;
        let utf8_sysroot = Utf8Path::from_path(sysroot.path()).expect("UTF-8");

        // A payload with only the shim component, missing grub2
        let shim = utf8_sysroot.join(EFILIB).join("shim/16.1/EFI/fedora");
        std::fs::create_dir_all(&shim)?;
        std::fs::write(shim.join("shimx64.efi"), "shim")?;
        std::fs::create_dir_all(utf8_sysroot.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            utf8_sysroot.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("shim 16.1"),
        )?;

        let dest = tempfile::tempdir()?;
        let err = Efi::default()
            .install(
                sysroot.path().to_str().unwrap(),
                dest.path().to_str().unwrap(),
                None,
                false,
                Bootloader::Grub,
            )
            .expect_err("install must refuse a payload missing the bootloader");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "Cannot install bootloader 'grub': {EFILIB} has no 'grub2' component holding {BOOTLOADER_BIN}; the update payload carries no bootloader"
            )
        );

        Ok(())
    }

    /// Run `install` from `src_root` to a fresh destination without an ESP, so
    /// that it fails at the latest when looking for the ESP.
    fn install_without_esp(src_root: &Utf8Path, bootloader: Bootloader) -> Result<()> {
        let dest = tempfile::tempdir()?;
        let dest = Utf8Path::from_path(dest.path()).expect("UTF-8");
        Efi::default().install(src_root.as_str(), dest.as_str(), None, false, bootloader)?;
        Ok(())
    }

    #[test]
    fn test_install_refuses_bootloader_not_in_payload() -> Result<()> {
        // The legacy update directory, which only carries GRUB
        let sysroot = tempfile::tempdir()?;
        let utf8_sysroot = Utf8Path::from_path(sysroot.path()).expect("UTF-8");
        let vendor = utf8_sysroot.join(BOOTUPD_UPDATES_DIR).join("EFI/centos");
        std::fs::create_dir_all(&vendor)?;
        std::fs::write(vendor.join(SHIM), "shim")?;
        std::fs::write(vendor.join(BOOTLOADER_BIN), "grub")?;
        write_update_metadata(
            utf8_sysroot.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2-efi-x64 1:2.12-58.el10"),
        )?;

        for bootloader in [Bootloader::GrubCC, Bootloader::Systemd] {
            let err = install_without_esp(utf8_sysroot, bootloader)
                .expect_err("install must refuse a bootloader the payload does not carry");
            assert!(
                format!("{err:#}").contains("in usr/lib/bootupd/updates/EFI carries only grub"),
                "{err:#}"
            );
        }
        // GRUB gets past the payload checks.
        let err = install_without_esp(utf8_sysroot, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("no mounted ESP"), "{err:#}");
        Ok(())
    }

    #[test]
    fn test_install_refuses_two_versions_of_bootloader() -> Result<()> {
        let sysroot = tempfile::tempdir()?;
        let utf8_sysroot = Utf8Path::from_path(sysroot.path()).expect("UTF-8");
        std::fs::create_dir_all(utf8_sysroot.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            utf8_sysroot.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2 1:2.12-2"),
        )?;
        for version in ["1:2.12-2", "1:2.12-1"] {
            let grub = utf8_sysroot.join(EFILIB).join("grub2").join(version);
            std::fs::create_dir_all(grub.join("EFI/fedora"))?;
            std::fs::write(grub.join("EFI/fedora").join(BOOTLOADER_BIN), version)?;
        }
        let shim = utf8_sysroot.join(EFILIB).join("shim/16.1-1/EFI/fedora");
        std::fs::create_dir_all(&shim)?;
        std::fs::write(shim.join(SHIM), "shim")?;

        let err = install_without_esp(utf8_sysroot, Bootloader::Grub).unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("several versions of its 'grub2' component: 1:2.12-1, 1:2.12-2"),
            "{err:#}"
        );

        // An upgrade can leave the empty directory of the older version.
        let older = utf8_sysroot.join(EFILIB).join("grub2/1:2.12-1/EFI/fedora");
        std::fs::remove_file(older.join(BOOTLOADER_BIN))?;
        let err = install_without_esp(utf8_sysroot, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("no mounted ESP"), "{err:#}");
        Ok(())
    }

    #[test]
    fn test_ensure_one_version() {
        ensure_one_version(Bootloader::Grub, &["1:2.12-9.fc44".into()]).unwrap();
        let versions = ["1:2.12-9.fc44".into(), "1:2.12-10.fc44".into()];
        let err = ensure_one_version(Bootloader::Grub, &versions).unwrap_err();
        // Sorted, as strings
        assert!(
            err.to_string().ends_with(
                "several versions of its 'grub2' component: 1:2.12-10.fc44, 1:2.12-9.fc44"
            ),
            "{err}"
        );
    }

    #[test]
    fn test_install_checks_shim_before_the_esp() -> Result<()> {
        let sysroot = tempfile::tempdir()?;
        let utf8_sysroot = Utf8Path::from_path(sysroot.path()).expect("UTF-8");
        std::fs::create_dir_all(utf8_sysroot.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            utf8_sysroot.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2 1:2.12-1"),
        )?;
        let grub = utf8_sysroot.join(EFILIB).join("grub2/1:2.12-1/EFI/fedora");
        std::fs::create_dir_all(&grub)?;
        std::fs::write(grub.join(BOOTLOADER_BIN), "grub")?;
        let shim = |version: &str| utf8_sysroot.join(EFILIB).join("shim").join(version);

        let err = install_without_esp(utf8_sysroot, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("Failed to find"), "{err:#}");

        for version in ["16.1-1", "16.1-2"] {
            let vendor = shim(version).join("EFI/fedora");
            std::fs::create_dir_all(&vendor)?;
            std::fs::write(vendor.join(SHIM), "shim")?;
        }
        let err = install_without_esp(utf8_sysroot, Bootloader::Grub).unwrap_err();
        let found = ["16.1-1", "16.1-2"].map(|v| shim(v).join("EFI/fedora").join(SHIM).to_string());
        assert!(
            format!("{err:#}").ends_with(&format!(
                "Found multiple {SHIM} in the image: {}",
                found.join(", ")
            )),
            "{err:#}"
        );

        // With one shim, `install` gets to the ESP.
        std::fs::remove_dir_all(shim("16.1-2"))?;
        let err = install_without_esp(utf8_sysroot, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("no mounted ESP"), "{err:#}");
        Ok(())
    }

    /// An unreadable payload is an error even without a bootloader to
    /// install, as in one with only shim.
    #[test]
    fn test_payload_bootloaders_unreadable_without_bootloader() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        let efi = Efi::default();
        let meta = ContentMetadata {
            timestamp: chrono::Utc::now(),
            version: "shim".into(),
            versions: Some(vec![Module {
                name: "shim".into(),
                evr: "1.0-1".into(),
            }]),
            default_bootloader: None,
        };
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(root.as_str(), efi.component_update_data_name(), &meta)?;
        let shim = root.join(EFILIB).join("shim/1.0-1/EFI");
        std::fs::create_dir_all(shim.join("fedora"))?;
        std::fs::write(shim.join("fedora").join(SHIM), "")?;
        let available = |root: &Utf8Path| -> Result<_> {
            Ok(efi.payload_bootloaders(root.as_str())?.map(|p| p.available))
        };
        assert_eq!(available(root)?, Some(vec![]));
        // A directory that cannot be read, below where components are found
        let (padded, long) = unreadable_below(root);
        std::fs::create_dir_all(shim.join(&long))?;
        let err = available(&padded).expect_err("an unreadable payload must not look empty");
        let enametoolong = os_error_text(libc::ENAMETOOLONG);
        assert!(format!("{err:#}").contains(&enametoolong), "{err:#}");
        Ok(())
    }

    /// `install` refuses a shim that it would not copy for the bootloader, or
    /// that is not in a 'shim' component, which updates require, while a shim
    /// component goes with every bootloader.
    #[test]
    fn test_install_refuses_shim_it_does_not_copy() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            root.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2 1:2.12-1"),
        )?;
        for component in ["grub2/1:2.12-1", "systemd-boot/262-1"] {
            let vendor = root.join(EFILIB).join(component).join("EFI/fedora");
            std::fs::create_dir_all(&vendor)?;
            std::fs::write(vendor.join(BOOTLOADER_BIN), component)?;
        }
        // The only shim is in systemd-boot's component, which a GRUB install
        // does not copy.
        let sdboot = root.join(EFILIB).join("systemd-boot/262-1/EFI/fedora");
        std::fs::write(sdboot.join(SHIM), "shim")?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(
            format!("{err:#}").ends_with(&format!(
                "Cannot install bootloader 'grub': the update payload has {SHIM} only in {EFILIB}/systemd-boot/262-1/EFI/fedora, which is not installed with it"
            )),
            "{err:#}"
        );
        let err = install_without_esp(root, Bootloader::Systemd).unwrap_err();
        assert!(
            format!("{err:#}").ends_with(&format!(
                "Cannot install bootloader 'systemd': {SHIM} is in the 'systemd-boot' component, not in a 'shim' component, which updates require"
            )),
            "{err:#}"
        );

        // In a component of its own, shim is installed with either bootloader.
        let shim = root.join(EFILIB).join("shim/16.1-1/EFI/fedora");
        std::fs::create_dir_all(&shim)?;
        std::fs::rename(sdboot.join(SHIM), shim.join(SHIM))?;
        for bootloader in [Bootloader::Grub, Bootloader::Systemd] {
            let err = install_without_esp(root, bootloader).unwrap_err();
            assert!(
                format!("{err:#}").contains("no mounted ESP"),
                "{bootloader}: {err:#}"
            );
        }
        Ok(())
    }

    /// `install` refuses a bootloader that would not land where shim loads it
    /// from, its own directory.
    #[test]
    fn test_install_refuses_bootloader_shim_cannot_load() -> Result<()> {
        // In usr/lib/efi, shim and the bootloader come from different
        // components.
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            root.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2 1:2.12-1"),
        )?;
        let shim = root.join(EFILIB).join("shim/16.1-1/EFI/fedora");
        std::fs::create_dir_all(&shim)?;
        std::fs::write(shim.join(SHIM), "shim")?;
        let grub = root.join(EFILIB).join("grub2/1:2.12-1/EFI");
        std::fs::create_dir_all(grub.join("redhat"))?;
        std::fs::write(grub.join("redhat").join(BOOTLOADER_BIN), "grub")?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(
            format!("{err:#}").ends_with(&format!(
                "Cannot install bootloader 'grub': {SHIM} would load EFI/fedora/{BOOTLOADER_BIN}, which the 'grub2' component does not provide"
            )),
            "{err:#}"
        );
        std::fs::create_dir_all(grub.join("fedora"))?;
        std::fs::rename(
            grub.join("redhat").join(BOOTLOADER_BIN),
            grub.join("fedora").join(BOOTLOADER_BIN),
        )?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("no mounted ESP"), "{err:#}");

        // The legacy update directory
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        let updates = root.join(BOOTUPD_UPDATES_DIR).join("EFI");
        for (vendor, binary) in [("fedora", SHIM), ("redhat", BOOTLOADER_BIN)] {
            std::fs::create_dir_all(updates.join(vendor))?;
            std::fs::write(updates.join(vendor).join(binary), "")?;
        }
        write_update_metadata(
            root.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2-efi-x64 1:2.12-1"),
        )?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(
            format!("{err:#}").ends_with(&format!(
                "Cannot install bootloader 'grub': {SHIM} would load EFI/fedora/{BOOTLOADER_BIN}, which {BOOTUPD_UPDATES_DIR}/EFI does not provide"
            )),
            "{err:#}"
        );
        std::fs::rename(
            updates.join("redhat").join(BOOTLOADER_BIN),
            updates.join("fedora").join(BOOTLOADER_BIN),
        )?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("no mounted ESP"), "{err:#}");
        Ok(())
    }

    /// `install` refuses a shim below a vendor directory, since bootupd
    /// registers EFI/<vendor>/<shim> with the firmware.
    #[test]
    fn test_install_refuses_nested_shim() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            root.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2 1:2.12-1"),
        )?;
        for (dir, binary) in [
            ("shim/16.1-1/EFI/extra/fedora", SHIM),
            ("grub2/1:2.12-1/EFI/extra/fedora", BOOTLOADER_BIN),
        ] {
            let dir = root.join(EFILIB).join(dir);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join(binary), "")?;
        }
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(
            format!("{err:#}").ends_with(&format!(
                "Cannot install bootloader 'grub': {SHIM} would be installed as EFI/extra/fedora/{SHIM}, not directly in a vendor directory such as EFI/fedora"
            )),
            "{err:#}"
        );
        Ok(())
    }

    /// A payload that cannot be read is an error, not a reason why the
    /// bootloader cannot be installed.
    #[test]
    fn test_shim_load_problem_read_error() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        for (dir, binary) in [
            ("shim/16.1-1/EFI/fedora", SHIM),
            ("grub2/1:2.12-1/EFI/fedora", BOOTLOADER_BIN),
        ] {
            let dir = root.join(EFILIB).join(dir);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join(binary), "")?;
        }
        let shim = |root: &Utf8Path| root.join(EFILIB).join("shim/16.1-1/EFI/fedora").join(SHIM);
        assert_eq!(
            shim_load_problem(root, Bootloader::Grub, shim(root).as_std_path())?,
            None
        );
        // A directory in the GRUB component that cannot be read
        let (padded, long) = unreadable_below(root);
        std::fs::create_dir_all(
            root.join(EFILIB)
                .join("grub2/1:2.12-1/EFI/fedora")
                .join(&long),
        )?;
        let err = shim_load_problem(&padded, Bootloader::Grub, shim(&padded).as_std_path())
            .expect_err("a directory that cannot be read");
        let enametoolong = os_error_text(libc::ENAMETOOLONG);
        assert!(format!("{err:#}").contains(&enametoolong), "{err:#}");
        Ok(())
    }

    /// `install` refuses a payload that it cannot copy to the ESP's FAT file
    /// system, which ignores case and trailing dots, and cannot hold symbolic
    /// links.
    #[test]
    fn test_install_refuses_what_the_esp_cannot_hold() -> Result<()> {
        enum Extra {
            File(&'static str),
            Symlink(&'static str),
            /// A file of that size, without data
            Sparse(u64),
        }
        struct Case {
            /// Where the GRUB component has its binary, below usr/lib/efi
            grub: String,
            /// Another entry below usr/lib/efi
            extra: Option<(String, Extra)>,
            /// Why `install` refuses the payload, `None` if it gets to the ESP
            refused: Option<String>,
        }
        let (bin, shim) = (BOOTLOADER_BIN, SHIM);
        let (bin_upper, shim_upper) = (bin.to_ascii_uppercase(), shim.to_ascii_uppercase());
        let grub = format!("grub2/1:2.12-1/EFI/fedora/{bin}");
        let different = "would be the same file on the ESP, with different contents";
        let two_names = "would be the same file on the ESP, under two names";
        let two_dirs = "would be the same directory on the ESP, under two names";
        let and_shims = |path: &str, what: &str| {
            Some(format!(
                "EFI/fedora/{bin} from the 'grub2' component and {path} from the 'shim' component {what}"
            ))
        };
        let file = |path: String, contents| Some((path, Extra::File(contents)));
        let cases = vec![
            Case {
                grub: grub.clone(),
                extra: None,
                refused: None,
            },
            // Another component's file where shim loads the bootloader from
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/fedora/{bin}"), "not grub"),
                refused: and_shims(&format!("EFI/fedora/{bin}"), different),
            },
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/fedora/{bin_upper}"), "not grub"),
                refused: and_shims(&format!("EFI/fedora/{bin_upper}"), two_names),
            },
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/FEDORA/{bin}"), "not grub"),
                refused: Some(format!(
                    "EFI/fedora from the 'grub2' component and EFI/FEDORA from the 'shim' component {two_dirs}"
                )),
            },
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/fedora/{bin}."), "not grub"),
                refused: and_shims(&format!("EFI/fedora/{bin}."), two_names),
            },
            // The same file twice is copied over itself, but not under two
            // names, which the recorded file tree would track separately.
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/fedora/{bin}"), "grub"),
                refused: None,
            },
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/fedora/{bin_upper}"), "grub"),
                refused: and_shims(&format!("EFI/fedora/{bin_upper}"), two_names),
            },
            // A second loader, or shim, in the same component
            Case {
                grub: grub.clone(),
                extra: file(format!("grub2/1:2.12-1/EFI/fedora/{bin_upper}"), "other grub"),
                refused: Some(format!(
                    "EFI/fedora/{bin_upper} from the 'grub2' component and EFI/fedora/{bin} from the 'grub2' component {two_names}"
                )),
            },
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/fedora/{shim_upper}"), "other shim"),
                refused: Some(format!(
                    "EFI/fedora/{shim_upper} from the 'shim' component and EFI/fedora/{shim} from the 'shim' component {two_names}"
                )),
            },
            // A file where the vendor directory goes
            Case {
                grub: grub.clone(),
                extra: file("zz-extra/1/EFI/FEDORA".into(), ""),
                refused: Some(
                    "EFI/fedora from the 'grub2' component and EFI/FEDORA from the 'zz-extra' component would be the same entry on the ESP, one a directory and the other a file".into(),
                ),
            },
            Case {
                grub: grub.clone(),
                extra: Some((
                    "shim/16.1-1/EFI/BOOT/alias.efi".into(),
                    Extra::Symlink("../fedora/shimx64.efi"),
                )),
                refused: Some(
                    "the 'shim' component has a symbolic link at EFI/BOOT/alias.efi, which cannot be copied to the ESP".into(),
                ),
            },
            // On the ESP, GRUB would land in shim's directory, but bootupd
            // records the directory under two names.
            Case {
                grub: format!("grub2/1:2.12-1/EFI/FEDORA/{bin}"),
                extra: None,
                refused: Some(format!(
                    "EFI/FEDORA from the 'grub2' component and EFI/fedora from the 'shim' component {two_dirs}"
                )),
            },
            // GRUB only under a name that bootupd's update checks miss
            Case {
                grub: format!("grub2/1:2.12-1/EFI/fedora/{bin_upper}"),
                extra: file(format!("grub2/1:2.12-1/EFI/BOOT/{bin}"), "grub"),
                refused: Some(format!(
                    "{shim} would load EFI/fedora/{bin}, which the 'grub2' component provides only as EFI/fedora/{bin_upper}, a name bootupd's update checks do not recognize"
                )),
            },
            // Names that the ESP cannot hold, or bootupd does not record
            Case {
                grub: grub.clone(),
                extra: file("shim/16.1-1/EFI/fedora/help:debug.txt".into(), ""),
                refused: Some(
                    "the 'shim' component has EFI/fedora/help:debug.txt, a name the ESP's FAT file system cannot hold".into(),
                ),
            },
            Case {
                grub: grub.clone(),
                extra: file("shim/16.1-1/EFI/fedora/help-debug.txt".into(), ""),
                refused: None,
            },
            Case {
                grub: grub.clone(),
                extra: file("shim/16.1-1/EFI/fedora/notes.txt ".into(), ""),
                refused: Some(
                    "the 'shim' component has EFI/fedora/notes.txt , a name the ESP's FAT file system cannot hold".into(),
                ),
            },
            Case {
                grub: grub.clone(),
                extra: file("shim/16.1-1/EFI/fedora/release notes.txt".into(), ""),
                refused: None,
            },
            Case {
                grub: grub.clone(),
                extra: file("shim/16.1-1/EFI/fedora/.btmp.x".into(), ""),
                refused: Some(
                    "the 'shim' component has EFI/fedora/.btmp.x, a name bootupd reserves for temporary files".into(),
                ),
            },
            Case {
                grub: grub.clone(),
                extra: file("shim/16.1-1/EFI/.BTMP.fedora/notes.txt".into(), ""),
                refused: Some(
                    "the 'shim' component has EFI/.BTMP.fedora, a name bootupd reserves for temporary files".into(),
                ),
            },
            // A name like the short name vfat makes up for a long one
            Case {
                grub: grub.clone(),
                extra: file("zz-extra/1/EFI/fedora/RELEAS~1".into(), ""),
                refused: Some(
                    "the 'zz-extra' component has EFI/fedora/RELEAS~1, a name the ESP's FAT file system may give another entry as its short name".into(),
                ),
            },
            Case {
                grub: grub.clone(),
                extra: file("grub2/1:2.12-1/EFI/fedora/release-notes/README".into(), ""),
                refused: None,
            },
            // A short name keeps one byte for each character, in the code page.
            Case {
                grub: grub.clone(),
                extra: file("zz-extra/1/EFI/fedora/LONGFÉ~1".into(), ""),
                refused: Some(
                    "the 'zz-extra' component has EFI/fedora/LONGFÉ~1, a name the ESP's FAT file system may give another entry as its short name".into(),
                ),
            },
            // vfat drops trailing dots when it looks a name up.
            Case {
                grub: grub.clone(),
                extra: file("zz-extra/1/EFI/fedora/RELEAS~1..".into(), ""),
                refused: Some(
                    "the 'zz-extra' component has EFI/fedora/RELEAS~1.., a name the ESP's FAT file system may give another entry as its short name".into(),
                ),
            },
            // apply_diff stages an update of a directory below EFI under the
            // temporary prefix and its name.
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/{}/notes.txt", "x".repeat(250)), ""),
                refused: Some(format!(
                    "the 'shim' component has EFI/{}, a name too long for bootupd to stage when it updates it",
                    "x".repeat(250)
                )),
            },
            Case {
                grub: grub.clone(),
                extra: file(format!("shim/16.1-1/EFI/{}/notes.txt", "x".repeat(249)), ""),
                refused: None,
            },
            Case {
                grub: grub.clone(),
                extra: Some((
                    "shim/16.1-1/EFI/fedora/big.img".into(),
                    Extra::Sparse(u64::from(u32::MAX) + 1),
                )),
                refused: Some(
                    "the 'shim' component has EFI/fedora/big.img, a file too large for the ESP's FAT file system".into(),
                ),
            },
            // Files that bootupd would record without copying them
            Case {
                grub: grub.clone(),
                extra: file("notes.txt".into(), ""),
                refused: Some(format!(
                    "{EFILIB}/notes.txt is not in a component's EFI directory, so bootupd would record it without copying it"
                )),
            },
            Case {
                grub: grub.clone(),
                extra: file("grub2/1:2.12-1/README".into(), ""),
                refused: Some(format!(
                    "{EFILIB}/grub2/1:2.12-1/README is not in a component's EFI directory, so bootupd would record it without copying it"
                )),
            },
            Case {
                grub: grub.clone(),
                extra: file(".btmp.leftover".into(), ""),
                refused: Some(format!(
                    "{EFILIB}/.btmp.leftover has a name bootupd reserves for temporary files"
                )),
            },
            // A directory directly below EFI with a trailing dot, which FAT
            // drops while updates stage it under the recorded name
            Case {
                grub: grub.clone(),
                extra: file("shim/16.1-1/EFI/assets./note.txt".into(), ""),
                refused: Some(
                    "the 'shim' component has EFI/assets., a directory name ending in a dot, which the ESP's FAT file system drops, so that updates naming it without the dot would be refused".into(),
                ),
            },
            Case {
                grub: grub.clone(),
                extra: file("shim/16.1-1/EFI/fedora/assets./note.txt".into(), ""),
                refused: None,
            },
            // A version directory that bootupd would copy without recording it
            Case {
                grub: format!("grub2/systemd-boot/EFI/fedora/{bin}"),
                extra: None,
                refused: Some(format!(
                    "{EFILIB}/grub2/systemd-boot is a version directory named like another bootloader's component, which bootupd would copy but not record"
                )),
            },
            // A directory that bootupd would copy without recording it
            Case {
                grub: grub.clone(),
                extra: file("grub2/1:2.12-1/EFI/fedora/systemd-boot/helper.efi".into(), ""),
                refused: Some(
                    "the 'grub2' component has EFI/fedora/systemd-boot, named like another bootloader's component, which bootupd would copy but not record".into(),
                ),
            },
        ];
        for case in cases {
            let td = tempfile::tempdir()?;
            let root = Utf8Path::from_path(td.path()).expect("UTF-8");
            std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
            write_update_metadata(
                root.as_str(),
                PathBuf::from("EFI.json"),
                &create_test_meta("grub2 1:2.12-1"),
            )?;
            let efilib = root.join(EFILIB);
            let shim_path = efilib.join("shim/16.1-1/EFI/fedora").join(shim);
            for (path, contents) in [(shim_path, "shim"), (efilib.join(&case.grub), "grub")] {
                std::fs::create_dir_all(path.parent().unwrap())?;
                std::fs::write(path, contents)?;
            }
            if let Some((path, extra)) = &case.extra {
                let path = efilib.join(path);
                std::fs::create_dir_all(path.parent().unwrap())?;
                match extra {
                    Extra::File(contents) => std::fs::write(&path, contents)?,
                    Extra::Symlink(target) => std::os::unix::fs::symlink(target, &path)?,
                    Extra::Sparse(len) => std::fs::File::create(&path)?.set_len(*len)?,
                }
            }
            let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
            let err = format!("{err:#}");
            match &case.refused {
                None => assert!(err.contains("no mounted ESP"), "{err}"),
                Some(refused) => assert!(
                    err.ends_with(&format!("Cannot install bootloader 'grub': {refused}")),
                    "{err}"
                ),
            }
        }
        Ok(())
    }

    /// A name that is not UTF-8, which the file tree cannot record, is a
    /// reason why the bootloader cannot be installed, so that
    /// `list-bootloaders` leaves out only that bootloader.
    #[test]
    fn test_install_refuses_name_not_utf8() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"notes-\xff.txt");
        // In the GRUB component's EFI directory, and outside it, where the
        // file tree reads it too
        for (dir, is_file, refused) in [
            (
                "grub2/1:2.12-1/EFI/fedora",
                true,
                "the 'grub2' component has EFI/fedora/notes-\u{FFFD}.txt, a name that is not UTF-8, which bootupd cannot record".to_string(),
            ),
            (
                "grub2",
                false,
                format!("{EFILIB}/grub2/notes-\u{FFFD}.txt has a name that is not UTF-8, which bootupd cannot record"),
            ),
        ] {
            let td = tempfile::tempdir()?;
            let root = Utf8Path::from_path(td.path()).expect("UTF-8");
            std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
            write_update_metadata(
                root.as_str(),
                PathBuf::from("EFI.json"),
                &create_test_meta("grub2 1:2.12-1"),
            )?;
            let efilib = root.join(EFILIB);
            for (path, contents) in [
                (efilib.join("shim/16.1-1/EFI/fedora").join(SHIM), "shim"),
                (
                    efilib.join("grub2/1:2.12-1/EFI/fedora").join(BOOTLOADER_BIN),
                    "grub",
                ),
            ] {
                std::fs::create_dir_all(path.parent().unwrap())?;
                std::fs::write(path, contents)?;
            }
            let odd = efilib.as_std_path().join(dir).join(name);
            if is_file {
                std::fs::write(&odd, "")?;
            } else {
                std::fs::create_dir(&odd)?;
            }
            let err = format!("{:#}", install_without_esp(root, Bootloader::Grub).unwrap_err());
            assert!(
                err.ends_with(&format!("Cannot install bootloader 'grub': {refused}")),
                "{err}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_same_contents() -> Result<()> {
        let td = tempfile::tempdir()?;
        let write = |name: &str, data: &[u8]| -> Result<PathBuf> {
            let path = td.path().join(name);
            std::fs::write(&path, data)?;
            Ok(path)
        };
        // Longer than the blocks it compares
        let block = 64 * 1024;
        let mut data = vec![7u8; 2 * block + 5];
        let a = write("a", &data)?;
        assert!(same_contents(&a, &write("b", &data)?)?);
        // A difference after the first block, and in length
        data[block + 3] = 8;
        assert!(!same_contents(&a, &write("c", &data)?)?);
        assert!(!same_contents(&a, &write("d", &data[..data.len() - 1])?)?);
        assert!(same_contents(&write("e", b"")?, &write("f", b"")?)?);
        let err = same_contents(&a, &td.path().join("missing")).unwrap_err();
        assert!(err.to_string().starts_with("Reading "), "{err}");
        Ok(())
    }

    #[test]
    fn test_numbered_short_names() {
        // As findmnt lists the options of a default mount
        let options = "rw,relatime,fmask=0077,dmask=0077,codepage=437,iocharset=ascii,shortname=winnt,errors=remount-ro";
        assert!(numbered_short_names(options));
        assert!(numbered_short_names("rw,relatime,numtail"));
        assert!(!numbered_short_names(&format!("{options},nonumtail")));
        assert!(!numbered_short_names("nonumtail,rw"));
    }

    /// `install` reads the payload within the source root, and the file tree
    /// it records before it touches the ESP, so a `usr/lib/efi` that links
    /// out of the source root fails before anything reads there.
    #[test]
    fn test_install_reads_its_file_tree_first() -> Result<()> {
        let payload = |dir: &Utf8Path| -> Result<()> {
            for (sub, binary) in [
                ("shim/16.1-1/EFI/fedora", SHIM),
                ("grub2/1:2.12-1/EFI/fedora", BOOTLOADER_BIN),
            ] {
                std::fs::create_dir_all(dir.join(sub))?;
                std::fs::write(dir.join(sub).join(binary), binary)?;
            }
            Ok(())
        };
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        write_update_metadata(
            root.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2 1:2.12-1"),
        )?;
        let efilib = root.join(EFILIB);
        // A link within the image
        payload(&root.join("usr/lib/efi.real"))?;
        std::os::unix::fs::symlink("efi.real", &efilib)?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("no mounted ESP"), "{err:#}");
        // A link out of it
        let outside = tempfile::tempdir()?;
        let outside = Utf8Path::from_path(outside.path()).expect("UTF-8");
        payload(outside)?;
        // Without shim there, a check that read outside the source root
        // first would fail differently.
        std::fs::remove_file(outside.join("shim/16.1-1/EFI/fedora").join(SHIM))?;
        std::fs::remove_file(&efilib)?;
        std::os::unix::fs::symlink(outside, &efilib)?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(
            format!("{err:#}").contains(&format!("opening update dir {EFILIB}")),
            "{err:#}"
        );
        Ok(())
    }

    /// `install` refuses a file in the legacy update directory that the file
    /// tree would record under another path, since it drops the first three
    /// parts of a path whose third part is EFI.
    #[test]
    fn test_install_refuses_legacy_path_recorded_elsewhere() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        let updates = root.join(BOOTUPD_UPDATES_DIR).join("EFI");
        for path in [
            format!("fedora/{SHIM}"),
            format!("fedora/{BOOTLOADER_BIN}"),
            "tools/1/EFI/helper.efi".into(),
        ] {
            let path = updates.join(path);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, path.as_str())?;
        }
        write_update_metadata(
            root.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2-efi-x64 1:2.12-1"),
        )?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(
            format!("{err:#}").ends_with(&format!(
                "Cannot install bootloader 'grub': {BOOTUPD_UPDATES_DIR}/EFI has EFI/tools/1/EFI/helper.efi, which bootupd would record as EFI/helper.efi"
            )),
            "{err:#}"
        );
        // Under another name, the directory is copied and recorded as it is.
        std::fs::rename(
            updates.join("tools/1/EFI"),
            updates.join("tools/1/efi-tools"),
        )?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("no mounted ESP"), "{err:#}");
        Ok(())
    }

    /// The firmware's boot entry uses the vendor directory of the shim that
    /// the checks found, not one looked up again after copying.
    #[test]
    fn test_prepare_install_returns_the_shim_vendor() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        std::fs::create_dir_all(root.join(BOOTUPD_UPDATES_DIR))?;
        for (dir, binary) in [
            ("shim/16.1-1/EFI/fedora", SHIM),
            ("grub2/1:2.12-1/EFI/fedora", BOOTLOADER_BIN),
        ] {
            let dir = root.join(EFILIB).join(dir);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join(binary), binary)?;
        }
        // Where the lookup after copying looked first, from usr/lib/efi
        std::fs::create_dir_all(root.join(EFILIB).join(EFILIB))?;
        let (_, vendor) = Efi::default().prepare_install(root, Bootloader::Grub)?;
        assert_eq!(vendor, "fedora");
        Ok(())
    }

    /// `install` refuses a legacy update directory that is a symbolic link,
    /// which `cp -r` would copy as such.
    #[test]
    fn test_install_refuses_symlinked_legacy_directory() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).expect("UTF-8");
        let updates = root.join(BOOTUPD_UPDATES_DIR);
        let real = updates.join("EFI.real/fedora");
        std::fs::create_dir_all(&real)?;
        std::fs::write(real.join(SHIM), "")?;
        std::fs::write(real.join(BOOTLOADER_BIN), "")?;
        std::os::unix::fs::symlink("EFI.real", updates.join("EFI"))?;
        write_update_metadata(
            root.as_str(),
            PathBuf::from("EFI.json"),
            &create_test_meta("grub2-efi-x64 1:2.12-1"),
        )?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(
            format!("{err:#}").ends_with(&format!(
                "Cannot install bootloader 'grub': {BOOTUPD_UPDATES_DIR}/EFI is a symbolic link, which cannot be copied to the ESP"
            )),
            "{err:#}"
        );
        // A directory gets past the payload checks.
        std::fs::remove_file(updates.join("EFI"))?;
        std::fs::rename(updates.join("EFI.real"), updates.join("EFI"))?;
        let err = install_without_esp(root, Bootloader::Grub).unwrap_err();
        assert!(format!("{err:#}").contains("no mounted ESP"), "{err:#}");
        Ok(())
    }

    /// The shim check before the ESP fails on a payload directory that cannot
    /// be read, while the vendor lookups after it keep skipping such
    /// directories, as in 0.4.0.
    #[test]
    fn test_shim_search_unreadable() -> Result<()> {
        let td = tempfile::tempdir()?;
        let root = Utf8Path::from_path(td.path()).unwrap();
        let shim = root.join(EFILIB).join("shim/1.0-1/EFI/fedora");
        std::fs::create_dir_all(&shim)?;
        std::fs::write(shim.join(SHIM), "shim")?;
        // A directory that cannot be read next to the one shim
        let (padded, long) = unreadable_below(root);
        std::fs::create_dir_all(root.join(EFILIB).join(&long))?;
        let efi = Efi::default();
        let err = efi
            .ensure_shim(&padded, Bootloader::Grub)
            .expect_err("an unreadable directory could hide a shim");
        let enametoolong = os_error_text(libc::ENAMETOOLONG);
        assert!(format!("{err:#}").contains(&enametoolong), "{err:#}");
        let vendor = efi.get_efi_vendor(padded.as_std_path())?;
        assert_eq!(vendor, Some("fedora".to_string()));
        Ok(())
    }
}
