# lapasUmuManager

Runs Wine applications (games) in the LAPAS guest with umu-launcher and GE-Proton. umu-launcher is
not expected on the system: its zipapp release is downloaded into each user's
`~/.local/share/umu` (next to the Steam Linux Runtime umu-run downloads there).

Built by the server's `build.rs` and installed into the guest as `/usr/local/bin/lapasUmuManager` on every
finalization, together with the repository folders `/games/umuManager/{bottles,protons}`, owned by the
base user `lapas` (`res/guest`). `res/install.sh` installs `fuse-overlayfs`. The registry files are handled by the `wineregistry` crate (`crates/wineregistry`).

## Repository

`/games/umuManager` (`bottles/`, `protons/`), owned by the base user: the owner of that folder.
Only the base user changes it: `bottles create|delete`, `protons add`, `system updatePrefixes`,
`winecfg`, `winetricks`, `exec` and `start --persist` refuse other users (the last four run directly
in the bottle's real prefix). `start`, `bottles list`, `protons list`, `system updateUmu` and
`system updateDesktopFiles` work for everyone.

```
lapasUmuManager bottles list | create <bottle> | delete <bottle>
lapasUmuManager protons list | add <version>                (GE-Proton)
lapasUmuManager system updateUmu | updatePrefixes | updateDesktopFiles
lapasUmuManager start [--persist] <bottle> <shortcut>
lapasUmuManager winecfg <bottle>
lapasUmuManager winetricks <bottle> [<verb>...]
lapasUmuManager exec <bottle> <binary> [<arg>...]
```

## Starting an application

`lapasUmuManager start <bottle> <shortcut>` (also what the desktop launchers run). Everything runs
as the user, no root and no sudo involved:

1. **`start`:** `systemd-run --user` starts the transient unit `lapas-umu-<bottle>` in the
   user's own systemd and waits for it (with the usual progress window). The application gets the user
   manager's environment, not the caller's: the display, session bus and language variables
   the desktop session (KDE, GNOME) imports into it at login. Started from elsewhere (e.g. SSH),
   run `systemctl --user import-environment DISPLAY XAUTHORITY WAYLAND_DISPLAY` first.
   A unit of that name can only exist once, so systemd refuses a second start of the same
   bottle by the same user ("Unit … was already loaded"). `systemctl --user stop lapas-umu-<bottle>` kills it.
2. **`session run`, in the unit:** in the unit's runtime directory `$XDG_RUNTIME_DIR/lapas-umu-<bottle>`
   (the temporary folder; a tmpfs, removed by systemd afterwards):
   - creates `prefix/`, `overlay/upper` and `overlay/work`
   - mounts a fuse-overlayfs onto `prefix/`: the bottle's prefix as the read-only lower layer,
     its files shown as the user's own (`squash_to_uid`/`squash_to_gid`), `upper`/`work` as
     the writable layer
   - runs umu-run with the shortcut's binary in `prefix/`, then unmounts again. If the unit is
     killed, its `ExecStopPost` unmounts.

Everything the application writes is gone when it ends. `bottles delete` refuses while any user has a
fuse-overlayfs on the bottle's prefix. Bottle names are limited to letters, digits, `_`, `-` and
`.`, since they end up in unit and folder names.

`start --persist` (base user only) runs the shortcut in the bottle's real prefix instead, keeping every
change, e.g. to set an application up for everyone: still in its unit, but without the overlay, hooks and
persisted files or registry keys, like `winecfg` and `exec`.

Why not the spec's private mounts and kernel overlay: in a user unit, `PrivateMounts=yes` puts the
service into a user namespace without mount rights (neither tmpfs nor FUSE can be mounted), and
an idmapped kernel mount needs root. fuse-overlayfs does the id mapping itself, as the user.

## Persistence

The prefix itself stays read-only for users: everything an application writes lands in the session's
overlay and is gone afterwards, except the paths in the bottle's `persist` list (relative to the
prefix, files or folders):

```toml
[bottle]
proton = "GE-Proton11-17"
persist = ["drive_c/Program Files/App/Saves", "drive_c/Program Files/App/settings.cfg"]
```

- **After the run** (also after a crash of the application, not when the unit is killed):
  `~/.umuManager/<bottle>/data/` is cleared completely, then the listed paths that exist in the
  overlay are copied into it (mirroring the prefix). Paths the application deleted are gone from it too.
- **Before the next run,** once the overlay is mounted: the whole data folder is copied into
  the overlay, over the prefix's own files.
- **Finding the paths:** when the base user runs it, the session prints everything in the overlay's
  upper layer (what the application changed) as paths relative to the prefix, deleted ones marked.

### Registry

Registry keys an application writes (settings, profiles) are persisted per key, not as whole registry
files: `persist_registry` lists keys in Windows notation, each with all its subkeys. TOML's single
quotes keep the backslashes as they are:

```toml
persist_registry = ['HKCU\Software\Microsoft\Microsoft Games\Age of Empires\2.0']
```

Allowed hives: `HKCU` (Wine's `user.reg`), `HKLM` (`system.reg`), `HKU\.Default` (`userdef.reg`).
A 32-bit application writing to `HKLM\Software\X` lands in `HKLM\Software\Wow6432Node\X`.

- **Before the run:** all keys under the listed ones are removed from the overlay's registry
  files, then the saved ones from `~/.umuManager/<bottle>/registry/` are added. Keys the application
  deleted stay deleted, keys that are not listed keep what the prefix has (Proton updates). Only
  listed keys that were saved are replaced: on the first start, and for keys added to the list
  since, the prefix's keys stay.
- **After the run:** the session waits until Wine has written its registry (all of Wine's
  processes have exited, the wineserver included), clears `registry/`, then saves the listed
  keys there: one file per hive, in Wine's own format. A listed key the application deleted is
  saved empty, so it comes back empty, not with the prefix's values.
- **Finding the keys:** when the base user runs it, the session also prints how the application changed
  the registry against the bottle's prefix, timestamps ignored: `+` new keys with their values,
  `~` changed keys with the changed values, `-` deleted keys. Keys Wine changes on every start
  (devices, services, its own settings) are left out. The registry files themselves are left
  out of the file listing.

Wine's registry files are edited directly (Wine is not running at either point). The parser keeps
every line, so files are written back byte for byte except for the replaced keys;
`LAPAS_REG_FILES="…/system.reg …/user.reg" cargo test -p wineregistry -- --ignored` checks that on real files.


## Hooks

A bottle can have a `hooks.sh` (next to `bottle.conf`, written by the base user) with optional
bash functions that run inside the session, as the user:

```
mount overlay
  ▶ pre_restore    persistence folder exists, nothing restored yet
restore files + registry
  ▶ pre_start      prefix complete
run application, wait for wineserver
  ▶ post_exit      nothing saved yet
save files + registry
  ▶ post_save
unmount
```

Each stage runs in a fresh bash (working folder: the bottle) that sources `hooks.sh` and calls the
function if it is defined, so only definitions belong at the top level, and shell variables do
not carry over between stages (keep state in files in `$LAPAS_SESSION_PATH`). A non-zero return
of `pre_restore`/`pre_start` vetoes the run: the application does not start and nothing is
saved. Mind that a function returns its last command's status, so end with `return 0` where
that might fail. A failing `post_*` function is only reported. `winecfg`, `winetricks` and
`exec` run no hooks.

Environment: `LAPAS_HOOK` (stage), `LAPAS_BOTTLE`, `LAPAS_SHORTCUT`, `LAPAS_UNIT`,
`LAPAS_BOTTLE_PATH`, `LAPAS_BOTTLE_PREFIX` (the real prefix), `LAPAS_PREFIX` (the overlay the
application runs in), `LAPAS_SESSION_PATH`, `LAPAS_OVERLAY_UPPER`, `LAPAS_OVERLAY_WORK`,
`LAPAS_USER_PATH` (`~/.umuManager/<bottle>`), `LAPAS_PERSIST_DATA`, `LAPAS_PERSIST_REGISTRY`,
`LAPAS_PROTON`, `LAPAS_IS_BASE_USER` (`1`/`0`), `LAPAS_UMU_MANAGER` (the running lapasUmuManager,
for the helpers), and after the run `LAPAS_EXIT_CODE`.

Helpers (defined before `hooks.sh` is sourced):

- `lapas_screen_width`, `lapas_screen_height`: the primary monitor's size (`xrandr
  --listactivemonitors`; the first monitor without a primary one), failing without a display.
- `lapas_fill_template <file> [NAME=value]...`: replaces every `${NAME}` in the file, in place
  (plain `$NAME` stays as it is). Fails and leaves the file as it is when a `${NAME}` is left
  unfilled.
- `lapas_random_key <alphabet> <length>`: a random key, e.g. `lapas_random_key 'A-Z0-9' 25`.
- `lapas_goldberg_config [name]`: the account name (`$USER` by default) of the Goldberg Steam
  emulator and its gbe_fork, in the persist data folder: written when missing, always for the
  base user. The `hooks.sh` of new bottles calls it in `pre_restore`; add
  `drive_c/users/steamuser/AppData/Roaming/GSE Saves` (or `Goldberg SteamEmu Saves`) to `persist`
  to keep the application's own changes to it.

Example: a config with placeholders in the bottle's prefix, filled in each session's overlay
(the prefix keeps the placeholders for the next session):

```bash
pre_start() {
	lapas_fill_template "$LAPAS_PREFIX/drive_c/Program Files/App/config.ini" \
		WIDTH="$(lapas_screen_width)" HEIGHT="$(lapas_screen_height)" USER="$USER"
}
```
