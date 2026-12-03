#!/bin/bash
# Install the EFI component onto two disks with an ESP each, as for a root
# mirrored across them, and check that both ESPs get shim and GRUB's static
# configs, which install writes inside its per-device loop.

set -euxo pipefail

IMAGE=$1
OS_ID=$2

case "$(uname -m)" in
    x86_64) shim=shimx64.efi ;;
    aarch64) shim=shimaa64.efi ;;
    *) echo "unsupported architecture $(uname -m)"; exit 1 ;;
esac

tmp=$(mktemp -d /var/tmp/multi-esp.XXXXXX)
devices=()
cleanup() {
    umount "$tmp/esp" "$tmp/root" 2>/dev/null || true
    for dev in "${devices[@]}"; do
        losetup -d "$dev" || true
    done
    rm -rf "$tmp"
}
trap cleanup EXIT

in_image() {
    podman run --rm --privileged --security-opt label=disable \
        -v /dev:/dev -v /run/udev:/run/udev:ro "$@"
}

mkdir "$tmp/root" "$tmp/esp"
for n in 1 2; do
    truncate -s 1G "$tmp/disk$n.img"
    sfdisk --wipe=always "$tmp/disk$n.img" <<EOF
label: gpt
size=256MiB, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name="EFI-SYSTEM"
type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="root"
EOF
    dev=$(losetup -P -f --show "$tmp/disk$n.img")
    devices+=("$dev")
    udevadm settle
    in_image "$IMAGE" mkfs.fat -F 32 "${dev}p1"
done
# The root, with /boot on it, is on the first disk
mkfs.ext4 -q "${devices[0]}p2"
mount "${devices[0]}p2" "$tmp/root"
mkdir "$tmp/root/boot"
udevadm settle

in_image --env RUST_LOG=info -v "$tmp/root":/target "$IMAGE" \
    bootupctl backend install --component EFI --write-uuid \
    --device "${devices[0]}" --device "${devices[1]}" /target

boot_uuid=$(blkid -s UUID -o value "${devices[0]}p2")
test -f "$tmp/root/boot/grub2/grub.cfg"
for dev in "${devices[@]}"; do
    mount "${dev}p1" "$tmp/esp"
    ls -l "$tmp/esp/EFI/$OS_ID"
    test -f "$tmp/esp/EFI/$OS_ID/$shim"
    test -f "$tmp/esp/EFI/$OS_ID/grub.cfg"
    grep -F "$boot_uuid" "$tmp/esp/EFI/$OS_ID/bootuuid.cfg"
    umount "$tmp/esp"
done
