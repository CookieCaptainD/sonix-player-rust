#!/bin/bash
# The check the linker does not do (see check-abi in sonix-player/Makefile):
# the toolchain links against glibc 2.27, the R1 has 2.22. A binary asking for a
# newer versioned symbol links fine and then does not start -- on the device a
# boot loop, since sonix_launch reboots when the player exits.
#
#   tools/check-abi.sh <binary> [readelf]
set -u
bin="$1"
readelf="${2:-${CROSS_READELF:-mipsel-rockbox-linux-gnu-readelf}}"
major=2
minor=22

bad=$("$readelf" --dyn-syms -W "$bin" | awk -v M=$major -v m=$minor '
	{ for (i = 1; i <= NF; i++) if (match($i, /@GLIBC_[0-9.]+$/)) {
		ver = substr($i, RSTART + 7); split(ver, v, ".");
		if (v[1] > M || (v[1] == M && v[2] > m)) print "  " $i } }' | sort -u)

if [ -n "$bad" ]; then
	echo "*** ERROR: $bin asks for symbols beyond glibc $major.$minor:"
	echo "$bad"
	echo "*** It DOES NOT START on the device. Use the libm crate for maths,"
	echo "*** or pin the symbol version (see sonix-player/src/system/core/glibc_compat.h)."
	exit 1
fi
echo "check-abi: no symbol beyond glibc $major.$minor."
