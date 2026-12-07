#!/bin/sh
# Wake-ups of the running player, per thread, over N seconds (default 10):
# the voluntary + involuntary context switches each thread made. On the
# device (busybox sh), e.g. over adb shell:
#   sh /tmp/wakeups.sh 30
# Run it once with the screen on and idle, once with the screen off and
# playing, once off and paused, before and after a change.
secs="${1:-10}"
pid="$(pidof sonix_player 2>/dev/null | cut -d' ' -f1)"
[ -n "$pid" ] || { echo "sonix_player is not running" >&2; exit 1; }

snap() {
	for t in /proc/"$pid"/task/*; do
		n="$(cat "$t/comm" 2>/dev/null)"
		v="$(sed -n 's/^voluntary_ctxt_switches:[[:space:]]*//p' "$t/status" 2>/dev/null)"
		i="$(sed -n 's/^nonvoluntary_ctxt_switches:[[:space:]]*//p' "$t/status" 2>/dev/null)"
		echo "${t##*/} $((v + i)) $n"
	done
}

a="$(snap)"
cpu_a="$(awk '{print $14 + $15}' /proc/"$pid"/stat)"
sleep "$secs"
b="$(snap)"
cpu_b="$(awk '{print $14 + $15}' /proc/"$pid"/stat)"

echo "$a" > /tmp/.wk_a
echo "$b" | while read -r tid n name; do
	o="$(awk -v t="$tid" '$1 == t {print $2}' /tmp/.wk_a)"
	[ -n "$o" ] || o=0
	echo "$((n - o)) $tid $name"
done | sort -rn | awk -v s="$secs" '{tot += $1; printf "%8.1f/s  %-6s %s\n", $1 / s, $2, $3} END {printf "%8.1f/s  total\n", tot / s}'
rm -f /tmp/.wk_a
hz="$(getconf CLK_TCK 2>/dev/null || echo 100)"
awk -v d="$((cpu_b - cpu_a))" -v s="$secs" -v hz="$hz" 'BEGIN {printf "CPU: %.1f %% of one core\n", d * 100 / hz / s}'
