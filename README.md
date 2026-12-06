LAPAS
====

**La**n**Pa**rty**S**erver, or LAPAS for short, is a network boot server that cuts down the work needed on-site at a LAN party before gaming can start.

It works much like the setups used in gaming cafés. A central server hosts a network-bootable guest operating system (based on openSUSE Tumbleweed) that contains all of the software (games) needed for the LAN party. Biological guests connect their PCs to the internal network that LAPAS serves, enable network boot, and boot into the guest OS. Then they log in with their own user and are ready to go.

Each player's settings and game states are stored on their own persistent home disk, which follows them to whichever machine they log in on.

The whole server is a single Rust binary called `lapas`. It contains all of the network services (DHCP, TFTP, DNS, NBD), a gRPC API with a small web interface, and a CLI for administration. You don't have to write config files for a handful of system daemons on the host.

### System Architecture
Here is a small overview of how a LAPAS installation works.

#### Network Architecture
The following graph shows the network architecture of LAPAS.
The server needs one internal NIC, connected to the switch that all guests are plugged into. A second, upstream NIC into a network with internet access is optional. When it is configured, the admin can switch internet access for the internal network on and off (IPv4 forwarding + NAT) from the web interface or the CLI.
LAPAS does not touch the host's network configuration otherwise. If you want more bandwidth on the internal network, bond several NICs on the host and give LAPAS the bond interface.
Since the entire guest operating system and all of the game data are stored on the server, a fast internal link directly reduces game loading times when many players are connected.
```mermaid
graph BT
    lapas(LAPAS);
    subgraph "Upstream Network"
        router(Router); internet(Internet);
    end
    subgraph "Internal Network"
        switch(Switch); guest0(Guest 0); guest1(Guest 1); guestN(...);
    end

    lapas -.->|optional<br/>NAT forwarding| router;
    router --> internet;

    lapas ==>|DHCP, TFTP, DNS,<br/>NBD, API| switch;
    switch --> guest0;
    switch --> guest1;
    switch --> guestN;
```

#### Guest Image Revisions
The guest operating system lives in sparse, ext4-formatted disk images. LAPAS keeps multiple **revisions** of it, each
with two images (see below). A published revision is immutable, and guests always boot the newest one. Revisions are
copied with `cp --reflink`-style clones, so the data folder **must** be on a filesystem with reflink support
(e.g. Btrfs or XFS). A new revision then only costs disk space for what actually changed.

The guest can be booted into two modes, selected in the grub menu:

**Admin-Mode** is used to make permanent changes to the guest operating system, such as updating it or installing games.
When an admin boots into Admin-Mode (or opens `lapas image shell` on the server), LAPAS creates a writable **pending** copy
of the latest revision's source image. Only one admin session can be active at a time, and only the base user `lapas` (and system
users like `root`) can log in. When the admin shuts the guest down cleanly, LAPAS **finalizes** the pending image and
publishes it as a new revision:
- it extracts the guest files bundled into the `lapas` binary (configuration, the guest agent and its PAM module) into the image,
- it copies the signed shim/grub of the image into its `/boot`, so that exactly what the TFTP server serves always comes from the image itself,
- it makes a reflink copy of the image for the players and runs the user data cleanup on the copy's base home (see [Player Home Folders](#player-home-folders)),
- and finally it atomically renames the pending folder into the next revision number.

A revision thus holds two images: `source.img`, the state the admin left it in, and `guestdisk.img`, the cleaned copy
that players boot. The next admin session continues from `source.img`, so the base home may hold files only meant for
admins (e.g. scripts that generate the files players get): the cleanup never touches them. Deleting the latest
revision (`lapas image delete`) thus also rolls back the admins' state.

If an admin session is interrupted, the pending image is kept and the next admin session resumes it. It can also be
published by hand with `lapas image commit`, or discarded with `lapas image discard` (shut a still running admin guest
down first). While a pending image exists, the revision it was copied from (the latest one) can't be deleted:
committing the pending image would publish that revision's state again. After a `lapas` update, the server publishes a
refreshed copy of the latest revision on its own, so the guests get the new guest files and agent.

**User-Mode** is meant for "production" use. This is the boot option that players log in with. In this mode, no
permanent changes can be made to the system. The guest mounts its root disk read/write as usual, but the NBD server routes
all writes into a **copy-on-write overlay file** that belongs to that one client (identified by its MAC address).
The published revision itself is never modified. The overlay is deleted when the guest disconnects cleanly, and otherwise
garbage-collected after `nbd.overlay_ttl`. This keeps the guest's initramfs trivial and moves all of the complexity into
the server.
```mermaid
graph BT
    classDef image fill:#333377,color:#fff;
    classDef overlay fill:#aa3333,color:#fff;
    classDef guest fill:#337733,color:#fff;

    subgraph published ["Published Revisions"]
        rev1["images/1/"]:::image;
        rev2["images/2/source.img<br/>images/2/guestdisk.img"]:::image;
        rev1 -.->|reflink copy| rev2;
    end

    subgraph admin ["Admin modification and commit"]
        pending["images/pending/source.img"]:::image;
        adminGuest(Admin Guest):::guest;
        rev3["images/3/"]:::image;
        pending <-->|"NBD admin<br/>(read/write)"| adminGuest;
        pending -.->|finalize + commit| rev3;
    end

    subgraph user ["Normal operation (User-Mode)"]
        ov0["overlays/2/&lt;mac0&gt;.woi"]:::overlay;
        ov1["overlays/2/&lt;mac1&gt;.woi"]:::overlay;
        guest0(Guest 0):::guest;
        guest1(Guest 1):::guest;
        ov0 -->|NBD user/2| guest0;
        ov1 -->|NBD user/2| guest1;
    end

    rev2 -.->|"reflink copy of source.img<br/>on admin session start"| pending;
    rev2 -->|read guestdisk.img| ov0;
    rev2 -->|read guestdisk.img| ov1;
```

#### Services Architecture
This graph gives a rough overview of the services built into the `lapas serve` process and how they're connected.
The DHCP, TFTP and DNS servers are bound to the internal NIC, so LAPAS never answers requests on the upstream network.
```mermaid
graph LR
    lapas(lapas serve);
    lapas --> dhcpServer(DHCP-Server);
    lapas --> tftpServer(TFTP-Server);
    lapas --> dnsServer(DNS-Server);
    lapas --> nbdServer(NBD-Server);
    lapas --> api(gRPC API);
    lapas --> hostnet(Host Networking);

    dhcpServer -.->|announces| bootInfo[TFTP server + boot file,<br/>gateway, DNS server];

    tftpServer -.->|provides| grub[shim / grub2];
    tftpServer -.->|provides| grubCfg[generated grub.cfg];
    tftpServer -.->|provides| kernel[Kernel + Initramfs<br/>per revision];

    dnsServer -.->|resolves| lapasLan[lapas.lan];
    dnsServer -.->|forwards upstream<br/>while forwarding is on| hostDns[Host's DNS servers];

    nbdServer -->|user/&lt;rev&gt;| userDisk[Guestdisk revision<br/>+ per-client COW overlay];
    nbdServer -->|admin| pendingDisk[Pending image<br/>source.img];
    nbdServer -->|home/&lt;user&gt;.img| homeDisk[Player home disks];

    api -->|unix socket| cli(lapas CLI);
    api -->|HTTP + grpc-web| webui(Web Interface);
    api -->|UserDb| guestAgent(lapas-guest-agent);

    hostnet -->|ip_forward + nftables| upstream[Upstream NIC];
```

| Service | Purpose |
|---------|---------|
| **DHCP** | Hands out addresses (with the longest lease time the protocol allows; the lease table is persisted). It tells the guest's firmware where to find the TFTP server and what to boot: `shim.efi` for UEFI, `core.0` for BIOS. |
| **TFTP** | Serves shim, grub and a `grub.cfg` that is generated for each request, plus the kernel and initramfs of each revision under `rev/<revision>/`. All files are read directly out of the guestdisk images. Nothing is extracted onto the host. |
| **DNS** | Resolves `lapas.lan` to the server. Everything else is forwarded to the host's DNS servers, but only while internet forwarding is on. |
| **NBD** | Serves the guest's root disk and the players' home disks as network block devices. In User-Mode, the published revision stays immutable: each client gets a temporary write overlay that holds all of its writes, and the overlay is discarded when the client disconnects. In Admin-Mode, the root disk is read/write directly on the (pending) image. |
| **API** | gRPC over a root-only unix socket (`/run/lapas/api.socket`, used by the CLI) and over HTTP next to the web interface (protected by the web password). |
| **Web Interface** | Player management, the internet forwarding switch and a read-only view of the guest image revisions. |

#### Boot Procedure
This is what happens when a guest machine is switched on:
```mermaid
sequenceDiagram
    participant G as Guest Machine
    participant L as LAPAS
    G->>L: DHCP request (client architecture: BIOS / UEFI)
    L-->>G: IP address, gateway, DNS, TFTP server, boot file
    G->>L: TFTP: shim / grub
    G->>L: TFTP: grub.cfg (User / Admin entry)
    G->>L: TFTP: rev/<revision>/boot/vmlinuz + initrd
    G->>L: NBD: connect root disk (user/<revision> or admin)
    Note over G: dracut mounts the root disk,<br/>systemd boots the guest OS
    G->>L: API: fetch user database (lapas-guest-agent)
    Note over G: Player logs in
    G->>L: NBD: connect home/<user>.img
```

#### Central User Management
Players are managed centrally on the server, using the web interface or `lapas user ...`. Each player gets a user ID, a
password hash and their own sparse, ext4-formatted home disk (`users/<username>/home.img`).

Inside the guest, the `lapas-guest-agent` daemon makes those players known to the system. It fetches the user database
from the LAPAS API, caches it in RAM (refreshed every 10 seconds) and serves it to `systemd-userdbd` via the varlink
`org.systemd.UserDatabase` interface. openSUSE already consults userdb through `/etc/nsswitch.conf`, so players can
log in on any guest without a single local account.
In effect, this is a very crude, simple built-in LDAP: one central directory of accounts that every guest looks up,
without having to set up and run a directory server.

#### Player Home Folders
Wine is very picky about permissions: a wine prefix (which also contains the game's files) **must** be owned by the user
that runs it. Copying game files into every player's home is not an option, because it would take hours.

LAPAS works around this with a layered home directory. The base user `lapas` (uid 1000) owns the **base home**
(`/mnt/homeBase`), where the admin sets up wine prefixes and default settings in Admin-Mode. When a player logs in, their home
is assembled as an overlayfs:
- **lower layer:** the base home, bind-mounted read-only with a kernel **idmapped mount** that maps uid 1000 to the player's uid. All base files thus appear to belong to the player, including the wine prefixes.
- **upper layer:** the player's own home disk, attached via the NBD export `home/<username>.img`. Everything the player changes ends up there.

A `.keep` rules file in the base home decides which files survive in which layer. It is owned by root and shipped
by LAPAS; admins add their own rules as files in `.keep.d/`, which it includes at its end (`include ".keep.d/*"`). Base-layer rules are applied once at
finalization, only to the players' copy of the image (`guestdisk.img`); the admins' `source.img` keeps everything.
User-layer rules are applied each time a player's home disk is first mounted after a boot.

The homes are owned by the `lapas-guest-agent` daemon, which works much like systemd-homed. The PAM session module
`pam_lapas.so` asks the daemon to mount the home on login and holds a reference on it while the session is open. When the
last reference is gone, the daemon unmounts the home and disconnects its home disk, so the player can log in on another
machine right away. The NBD server only allows one writable connection per home disk.

Here is the mount tree in User-Mode when a normal player `playerX` logs in:
```mermaid
---
title: Guest OS Filesystem Mount Tree [User Home Mounting]
---
graph BT
    classDef ext4Img fill:#aa3333,color:#fff;
    classDef mountPoint fill:#337733,color:#fff;
    classDef nbdExport fill:#333377,color:#fff;

    subgraph "Lapas"
        nbdServer(NBD-Server);
        nbdServer -.-> rootExport["user/&lt;rev&gt;"]:::nbdExport;
        nbdServer -.-> homeExport["home/playerX.img"]:::nbdExport;
    end

    subgraph "Guest OS Filesystem"
        guestRoot["/"];
        guestRoot --> guestUsr["/usr"];
        guestRoot --> guestEtc[...];
        guestRoot --> guestMnt["/mnt"];
        guestRoot --> guestRun["/run"];
        guestRoot --> guestHome["/home"];

        rootExport -.->|"/dev/nbd0<br/>(dracut)"| guestRoot;
    end

    subgraph "Guest OS User Home Mounting (lapas-guest-agent)"
        guestMnt --> guestMntHomeBase["/mnt/homeBase<br/>(owned by lapas, uid 1000)"];

        guestRun --> homesState["/run/lapas/homes/playerX"];
        homesState --> homeDiskMount["/run/lapas/homes/playerX/disk"]:::mountPoint;
        homesState --> homeBaseMount["/run/lapas/homes/playerX/base"]:::mountPoint;

        homeExport -.->|"/dev/nbdN<br/>(nbd-client)"| playerDisk["playerX home disk"]:::ext4Img;
        playerDisk -.->|mounted to| homeDiskMount;
        guestMntHomeBase -.->|idmapped bind mount<br/>uid 1000 to playerX| homeBaseMount;

        homeDiskMount --> homeDiskUpper["/upper"];
        homeDiskMount --> homeDiskWork["/work"];

        homeDiskUpper -->|overlayfs<br/>upper dir| guestHomePlayerX["/home/playerX"]:::mountPoint;
        homeDiskWork -->|overlayfs<br/>work dir| guestHomePlayerX;
        homeBaseMount -->|overlayfs<br/>lower dir| guestHomePlayerX;
        guestHome --> guestHomePlayerX;
    end

    subgraph "Legend"
        nbdExport[NBD export]:::nbdExport;
        ext4Img[Ext4 formatted<br/>home disk]:::ext4Img;
        mountPoint[Mountpoint]:::mountPoint;
        normalDir[Directory];
    end
```

#### Data Folder
Everything LAPAS manages lives in a single data folder, which `lapas serve` runs in:
```
.
├── lapas.toml              - Server configuration
├── state/                  - Persistent runtime state (DHCP leases, forwarding state, COW overlays)
├── images/
│   ├── <revision>/         - Published, immutable guest OS revisions (source.img, guestdisk.img, metadata.json)
│   └── pending/            - Writable copy used by the current / last admin session
├── users/
│   └── <username>/         - home.img + user.json (uid, display name, password hash)
└── tmp/                    - Scratch space, cleaned on every start
```

### Project Architecture
The entire project, including everything that has to end up inside the guest, is built into a single Rust binary: `lapas`.
It contains all of the network services, the API, the CLI, the web interface (release builds), the guest agent with its
PAM module, and the guest files (`res/guest`) that are extracted into every image during finalization.
The previous version of LAPAS was a Bash installer that wrote config files for a handful of system daemons
(DHCP, TFTP, DNS, NFS, ...) and scripts into the guest. Once installed, such a system was very hard to update.

A single binary makes updating a production system simple:
- **Update = replace the binary.** Replace `/usr/local/bin/lapas` and restart `lapas.service`. There are no config files of other daemons on the host that would have to be migrated, only the small `lapas.toml`.
- **The guest is updated along with it.** On startup, a new `lapas` version notices that the latest revision was finalized by an older version. It then finalizes a copy again and publishes it as a new revision, so guests automatically get the matching guest agent, PAM module and guest files on their next boot. Everything the admin installed or changed in the image is kept (only the bundled guest files themselves are replaced).
- **Server and guest are released together.** The guest agent and its PAM module are built from the same source tree as the server, so there are no separately versioned components to keep in sync.
- **Nothing to install on the host** apart from a few standard tools (see [Requirements](#requirements)).

#### Workspace
The project is a single cargo workspace:
```
.
├── server/                 - The `lapas` binary (services, API, CLI) and its Svelte web interface (server/web)
├── crates/                 - Reusable library crates
│   ├── nbdserver           - NBD protocol server with a copy-on-write overlay device
│   ├── chrootd             - Sandboxed daemon to modify guest images (loop mount + chroot, gRPC over stdio)
│   ├── userdb-varlink      - org.systemd.UserDatabase varlink server
│   ├── keeprules           - Parser and engine for `.keep` rule files
│   ├── lapas-api           - gRPC API definition shared by the server, CLI, guest agent and web interface
│   └── ...                 - fsutil, fsmanifest, misc
├── guest/                  - Crates that run on the guest
│   ├── guest-agent         - `lapas-guest-agent`: userdb provider and player home management
│   └── pam                 - `pam_lapas.so`: PAM session module that holds a reference on the player's home
├── res/
│   ├── install.sh          - Installs the initial guest OS into a fresh guestdisk
│   ├── guest/              - Files extracted into the guest image on every finalization
│   └── guest.xml           - Ownership and modes of the files in res/guest
└── test/                   - Host integration tests (VM boot, NBD, API, networking, ...)
```
The guest agent and its PAM module are built by the server's `build.rs` and bundled into the `lapas` binary together
with `res/guest`, so one binary is all you need to deploy.

### Requirements
- A Linux server host with systemd.
	- One NIC connected to the internal network that all the clients are plugged into. Bond multiple NICs on the host if you want more bandwidth.
	- Optionally, a second NIC upstream into a network with internet access. It's needed for the initial installation and updates of the guest OS, but not during an offline LAN party.
- A data folder on a filesystem that supports reflinks (e.g. Btrfs or XFS), with high I/O throughput and a large capacity. That's where the guest OS, all of the games and the players' home disks are stored.
- The following tools on the host: `mkfs.ext4`, `unshare`, `mount`, `umount`, `chroot`, `tar`, `xz`, `systemd-firstboot`, `ip` and `nft`.
- Clients that support network booting / PXE booting (BIOS or UEFI).
	- **Secure Boot** works, but only if the client trusts third-party software. LAPAS boots openSUSE's shim, which is signed
	  with the *Microsoft UEFI CA* (the "third-party" CA). The stricter mode that only trusts the *Microsoft Windows CA*
	  can only boot Windows. Many machines ship that way, e.g. Secured-core PCs and some Lenovo/Microsoft Surface devices.
	  On such clients, enable the option in the firmware setup that's usually called "Allow Microsoft 3rd Party UEFI CA"
	  (or similar), or switch Secure Boot off. This can become a problem on devices whose BIOS is password-secured, like work devices (which you would obviously never use for a private lanparty 👀).

### Building
Building requires a Rust toolchain, Node.js / npm (for the web interface) and the PAM development
headers (`pam-devel` / `libpam0g-dev`, for the guest's PAM module).
```sh
cargo build --release
```
The resulting binary `target/release/lapas` contains everything: the services, the web interface and the guest files.

### Getting Started
`lapas setup <path>` creates a new data folder. This also downloads and sets up the initial guest image based on the newest openSUSE Tumbleweed Snapshot available at runtime.

#### Step by Step:
- Host Setup
    - Install required dependencies (see [Requirements](#requirements))
    - Setup your network config (e.g. by creating a bond for the internal network)
    - Configure an internal IP range on the internal NIC (default is `192.168.42.1/24`). Be careful about 10.0.0.0/8 with older games
- Run **(as root)** `lapas setup <path>` to seetup the lapas environment in `<path>`. This:
	- asks for the configuration (NICs, internal address and DHCP range, password, home disk size, and the guest's console keymap, X11 keyboard layout, locale and timezone),
	- downloads the newest openSUSE Tumbleweed appliance image and installs the guest OS into the initial guestdisk,
	- finalizes it into revision `1`,
	- writes `lapas.toml`,
	- installs the binary to `/usr/local/bin/lapas` and installs/enables a `lapas.service` systemd unit.
- Open the web interface (`http://<server>/`) and add your players. Or use `lapas user add <name>`.
- Boot a client from the network into **Admin** mode, log in as `lapas` and install your games. Shut it down cleanly to publish a new revision.
- Let your guests boot from the network in **User** mode. Have fun!

#### CLI
Apart from `serve` and `setup`, all commands talk to the running server:
```
lapas user add|delete|passwd|list        Manage player accounts
lapas image list|commit|discard|delete|shell
                                         Manage guestdisk revisions (shell: edit the image directly on the server)
lapas forwarding [on|off]                Show or switch internet access for the internal network
```
