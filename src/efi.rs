/*
 * Copyright (C) 2020 Red Hat, Inc.
 *
 * SPDX-License-Identifier: Apache-2.0
 */

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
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
    /// Whether this install has updated the firmware's boot entries yet, see
    /// [`Efi::update_firmware`]
    updated_firmware: Cell<bool>,
    /// The ESPs that [`Component::install`] installs to, one call each, see
    /// [`Efi::set_install_esps`]
    install_esps: RefCell<Vec<Device>>,
    /// Whether the ESP mounted now was mounted on its own because another of
    /// the ESPs being written to is mounted under the root, see
    /// [`MountedEsp::Other`]
    beside_mounted_esp: Cell<bool>,
    /// Whether [`Efi::mount_esp_device`] said it uses an ESP that is none of
    /// those it writes to
    told_other_esp: Cell<bool>,
    /// The device path of the ESP that `mountpoint` is used for, if known
    mounted_for: RefCell<Option<String>>,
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

/// Whether the filesystem on the block device `mnt_dev` is the ESP `esp`:
/// the same device, an array holding it, such as an md RAID1 array of ESP
/// partitions, or a partition of such an array. An ESP that can't be checked,
/// because its device or sysfs can't be inspected, counts as matching, so that
/// it is never mounted on its own: the ESP mounted for it is used, as before.
/// `sys` is the root of sysfs, if it could be opened.
fn is_esp_on(sys: Option<&Dir>, mnt_dev: u64, esp: &Device) -> bool {
    use rustix::fs::FileType;
    let path = esp.path();
    let dev = match rustix::fs::stat(path.as_str()) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::BlockDevice => st.st_rdev,
        Ok(_) => {
            log::debug!("{path} is not a block device");
            return true;
        }
        Err(e) => {
            log::debug!("Inspecting {path}: {e}");
            return true;
        }
    };
    if dev == mnt_dev {
        return true;
    }
    let Some(sys) = sys else {
        return true;
    };
    is_held_by(sys, dev, mnt_dev).unwrap_or_else(|e| {
        log::debug!("Looking up the holders of {path}: {e:#}");
        true
    })
}

/// Reads a block device's numbers from the `dev` file at `path` in sysfs.
fn read_dev_numbers(sys: &Dir, path: &str) -> Result<u64> {
    let numbers = sys.read_to_string(path)?;
    let (maj, min) = numbers
        .trim()
        .split_once(':')
        .with_context(|| format!("Parsing {path}: {numbers:?}"))?;
    Ok(rustix::fs::makedev(maj.parse()?, min.parse()?))
}

/// The sysfs directory of the block device `dev`.
fn sys_block_dir(dev: u64) -> String {
    format!(
        "dev/block/{}:{}",
        rustix::fs::major(dev),
        rustix::fs::minor(dev)
    )
}

/// Whether the block device `dev` is held by `by`, or by the device that `by`
/// is a partition of, directly or through other holders, as listed in `sys`,
/// the root of sysfs.
fn is_held_by(sys: &Dir, dev: u64, by: u64) -> Result<bool> {
    let by_dir = sys_block_dir(by);
    let by_parent = if sys.try_exists(format!("{by_dir}/partition"))? {
        Some(read_dev_numbers(sys, &format!("{by_dir}/../dev"))?)
    } else {
        None
    };
    let mut todo = vec![dev];
    let mut seen = HashSet::new();
    while let Some(dev) = todo.pop() {
        if !seen.insert(dev) {
            continue;
        }
        let Some(holders) = sys.open_dir_optional(format!("{}/holders", sys_block_dir(dev)))?
        else {
            continue;
        };
        for entry in holders.entries()? {
            let name = entry?.file_name();
            let name = name
                .to_str()
                .with_context(|| format!("Invalid holder name {name:?}"))?;
            let holder = read_dev_numbers(sys, &format!("class/block/{name}/dev"))?;
            if holder == by || Some(holder) == by_parent {
                return Ok(true);
            }
            todo.push(holder);
        }
    }
    Ok(false)
}

/// Whether the ESP mounted at `esp` holds a file of `tree`, outside
/// `EFI/BOOT`, which other systems' loaders use too. Only names are compared,
/// so another system's files under the same vendor directory count as well,
/// which is fine as the ESPs looked at are those on the root's disks.
pub(crate) fn holds_any_of(tree: &filetree::FileTree, esp: &Path) -> Result<bool> {
    let esp = Dir::open_ambient_dir(esp, ambient_authority())
        .with_context(|| format!("Opening {}", esp.display()))?;
    let Some(efidir) = esp.open_dir_optional("EFI")? else {
        return Ok(false);
    };
    for name in tree.children.keys() {
        if !name.starts_with("BOOT/") && efidir.try_exists(name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Logs `message` as a warning, once per process for `key`.
fn warn_once(key: &str, message: &str) {
    static WARNED: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if warned.insert(key.to_string()) {
        log::warn!("{message}");
    }
}

/// What to do with an ESP, see [`choose_esp`].
#[derive(Debug, PartialEq)]
enum EspChoice {
    /// Write to it, mounted here.
    Use(PathBuf),
    /// Leave it, for this reason.
    Skip(String),
}

/// What to do with an ESP that was mounted, or failed to be (`mounted`). One
/// mounted on its own beside another of the ESPs being written to (`beside`,
/// see [`MountedEsp::Other`]) is skipped if it can't be mounted, or if
/// `installed` says it holds nothing bootupd installed: bootupd used to write
/// to the mounted ESP in its place. Any other mount failure is an error.
fn choose_esp(
    beside: bool,
    mounted: Result<PathBuf>,
    installed: impl FnOnce(&Path) -> Result<bool>,
) -> Result<EspChoice> {
    if !beside {
        return mounted.map(EspChoice::Use);
    }
    Ok(match mounted.map(|path| (installed(&path), path)) {
        Ok((Ok(true), path)) => EspChoice::Use(path),
        Ok((Ok(false), _)) => EspChoice::Skip("it holds nothing bootupd installed".to_string()),
        Ok((Err(e), _)) | Err(e) => EspChoice::Skip(format!("{e:#}")),
    })
}

/// What the ESP mounted under the root is to `esp`, one of the ESPs being
/// written to, see [`MountedEsp::of`].
#[derive(Debug, PartialEq)]
enum MountedEsp {
    /// It is `esp`.
    This,
    /// It is another of the ESPs being written to, so `esp` gets mounted on
    /// its own.
    Other,
    /// It is none of them: the system uses an ESP elsewhere, which stays the
    /// one written to, as before.
    Elsewhere,
}

impl MountedEsp {
    /// What the mounted ESP is to `esp`, one of `esps`, the ESPs being written
    /// to, given which of them it is (`is_esp_on`). If `esp` is a RAID member,
    /// it counts as the mounted ESP too, so that it is never mounted on its
    /// own, bypassing its array, even when it has dropped out of it: the ESP
    /// mounted for it is used, as before.
    fn of(esp: &Device, esps: &[Device], is_esp_on: impl Fn(&Device) -> bool) -> Self {
        if esp.fstype.as_deref() == Some("linux_raid_member") || is_esp_on(esp) {
            Self::This
        } else if esps
            .iter()
            .any(|other| other.path() != esp.path() && is_esp_on(other))
        {
            Self::Other
        } else {
            Self::Elsewhere
        }
    }
}

impl Efi {
    /// Whether the ESP that [`Efi::mount_installed_esp`] mounted last was
    /// mounted on its own beside another of the ESPs being written to, see
    /// [`MountedEsp::Other`]
    pub(crate) fn mounted_beside_another(&self) -> bool {
        self.beside_mounted_esp.get()
    }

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
        *self.mounted_for.borrow_mut() = None;
        self.beside_mounted_esp.set(false);
        Ok(Some(mnt))
    }

    /// Sets the ESPs that [`Component::install`] is about to install to, one
    /// call each, so that it can tell whether an ESP mounted under the target
    /// root is one of them, see [`Efi::mount_esp_device`].
    pub(crate) fn set_install_esps(&self, esps: Vec<Device>) {
        *self.install_esps.borrow_mut() = esps;
    }

    /// Mount the ESP `esp`, one of `esps`, the ESPs being written to, and
    /// return its mountpoint. An ESP mounted at one of the common mountpoints
    /// under `root` is used instead, unless it is another of `esps`, see
    /// [`MountedEsp`].
    #[context("Mounting ESP device at {}", root.display())]
    pub(crate) fn mount_esp_device(
        &self,
        root: &Path,
        esp: &Device,
        esps: &[Device],
    ) -> Result<PathBuf> {
        self.beside_mounted_esp.set(false);
        let mounted = match self.search_common_esp_mountpoints(root)? {
            Some(mnt) => {
                let mnt_dev = rustix::fs::stat(&mnt)
                    .with_context(|| format!("Inspecting {mnt:?}"))?
                    .st_dev;
                let sys = Dir::open_ambient_dir("/sys", ambient_authority())
                    .inspect_err(|e| log::debug!("Opening /sys: {e}"))
                    .ok();
                match MountedEsp::of(esp, esps, |esp| is_esp_on(sys.as_ref(), mnt_dev, esp)) {
                    MountedEsp::This => Some(mnt),
                    MountedEsp::Other => {
                        log::debug!("{mnt:?} is another ESP than {}", esp.path());
                        self.beside_mounted_esp.set(true);
                        None
                    }
                    MountedEsp::Elsewhere => {
                        if !self.told_other_esp.replace(true) {
                            log::info!(
                                "Using the ESP mounted at {mnt:?}, which is none of the ESPs found, for all of them"
                            );
                        }
                        Some(mnt)
                    }
                }
            }
            None => None,
        };
        match mounted {
            Some(mnt) => {
                log::debug!("Mounted at {:?}", mnt);
                *self.mountpoint.borrow_mut() = Some(mnt.clone());
                *self.mounted_for.borrow_mut() = Some(esp.path());
                Ok(mnt)
            }
            None => {
                // If the ESP isn't already mounted at /boot, /boot/efi mount it at a temporary point
                // This is so that we don't shadow existing files in the above directories
                let esp_mount = mount_esp(&esp.path()).context("Creating temp ESP mount")?;

                let mnt_path = esp_mount.dir.path().to_path_buf();
                *self.mountpoint.borrow_mut() = Some(mnt_path.clone());
                *self.tempmount_guard.borrow_mut() = Some(esp_mount);
                *self.mounted_for.borrow_mut() = Some(esp.path());

                Ok(mnt_path)
            }
        }
    }

    /// Returns the ESP's mountpoint if present
    pub(crate) fn get_esp_mountpoint(&self) -> std::cell::Ref<'_, Option<PathBuf>> {
        self.mountpoint.borrow()
    }

    /// Returns where `esp`, one of `esps`, is mounted already, if it is, and
    /// otherwise mounts it, after dropping a mount for another ESP, see
    /// [`Efi::mount_esp_device`].
    #[context("Ensuring mounted ESP")]
    pub(crate) fn ensure_mounted_esp(
        &self,
        root: &Path,
        esp: &Device,
        esps: &[Device],
    ) -> Result<PathBuf> {
        let mountpoint = self.mountpoint.borrow().clone();
        if let Some(mountpoint) = mountpoint {
            if self.mounted_for.borrow().as_deref() == Some(esp.path().as_str()) {
                return Ok(mountpoint);
            }
            self.unmount()?;
        }
        self.mount_esp_device(root, esp, esps)
    }

    /// Mounts `esp`, one of `esps`, to update or check what bootupd installed
    /// there, see [`Efi::ensure_mounted_esp`]. Returns `None`, after a warning,
    /// for an ESP that is mounted on its own beside another of `esps` mounted
    /// under `root` (see [`MountedEsp::Other`]) if it can't be mounted or
    /// `installed` says it holds nothing bootupd installed: bootupd used to
    /// write to the mounted ESP instead, so it may never have written to this.
    pub(crate) fn mount_installed_esp(
        &self,
        root: &Path,
        esp: &Device,
        esps: &[Device],
        installed: impl FnOnce(&Path) -> Result<bool>,
    ) -> Result<Option<PathBuf>> {
        let mounted = self.ensure_mounted_esp(root, esp, esps);
        let why = match choose_esp(self.beside_mounted_esp.get(), mounted, installed)? {
            EspChoice::Use(path) => return Ok(Some(path)),
            EspChoice::Skip(why) => why,
        };
        warn_once(
            &format!("skip {}", esp.path()),
            &format!(
                "Skipping ESP {}: {why}. So far, bootupd wrote to the ESP mounted under {} in its place.",
                esp.path(),
                root.display()
            ),
        );
        self.unmount()?;
        Ok(None)
    }

    pub(crate) fn unmount(&self) -> Result<()> {
        if let Some(tmpmount) = self.tempmount_guard.borrow_mut().take() {
            drop(tmpmount);
            log::trace!("Dropped tempmount");
        }

        *self.mountpoint.borrow_mut() = None;
        *self.mounted_for.borrow_mut() = None;
        self.beside_mounted_esp.set(false);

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

        // Clear the boot entries that match the target name before the first
        // ESP's entry only, so that each ESP keeps an entry of its own and the
        // firmware can boot from another disk when one fails.
        if !self.updated_firmware.replace(true) {
            clear_efi_target(&product_name)?;
        }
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
    /// binary. After copying the payload, `install` takes the EFI vendor
    /// directory from it, so it checks this before touching the ESP.
    ///
    /// Unlike the later vendor lookups, this fails on a payload directory that
    /// cannot be read, since one could hide a shim.
    fn ensure_shim(&self, src_root: &Utf8Path) -> Result<()> {
        ensure_single_shim(self.find_shims(src_root.as_std_path(), false)?)?;
        Ok(())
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
        // exactly one shim only when there is one.
        let shims = self.find_shims(src_path.as_std_path(), false)?;
        if !available.is_empty() {
            if let Err(e) = ensure_single_shim(shims) {
                log::warn!("Cannot install {}: {e:#}", bootloader_names(&available));
                available.clear();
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

        // An ESP that adoption filled beside the mounted one may have no
        // GRUB config to back up.
        if !efidir.exists(grubconfigs::GRUBCONFIG_BACKUP) && efidir.exists(grubconfigs::GRUBCONFIG)
        {
            println!("Creating a backup of the current GRUB config on EFI");
            efidir
                .copy(
                    grubconfigs::GRUBCONFIG,
                    &efidir,
                    grubconfigs::GRUBCONFIG_BACKUP,
                )
                .context("Failed to backup GRUB config")?;
        }

        grubconfigs::install(&sysroot, None, true)?.install_efi(dest_efi_dir, &vendor)?;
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
        for esp in esp_devices.iter() {
            let Some(destpath) =
                self.mount_installed_esp(rootcxt.path.as_ref(), esp, &esp_devices, |esp| {
                    holds_any_of(&updatef, esp)
                })?
            else {
                continue;
            };

            let efidir = Dir::open_ambient_dir(destpath.join("EFI"), ambient_authority())
                .context("opening EFI dir")?;
            validate_esp_fstype(&efidir)?;

            // For adoption, we should only touch files that we know about. An
            // ESP mounted beside the mounted one also gets the files it lacks,
            // so that it holds the tree that adoption records.
            let diff = if self.beside_mounted_esp.get() {
                updatef.sync_diff_to(&efidir, &HashSet::new())?
            } else {
                updatef.relative_diff_to(&efidir)?
            };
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

    /// Refuses a payload without the bootloader, or without exactly one shim.
    fn check_payload(&self, src_root: &str, bootloader: Bootloader) -> Result<()> {
        let src_root = Utf8Path::new(src_root);
        self.ensure_carried(src_root, bootloader)?;
        self.ensure_shim(src_root)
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
        self.check_payload(src_root, bootloader)?;

        // Determine the destination path for the ESP.
        // If a device is provided, find and mount its ESP partition (unmounting
        // any previously mounted ESP first to target the correct device), or
        // use an ESP mounted under the destination, see mount_esp_device().
        // If no device is provided, fall back to an already-mounted ESP.
        let destpath = if let Some(dev) = device {
            // Unmount any previously mounted ESP to ensure we install to the
            // correct device. This is important for multi-device installs where
            // each device has its own ESP.
            self.unmount()?;

            let esp = dev
                .find_partition_of_esp()
                .with_context(|| format!("Failed to find ESP device on {}", dev.path()))?;
            // Without the ESPs of the other devices, an ESP mounted under the
            // destination is used, as before.
            let esps = match self.install_esps.borrow().as_slice() {
                [] => vec![esp.clone()],
                esps => esps.to_vec(),
            };
            let mounted = self.mount_esp_device(Path::new(dest_root), esp, &esps);
            // install fills the ESP, so it needn't hold anything yet
            match choose_esp(self.beside_mounted_esp.get(), mounted, |_| Ok(true))? {
                EspChoice::Use(destpath) => destpath,
                // As before, install to the mounted ESP in its place
                EspChoice::Skip(why) => {
                    warn_once(
                        &format!("install {}", esp.path()),
                        &format!(
                            "Installing to the ESP mounted under {dest_root} in place of {}: {why}",
                            esp.path()
                        ),
                    );
                    self.get_mounted_esp(Path::new(dest_root))?
                        .ok_or_else(|| anyhow::anyhow!("No ESP mounted under {dest_root}"))?
                }
            }
        } else if let Some(destdir) = self.get_mounted_esp(Path::new(dest_root))? {
            destdir
        } else {
            anyhow::bail!("No device specified and no mounted ESP found");
        };

        let destd = &Dir::open_ambient_dir(&destpath, ambient_authority())
            .with_context(|| format!("opening dest dir {}", destpath.display()))?;
        validate_esp_fstype(destd)?;

        let src_path = Utf8Path::new(src_root);
        let efi_comps = if payload_in_usr_lib_efi(src_path)? {
            get_efi_component_from_usr(src_path, EFILIB, Some(bootloader))?
        } else {
            None
        };
        let dest = destpath.to_str().with_context(|| {
            format!(
                "Include invalid UTF-8 characters in dest {}",
                destpath.display()
            )
        })?;

        let efi_path = if let Some(efi_components) = efi_comps {
            for efi in efi_components {
                filetree::copy_dir_with_args(&src_dir, efi.path.as_str(), dest, OPTIONS)?;
            }
            EFILIB
        } else {
            let updates = component_updatedirname(self);
            let src = updates
                .to_str()
                .context("Include invalid UTF-8 characters in path")?;
            filetree::copy_dir_with_args(&src_dir, src, dest, OPTIONS)?;
            &src.to_owned()
        };

        // Now that we have multiple bootloaders (all named grubx64.efi/grubaa64.efi
        // due to that name being baked into the shim), we can't blindly use the key
        // "fedora/grubx64.efi" to refer to the installed bootloader, hence we ask for
        // any extra bootloaders to not be included in the FileTree
        let dirs_to_skip = bootloader.dirs_to_skip();

        // Get filetree from efi path
        let ft = crate::filetree::FileTree::new_from_dir(
            &src_dir.open_dir(efi_path)?,
            Some(dirs_to_skip),
        )?;

        if update_firmware {
            if let Some(dev) = device {
                if let Some(vendordir) =
                    self.get_efi_vendor(src_path.join(efi_path).as_std_path())?
                {
                    self.update_firmware(dev, destd, &vendordir)?
                }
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

        let Some(esp_devices) = rootcxt.device.find_colocated_esps()? else {
            anyhow::bail!("Failed to find all esp devices");
        };

        for esp in esp_devices.iter() {
            let Some(destpath) =
                self.mount_installed_esp(rootcxt.path.as_ref(), esp, &esp_devices, |esp| {
                    holds_any_of(currentf, esp)
                })?
            else {
                continue;
            };
            let destdir = Dir::open_ambient_dir(destpath.join("EFI"), ambient_authority())
                .context("opening EFI dir")?;
            validate_esp_fstype(&destdir)?;
            // bootupd used to write to the mounted ESP in this one's place, so
            // it may hold an older version: bring all of it up to date.
            let synced;
            let diff = if self.beside_mounted_esp.get() {
                synced = updatef.sync_diff_to(&destdir, &diff.removals)?;
                &synced
            } else {
                &diff
            };
            log::trace!("applying diff: {}", diff);
            filetree::apply_diff(&updated, &destdir, diff, None)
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
            let Some(destpath) =
                self.mount_installed_esp(Path::new("/"), esp, &esp_devices, |esp| {
                    holds_any_of(currentf, esp)
                })?
            else {
                continue;
            };

            let efidir = Dir::open_ambient_dir(destpath.join("EFI"), ambient_authority())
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
        Ok(())
    }

    /// A sysfs layout with relative symlinks like the real one: sda1 and sdb1
    /// in md127, which is in dm-0 and has a partition md127p1, and sdc1 with
    /// no holders.
    fn fake_sysfs() -> Result<cap_std_ext::cap_tempfile::TempDir> {
        let sys = cap_std_ext::cap_tempfile::tempdir(cap_std::ambient_authority())?;
        let devices = [
            ("sda", "8:0", None),
            ("sdb", "8:16", None),
            ("sdc", "8:32", None),
            ("sda/sda1", "8:1", Some("md127")),
            ("sdb/sdb1", "8:17", Some("md127")),
            ("sdc/sdc1", "8:33", None),
            ("md127", "9:127", Some("dm-0")),
            ("md127/md127p1", "259:5", None),
            ("dm-0", "253:0", None),
        ];
        sys.create_dir_all("dev/block")?;
        sys.create_dir_all("class/block")?;
        for (path, dev, holder) in devices {
            let dir = format!("devices/virtual/block/{path}");
            sys.create_dir_all(format!("{dir}/holders"))?;
            sys.write(format!("{dir}/dev"), format!("{dev}\n"))?;
            if path.contains('/') {
                sys.write(format!("{dir}/partition"), "1\n")?;
            }
            if let Some(holder) = holder {
                let up = "../".repeat(dir.split('/').count() + 1);
                sys.symlink(
                    format!("{up}devices/virtual/block/{holder}"),
                    format!("{dir}/holders/{holder}"),
                )?;
            }
            let name = path.rsplit('/').next().unwrap();
            sys.symlink(format!("../../{dir}"), format!("dev/block/{dev}"))?;
            sys.symlink(format!("../../{dir}"), format!("class/block/{name}"))?;
        }
        Ok(sys)
    }

    #[test]
    fn test_is_held_by() -> Result<()> {
        use rustix::fs::makedev;
        let sys = fake_sysfs()?;
        let sda1 = makedev(8, 1);
        let md127 = makedev(9, 127);
        assert!(is_held_by(&sys, sda1, md127)?);
        assert!(is_held_by(&sys, makedev(8, 17), md127)?);
        // A partition of the array that holds sda1
        assert!(is_held_by(&sys, sda1, makedev(259, 5))?);
        // Through md127
        assert!(is_held_by(&sys, sda1, makedev(253, 0))?);
        assert!(!is_held_by(&sys, md127, sda1)?);
        // No holders
        assert!(!is_held_by(&sys, makedev(8, 33), md127)?);
        Ok(())
    }

    fn esp_device(name: &str, fstype: &str) -> Device {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "path": format!("/dev/{name}"),
            "size": 1,
            "fstype": fstype,
        }))
        .unwrap()
    }

    /// Each layout from what the mounted ESP is.
    #[test]
    fn test_mounted_esp_of() {
        let esps = |names: &[&str]| -> Vec<Device> {
            names.iter().map(|n| esp_device(n, "vfat")).collect()
        };
        let of = |esp: &str, written: &[&str], mounted: &[&str]| {
            MountedEsp::of(&esp_device(esp, "vfat"), &esps(written), |esp| {
                mounted.contains(&esp.name.as_str())
            })
        };
        // A member that dropped out of an md RAID1 array of ESPs, which no
        // longer holds it
        let member = esp_device("sdb1", "linux_raid_member");
        let members = [esp_device("sda1", "linux_raid_member"), member.clone()];
        assert_eq!(
            MountedEsp::of(&member, &members, |esp| esp.name == "sda1"),
            MountedEsp::This
        );
        // Beside such a member, an ESP that isn't the mounted one
        let sdc1 = esp_device("sdc1", "vfat");
        assert_eq!(
            MountedEsp::of(&sdc1, &[member, sdc1.clone()], |_| false),
            MountedEsp::Elsewhere
        );
        // An ESP on each disk, the first mounted
        assert_eq!(of("sda1", &["sda1", "sdb1"], &["sda1"]), MountedEsp::This);
        assert_eq!(of("sdb1", &["sda1", "sdb1"], &["sda1"]), MountedEsp::Other);
        // An md RAID1 array of both ESPs mounted
        let raid = &["sda1", "sdb1"];
        assert_eq!(of("sda1", raid, raid), MountedEsp::This);
        assert_eq!(of("sdb1", raid, raid), MountedEsp::This);
        // An ESP mounted from a disk that isn't behind the root
        assert_eq!(of("sdb1", &["sdb1"], &[]), MountedEsp::Elsewhere);
        assert_eq!(of("sdb1", &["sdb1", "sdc1"], &[]), MountedEsp::Elsewhere);
        // Without the other ESPs, install uses the mount, as before
        assert_eq!(of("sdb1", &["sdb1"], &["sda1"]), MountedEsp::Elsewhere);
    }

    /// A device that can't be inspected is never mounted on its own.
    #[test]
    fn test_is_esp_on_fallbacks() -> Result<()> {
        let td = tempfile::tempdir()?;
        let dev = rustix::fs::stat(td.path())?.st_dev;
        std::fs::write(td.path().join("file"), "")?;
        let at = |path: &Path, fstype: &str| {
            let mut esp = esp_device("x", fstype);
            esp.path = Some(path.to_str().unwrap().into());
            esp
        };
        assert!(is_esp_on(None, dev, &at(&td.path().join("file"), "vfat")));
        assert!(is_esp_on(
            None,
            dev,
            &at(&td.path().join("missing"), "vfat")
        ));
        assert!(is_esp_on(None, dev, &at(Path::new("/dev/null"), "vfat")));
        Ok(())
    }

    /// An ESP mounted on its own beside the mounted one is skipped when it
    /// can't be mounted or holds nothing bootupd installed; any other mount
    /// failure stays an error.
    #[test]
    fn test_choose_esp() {
        use EspChoice::{Skip, Use};
        let esp = || Ok(PathBuf::from("/esp"));
        let failed = || Err(anyhow::anyhow!("EPERM"));
        let unreadable = |_: &Path| -> Result<bool> { anyhow::bail!("unreadable") };
        assert!(choose_esp(false, failed(), |_| Ok(true)).is_err());
        assert_eq!(
            choose_esp(false, esp(), |_| Ok(false)).unwrap(),
            Use("/esp".into())
        );
        assert_eq!(
            choose_esp(true, esp(), |_| Ok(true)).unwrap(),
            Use("/esp".into())
        );
        assert_eq!(
            choose_esp(true, esp(), |_| Ok(false)).unwrap(),
            Skip("it holds nothing bootupd installed".into())
        );
        assert_eq!(
            choose_esp(true, failed(), |_| Ok(true)).unwrap(),
            Skip("EPERM".into())
        );
        assert_eq!(
            choose_esp(true, esp(), unreadable).unwrap(),
            Skip("unreadable".into())
        );
    }

    /// A mount is reused only for the ESP it is used for.
    #[test]
    fn test_ensure_mounted_esp_only_reuses_its_own() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mnt = root.path().join("mnt");
        let a = esp_device("bootupd-test-esp-a", "vfat");
        let b = esp_device("bootupd-test-esp-b", "vfat");
        let esps = [a.clone(), b.clone()];
        let efi = Efi::default();
        *efi.mountpoint.borrow_mut() = Some(mnt.clone());
        *efi.mounted_for.borrow_mut() = Some(a.path());
        assert_eq!(efi.ensure_mounted_esp(root.path(), &a, &esps)?, mnt);
        // For another ESP, the mount is dropped, and that ESP mounted, which
        // fails here as it doesn't exist.
        assert!(efi.ensure_mounted_esp(root.path(), &b, &esps).is_err());
        assert!(efi.get_esp_mountpoint().is_none());
        Ok(())
    }

    /// Only files outside EFI/BOOT show that bootupd installed to an ESP.
    #[test]
    fn test_holds_any_of() -> Result<()> {
        let td = tempfile::tempdir()?;
        let esp = td.path();
        std::fs::write(esp.join("file"), "x")?;
        let meta = filetree::FileMetadata::new_from_path(
            &Dir::open_ambient_dir(esp, ambient_authority())?,
            "file",
        )?;
        let installed = filetree::FileTree {
            children: ["fedora/shimx64.efi", "BOOT/BOOTX64.EFI"]
                .into_iter()
                .map(|name| (name.to_string(), meta.clone()))
                .collect(),
        };
        // No EFI directory
        assert!(!holds_any_of(&installed, esp)?);
        std::fs::create_dir_all(esp.join("EFI/BOOT"))?;
        std::fs::write(esp.join("EFI/BOOT/BOOTX64.EFI"), "other")?;
        assert!(!holds_any_of(&installed, esp)?);
        std::fs::create_dir_all(esp.join("EFI/fedora"))?;
        std::fs::write(esp.join("EFI/fedora/shimx64.efi"), "old")?;
        assert!(holds_any_of(&installed, esp)?);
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
            .ensure_shim(&padded)
            .expect_err("an unreadable directory could hide a shim");
        let enametoolong = os_error_text(libc::ENAMETOOLONG);
        assert!(format!("{err:#}").contains(&enametoolong), "{err:#}");
        let vendor = efi.get_efi_vendor(padded.as_std_path())?;
        assert_eq!(vendor, Some("fedora".to_string()));
        Ok(())
    }
}
