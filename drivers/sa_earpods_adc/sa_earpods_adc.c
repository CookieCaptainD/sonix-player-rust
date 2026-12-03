// SPDX-License-Identifier: GPL-2.0
/*
 * sa_earpods_adc - headset remote buttons on the microphone line, read as a
 * DC voltage by the SoC ADC (HiBy X1600 players).
 *
 * Derived from sa_earpods_adc.c by Mattia D'Oronzo (hiby-custom-kernel,
 * GPL-2.0): same module parameters, sysfs switch and platform device, so it
 * drops in for it. Changes, all opt-in or harmless by default:
 *
 *  - sea_raw_mode=1: the centre button is reported as it happens --
 *    KEY_PLAYPAUSE 1 on the press, 0 on the release -- with no click
 *    counting and no KEY_NEXTSONG / KEY_PREVIOUSSONG / KEY_FASTFORWARD /
 *    KEY_REWIND. User space (the player's input handler) times clicks and
 *    holds itself, without the 500 ms wait for "no further click".
 *    0 (default) keeps the click counting of the original.
 *
 *  - sea_debounce_polls (default 2): a button (and its release) counts only
 *    after that many consecutive polls agree. A pulse shorter than one poll
 *    -- an Apple remote grounds the line for ~4.8 ms during a volume press --
 *    can never register as a button. 1 = the original behaviour.
 *
 *  - sea_apple_handshake=1 (EXPERIMENTAL, default 0): the host half of the
 *    Apple inline remote's power-on handshake, as far as it is known. The
 *    remote powers up from the mic bias, applies a pulldown and sends a short
 *    ~244-280 kHz chirp, then waits for the host to pull the line low (the
 *    "ack"); after it, its volume buttons load the line with ~160 uA (up) and
 *    ~200 uA (down), read like any other button through sea_volume_*: on the
 *    iPod (supply 2.08 V behind a fixed impedance, ~2.4 kOhm by these
 *    numbers) they pull the line to 1.68 V (up) and 1.52 V (down) for as
 *    long as they are held. The ack is made here by switching the existing
 *    mic-bias regulator off for ~8 ms, once, ~70 ms after each power-on of
 *    the bias -- the timing measured on an iPod; it grounds the line
 *    actively, whether switching the bias off is accepted is not known.
 *
 *  - sea_apple_low_ldo=1 (EXPERIMENTAL, default 0, needs sea_apple_handshake):
 *    on the iPod the line drops to 2.08 V right at the end of the ack; the
 *    remote may want that drop. The R1's bias comes from the AXP2101's ALDO4
 *    (3.3 V, divided to ~2.5 V on the line), which the kernel pins to 3.3 V,
 *    so it is lowered by writing the PMIC directly (i2c bus 0, 0x34, register
 *    0x95, 100 mV steps from 500 mV) while the bias is off for the ack, to
 *    sea_apple_low_ldo_mv (2600-3200, default 2800: ~2.1 V on the line).
 *    Only for an Apple remote: the line before the ack must sit in the window
 *    of the remote's pulldown (sea_apple_detect_min_mv..max_mv, default
 *    1600-2100; 1829 measured on an R1), and after the ack the pulldown must
 *    be gone, else 3.3 V is restored at once. Any other headset never sees a
 *    changed voltage, and an Apple one gets 3.3 V back on every unplug, bias
 *    off, switch off and unload.
 *
 *  - sysfs earpods_adc_mv (read-only): the last ADC reading in mV, to find
 *    the windows for sea_volume_* on a given player and remote.
 *    sysfs earpods_adc_handshake (write 1): run the handshake again now.
 *    sysfs earpods_adc_capture (write 1 or ms): read the line back to back
 *    for 3 s and log the short pulses on it.
 *
 *  - sea_capture_handshake=1: record the line from each bias power-on
 *    through the chirp, the ack and 250 ms after it into the log ("hscap").
 *    The handshake is timed in microseconds from the power-on (it was in
 *    10 ms jiffies before, msleep rounding up on top).
 *
 *  - earpods_sweep.sh next to this file: tries the handshake's parameters
 *    one after the other and logs which ones leave the remote drawing
 *    current (the iPod-like state).
 *
 *  - resume no longer restarts polling while the switch is off, and the work
 *    does nothing while switched off or suspended.
 *
 * Hardware safety. This driver never drives the line and generates no
 * signal: it reads the ADC and switches the mic-bias regulator the original
 * driver already switches on every unplug. The only voltage it changes is
 * ALDO4 with sea_apple_low_ldo, and only downwards: it writes register 0x95
 * only after reading it back as exactly 3.3 V (0x1c), writes only the
 * voltage bits, never a value above 0x1c, and nothing else on the PMIC. The
 * handshake's off phase is bounded by constants to at most 30 ms (the
 * remote treats > 100 ms as an unplug) and runs at most once per bias
 * power-on and never more often than once a second. If the line does not
 * fall (a regulator shared with another consumer, or a slow one), nothing
 * else is tried. Every regulator_disable() is paired with exactly one
 * regulator_enable(), so the regulator's use count stays balanced.
 */

#include <linux/delay.h>
#include <linux/device.h>
#include <linux/err.h>
#include <linux/i2c.h>
#include <linux/input.h>
#include <linux/jiffies.h>
#include <linux/kernel.h>
#include <linux/ktime.h>
#include <linux/math64.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/platform_device.h>
#include <linux/pm_wakeup.h>
#include <linux/regulator/consumer.h>
#include <linux/slab.h>
#include <linux/vmalloc.h>
#include <linux/string.h>
#include <linux/sysfs.h>
#include <linux/workqueue.h>

// Exported by soc_adc.ko.
extern void adc_enable(void);
extern void adc_disable(void);
extern int adc_read_channel_voltage(int channel);
// Exported by sa_sound_switch.ko.
extern int get_switch_status(const char *name);

#define EARPODS_SETTLE_POLLS 10
#define EARPODS_START_DELAY 50 /* jiffies, from "on" or resume to the first poll */

/*
 * Hard limits of the handshake, whatever the parameters say. Measured on an
 * iPod shuffle with a genuine remote: power on (2.72 V floating, 2.4 V with
 * the remote's pulldown), the ack ~69 ms later as the line grounded for
 * ~8 ms, then 2.08 V. Without the ack the iPod cuts the supply after
 * ~110 ms. The line is never off longer than FALL + HOLD = 30 ms here,
 * well under the 100 ms the remote takes for an unplug.
 */
#define EARPODS_HS_DELAY_MIN_MS 15	/* the chirp ends ~14.3 ms after power-on */
#define EARPODS_HS_DELAY_MAX_MS 100
#define EARPODS_HS_FALL_MAX_MS 20	/* longest wait for the line to fall */
#define EARPODS_HS_HOLD_MAX_MS 10	/* longest it is held low once it fell */
#define EARPODS_HS_CHECK_MS 20		/* bias back on to the check of the pulldown */
#define EARPODS_HS_MIN_INTERVAL_MS 1000
#define EARPODS_DEBOUNCE_MAX 5

/*
 * ALDO4 of the AXP2101 (R1: mic bias, 3.3 V, the kernel's only allowed
 * value). Voltage register: bits 4:0 = (mV - 500) / 100, bits 7:5 left as
 * they are. Read back as 0x1c on an R1, matching the regulator's 3300000 uV.
 */
#define EARPODS_PMIC_BUS 0
#define EARPODS_PMIC_ADDR 0x34
#define EARPODS_ALDO4_REG 0x95
#define EARPODS_ALDO_MASK 0x1f
#define EARPODS_ALDO_NORMAL 0x1c	/* 3.3 V */
#define EARPODS_LOW_MV_MIN 2600
#define EARPODS_LOW_MV_MAX 3200
#define EARPODS_ALDO_CODE(mv) (((mv) - 500) / 100)

enum earpods_state {
	EARPODS_SETTLING = 1, /* just plugged in */
	EARPODS_READY = 2,
};

struct earpods_adc_platform_data {
	int adc_channel;
	char *sdev_name;
	char *pwr_name;
	int play_pause_min;
	int play_pause_max;
	int volume_up_min;
	int volume_up_max;
	int volume_down_min;
	int volume_down_max;
	int poll_ms;
	int press_hold_ms;
	int press_hold_repeat_ms;
	int release_reset_ms;
	/* new */
	int raw_mode;
	int debounce_polls;
	int apple_handshake;
	int apple_ack_delay_ms;
	int apple_ack_mv;
	int apple_ack_timeout_ms;
	int apple_ack_hold_ms;
	int apple_max_acks;
	int apple_ack2_delay_ms;
	int apple_low_ldo;
	int apple_low_ldo_mv;
	int apple_detect_min_mv;
	int apple_detect_max_mv;
	int log_buttons;
	int capture_handshake;
	int debug;
};

static struct earpods_adc_platform_data earpods_adc_pdata = {
	.adc_channel = -1,
	.play_pause_min = -1,
	.play_pause_max = -1,
	.volume_up_min = -1,
	.volume_up_max = -1,
	.volume_down_min = -1,
	.volume_down_max = -1,
	.poll_ms = 10,
	.press_hold_ms = 500,
	.press_hold_repeat_ms = 200,
	.release_reset_ms = 500,
	.raw_mode = 0,
	.debounce_polls = 2,
	.apple_handshake = 0,
	.apple_ack_delay_ms = 70,
	.apple_ack_mv = 1000,
	.apple_ack_timeout_ms = 10,
	.apple_ack_hold_ms = 8,
	.apple_max_acks = 1,
	.apple_ack2_delay_ms = 5,
	.apple_low_ldo = 0,
	.apple_low_ldo_mv = 2800,
	.apple_detect_min_mv = 1600,
	.apple_detect_max_mv = 2100,
	.log_buttons = 1,
	.capture_handshake = 0,
	.debug = 0,
};

module_param_named(sea_adc_channel, earpods_adc_pdata.adc_channel, int, 0644);
module_param_named(sea_sdev_name, earpods_adc_pdata.sdev_name, charp, 0644);
module_param_named(sea_pwr_name, earpods_adc_pdata.pwr_name, charp, 0644);
module_param_named(sea_play_pause_min, earpods_adc_pdata.play_pause_min, int, 0644);
module_param_named(sea_play_pause_max, earpods_adc_pdata.play_pause_max, int, 0644);
module_param_named(sea_volume_up_min, earpods_adc_pdata.volume_up_min, int, 0644);
module_param_named(sea_volume_up_max, earpods_adc_pdata.volume_up_max, int, 0644);
module_param_named(sea_volume_down_min, earpods_adc_pdata.volume_down_min, int, 0644);
module_param_named(sea_volume_down_max, earpods_adc_pdata.volume_down_max, int, 0644);
module_param_named(sea_poll_ms, earpods_adc_pdata.poll_ms, int, 0644);
module_param_named(sea_play_pause_press_hold_ms, earpods_adc_pdata.press_hold_ms, int, 0644);
module_param_named(sea_play_pause_press_hold_repeat_ms, earpods_adc_pdata.press_hold_repeat_ms, int, 0644);
module_param_named(sea_play_pause_release_reset_ms, earpods_adc_pdata.release_reset_ms, int, 0644);
module_param_named(sea_raw_mode, earpods_adc_pdata.raw_mode, int, 0644);
MODULE_PARM_DESC(sea_raw_mode, "1: centre button as KEY_PLAYPAUSE press/release, no click counting (set at load)");
module_param_named(sea_debounce_polls, earpods_adc_pdata.debounce_polls, int, 0644);
MODULE_PARM_DESC(sea_debounce_polls, "consecutive polls a button must be seen (1-5, default 2)");
module_param_named(sea_apple_handshake, earpods_adc_pdata.apple_handshake, int, 0644);
MODULE_PARM_DESC(sea_apple_handshake, "EXPERIMENTAL: ack an Apple remote by a short mic-bias off after power-on");
module_param_named(sea_apple_ack_delay_ms, earpods_adc_pdata.apple_ack_delay_ms, int, 0644);
MODULE_PARM_DESC(sea_apple_ack_delay_ms, "bias power-on to ack (15-100, default 70 as measured on an iPod)");
module_param_named(sea_apple_ack_mv, earpods_adc_pdata.apple_ack_mv, int, 0644);
MODULE_PARM_DESC(sea_apple_ack_mv, "the line counts as low below this (default 1000)");
module_param_named(sea_apple_ack_timeout_ms, earpods_adc_pdata.apple_ack_timeout_ms, int, 0644);
MODULE_PARM_DESC(sea_apple_ack_timeout_ms, "longest wait for the line to fall (1-20, default 10)");
module_param_named(sea_apple_ack_hold_ms, earpods_adc_pdata.apple_ack_hold_ms, int, 0644);
MODULE_PARM_DESC(sea_apple_ack_hold_ms, "how long it stays low once it fell (1-10, default 8 as measured)");
module_param_named(sea_apple_max_acks, earpods_adc_pdata.apple_max_acks, int, 0644);
MODULE_PARM_DESC(sea_apple_max_acks, "EXPERIMENTAL: ack further chirps after a taken ack too, up to this many acks (1-4, default 1)");
module_param_named(sea_apple_ack2_delay_ms, earpods_adc_pdata.apple_ack2_delay_ms, int, 0644);
MODULE_PARM_DESC(sea_apple_ack2_delay_ms, "a further chirp's onset to its ack (0-30, default 5)");
module_param_named(sea_apple_low_ldo, earpods_adc_pdata.apple_low_ldo, int, 0644);
MODULE_PARM_DESC(sea_apple_low_ldo, "EXPERIMENTAL: lower ALDO4 during the ack, Apple remotes only (needs sea_apple_handshake)");
module_param_named(sea_apple_low_ldo_mv, earpods_adc_pdata.apple_low_ldo_mv, int, 0644);
MODULE_PARM_DESC(sea_apple_low_ldo_mv, "ALDO4 after the ack (2600-3200, default 2800; line ~0.76 of it)");
module_param_named(sea_apple_detect_min_mv, earpods_adc_pdata.apple_detect_min_mv, int, 0644);
MODULE_PARM_DESC(sea_apple_detect_min_mv, "line before the ack counts as an Apple remote's pulldown from (default 1600)");
module_param_named(sea_apple_detect_max_mv, earpods_adc_pdata.apple_detect_max_mv, int, 0644);
MODULE_PARM_DESC(sea_apple_detect_max_mv, "... up to (default 2100)");
module_param_named(sea_log_buttons, earpods_adc_pdata.log_buttons, int, 0644);
MODULE_PARM_DESC(sea_log_buttons, "1 (default): log each press/release (PLAY, VOL+, VOL-, or an unknown drop of the line) with its mV");
module_param_named(sea_capture_handshake, earpods_adc_pdata.capture_handshake, int, 0644);
MODULE_PARM_DESC(sea_capture_handshake, "1: record the line from the bias power-on through the ack and 250 ms after, into the log");
module_param_named(sea_debug, earpods_adc_pdata.debug, int, 0644);
MODULE_PARM_DESC(sea_debug, "1: log ADC readings that change by more than 30 mV");

struct earpods_key {
	int hold_polls;   /* centre button: polls until a long press */
	int repeat_polls; /* polls between long-press repeats */
	int reset_polls;  /* polls of silence that end the clicks */
	int min;
	int max;
	int last;  /* reported as pressed */
	int code;  /* volume: the key; centre: the long press being reported */
	int presses;
	int releases;
	int held;  /* polls held */
	int repeat;
	int idle;  /* polls since the last release */
	bool holding;
	void (*process)(struct earpods_key *key, struct input_dev *input, int pressed);
};

struct earpods_adc {
	int channel;
	int poll_ms;
	int state;
	int settle; /* polls left to ignore the centre button */
	bool reg_on;
	struct regulator *reg;
	bool suspended;
	struct input_dev *input;
	struct delayed_work work;
	struct mutex lock;
	int nkeys;
	struct earpods_key keys[3];
	/* debounce */
	int cand;       /* window seen at the last poll, -1: none */
	int cand_polls; /* for how many polls in a row */
	int active;     /* the debounced one */
	/* button log */
	int logged_active; /* last logged window, -1: none */
	int idle_mv;       /* the line with nothing pressed (smoothed), 0: not yet known */
	int unknown_polls; /* polls in a row well below idle_mv in no window */
	int unknown_min;   /* lowest mV of the unknown press being logged */
	bool unknown;
	/* handshake */
	bool hs_pending;
	bool hs_ran;
	ktime_t powered_kt; /* the last bias power-on */
	unsigned long hs_last;
	bool ldo_low; /* ALDO4 lowered by us, to be restored */
	int last_mv;
	int logged_mv;
};

static int gi_earpods_adc_sw;

static int clampi(int v, int lo, int hi)
{
	return v < lo ? lo : v > hi ? hi : v;
}

/* A time in polls, rounded to the nearest. */
static int earpods_polls(int ms, int poll_ms)
{
	return (poll_ms / 2 + ms) / poll_ms;
}

static void earpods_report(struct input_dev *input, int code, int value)
{
	input_report_key(input, code, value);
	input_sync(input);
}

static void earpods_click(struct input_dev *input, int code)
{
	earpods_report(input, code, 1);
	earpods_report(input, code, 0);
}

/* ------------------------------------------------------------------------ */
/* the buttons                                                               */
/* ------------------------------------------------------------------------ */

static void earpods_play_pause_key_process(struct earpods_key *k, struct input_dev *input, int pressed)
{
	if (earpods_adc_pdata.raw_mode) {
		if (pressed != k->last)
			earpods_report(input, KEY_PLAYPAUSE, pressed);
		k->last = pressed;
		return;
	}

	if (pressed) {
		if (!k->last) {
			k->presses++;
			k->held = 0;
		}
		k->held++;
		k->idle = 0;
		if (k->holding) {
			if (k->code && ++k->repeat >= k->repeat_polls) {
				k->repeat = 0;
				earpods_report(input, k->code, 1);
			}
		} else if (k->held >= k->hold_polls) {
			/* Held from the first press, or after one click; a hold
			 * after more clicks means nothing. */
			k->holding = true;
			k->repeat = 0;
			k->code = k->presses == 1 ? KEY_FASTFORWARD : k->presses == 2 ? KEY_REWIND : 0;
			if (k->code)
				earpods_report(input, k->code, 1);
		}
	} else if (k->last) {
		if (k->holding) {
			if (k->code)
				earpods_report(input, k->code, 0);
			k->holding = false;
			k->code = 0;
			k->presses = 0;
			k->releases = 0;
		} else {
			k->releases++;
		}
		k->idle = 0;
	} else if (k->releases && ++k->idle >= k->reset_polls) {
		earpods_click(input, k->releases == 1 ? KEY_PLAYPAUSE : k->releases == 2 ? KEY_NEXTSONG : KEY_PREVIOUSSONG);
		k->presses = 0;
		k->releases = 0;
		k->idle = 0;
	}
	k->last = pressed;
}

static void earpods_volume_key_process(struct earpods_key *k, struct input_dev *input, int pressed)
{
	if (pressed != k->last)
		earpods_report(input, k->code, pressed);
	k->last = pressed;
}

/* Everything let go, clicks dropped: unplugged, switched off, removed. */
static void earpods_release_all(struct earpods_adc *ea)
{
	int i;

	for (i = 0; i < ea->nkeys; i++) {
		struct earpods_key *k = &ea->keys[i];

		if (i == 0) {
			if (k->holding && k->code)
				earpods_report(ea->input, k->code, 0);
			else if (earpods_adc_pdata.raw_mode && k->last)
				earpods_report(ea->input, KEY_PLAYPAUSE, 0);
		} else if (k->last) {
			earpods_report(ea->input, k->code, 0);
		}
		k->last = 0;
		k->presses = 0;
		k->releases = 0;
		k->held = 0;
		k->idle = 0;
		k->holding = false;
		if (i == 0)
			k->code = 0;
	}
	ea->cand = -1;
	ea->cand_polls = 0;
	ea->active = -1;
	ea->logged_active = -1;
	ea->idle_mv = 0;
	ea->unknown_polls = 0;
	ea->unknown = false;
}

static int earpods_window(struct earpods_adc *ea, int mv)
{
	int i;

	for (i = 0; i < ea->nkeys; i++)
		if (ea->keys[i].min >= 0 && mv >= ea->keys[i].min && mv < ea->keys[i].max)
			return i;
	return -1;
}

#define EARPODS_UNKNOWN_DROP_MV 150

/*
 * The button log (sea_log_buttons): every debounced press and release of a
 * known window, and a drop of the line by more than 150 mV below its idle
 * level that matches no window -- e.g. a volume button before sea_volume_*
 * are set -- with its lowest reading, to set those windows from.
 */
static void earpods_log_button(struct earpods_adc *ea, int idx, int mv, int debounce)
{
	static const char *const names[] = { "PLAY (centre)", "VOL+", "VOL-" };

	if (!earpods_adc_pdata.log_buttons)
		return;

	if (ea->active != ea->logged_active) {
		if (ea->active >= 0)
			pr_info("earpods_adc: button %s pressed (%d mV, idle %d mV)\n",
				names[ea->active], mv, ea->idle_mv);
		else
			pr_info("earpods_adc: button %s released (%d mV)\n", names[ea->logged_active], mv);
		ea->logged_active = ea->active;
	}

	if (idx >= 0 || ea->active >= 0) {
		ea->unknown_polls = 0;
		return;
	}
	if (ea->idle_mv && mv < ea->idle_mv - EARPODS_UNKNOWN_DROP_MV) {
		if (ea->unknown) {
			if (mv < ea->unknown_min)
				ea->unknown_min = mv;
		} else if (++ea->unknown_polls >= debounce) {
			ea->unknown = true;
			ea->unknown_min = mv;
			pr_info("earpods_adc: button UNKNOWN pressed (%d mV, idle %d mV): in no sea_*_min/max window\n",
				mv, ea->idle_mv);
		}
		return;
	}
	if (ea->unknown)
		pr_info("earpods_adc: button UNKNOWN released (lowest %d mV, idle %d mV)\n",
			ea->unknown_min, ea->idle_mv);
	ea->unknown = false;
	ea->unknown_polls = 0;
	/* Follows slow changes (a lowered ALDO4) without jumping on noise. */
	ea->idle_mv = ea->idle_mv ? (3 * ea->idle_mv + mv) / 4 : mv;
}

static void earpods_scan(struct earpods_adc *ea, int mv)
{
	int debounce = clampi(earpods_adc_pdata.debounce_polls, 1, EARPODS_DEBOUNCE_MAX);
	int idx = earpods_window(ea, mv);
	int i;

	if (idx == ea->cand) {
		if (ea->cand_polls < debounce)
			ea->cand_polls++;
	} else {
		ea->cand = idx;
		ea->cand_polls = 1;
	}
	if (ea->cand_polls >= debounce)
		ea->active = ea->cand;
	for (i = 0; i < ea->nkeys; i++)
		ea->keys[i].process(&ea->keys[i], ea->input, ea->active == i);
	earpods_log_button(ea, idx, mv, debounce);
}

/* ------------------------------------------------------------------------ */
/* mic bias and the Apple handshake                                          */
/* ------------------------------------------------------------------------ */

/* One register of the PMIC, past the axp20x driver (its regmap does not
 * know; only the voltage bits of ALDO4 are touched, which nothing else in
 * the kernel writes while the regulator is pinned to 3.3 V). */
static int earpods_pmic_read(u8 reg)
{
	struct i2c_adapter *adap = i2c_get_adapter(EARPODS_PMIC_BUS);
	union i2c_smbus_data d;
	int ret;

	if (!adap)
		return -ENODEV;
	ret = i2c_smbus_xfer(adap, EARPODS_PMIC_ADDR, 0, I2C_SMBUS_READ, reg, I2C_SMBUS_BYTE_DATA, &d);
	i2c_put_adapter(adap);
	return ret < 0 ? ret : d.byte;
}

static int earpods_pmic_write(u8 reg, u8 val)
{
	struct i2c_adapter *adap = i2c_get_adapter(EARPODS_PMIC_BUS);
	union i2c_smbus_data d;
	int ret;

	if (!adap)
		return -ENODEV;
	d.byte = val;
	ret = i2c_smbus_xfer(adap, EARPODS_PMIC_ADDR, 0, I2C_SMBUS_WRITE, reg, I2C_SMBUS_BYTE_DATA, &d);
	i2c_put_adapter(adap);
	return ret;
}

/* ALDO4 from 3.3 V down to sea_apple_low_ldo_mv. Only from exactly 3.3 V,
 * only downwards; anything unexpected leaves it alone. */
static bool earpods_ldo_lower(struct earpods_adc *ea)
{
	int code = EARPODS_ALDO_CODE(clampi(earpods_adc_pdata.apple_low_ldo_mv,
					    EARPODS_LOW_MV_MIN, EARPODS_LOW_MV_MAX));
	int v = earpods_pmic_read(EARPODS_ALDO4_REG);

	if (v < 0) {
		pr_warn("earpods_adc: apple: ALDO4 unreadable (%d); voltage left alone\n", v);
		return false;
	}
	if ((v & EARPODS_ALDO_MASK) != EARPODS_ALDO_NORMAL) {
		pr_warn("earpods_adc: apple: ALDO4 reads 0x%02x, not 3.3 V; voltage left alone\n", v);
		return false;
	}
	if (code >= EARPODS_ALDO_NORMAL)
		return false;
	if (earpods_pmic_write(EARPODS_ALDO4_REG, (v & ~EARPODS_ALDO_MASK) | code)) {
		pr_warn("earpods_adc: apple: ALDO4 write failed; voltage left alone\n");
		return false;
	}
	ea->ldo_low = true;
	return true;
}

/* Back to 3.3 V if we lowered it; kept pending (and retried at the next
 * bias off) if the bus fails. */
static void earpods_ldo_restore(struct earpods_adc *ea)
{
	int v;

	if (!ea->ldo_low)
		return;
	v = earpods_pmic_read(EARPODS_ALDO4_REG);
	if (v < 0 || earpods_pmic_write(EARPODS_ALDO4_REG, (v & ~EARPODS_ALDO_MASK) | EARPODS_ALDO_NORMAL)) {
		pr_err("earpods_adc: apple: ALDO4 could not be set back to 3.3 V (a reboot does)\n");
		return;
	}
	ea->ldo_low = false;
}

static void earpods_mic_power(struct earpods_adc *ea, bool on)
{
	if (!ea->reg || ea->reg_on == on)
		return;
	if (on) {
		if (regulator_enable(ea->reg)) {
			pr_warn("earpods_adc: mic bias will not switch on\n");
			return;
		}
		ea->reg_on = true;
		ea->powered_kt = ktime_get();
		ea->hs_pending = true;
	} else {
		/* The next power-on (and its handshake) starts from 3.3 V. */
		earpods_ldo_restore(ea);
		regulator_disable(ea->reg);
		ea->reg_on = false;
		ea->hs_pending = false;
	}
}

/*
 * The handshake's own recording (sea_capture_handshake): the line from the
 * bias power-on through the chirp, the ack and EARPODS_HSCAP_POST_MS after
 * it, every reading with its time since the power-on.
 */
#define EARPODS_HSCAP_N 2048
#define EARPODS_HSCAP_POST_MS 250
#define EARPODS_HS_STEP_US 250		/* between readings while waiting */
#define EARPODS_HSCAP_DEV_MV 25		/* a move the dump shows */

struct earpods_hscap {
	short *mv;
	u32 *t;
	int n;
};

/* Microseconds since the bias was switched on. */
static s64 earpods_since_power(struct earpods_adc *ea)
{
	return ktime_to_us(ktime_sub(ktime_get(), ea->powered_kt));
}

static int earpods_hs_read(struct earpods_adc *ea, struct earpods_hscap *c)
{
	int mv = adc_read_channel_voltage(ea->channel);

	if (c && c->n < EARPODS_HSCAP_N) {
		c->mv[c->n] = mv < 0 ? -1 : mv;
		c->t[c->n] = (u32)earpods_since_power(ea);
		c->n++;
	}
	return mv;
}

/* Until `until_us` after the power-on, to the tens of microseconds (msleep
 * would round up to whole jiffies, 10 ms here); recording meanwhile. */
static void earpods_hs_wait(struct earpods_adc *ea, struct earpods_hscap *c, s64 until_us)
{
	s64 left;

	while ((left = until_us - earpods_since_power(ea)) > 0) {
		if (c) {
			earpods_hs_read(ea, c);
			left = min_t(s64, left, EARPODS_HS_STEP_US);
		} else {
			left = min_t(s64, left, 5000);
		}
		usleep_range((unsigned long)left, (unsigned long)left + 50);
	}
}

/* The recording into the log: a reading wherever the line moved by more
 * than EARPODS_CAPTURE_DEV_MV, else one every 10 ms; "ms:mV", 8 a line. */
static void earpods_hs_dump(struct earpods_hscap *c, s64 off_us, s64 fell_us, s64 on_us)
{
	char line[8 * 16 + 1];
	int i, k = 0, len = 0, last = 0;
	u32 last_t = 0;

	pr_info("earpods_adc: hscap: %d readings; bias off at %lld us, line low at %lld us, bias on at %lld us after the power-on (0: did not happen)\n",
		c->n, off_us, fell_us, on_us);
	for (i = 0; i < c->n; i++) {
		int v = c->mv[i];

		if (i && i != c->n - 1 && abs(v - last) <= EARPODS_HSCAP_DEV_MV && c->t[i] - last_t < 10000)
			continue;
		len += scnprintf(line + len, sizeof(line) - len, " %u.%u:%d", c->t[i] / 1000, (c->t[i] % 1000) / 100, v);
		last = v;
		last_t = c->t[i];
		if (++k == 8) {
			pr_info("earpods_adc: hscap:%s\n", line);
			k = 0;
			len = 0;
		}
	}
	if (k)
		pr_info("earpods_adc: hscap:%s\n", line);
}

/*
 * A recording on an R1 (round 2): the remote pulls the line down ~75 ms
 * after the bias power-on (its chirp), takes an ack 1-13 ms after that, and
 * ~75 ms after the ack pulls it down once more -- then draws nothing any
 * more. Maybe it waits for a second ack there: with sea_apple_max_acks > 1,
 * after each taken ack the line is watched for EARPODS_HS_WATCH_MS; a fall
 * by more than EARPODS_HS_ONSET_MV below its level after the ack is taken
 * for the next chirp, and acked sea_apple_ack2_delay_ms after its onset.
 */
#define EARPODS_HS_ACKS_MAX 4
#define EARPODS_HS_WATCH_MS 250
#define EARPODS_HS_ONSET_MV 150
#define EARPODS_HS_ACK2_MAX_MS 30

struct earpods_ack {
	s64 off_us, fell_us, on_us;
	int before, low_mv;
	bool fell, apple_like;
};

/*
 * One ack: the bias off until the line is low, held, the bias on again.
 * `lower`: ALDO4 may be lowered meanwhile, if the line before it is in the
 * window of the remote's pulldown. False when the bias would not switch:
 * nothing more is tried then.
 */
static bool earpods_hs_ack(struct earpods_adc *ea, struct earpods_hscap *c, int fall_max, int hold,
			   bool lower, bool *lowered, struct earpods_ack *a)
{
	const struct earpods_adc_platform_data *pd = &earpods_adc_pdata;
	int mv = -1;

	a->fell = false;
	a->fell_us = 0;
	a->on_us = 0;
	a->before = earpods_hs_read(ea, c);
	/* The remote's 17.2 kOhm pulldown puts the line in a narrow window
	 * (1829 mV on an R1); a plain headset's mic sits elsewhere. Only
	 * then is the supply ever lowered. */
	a->apple_like = lower && a->before >= pd->apple_detect_min_mv && a->before <= pd->apple_detect_max_mv;
	a->off_us = earpods_since_power(ea);
	if (regulator_disable(ea->reg)) {
		pr_warn("earpods_adc: apple: mic bias will not switch off; no ack\n");
		return false;
	}
	while (earpods_since_power(ea) - a->off_us < (s64)fall_max * 1000) {
		usleep_range(EARPODS_HS_STEP_US, EARPODS_HS_STEP_US + 50);
		mv = earpods_hs_read(ea, c);
		if (mv >= 0 && mv < pd->apple_ack_mv) {
			a->fell = true;
			break;
		}
	}
	a->low_mv = mv;
	if (a->fell) {
		a->fell_us = earpods_since_power(ea);
		/* While the line is low: the bias comes back at the lower
		 * voltage, as the iPod's line goes to 2.08 V at the ack's end. */
		if (a->apple_like && !*lowered)
			*lowered = earpods_ldo_lower(ea);
		earpods_hs_wait(ea, c, a->fell_us + (s64)hold * 1000);
	}
	a->on_us = earpods_since_power(ea);
	if (regulator_enable(ea->reg)) {
		/* Leave it off rather than toggling again; the next poll
		 * tries to switch it on like after an unplug. */
		ea->reg_on = false;
		earpods_ldo_restore(ea);
		pr_err("earpods_adc: apple: mic bias will not switch back on\n");
		return false;
	}
	return true;
}

/*
 * The host's ack: once the remote's chirp is over, the line is pulled low by
 * taking the bias away for a few milliseconds, then the bias comes back;
 * with sea_apple_max_acks > 1 again for each further chirp. Timed in
 * microseconds from the bias power-on. Called from the work with the lock
 * held and the bias on.
 */
static void earpods_apple_handshake(struct earpods_adc *ea)
{
	const struct earpods_adc_platform_data *pd = &earpods_adc_pdata;
	int delay = clampi(pd->apple_ack_delay_ms, EARPODS_HS_DELAY_MIN_MS, EARPODS_HS_DELAY_MAX_MS);
	int fall_max = clampi(pd->apple_ack_timeout_ms, 1, EARPODS_HS_FALL_MAX_MS);
	int hold = clampi(pd->apple_ack_hold_ms, 1, EARPODS_HS_HOLD_MAX_MS);
	int acks = clampi(pd->apple_max_acks, 1, EARPODS_HS_ACKS_MAX);
	int ack2 = clampi(pd->apple_ack2_delay_ms, 0, EARPODS_HS_ACK2_MAX_MS);
	struct earpods_hscap cap = { NULL, NULL, 0 }, *c = NULL;
	struct earpods_ack a, first;
	int k, sent = 0, taken_n = 0, after = 0;
	bool lowered = false, taken = false;

	memset(&a, 0, sizeof(a));
	memset(&first, 0, sizeof(first));
	ea->hs_pending = false;
	if (!pd->apple_handshake || !ea->reg || !ea->reg_on)
		return;
	if (ea->hs_ran && time_before(jiffies, ea->hs_last + msecs_to_jiffies(EARPODS_HS_MIN_INTERVAL_MS))) {
		pr_info("earpods_adc: apple: handshake skipped, the last one was under a second ago\n");
		return;
	}
	ea->hs_ran = true;
	ea->hs_last = jiffies;
	if (pd->capture_handshake) {
		cap.mv = vmalloc(EARPODS_HSCAP_N * sizeof(*cap.mv));
		cap.t = vmalloc(EARPODS_HSCAP_N * sizeof(*cap.t));
		if (cap.mv && cap.t)
			c = &cap;
		else
			pr_warn("earpods_adc: apple: no memory for the handshake recording\n");
	}

	/* Not inside the chirp; the iPod acks ~69 ms after power-on (and gives
	 * up at ~110 ms), so that is the default. */
	earpods_hs_wait(ea, c, (s64)delay * 1000);
	for (k = 1; k <= acks; k++) {
		bool was_lowered = lowered;
		int ref;

		if (k > 1) {
			/* A further chirp: the line falling well below where the
			 * last ack left it. */
			s64 until = a.on_us + (s64)EARPODS_HS_WATCH_MS * 1000, onset = 0;
			int mv = 0;

			while (earpods_since_power(ea) < until) {
				mv = earpods_hs_read(ea, c);
				if (mv >= 0 && mv < after - EARPODS_HS_ONSET_MV) {
					onset = earpods_since_power(ea);
					break;
				}
				usleep_range(EARPODS_HS_STEP_US, EARPODS_HS_STEP_US + 50);
			}
			if (!onset) {
				pr_info("earpods_adc: apple: no further chirp within %d ms of ack %d\n",
					EARPODS_HS_WATCH_MS, k - 1);
				break;
			}
			pr_info("earpods_adc: apple: chirp %d: the line fell to %d mV at %lld us after power-on (%lld us after ack %d); ack %d follows %d ms after it\n",
				k, mv, onset, onset - a.on_us, k - 1, k, ack2);
			earpods_hs_wait(ea, c, onset + (s64)ack2 * 1000);
		}
		if (!earpods_hs_ack(ea, c, fall_max, hold, k == 1 && pd->apple_low_ldo, &lowered, &a))
			break;
		sent++;
		if (k == 1)
			first = a;
		if (!a.fell) {
			pr_info("earpods_adc: apple: ack %d: the line stayed at %d mV for %d ms (shared or slow regulator?)\n",
				k, a.low_mv, fall_max);
			break;
		}
		/* An accepted ack takes the remote's pulldown away: the line
		 * settles higher than before the ack (on the iPod 2.4 V before,
		 * the full supply after). Where this ack lowered ALDO4 the line
		 * scales with it: "before" is compared as it would read there
		 * (1778 mV at 3.3 V -> ~1510 mV at 2.8 V with the pulldown,
		 * ~2000 mV without). */
		earpods_hs_wait(ea, c, a.on_us + EARPODS_HS_CHECK_MS * 1000);
		after = earpods_hs_read(ea, c);
		ref = a.before;
		if (lowered && !was_lowered)
			ref = a.before * (EARPODS_ALDO_CODE(clampi(pd->apple_low_ldo_mv, EARPODS_LOW_MV_MIN,
								   EARPODS_LOW_MV_MAX)) * 100 + 500) / 3300;
		taken = after > ref + 100;
		if (taken)
			taken_n++;
		pr_info("earpods_adc: apple: ack %d at %lld us after power-on (line %d mV before, below %d mV after %lld us, off %lld us in all); %d mV 20 ms later (%d with the pulldown): %s\n",
			k, a.off_us, a.before, pd->apple_ack_mv, a.fell_us - a.off_us, a.on_us - a.off_us, after, ref,
			taken ? "pulldown gone" : "pulldown still there");
		if (!taken)
			break;
	}
	/* The first ack decides; a later one not taken is only logged. */
	taken = taken_n > 0;
	if (ea->ldo_low && !taken)
		earpods_ldo_restore(ea);
	/* The last line of a handshake, the one earpods_sweep.sh reads. */
	pr_info("earpods_adc: apple: handshake: %d ack(s) sent, %d taken; %d mV now: %s; ALDO4 %s\n",
		sent, taken_n, after,
		taken ? "the remote took the ack" : "not taken (or no Apple remote)",
		!pd->apple_low_ldo ? "unchanged (sea_apple_low_ldo=0)" :
		!first.apple_like ? "unchanged (line before the ack outside sea_apple_detect_*: no Apple remote)" :
		!lowered ? "unchanged (see above)" :
		ea->ldo_low ? "lowered until unplug" : "lowered and set back to 3.3 V");
	if (c) {
		earpods_hs_wait(ea, c, (a.on_us ? a.on_us : earpods_since_power(ea)) + EARPODS_HSCAP_POST_MS * 1000);
		earpods_hs_dump(c, first.off_us, first.fell_us, first.on_us);
	}
	vfree(cap.mv);
	vfree(cap.t);
	/* What the bias switching did to the line is not a button. */
	ea->settle = EARPODS_SETTLE_POLLS;
	ea->state = EARPODS_SETTLING;
	earpods_release_all(ea);
}

/* ------------------------------------------------------------------------ */
/* polling                                                                   */
/* ------------------------------------------------------------------------ */

static void earpods_unplugged(struct earpods_adc *ea)
{
	earpods_release_all(ea);
	earpods_mic_power(ea, false);
	ea->settle = EARPODS_SETTLE_POLLS;
	ea->state = EARPODS_SETTLING;
}

static void earpods_log_mv(struct earpods_adc *ea, int mv)
{
	if (!earpods_adc_pdata.debug || abs(mv - ea->logged_mv) <= 30)
		return;
	ea->logged_mv = mv;
	pr_info("earpods_adc: %d mV\n", mv);
}

static void earpods_adc_work(struct work_struct *work)
{
	struct earpods_adc *ea = container_of(to_delayed_work(work), struct earpods_adc, work);
	const char *sdev = earpods_adc_pdata.sdev_name;
	int mv;

	mutex_lock(&ea->lock);
	if (!gi_earpods_adc_sw || ea->suspended)
		goto out;

	if (sdev && strcmp(sdev, "-1") && !get_switch_status(sdev)) {
		earpods_unplugged(ea);
		goto next;
	}
	earpods_mic_power(ea, true);
	if (ea->hs_pending)
		earpods_apple_handshake(ea);

	mv = adc_read_channel_voltage(ea->channel);
	if (mv < 0)
		goto next;
	ea->last_mv = mv;
	earpods_log_mv(ea, mv);

	if (ea->settle) {
		if (mv >= ea->keys[0].min && mv < ea->keys[0].max) {
			ea->settle--;
			ea->state = EARPODS_SETTLING;
		} else {
			ea->settle = 0;
			ea->state = EARPODS_READY;
		}
		goto next;
	}
	if (ea->state == EARPODS_READY)
		earpods_scan(ea, mv);
next:
	queue_delayed_work(system_wq, &ea->work, msecs_to_jiffies(ea->poll_ms));
out:
	mutex_unlock(&ea->lock);
}

/* ------------------------------------------------------------------------ */
/* sysfs                                                                     */
/* ------------------------------------------------------------------------ */

static ssize_t get_earpods_adc_sw(struct device *dev, struct device_attribute *attr, char *buf)
{
	return sprintf(buf, "%s\n", gi_earpods_adc_sw ? "on" : "off");
}

static ssize_t set_earpods_adc_sw(struct device *dev, struct device_attribute *attr, const char *buf, size_t count)
{
	struct earpods_adc *ea = dev_get_drvdata(dev);

	if (!strncmp(buf, "on", 2)) {
		if (!gi_earpods_adc_sw) {
			gi_earpods_adc_sw = 1;
			queue_delayed_work(system_wq, &ea->work, EARPODS_START_DELAY);
		}
		return count;
	}
	gi_earpods_adc_sw = 0;
	/* Outside the lock: the work takes it. */
	cancel_delayed_work_sync(&ea->work);
	mutex_lock(&ea->lock);
	earpods_release_all(ea);
	earpods_mic_power(ea, false);
	ea->settle = EARPODS_SETTLE_POLLS;
	ea->state = EARPODS_SETTLING;
	mutex_unlock(&ea->lock);
	return count;
}

static ssize_t get_earpods_adc_mv(struct device *dev, struct device_attribute *attr, char *buf)
{
	struct earpods_adc *ea = dev_get_drvdata(dev);

	return sprintf(buf, "%d\n", ea->last_mv);
}

static ssize_t set_earpods_adc_handshake(struct device *dev, struct device_attribute *attr, const char *buf, size_t count)
{
	struct earpods_adc *ea = dev_get_drvdata(dev);

	if (buf[0] != '1')
		return -EINVAL;
	if (!earpods_adc_pdata.apple_handshake)
		return -EPERM;
	mutex_lock(&ea->lock);
	if (ea->reg_on) {
		ea->hs_pending = true;
		ea->powered_kt = ktime_sub_us(ktime_get(), EARPODS_HS_DELAY_MAX_MS * 1000);
	}
	mutex_unlock(&ea->lock);
	return count;
}

/*
 * earpods_adc_capture: write 1 (3 s) or a duration in ms (200-5000) to read
 * the line back to back (~300 us apart) for that long, and log only what
 * stands out: every stretch more than EARPODS_CAPTURE_DEV_MV off the
 * average, with its time, length and readings -- to see the short pulses a
 * button press and release make between two 10 ms polls. Write, then press
 * and release the button within the time. Polling waits meanwhile; the bias
 * is not touched.
 */
#define EARPODS_CAPTURE_DEV_MV 25
#define EARPODS_CAPTURE_GAP 4		/* quiet samples that still join two stretches */
#define EARPODS_CAPTURE_CONTEXT 2	/* samples shown before and after a stretch */
#define EARPODS_CAPTURE_SHOW 40		/* readings shown per stretch at most */
#define EARPODS_CAPTURE_EVENTS 30	/* stretches logged at most */

static ssize_t set_earpods_adc_capture(struct device *dev, struct device_attribute *attr, const char *buf, size_t count)
{
	struct earpods_adc *ea = dev_get_drvdata(dev);
	unsigned long ms = 0;
	short *s;
	u32 *t;
	ktime_t t0;
	int i, j, n, cap, base, events = 0, min = INT_MAX, max = INT_MIN, valid = 0;
	long sum = 0;
	char line[EARPODS_CAPTURE_SHOW * 6 + 1];

	if (kstrtoul(buf, 0, &ms))
		return -EINVAL;
	ms = ms <= 1 ? 3000 : clamp_t(unsigned long, ms, 200, 5000);
	cap = ms * 10; /* a reading takes over 100 us; never more than this */
	s = vmalloc(cap * sizeof(*s));
	t = vmalloc(cap * sizeof(*t));
	if (!s || !t) {
		vfree(s);
		vfree(t);
		return -ENOMEM;
	}

	mutex_lock(&ea->lock);
	if (ea->suspended || !ea->reg_on) {
		mutex_unlock(&ea->lock);
		vfree(s);
		vfree(t);
		return -EAGAIN;
	}
	pr_info("earpods_adc: capture: %lu ms from now -- press and release the button\n", ms);
	t0 = ktime_get();
	for (n = 0; n < cap; n++) {
		s64 us = ktime_to_us(ktime_sub(ktime_get(), t0));
		int mv;

		if (us >= ms * 1000)
			break;
		mv = adc_read_channel_voltage(ea->channel);
		s[n] = mv < 0 ? -1 : mv;
		t[n] = (u32)us;
		if (mv >= 0) {
			min = min(min, mv);
			max = max(max, mv);
			sum += mv;
			valid++;
		}
		usleep_range(100, 120);
	}
	mutex_unlock(&ea->lock);

	if (!valid) {
		pr_info("earpods_adc: capture: no reading\n");
		goto out;
	}
	base = sum / valid;
	pr_info("earpods_adc: capture: %d readings in %lu ms (~%d us apart), avg %d, min %d, max %d mV\n",
		n, ms, n > 1 ? (int)(t[n - 1] / (n - 1)) : 0, base, min, max);

	for (i = 0; i < n; i++) {
		int start, end, quiet, lo = INT_MAX, hi = INT_MIN, from, to, len = 0;

		if (s[i] < 0 || abs(s[i] - base) <= EARPODS_CAPTURE_DEV_MV)
			continue;
		start = end = i;
		for (quiet = 0, j = i + 1; j < n && quiet <= EARPODS_CAPTURE_GAP; j++) {
			if (s[j] >= 0 && abs(s[j] - base) > EARPODS_CAPTURE_DEV_MV) {
				end = j;
				quiet = 0;
			} else {
				quiet++;
			}
		}
		for (j = start; j <= end; j++) {
			if (s[j] < 0)
				continue;
			lo = min(lo, (int)s[j]);
			hi = max(hi, (int)s[j]);
		}
		if (++events <= EARPODS_CAPTURE_EVENTS) {
			from = max(0, start - EARPODS_CAPTURE_CONTEXT);
			to = min(n - 1, end + EARPODS_CAPTURE_CONTEXT);
			to = min(to, from + EARPODS_CAPTURE_SHOW - 1);
			for (j = from; j <= to; j++)
				len += scnprintf(line + len, sizeof(line) - len, " %d", s[j]);
			pr_info("earpods_adc: capture: at %u.%03u ms, %u us long, %d..%d mV:%s%s\n",
				t[start] / 1000, t[start] % 1000, t[end] - t[start], lo, hi, line,
				to < min(n - 1, end + EARPODS_CAPTURE_CONTEXT) ? " ..." : "");
		}
		i = end;
	}
	pr_info("earpods_adc: capture: %d stretch(es) more than %d mV off %d mV%s\n",
		events, EARPODS_CAPTURE_DEV_MV, base,
		events > EARPODS_CAPTURE_EVENTS ? " (only the first ones logged)" : "");
out:
	vfree(s);
	vfree(t);
	return count;
}

static DEVICE_ATTR(earpods_adc_sw, 0644, get_earpods_adc_sw, set_earpods_adc_sw);
static DEVICE_ATTR(earpods_adc_mv, 0444, get_earpods_adc_mv, NULL);
static DEVICE_ATTR(earpods_adc_handshake, 0200, NULL, set_earpods_adc_handshake);
static DEVICE_ATTR(earpods_adc_capture, 0200, NULL, set_earpods_adc_capture);

static struct attribute *earpods_adc_attributes[] = {
	&dev_attr_earpods_adc_sw.attr,
	&dev_attr_earpods_adc_mv.attr,
	&dev_attr_earpods_adc_handshake.attr,
	&dev_attr_earpods_adc_capture.attr,
	NULL,
};

static const struct attribute_group earpods_adc_group = {
	.name = "earpods_adc",
	.attrs = earpods_adc_attributes,
};

/* ------------------------------------------------------------------------ */
/* driver                                                                    */
/* ------------------------------------------------------------------------ */

static bool earpods_window_valid(int min, int max)
{
	return min >= 0 && max > min;
}

static int earpods_adc_probe(struct platform_device *pdev)
{
	struct earpods_adc_platform_data *pd = pdev->dev.platform_data;
	struct earpods_adc *ea;
	struct input_dev *input;
	struct earpods_key *k;
	int ret;

	ea = kzalloc(sizeof(*ea), GFP_KERNEL);
	if (!ea)
		return -ENOMEM;
	ea->channel = pd->adc_channel;
	ea->poll_ms = pd->poll_ms;
	ea->state = EARPODS_SETTLING;
	ea->settle = EARPODS_SETTLE_POLLS;
	ea->cand = -1;
	ea->active = -1;
	ea->logged_active = -1;
	mutex_init(&ea->lock);
	INIT_DELAYED_WORK(&ea->work, earpods_adc_work);

	k = &ea->keys[ea->nkeys++];
	k->min = pd->play_pause_min;
	k->max = pd->play_pause_max;
	k->hold_polls = earpods_polls(pd->press_hold_ms, pd->poll_ms);
	k->repeat_polls = earpods_polls(pd->press_hold_repeat_ms, pd->poll_ms);
	k->reset_polls = earpods_polls(pd->release_reset_ms, pd->poll_ms);
	k->process = earpods_play_pause_key_process;

	if (earpods_window_valid(pd->volume_up_min, pd->volume_up_max) &&
	    earpods_window_valid(pd->volume_down_min, pd->volume_down_max)) {
		k = &ea->keys[ea->nkeys++];
		k->min = pd->volume_up_min;
		k->max = pd->volume_up_max;
		k->code = KEY_VOLUMEUP;
		k->process = earpods_volume_key_process;
		k = &ea->keys[ea->nkeys++];
		k->min = pd->volume_down_min;
		k->max = pd->volume_down_max;
		k->code = KEY_VOLUMEDOWN;
		k->process = earpods_volume_key_process;
	}

	if (pd->pwr_name) {
		ea->reg = regulator_get(&pdev->dev, pd->pwr_name);
		if (IS_ERR(ea->reg)) {
			pr_warn("earpods_adc: no regulator %s; mic bias and handshake unmanaged\n", pd->pwr_name);
			ea->reg = NULL;
		}
	}
	/* As the original: the bias is on from the probe. A remote already
	 * plugged in powers up now; its handshake runs at the first poll. */
	earpods_mic_power(ea, true);

	input = input_allocate_device();
	if (!input) {
		ret = -ENOMEM;
		goto err_reg;
	}
	input->dev.parent = &pdev->dev;
	input->name = pdev->name;
	input->phys = "earpods-adc/input0";
	input->id.bustype = BUS_HOST;
	input->id.vendor = 0x0001;
	input->id.product = 0x0002;
	input->id.version = 0x0100;
	input_set_capability(input, EV_KEY, KEY_PLAYPAUSE);
	input_set_capability(input, EV_KEY, KEY_NEXTSONG);
	input_set_capability(input, EV_KEY, KEY_PREVIOUSSONG);
	input_set_capability(input, EV_KEY, KEY_FASTFORWARD);
	input_set_capability(input, EV_KEY, KEY_REWIND);
	if (ea->nkeys == 3) {
		input_set_capability(input, EV_KEY, KEY_VOLUMEUP);
		input_set_capability(input, EV_KEY, KEY_VOLUMEDOWN);
	}
	ret = input_register_device(input);
	if (ret) {
		input_free_device(input);
		goto err_reg;
	}
	ea->input = input;

	platform_set_drvdata(pdev, ea);
	ret = sysfs_create_group(&pdev->dev.kobj, &earpods_adc_group);
	if (ret)
		goto err_input;

	adc_enable();
	pr_info("earpods_adc: channel %d, %d buttons, raw %d, debounce %d, apple handshake %s, low ALDO4 %s\n",
		ea->channel, ea->nkeys, pd->raw_mode, clampi(pd->debounce_polls, 1, EARPODS_DEBOUNCE_MAX),
		pd->apple_handshake ? "on (experimental)" : "off",
		pd->apple_low_ldo ? "on (experimental)" : "off");
	return 0;

err_input:
	input_unregister_device(input);
err_reg:
	earpods_mic_power(ea, false);
	if (ea->reg)
		regulator_put(ea->reg);
	kfree(ea);
	return ret;
}

static int earpods_adc_remove(struct platform_device *pdev)
{
	struct earpods_adc *ea = platform_get_drvdata(pdev);

	gi_earpods_adc_sw = 0;
	cancel_delayed_work_sync(&ea->work);
	sysfs_remove_group(&pdev->dev.kobj, &earpods_adc_group);
	mutex_lock(&ea->lock);
	earpods_release_all(ea);
	earpods_mic_power(ea, false);
	mutex_unlock(&ea->lock);
	if (ea->reg)
		regulator_put(ea->reg);
	input_unregister_device(ea->input);
	adc_disable();
	device_init_wakeup(&pdev->dev, false);
	kfree(ea);
	return 0;
}

static int earpods_adc_suspend(struct device *dev)
{
	struct earpods_adc *ea = dev_get_drvdata(dev);

	cancel_delayed_work_sync(&ea->work);
	mutex_lock(&ea->lock);
	ea->suspended = true;
	mutex_unlock(&ea->lock);
	adc_disable();
	return 0;
}

static int earpods_adc_resume(struct device *dev)
{
	struct earpods_adc *ea = dev_get_drvdata(dev);

	adc_enable();
	mutex_lock(&ea->lock);
	ea->suspended = false;
	mutex_unlock(&ea->lock);
	if (gi_earpods_adc_sw)
		queue_delayed_work(system_wq, &ea->work, EARPODS_START_DELAY);
	return 0;
}

static const struct dev_pm_ops earpods_adc_pm_ops = {
	.suspend = earpods_adc_suspend,
	.resume = earpods_adc_resume,
};

static void earpods_adc_dev_release(struct device *dev)
{
}

static struct platform_device earpods_adc_dev = {
	.name = "earpods_adc",
	.id = -1,
	.dev = {
		.platform_data = &earpods_adc_pdata,
		.release = earpods_adc_dev_release,
	},
};

static struct platform_driver earpods_adc_drv = {
	.probe = earpods_adc_probe,
	.remove = earpods_adc_remove,
	.driver = {
		.name = "earpods_adc",
		.pm = &earpods_adc_pm_ops,
	},
};

static int __init earpods_adc_init(void)
{
	struct earpods_adc_platform_data *pd = &earpods_adc_pdata;
	int ret;

	if (pd->adc_channel < 0 || pd->play_pause_min < 0 || pd->play_pause_max < 0 ||
	    pd->play_pause_max < pd->play_pause_min || pd->poll_ms <= 0 ||
	    pd->press_hold_ms < pd->poll_ms || pd->press_hold_repeat_ms < pd->poll_ms ||
	    pd->release_reset_ms < pd->poll_ms) {
		printk(KERN_ERR "earpods_adc_init: params error!\n");
		return -EINVAL;
	}
	ret = platform_device_register(&earpods_adc_dev);
	if (ret)
		return ret;
	ret = platform_driver_register(&earpods_adc_drv);
	if (ret)
		platform_device_unregister(&earpods_adc_dev);
	return ret;
}

static void __exit earpods_adc_exit(void)
{
	platform_driver_unregister(&earpods_adc_drv);
	platform_device_unregister(&earpods_adc_dev);
}

module_init(earpods_adc_init);
module_exit(earpods_adc_exit);

MODULE_ALIAS("Earpods-adc");
MODULE_DESCRIPTION("Headset remote buttons on the ADC for the HiBy X1600 players");
MODULE_AUTHOR("Mattia D'Oronzo <doronzomattia26@icloud.com>");
MODULE_LICENSE("GPL");
