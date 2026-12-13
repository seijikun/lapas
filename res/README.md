# res

Resources that are compiled into the `lapas` binary.

| Path | What it is |
|------|------------|
| `install.sh` | Installs the initial guest OS (openSUSE Tumbleweed) into an empty `guestdisk.img`. Run once by `lapas setup`; parameters come in as `LAPAS_GUEST_*` environment variables (see the script's header). |
| `guest/` | Files that are copied into the guest image on **every** finalization, replacing existing files: system config (`etc/`), the dracut module and systemd unit of the guest agent (`usr/`), and the base home `mnt/homeBase` with its `.keep` rules and the wine helper scripts. |
| `guest.xml` | Manifest with the ownership and mode of every entry in `guest/`. |

## guest.xml

Git only stores file contents, symlinks and the executable bit, but not owner or full mode bits. `guest.xml`
supplies those, so the tree ends up in the image with the right permissions.

```xml
<manifest uid="0" gid="0" dir-mode="0755" file-mode="0644">
	<dir name="etc">
		<file name="bash.bashrc.local"/>
	</dir>
	<dir name="mnt">
		<dir name="homeBase" uid="1000" gid="1000">
			<file name="run.sh" mode="0755"/>
			<link name="latest"/>
		</dir>
	</dir>
</manifest>
```

- `<dir>`, `<file>` and `<link>` (symlink) describe one entry each, nested like the tree in `guest/`.
- `uid` and `gid` apply to the entry and are inherited by everything below it. Any entry can override them.
- `mode` applies to its own entry only. Without it, `dir-mode` or `file-mode` of `<manifest>` is used.
  Links have no mode; their target is taken from the symlink in `guest/`.

The manifest has to match `guest/` exactly. The build fails if a file is missing from the manifest, if the
manifest lists an entry that doesn't exist, or if an entry is of the wrong kind (e.g. `<file>` for a
folder). So when you add, remove or rename something in `guest/`, update `guest.xml` along with it.

At build time, `server/build.rs` packs `guest/` with the manifest's ownership and modes into a tarball.
It also adds the guest agent (`/usr/lib/lapas/lapas-guest-agent`), its PAM module
(`/usr/lib64/security/pam_lapas.so`) and `lapasUmuManager` (`/usr/local/bin/lapasUmuManager`), which are built
from `guest/` in the repository root and therefore not part of `res/guest`.
