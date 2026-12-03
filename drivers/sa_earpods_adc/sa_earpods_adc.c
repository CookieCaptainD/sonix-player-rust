// SPDX-License-Identifier: GPL-2.0
/*
 * sa_earpods_adc - the buttons of a wired headset remote, read as a voltage
 * on the microphone line by an ADC channel of soc_adc.ko and reported as the
 * input device "earpods_adc" (HiBy X1600 players).
 *
 * Derived from sa_earpods_adc.c by Mattia D'Oronzo (hiby-custom-kernel,
 * GPL-2.0), a drop-in replacement for the vendor module: the same module
 * parameters (the stock sa_earpods_adc.sh passes them), sysfs switch and
 * platform device.
 *
 *   sea_adc_channel        ADC channel of the microphone line
 *   sea_sdev_name          switch of sa_sound_switch.ko that says a headset
 *                          is plugged in; "-1": always plugged in
 *   sea_pwr_name           regulator that powers the microphone; "-1": none
 *   sea_play_pause_min/max, sea_volume_up_min/max, sea_volume_down_min/max
 *                          mV windows of the three buttons, min <= mV < max;
 *                          the volume buttons only when both windows are set
 *   sea_poll_ms            poll interval
 *   sea_play_pause_press_hold_ms         click counting only (sea_raw_mode=0):
 *   sea_play_pause_press_hold_repeat_ms  a held centre button becomes a long
 *   sea_play_pause_release_reset_ms      press after this, repeats every this,
 *                                        clicks end after this gap
 *
 * Changes from the original:
 *
 *  - sea_raw_mode (default 1, read at load): the centre button is reported
 *    as it happens -- KEY_PLAYPAUSE 1 on the press, 0 on the release. The
 *    player times clicks and holds itself, without the 500 ms wait for "no
 *    further click", and can tell a hold after any number of clicks.
 *    0: the original's click counting (one, two, three clicks report
 *    KEY_PLAYPAUSE, KEY_NEXTSONG, KEY_PREVIOUSSONG; held from the first
 *    press or after one click KEY_FASTFORWARD or KEY_REWIND, repeated).
 *
 *  - sea_debounce_polls (default 2, 1-5): a button, and its release, counts
 *    only once that many polls in a row agree; a spike shorter than a poll
 *    is never a button. 1: the original's behaviour.
 *
 *  - The volume buttons report KEY_VOLUMEUP / KEY_VOLUMEDOWN as pressed and
 *    released, as before.
 *
 *  - Unplug, switch off, suspend and unload release whatever is held, so no
 *    key stays down; resume does not restart polling while switched off.
 *
 * Polling runs while /sys/devices/platform/earpods_adc/earpods_adc/
 * earpods_adc_sw is "on". After a headset is plugged in, readings in the
 * centre button's window are ignored for up to ten polls.
 *
 * Loaded after soc_adc.ko and sa_sound_switch.ko.
 */

#include <linux/device.h>
#include <linux/err.h>
#include <linux/input.h>
#include <linux/jiffies.h>
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/platform_device.h>
#include <linux/pm_wakeup.h>
#include <linux/regulator/consumer.h>
#include <linux/slab.h>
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
#define EARPODS_DEBOUNCE_MAX 5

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
	int raw_mode;
	int debounce_polls;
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
	.raw_mode = 1,
	.debounce_polls = 2,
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
module_param_named(sea_raw_mode, earpods_adc_pdata.raw_mode, int, 0444);
MODULE_PARM_DESC(sea_raw_mode, "1 (default): centre button as KEY_PLAYPAUSE press/release; 0: the original's click counting");
module_param_named(sea_debounce_polls, earpods_adc_pdata.debounce_polls, int, 0644);
MODULE_PARM_DESC(sea_debounce_polls, "polls in a row a button must be seen (1-5, default 2)");

enum earpods_state {
	EARPODS_SETTLING = 1, /* just plugged in */
	EARPODS_READY = 2,
};

struct earpods_key {
	int min;
	int max;
	int last;  /* reported as pressed */
	int code;  /* volume: the key; centre: the long press being reported */
	/* click counting (centre button, sea_raw_mode=0) */
	int hold_polls;   /* polls until a long press */
	int repeat_polls; /* polls between long-press repeats */
	int reset_polls;  /* polls of silence that end the clicks */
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
	bool suspended;
	struct regulator *reg;
	struct input_dev *input;
	struct delayed_work work;
	struct mutex lock;
	int nkeys;
	struct earpods_key keys[3];
	/* debounce */
	int cand;       /* window seen at the last poll, -1: none */
	int cand_polls; /* for how many polls in a row */
	int active;     /* the debounced one, -1: none */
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

/* A name parameter that is set and not "-1". */
static bool earpods_named(const char *s)
{
	return s && *s && strcmp(s, "-1");
}

static void earpods_report(struct input_dev *input, int code, int value)
{
	input_report_key(input, code, value);
	input_sync(input);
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
		int code = k->releases == 1 ? KEY_PLAYPAUSE : k->releases == 2 ? KEY_NEXTSONG : KEY_PREVIOUSSONG;

		earpods_report(input, code, 1);
		earpods_report(input, code, 0);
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
			k->code = 0;
		} else if (k->last) {
			earpods_report(ea->input, k->code, 0);
		}
		k->last = 0;
		k->presses = 0;
		k->releases = 0;
		k->held = 0;
		k->idle = 0;
		k->holding = false;
	}
	ea->cand = -1;
	ea->cand_polls = 0;
	ea->active = -1;
}

static int earpods_window(struct earpods_adc *ea, int mv)
{
	int i;

	for (i = 0; i < ea->nkeys; i++)
		if (mv >= ea->keys[i].min && mv < ea->keys[i].max)
			return i;
	return -1;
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
}

/* ------------------------------------------------------------------------ */
/* mic bias and polling                                                      */
/* ------------------------------------------------------------------------ */

/* One enable per disable, so the regulator's use count stays balanced. */
static void earpods_mic_power(struct earpods_adc *ea, bool on)
{
	if (!ea->reg || ea->reg_on == on)
		return;
	if (on) {
		if (regulator_enable(ea->reg)) {
			pr_warn("earpods_adc: mic bias will not switch on\n");
			return;
		}
	} else {
		regulator_disable(ea->reg);
	}
	ea->reg_on = on;
}

/* Unplugged or switched off: keys up, bias off, the next plug-in settles. */
static void earpods_reset(struct earpods_adc *ea)
{
	earpods_release_all(ea);
	earpods_mic_power(ea, false);
	ea->settle = EARPODS_SETTLE_POLLS;
	ea->state = EARPODS_SETTLING;
}

static void earpods_adc_work(struct work_struct *work)
{
	struct earpods_adc *ea = container_of(to_delayed_work(work), struct earpods_adc, work);
	const char *sdev = earpods_adc_pdata.sdev_name;
	int mv;

	mutex_lock(&ea->lock);
	if (!gi_earpods_adc_sw || ea->suspended)
		goto out;

	if (earpods_named(sdev) && !get_switch_status(sdev)) {
		earpods_reset(ea);
		goto next;
	}
	earpods_mic_power(ea, true);

	mv = adc_read_channel_voltage(ea->channel);
	if (mv < 0)
		goto next;

	if (ea->settle) {
		/* Plugging in passes through the centre button's window. */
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
	earpods_reset(ea);
	mutex_unlock(&ea->lock);
	return count;
}

static DEVICE_ATTR(earpods_adc_sw, 0644, get_earpods_adc_sw, set_earpods_adc_sw);

static struct attribute *earpods_adc_attributes[] = {
	&dev_attr_earpods_adc_sw.attr,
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

static void earpods_add_key(struct earpods_adc *ea, int min, int max, int code,
			    void (*process)(struct earpods_key *, struct input_dev *, int))
{
	struct earpods_key *k = &ea->keys[ea->nkeys++];

	k->min = min;
	k->max = max;
	k->code = code;
	k->process = process;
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
	mutex_init(&ea->lock);
	INIT_DELAYED_WORK(&ea->work, earpods_adc_work);

	earpods_add_key(ea, pd->play_pause_min, pd->play_pause_max, 0, earpods_play_pause_key_process);
	k = &ea->keys[0];
	k->hold_polls = earpods_polls(pd->press_hold_ms, pd->poll_ms);
	k->repeat_polls = earpods_polls(pd->press_hold_repeat_ms, pd->poll_ms);
	k->reset_polls = earpods_polls(pd->release_reset_ms, pd->poll_ms);
	if (earpods_window_valid(pd->volume_up_min, pd->volume_up_max) &&
	    earpods_window_valid(pd->volume_down_min, pd->volume_down_max)) {
		earpods_add_key(ea, pd->volume_up_min, pd->volume_up_max, KEY_VOLUMEUP,
				earpods_volume_key_process);
		earpods_add_key(ea, pd->volume_down_min, pd->volume_down_max, KEY_VOLUMEDOWN,
				earpods_volume_key_process);
	}

	if (earpods_named(pd->pwr_name)) {
		ea->reg = regulator_get(&pdev->dev, pd->pwr_name);
		if (IS_ERR(ea->reg)) {
			pr_warn("earpods_adc: no regulator %s; mic bias unmanaged\n", pd->pwr_name);
			ea->reg = NULL;
		}
	}
	/* As the original: the bias is on from the probe. */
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
	if (!pd->raw_mode) {
		input_set_capability(input, EV_KEY, KEY_NEXTSONG);
		input_set_capability(input, EV_KEY, KEY_PREVIOUSSONG);
		input_set_capability(input, EV_KEY, KEY_FASTFORWARD);
		input_set_capability(input, EV_KEY, KEY_REWIND);
	}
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
	pr_info("earpods_adc: channel %d, %d buttons, raw %d, debounce %d\n",
		ea->channel, ea->nkeys, pd->raw_mode, clampi(pd->debounce_polls, 1, EARPODS_DEBOUNCE_MAX));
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
	earpods_release_all(ea);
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
		pr_err("earpods_adc_init: params error!\n");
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
