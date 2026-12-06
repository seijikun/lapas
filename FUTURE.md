# Future improvements

Ideas and known limitations that are deliberately out of scope for now.

## nbdserver
- **Read performance**: reads use blocking `pread` on tokio's blocking pool. io_uring (`tokio-uring`) or
  `preadv2` with `RWF_NOWAIT` (fast path for page-cache hits without a thread hop) could reduce latency.
- **KNOWN ISSUE**: nbd-client's `-persist` flag is currently broken. See: https://github.com/NetworkBlockDevice/nbd/issues/93

## Guest resources (res/guest)
- **umu-launcher is not installed**: the games repo package (1.4.4, 2026-11) requires `python313-cbor2 < 6`, while
  Tumbleweed ships 6.x, so zypper can't install it. `lapasUmuManager` needs `umu-run`. Add it back to the package
  list in `res/install.sh` once the games repo rebuilds it (or install upstream's zipapp from within install.sh).

## Boot services (M6)
- **No NTP server** (dropped from OLD, see DESIGN.md "Not in scope"): clients can only sync time against public
  servers while forwarding is on, so with it off their clocks drift. Idea: an embedded (S)NTP server next to
  DHCP/DNS/TFTP (UDP 123 on the internal NIC, answering from the host clock), announced via DHCP option 42 so
  the guest's time daemon picks it up.

## Host networking (M8)
- **Firewall**: lapas only adds its masquerade table. A host firewall that drops forwarded traffic (e.g. firewalld
  with the internal NIC outside a zone that allows forwarding) still blocks the clients; nothing checks that.

## Guest agent (M9)
- `test/boot.sh` still carries its own VM driver; it could use `test/vm.py` like `test/guest.sh`.

## Web interface (M10)
- Read-only image list: no commit/delete of revisions in the UI yet (CLI `lapas image ...`), no image shell
  (would need a terminal emulator like xterm.js; grpc-web can't stream from the browser anyway).