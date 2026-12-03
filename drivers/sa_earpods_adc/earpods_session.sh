#!/bin/sh
# earpods_session.sh -- the current round of handshake tests, start to end,
# with nothing to type: puts the new sa_earpods_adc in place if needed, runs
# the planned earpods_sweep.sh steps and writes the short result that is
# needed for the next round to /tmp/earpods_result.txt (the full logs stay
# next to it in /tmp). This, earpods_sweep.sh and the built sa_earpods_adc.ko
# go to /tmp first:
#
#   adb push earpods_session.sh earpods_sweep.sh sa_earpods_adc.ko /tmp/
#   adb shell sh /tmp/earpods_session.sh
#   adb pull /tmp/earpods_result.txt
#
# Before: the Apple headset plugged in, the screen kept on, nothing playing.
# During the run: no button on the headset, no unplugging.
#
# The plan below changes from round to round; the rest stays.
#
# Module swap: when the loaded sa_earpods_adc is not the new one (no
# sea_apple_max_acks parameter), its parameters are read from sysfs, it
# is unloaded and /tmp/sa_earpods_adc.ko is loaded with the same values. If
# that fails the old module is loaded again from where it lives. Until the
# next reboot the new one stays; a reboot brings the system's one back.

P=${P:-/sys/module/sa_earpods_adc/parameters}
D=${D:-/sys/devices/platform/earpods_adc/earpods_adc}
DIR=${DIR:-/tmp}
RESULT=$DIR/earpods_result.txt
BASE_PARAMS="sea_adc_channel sea_sdev_name sea_pwr_name sea_play_pause_min sea_play_pause_max sea_volume_up_min sea_volume_up_max sea_volume_down_min sea_volume_down_max sea_poll_ms sea_play_pause_press_hold_ms sea_play_pause_press_hold_repeat_ms sea_play_pause_release_reset_ms"

# --- the plan of this round -------------------------------------------------
# Round 3: round 2 found the ack taken 76-88 ms after the power-on at every
# hold, and in the recording the remote pulling the line down once more
# ~75 ms after the ack, then drawing nothing. Does it want a second ack
# there? (1) one run with up to 3 acks, recorded; (2) the delay from that
# second chirp to its ack in 2 ms steps, ALDO4 as it is and lowered.
plan() {
	step capture "HOLDS=5 DELAYS=80 LDOS=0 ACK2S=5 CAPTURE=1" \
		"apple:|hscap"
	step ack2 "HOLDS=5 DELAYS=80 LDOS='0 1' ACK2S='- 0 1 3 5 7 9 11 13'" \
		"^--- run|apple: (chirp|ack [2-9]|no further)|^(ack taken|more than|ALDO4|  DRAWS|no run|restored|ERROR|interrupted)"
}

# --- steps ------------------------------------------------------------------
say() {
	echo "$*"
	echo "$*" >>"$RESULT"
}

# step NAME "VARIABLES" "what of its log goes into the result (egrep)"
step() {
	log=$DIR/earpods_$1.log
	rm -f "$log"
	say ""
	say "=== step $1: $2 ==="
	eval "$2 LOG=$log sh $DIR/earpods_sweep.sh"
	if [ -f "$log" ]; then
		grep -E "$3" "$log" | sed 's/^\[[ 0-9.]*\] //' >>"$RESULT"
	else
		say "(no log written)"
	fi
}

# --- the driver -------------------------------------------------------------
ensure_driver() {
	if [ -e "$P/sea_apple_max_acks" ]; then
		say "driver: the new sa_earpods_adc is loaded"
		return 0
	fi
	[ -f "$DIR/sa_earpods_adc.ko" ] || {
		say "ERROR: the new driver is not loaded and $DIR/sa_earpods_adc.ko is missing"
		return 1
	}
	[ -d "$P" ] || {
		say "ERROR: no sa_earpods_adc loaded to take the parameters from"
		return 1
	}
	args=""
	for p in $BASE_PARAMS; do
		[ -r "$P/$p" ] || continue
		v=$(cat "$P/$p")
		case "$v" in "" | "(null)") continue ;; esac
		args="$args $p=$v"
	done
	sw=$(cat "$D/earpods_adc_sw" 2>/dev/null)
	old=$(find / -name sa_earpods_adc.ko ! -path "$DIR/*" 2>/dev/null | head -n 1)
	say "driver: swapping in $DIR/sa_earpods_adc.ko with:$args (switch was ${sw:-?}; system module: ${old:-not found})"
	rmmod sa_earpods_adc || {
		say "ERROR: rmmod failed"
		return 1
	}
	if ! insmod "$DIR/sa_earpods_adc.ko" $args || [ ! -e "$P/sea_apple_max_acks" ]; then
		say "ERROR: the new driver did not load:"
		dmesg | grep earpods_adc | tail -n 5 >>"$RESULT"
		if [ -n "$old" ] && [ ! -d "$P" ]; then
			insmod "$old" $args && say "the system's module is loaded again"
		fi
		return 1
	fi
	case "$sw" in on | 1) echo on >"$D/earpods_adc_sw" ;; esac
	dmesg | grep 'earpods_adc: channel' | tail -n 1 | sed 's/^\[[ 0-9.]*\] //' >>"$RESULT"
	sleep 2
	return 0
}

# --- main -------------------------------------------------------------------
: >"$RESULT"
say "earpods_session $(date 2>/dev/null), kernel $(uname -r)"
[ -f "$DIR/earpods_sweep.sh" ] || {
	say "ERROR: $DIR/earpods_sweep.sh missing"
	exit 1
}
ensure_driver || exit 1
# The switch must be on for the sweep's runs (it puts it back as it was).
sw=$(cat "$D/earpods_adc_sw")
case "$sw" in on | 1) ;; *) echo on >"$D/earpods_adc_sw"; say "switch was off, turned on" ;; esac
plan
say ""
say "session done; result: $RESULT"
