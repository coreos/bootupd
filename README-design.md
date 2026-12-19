# Overall design

The initial focus here is updating the [ESP](https://en.wikipedia.org/wiki/EFI_system_partition), but the overall design of bootupd contains a lot of abstraction to support different "components".

Today there are two: an EFI component that updates shim and the bootloader on
the ESP (x86_64, aarch64, riscv64), and a BIOS component that runs `grub2-install`
(x86_64, ppc64le).

## Ideal case

In the ideal case, an OS builder uses `bootupctl backend install` to install all bootloader data,
and thereafter it is fully (exclusively) managed by bootupd. It would e.g. be an error
for an administrator to manually invoke `grub2-install` again.

In other words, an end user system would simply invoke `bootupctl update` as desired.
In practice this is driven by `bootloader-update.service` on boot.

However, we're not in that ideal case. Thus bootupd has the concept of "adoption" where
we start tracking the installed state as we find it.

## Handling adoption

Historically, Fedora CoreOS created the `EFI/fedora/grub.cfg` file outside of the
OSTree, so no updates for it were included in the OSTree.

This type of problem is exactly what bootupd should be solving, and it now does:
images ship static GRUB configs in `/usr/lib/bootupd/grub2-static`, and
`bootupctl backend install --with-static-configs` writes them to `/boot/grub2`
and the ESP. Existing systems can migrate with
`bootupctl adopt-and-update --with-static-config`.

However, we need to be very cautious in handling this because we basically can't
assume we own all of the state. We shouldn't touch any files that we
don't know about.

## Update decisions

An update is required when the update payload content differs from the installed content.
The saved state stores a filetree, which contains a set of file checksums of what was installed.
The update payload in the booted image provides the same kind of tree.
If the trees differ, bootupd applies the update.

Historically, package versions were used to decide updates, but they
are now only stored and displayed and are not a factor when
deciding if an update is required.

An update payload must carry the components the system boots from, such as the bootloader.
Where the installed content includes shim, the payload must carry it too.
`bootupctl update` refuses a payload which does not, since applying it would remove those
files from the ESP. The ESP's FAT file system treats names that differ only in case or trailing
dots as one, and makes up short names such as `RELEAS~1` for long names, while bootupd would apply
such names as two. So `bootupctl update` also refuses a payload that, with the installed files,
names a directory directly below `EFI` two ways, or that names any entry two ways itself. It
cannot stage a file that replaces a directory on the ESP, so it refuses that too. Adopting an ESP
refuses a payload that names an entry two ways itself.

When `bootupctl backend install` installs the EFI component, it also checks
the EFI update payload before installing any component. The payload must carry the bootloader to
install: in `usr/lib/efi`, exactly one version
of the bootloader's component must contain a file with the name shim loads, e.g.
`grubx64.efi`. Without `usr/lib/efi`, `install` copies the whole legacy update directory,
`usr/lib/bootupd/updates/EFI`, which can only carry GRUB, and only if it contains that file.
The payload must also contain exactly one shim binary, which `install` must copy for that bootloader
to a vendor directory directly below `EFI`. In `usr/lib/efi`, it must come from a `shim` component,
as updates require. The bootloader's file must land in shim's directory under its exact name, since
shim loads it from there, e.g. `EFI/fedora/grubx64.efi` beside `EFI/fedora/shimx64.efi`. The two may
come from different components. `install` reads the file tree it records
from within the source root before touching the ESP, so it refuses a payload that it cannot
record before writing anything.

`install` copies the components one over another to the ESP's FAT file system. FAT ignores case
and trailing dots and cannot hold symbolic links or some names, while the file tree bootupd
records and its updates compare names exactly. So the files `install` copies must have names FAT
can hold and include no symbolic links. Entries whose names would be the same on the ESP must be
copies of one directory or file at the same path. No entry may have a name that FAT can give
another one as its short name, such as `RELEAS~1`. The recorded file tree must hold exactly the
files `install` copies.

`install`, updates and adoption refuse an ESP mounted with `nonumtail`. There, FAT gives a long
name the short name made of its first characters, such as `SHIMAA64.EFI` for
`shimaa64-centos.efi`, which can be the name of another file bootupd copies.

## Upgrade edges

We don't necessarily want to update the bootloader data, even if a new update happens to be provided.
For example, Fedora does "mass rebuilds" usually once a release, but it's not strictly necessary
to update users' bootloaders then.

A common policy in fact might be "only update bootloader for security issue or if it's strictly necessary".

A "strictly necessary" upgrade would be one like the GRUB BLS parsing support.

There is no support for upgrade edges in the code.

Updates follow changed content, so an image with a changed payload always triggers an update.
To hold back bootloader updates on a system that has them enabled by default, mask `bootloader-update.service`.
