#!/bin/sh
# dracut shutdown hook: runs repeatedly until it succeeds, after dracut tried to unmount the old root.
# Disconnecting while the root filesystem is still mounted would lose its unwritten data.
grep -q '^/dev/nbd0 ' /proc/mounts && return 1
nbd-client -check /dev/nbd0 >/dev/null 2>&1 || return 0
nbd-client -d /dev/nbd0
