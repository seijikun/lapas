#!/bin/bash
# Installs the initial LAPAS guest OS (openSUSE Tumbleweed) into an empty disk image.
#
# Started by `lapas setup` inside `unshare --mount --propagation private`, with a temporary working
# directory as cwd that may be used as scratch space (it is cleaned up by lapas). Mounts made here
# vanish with the mount namespace.
#
# Usage: install.sh <guestdisk.img>
# Environment:
#   LAPAS_GUEST_ROOTFS         path to the openSUSE Tumbleweed rootfs tarball (.tar.xz)
#   LAPAS_GUEST_FS_UUID        filesystem UUID of the guest disk
#   LAPAS_GUEST_ROOT_PASSWORD  password of root and of the base user `lapas`
#   LAPAS_GUEST_KEYMAP         console keymap, e.g. "de-latin1-nodeadkeys"
#   LAPAS_GUEST_X11_LAYOUT     X11 keyboard layout (desktop, login screen), e.g. "de"
#   LAPAS_GUEST_LOCALE         e.g. "de_DE.UTF-8"
#   LAPAS_GUEST_TIMEZONE       e.g. "Europe/Berlin"
set -euo pipefail

IMAGE=$1
ROOT="$PWD/mnt"
: "${LAPAS_GUEST_ROOTFS:?}" "${LAPAS_GUEST_FS_UUID:?}" "${LAPAS_GUEST_ROOT_PASSWORD:?}"
: "${LAPAS_GUEST_KEYMAP:?}" "${LAPAS_GUEST_LOCALE:?}" "${LAPAS_GUEST_TIMEZONE:?}"
: "${LAPAS_GUEST_X11_LAYOUT:?}"

section() { echo -e "\n\e[1;34m==> $*\e[0m"; }
in_guest() { chroot "$ROOT" /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root LANG=C.UTF-8 "$@"; }

section "Formatting guest disk"
mkfs.ext4 -q -F -U "$LAPAS_GUEST_FS_UUID" -L lapas-guest "$IMAGE"
mkdir -p "$ROOT"
mount -o loop "$IMAGE" "$ROOT"

section "Extracting openSUSE Tumbleweed"
tar -x -f "$LAPAS_GUEST_ROOTFS" --numeric-owner -p -C "$ROOT"

for dir in dev proc sys; do mount --rbind "/$dir" "$ROOT/$dir"; done
mount -t tmpfs tmpfs "$ROOT/run"
# temporary DNS from the host for zypper; the guest gets its DNS from DHCP at runtime
mv "$ROOT/etc/resolv.conf" "$ROOT/etc/resolv.conf.lapas-backup" 2>/dev/null || true
cp -L /etc/resolv.conf "$ROOT/etc/resolv.conf"

section "Boot configuration"
# The rootfs tarball is a container image without /etc/fstab. Tumbleweed's kernel scriptlets treat that
# as a build chroot: they skip the initrd build and then refuse to create the /boot/vmlinuz and
# /boot/initrd symlinks. The root filesystem is mounted by the initramfs (netroot), so it stays empty.
echo "# The root filesystem is mounted by the initramfs via NBD (netroot=nbd:...)." >"$ROOT/etc/fstab"
# lapas' dracut config is extracted again on every finalization; it must already be in place when the
# kernel package builds the first initrd
mkdir -p "$ROOT/etc/dracut.conf.d"
printf 'hostonly="no"\ncompress="zstd"\nadd_dracutmodules+=" network nbd shutdown "\nfilesystems+=" ext4 "\n' \
	>"$ROOT/etc/dracut.conf.d/99-lapas.conf"

section "Locale, keymap, timezone"
rm -f "$ROOT/etc/locale.conf" "$ROOT/etc/vconsole.conf" "$ROOT/etc/localtime" "$ROOT/etc/hostname"
systemd-firstboot --root="$ROOT" --force --locale="$LAPAS_GUEST_LOCALE" --keymap="$LAPAS_GUEST_KEYMAP" \
	--timezone="$LAPAS_GUEST_TIMEZONE" --hostname=lapas-guest --root-password="$LAPAS_GUEST_ROOT_PASSWORD"
# X11 keyboard layout: localectl can't be used here, so write what `localectl set-x11-keymap` would
mkdir -p "$ROOT/etc/X11/xorg.conf.d"
{
	echo "# Written by systemd-localed(8), read by systemd-localed and Xorg. It's"
	echo "# probably wise not to edit this file manually. Use localectl(1) to"
	echo "# update this file."
	echo 'Section "InputClass"'
	echo '        Identifier "system-keyboard"'
	echo '        MatchIsKeyboard "on"'
	echo "        Option \"XkbLayout\" \"$LAPAS_GUEST_X11_LAYOUT\""
	echo 'EndSection'
} >"$ROOT/etc/X11/xorg.conf.d/00-keyboard.conf"

section "Installing base system"
in_guest zypper --non-interactive addlock -t package wicked-service firewalld yast2
in_guest zypper --non-interactive install -y -l --force-resolution \
	branding-upstream grub2 grub2-x86_64-efi grub2-i386-pc shim dracut nbd \
	patterns-base-base NetworkManager systemd-resolved openssh-server
# The kernel package builds the initrd in its %post: everything the netboot initrd includes (nbd,
# NetworkManager) has to be installed by then, so the kernel comes in its own, later transaction.
in_guest zypper --non-interactive install -y -l --force-resolution kernel-default

section "Installing desktop and gaming software"
in_guest zypper --non-interactive addlock -t pattern kde_internet kde_pim kde_games kde_office kde_yast games office
in_guest zypper --non-interactive addrepo --refresh https://download.opensuse.org/repositories/games/openSUSE_Tumbleweed/games.repo
in_guest zypper --non-interactive --gpg-auto-import-keys refresh
in_guest zypper --non-interactive install -y -l --force-resolution \
	patterns-kde-kde gstreamer-plugins-bad gstreamer-plugins-ugly gstreamer-plugins-vaapi \
	libvulkan_radeon libvulkan_radeon-32bit xf86-video-amdgpu xf86-video-r128 ucode-amd \
	libvulkan_intel libvulkan_intel-32bit xf86-video-intel ucode-intel \
	libvulkan_nouveau libvulkan_nouveau-32bit xf86-video-nouveau \
	xf86-video-qxl \
	nano autorandr zenity libnotify-tools wine-staging python3-gst gstreamer-rtsp-server-devel

section "Services"
in_guest systemctl disable ModemManager || true
in_guest systemctl enable NetworkManager systemd-resolved sshd

section "Base user"
in_guest groupadd --gid 1000 lanparty
in_guest useradd --uid 1000 --gid lanparty --home-dir /mnt/homeBase --create-home lapas
echo "lapas:${LAPAS_GUEST_ROOT_PASSWORD}" | in_guest chpasswd

section "Cleanup"
rm "$ROOT/etc/resolv.conf"
mv "$ROOT/etc/resolv.conf.lapas-backup" "$ROOT/etc/resolv.conf" 2>/dev/null || true
in_guest zypper --non-interactive clean --all
# every booting client generates its own machine-id
: >"$ROOT/etc/machine-id"

# Daemons started inside the guest (e.g. gpg-agent by zypper) would keep the image mounted
# after this script ended. lapas mounts it again for finalization, so they must be gone.
for proc in /proc/[0-9]*; do
	[[ $(readlink "$proc/root" 2>/dev/null) == "$ROOT" ]] && kill -9 "${proc#/proc/}" 2>/dev/null || true
done
sleep 1
umount -R "$ROOT"
echo "guest installation finished"
