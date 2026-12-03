#!/bin/sh
# earpods_sweep.sh -- try the Apple handshake's parameters of sa_earpods_adc
# one after the other and log, for each, whether the remote took the ack and
# whether it then draws current (the line stays well below its no-load level,
# as on an iPod: 2.72 V without load, 2.08 V once the remote runs).
#
# Run on the player as root, with the Apple headset plugged in, the screen
# kept on (the player may switch the remote off in standby) and nothing
# played that needs the microphone:
#
#   adb push earpods_sweep.sh /tmp/ && adb shell sh /tmp/earpods_sweep.sh
#   adb pull /tmp/earpods_sweep.log
#
# Narrow it with variables, e.g. one run with the handshake recorded:
#
#   adb shell "HOLDS=8 DELAYS=70 LDOS=0 CAPTURE=1 sh /tmp/earpods_sweep.sh"
#
#   HOLDS    ack hold times, ms          (default 1 2 3 4 5 6 7 8 9)
#   DELAYS   power-on to ack, ms         (default 20 30 ... 100)
#   LDOS     sea_apple_low_ldo values    (default 0 1)
#   ACK2S    further chirps: "-" one ack only (default); a number: up to
#            3 acks, each this many ms after its chirp (sea_apple_ack2_delay_ms)
#   CAPTURE  1: sea_capture_handshake=1, the recording goes into the log
#   LOG      log file (default /tmp/earpods_sweep.log: RAM, no flash wear)
#
# Gentle on the hardware: the remote's supply is switched off and on once per
# run through the driver's own switch, with OFF_MS off (over the 100 ms the
# remote takes for an unplug) and at least ~2 s per run; the driver bounds
# every ack (at most 30 ms off, at most one per second) and lowers ALDO4 only
# for an Apple remote, only from exactly 3.3 V and never above it. At the end
# (also on Ctrl-C) every parameter gets its old value back and the switch its
# old state; ALDO4 goes back to 3.3 V with the switch off. Nothing else is
# written, nothing on flash.

P=${P:-/sys/module/sa_earpods_adc/parameters}
D=${D:-/sys/devices/platform/earpods_adc/earpods_adc}
KMSG=${KMSG:-/dev/kmsg}
SW=$D/earpods_adc_sw
MV=$D/earpods_adc_mv
LOG=${LOG:-/tmp/earpods_sweep.log}
HOLDS=${HOLDS:-"1 2 3 4 5 6 7 8 9"}
DELAYS=${DELAYS:-"20 30 40 50 60 70 80 90 100"}
LDOS=${LDOS:-"0 1"}
ACK2S=${ACK2S:-"-"}
CAPTURE=${CAPTURE:-0}
OFF_MS=400      # supply off between runs
SETTLE_MS=1500  # switch on -> first poll (500 ms) -> ack -> settled
READS=5         # idle readings per run, 200 ms apart
MAX_RUNS=300
LOAD_MV=100     # this far below the no-load level counts as drawing current
PARAMS="sea_apple_handshake sea_apple_ack_hold_ms sea_apple_ack_delay_ms sea_apple_low_ldo sea_apple_max_acks sea_apple_ack2_delay_ms sea_capture_handshake sea_log_buttons"
TAG="earpods_sweep.$$"
RESULTS=/tmp/$TAG.csv

msleep() {
	usleep $(($1 * 1000)) 2>/dev/null || sleep $((($1 + 999) / 1000))
}

say() {
	echo "$*"
	echo "$*" >>"$LOG"
}

die() {
	say "ERROR: $*"
	exit 1
}

# --- checks -----------------------------------------------------------------
[ "$(id -u 2>/dev/null || echo 0)" = "0" ] || die "run as root"
[ -w "$SW" ] || die "$SW missing: sa_earpods_adc not loaded?"
for p in $PARAMS; do
	[ -w "$P/$p" ] || die "$P/$p missing: this needs the new sa_earpods_adc (with sea_capture_handshake)"
done
[ -w "$KMSG" ] || die "$KMSG not writable"
runs=0
for l in $LDOS; do for d in $DELAYS; do for h in $HOLDS; do for a in $ACK2S; do runs=$((runs + 1)); done; done; done; done
[ "$runs" -le "$MAX_RUNS" ] || die "$runs runs, more than $MAX_RUNS; narrow HOLDS/DELAYS/LDOS/ACK2S"

# --- save and restore -------------------------------------------------------
SAVED=""
for p in $PARAMS; do
	SAVED="$SAVED $p=$(cat "$P/$p")"
done
SW_WAS=$(cat "$SW")

restored=0
restore() {
	[ "$restored" = 1 ] && return
	restored=1
	# Off first: the driver sets ALDO4 back to 3.3 V as the bias goes off.
	echo off >"$SW"
	msleep 200
	for kv in $SAVED; do
		echo "${kv#*=}" >"$P/${kv%%=*}"
	done
	case "$SW_WAS" in
	on | 1) echo on >"$SW" ;;
	esac
	aldo=""
	if command -v i2cget >/dev/null 2>&1; then
		aldo=$(i2cget -f -y 0 0x34 0x95 2>/dev/null)
	fi
	say "restored:$SAVED, switch $SW_WAS; ALDO4 register 0x95 = ${aldo:-not read (no i2cget)} (0x1c = 3.3 V)"
	rm -f "$RESULTS"
}
trap 'say "interrupted"; restore; exit 130' INT TERM
trap restore EXIT

# --- one run ----------------------------------------------------------------
# Prints: taken(0/1) after_mV idle_avg idle_min idle_max lowered(0/1) acks_taken
run_one() {
	n=$1 hold=$2 delay=$3 ldo=$4 a2=$5
	echo off >"$SW"
	msleep $OFF_MS
	echo "$hold" >"$P/sea_apple_ack_hold_ms"
	echo "$delay" >"$P/sea_apple_ack_delay_ms"
	echo "$ldo" >"$P/sea_apple_low_ldo"
	if [ "$a2" = "-" ]; then
		echo 1 >"$P/sea_apple_max_acks"
	else
		echo 3 >"$P/sea_apple_max_acks"
		echo "$a2" >"$P/sea_apple_ack2_delay_ms"
	fi
	echo "$TAG run $n" >"$KMSG"
	echo on >"$SW"
	msleep $SETTLE_MS
	sum=0 min=99999 max=0 i=0
	while [ $i -lt $READS ]; do
		v=$(cat "$MV")
		sum=$((sum + v))
		[ "$v" -lt "$min" ] && min=$v
		[ "$v" -gt "$max" ] && max=$v
		i=$((i + 1))
		msleep 200
	done
	avg=$((sum / READS))
	# The kernel's lines since this run's marker.
	klog=$(dmesg | sed -n "/$TAG run $n\$/,\$p")
	ack=$(echo "$klog" | grep 'earpods_adc: apple:' | tail -n 1)
	taken=0
	echo "$ack" | grep -q 'took the ack' && taken=1
	# Whether ALDO4 really is lowered now (low_ldo=1 lowers only for an
	# accepted ack): the no-load level differs with it.
	low=0
	echo "$ack" | grep -q 'lowered until unplug' && low=1
	after=$(echo "$ack" | sed -n 's/.* \([0-9][0-9]*\) mV now.*/\1/p')
	nt=$(echo "$ack" | sed -n 's/.* \([0-9][0-9]*\) taken;.*/\1/p')
	{
		echo "--- run $n: hold $hold ms, delay $delay ms, low_ldo $ldo, ack2 $a2"
		lines=$(echo "$klog" | grep 'earpods_adc: apple:')
		echo "${lines:-  (no handshake line: skipped, no bias, or not an Apple remote?)}" | sed 's/^.*earpods_adc: /  /'
		echo "  idle after the ack: avg $avg mV, min $min, max $max (readings 1.5-2.5 s after switching on)"
		[ "$CAPTURE" = 1 ] && echo "$klog" | grep 'hscap' | sed 's/^.*earpods_adc: /  /'
	} >>"$LOG"
	echo "$taken ${after:-0} $avg $min $max $low ${nt:-0}"
}

# --- the sweep --------------------------------------------------------------
: >"$RESULTS"
{
	echo "=== earpods_sweep $(date 2>/dev/null) ==="
	echo "holds: $HOLDS | delays: $DELAYS | low_ldo: $LDOS | ack2: $ACK2S | capture: $CAPTURE | $runs runs"
	echo "kernel: $(uname -r)"
	echo "before:$SAVED, switch $SW_WAS"
} >>"$LOG"
say "earpods_sweep: $runs runs, about $((runs * (OFF_MS + SETTLE_MS + READS * 200 + 300) / 1000 / 60 + 1)) min; log: $LOG"

echo 1 >"$P/sea_apple_handshake"
echo "$CAPTURE" >"$P/sea_capture_handshake"
echo 0 >"$P/sea_log_buttons"

n=0
for ldo in $LDOS; do
	for delay in $DELAYS; do
		for hold in $HOLDS; do
			for a2 in $ACK2S; do
				n=$((n + 1))
				r=$(run_one $n $hold $delay $ldo $a2)
				set -- $r
				echo "$n $hold $delay $ldo $1 $2 $3 $4 $5 $6 $a2 $7" >>"$RESULTS"
				echo "run $n/$runs: hold $hold delay $delay low_ldo $ldo ack2 $a2 -> taken $1 ($7 acks), after $2 mV, idle $3 mV, ALDO4 lowered $6"
			done
		done
	done
done

# --- the summary ------------------------------------------------------------
# The no-load level per supply actually in force (ALDO4 at 3.3 V, or lowered
# after an accepted ack): the highest idle of a run whose ack was taken (the
# pulldown gone, nothing drawn). A taken run well below the level of its own
# supply has the remote drawing current -- what we are looking for.
{
	echo
	echo "=== summary ==="
	echo "run hold delay low_ldo taken after_mV idle_avg idle_min idle_max lowered ack2 acks_taken"
	cat "$RESULTS"
} >>"$LOG"
taken_at="" more_at=""
while read -r n hold delay l taken after avg min max low a2 nt; do
	[ "$taken" = 1 ] && taken_at="$taken_at $hold/$delay"
	[ "${nt:-0}" -gt 1 ] && more_at="$more_at $hold/$delay/$a2:$nt"
done <"$RESULTS"
say "ack taken (hold/delay ms):${taken_at:- none}"
say "more than one ack taken (hold/delay/ack2 ms:acks):${more_at:- none}"
found=0
for supply in 0 1; do
	ref=0 ok=0
	while read -r n hold delay l taken after avg min max low a2 nt; do
		[ "$low" = "$supply" ] && [ "$taken" = 1 ] || continue
		ok=$((ok + 1))
		[ "$avg" -gt "$ref" ] && ref=$avg
	done <"$RESULTS"
	[ "$ok" -gt 0 ] || continue
	if [ "$supply" = 1 ]; then name="ALDO4 lowered"; else name="ALDO4 at 3.3 V"; fi
	say "$name: $ok runs with the ack taken; no-load level $ref mV"
	while read -r n hold delay l taken after avg min max low a2 nt; do
		if [ "$low" = "$supply" ] && [ "$taken" = 1 ] && [ "$avg" -lt $((ref - LOAD_MV)) ]; then
			say "  DRAWS CURRENT: run $n, hold $hold ms, delay $delay ms, ack2 $a2 ($nt acks): idle $avg mV ($((ref - avg)) mV below)"
			found=1
		fi
	done <"$RESULTS"
done
[ "$found" = 1 ] || say "no run left the remote drawing current"
say "done; log: $LOG"
