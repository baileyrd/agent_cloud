#!/bin/sh
# Make sure Kata can boot a guest on the running kernel (#1669). Kata boots the host's kernel through
# /var/cache/kata-containers/vmlinuz.container, a symlink into /lib/modules/<version>/. When a kernel
# update removes that version the symlink dangles and every create and resume fails with
# "file /var/cache/kata-containers/vmlinuz.container does not exist". Fedora's own regeneration
# (kata-osbuilder-generate.service) is only wanted by kubelet, so on this host nothing re-runs it.
#
# 1. kata-osbuilder.sh -c: regenerates the guest image for the running kernel, and does nothing when
#    the symlink already points at it.
# 2. fix-kata-initrd.sh (next to this script), when the initrd lacks its kata-agent drop-in or the
#    virtio_balloon line in it (a regenerated initrd has neither; ADR-032 needs the balloon).
# Idempotent and quick when nothing changed. Run as root; ac-kata-image.service runs it at boot,
# before ac-gateway. [verified once: BaileyServ, Fedora 44, kernel 7.3.6]
set -eu
[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }
OSBUILDER=${OSBUILDER:-/usr/libexec/kata-containers/osbuilder/kata-osbuilder.sh}
CACHE=/var/cache/kata-containers
DROPIN=usr/lib/systemd/system/kata-agent.service.d/10-net-modules.conf
FIX=$(dirname "$(readlink -f "$0")")/fix-kata-initrd.sh
[ -x "$OSBUILDER" ] || { echo "missing $OSBUILDER (install kata-containers)" >&2; exit 1; }
[ -x "$FIX" ] || { echo "missing $FIX" >&2; exit 1; }

"$OSBUILDER" -c
kernel=$(readlink -f "$CACHE/vmlinuz.container" || true)
[ -n "$kernel" ] && [ -e "$kernel" ] || { echo "still no guest kernel: $CACHE/vmlinuz.container" >&2; exit 1; }
echo "guest kernel: $kernel"

initrd=$(readlink -f "$CACHE/kata-containers-initrd.img")
if zcat "$initrd" 2>/dev/null | cpio -i --quiet --to-stdout "$DROPIN" 2>/dev/null | grep -q 'virtio_balloon\.ko'; then
    echo "initrd already patched: $initrd"
    exit 0
fi
echo "initrd not patched, running $FIX"
"$FIX"
