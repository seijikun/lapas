#!/bin/bash
# LAPAS: disconnect the nbd root device cleanly at shutdown. The lapas server only publishes an admin
# session (and only deletes a client's write overlay) after a clean NBD disconnect.

check() {
	require_binaries nbd-client || return 1
	return 0
}

depends() {
	echo nbd shutdown
}

install() {
	inst_hook shutdown 90 "$moddir/nbd-disconnect.sh"
}
