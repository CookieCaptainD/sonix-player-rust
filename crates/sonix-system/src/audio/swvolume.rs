//! `src/system/audio/swvolume.c`: the SW/HDB curve of the stock
//! ot_devices.json applied to the samples, for the one route with nowhere
//! else to put the volume -- a USB-C device without a control of its own. On
//! the jacks the CS43198 holds the level, over Bluetooth the headphones do.
//!
//! HiBy's curve and arithmetic (routine 0x730c20 in the stock binary): 101
//! attenuations in tenths of a dB, gain = 10^(SW[i]/200), as Q31.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

/// In tenths of a dB. Huge steps at the bottom, 0.3 dB at the top: the last
/// points are fine adjustment, not a blunt 1 %. Index 0 is -150 dB on the
/// curve; silence is handled separately.
const SW_HDB: [i32; 101] = [
    -1500, -1200, -600, -510, -470, -420, -395, -375, -361, -358, -346, -335, -325, -316, -308, -300, -292, -285, -278,
    -271, -264, -258, -252, -246, -240, -235, -230, -225, -220, -215, -210, -207, -204, -201, -198, -195, -192, -189,
    -186, -183, -180, -177, -174, -171, -168, -165, -162, -159, -156, -153, -150, -147, -144, -141, -138, -135, -132,
    -129, -126, -123, -120, -117, -114, -111, -108, -105, -102, -99, -96, -93, -90, -87, -84, -81, -78, -75, -72, -69,
    -66, -63, -60, -57, -54, -51, -48, -45, -42, -39, -36, -33, -30, -27, -24, -21, -18, -15, -12, -9, -6, -3, 0,
];

const UNITY: i64 = 1 << 31;

/// The route as the audio code sees it: (output is Bluetooth, a USB card is
/// in use, that card has a volume control of its own). Registered by the
/// audio and usbaudio ports; unset means "on the jacks".
pub type RouteQuery = fn() -> (bool, bool, bool);
static ROUTE: Mutex<Option<RouteQuery>> = Mutex::new(None);

pub fn set_route_query(q: Option<RouteQuery>) {
    *ROUTE.lock().unwrap_or_else(|e| e.into_inner()) = q;
}

static INDEX: AtomicUsize = AtomicUsize::new(100);
/// The gain usbaudio asked for, Q31; 0 is silence. 0..=2^31 fits a u32 (mips32
/// has no 64-bit atomics).
static USB_GAIN_Q31: AtomicU32 = AtomicU32::new(UNITY as u32);
static USB_GAIN_SET: AtomicBool = AtomicBool::new(false);

/// The stock binary's own arithmetic, down to the intermediate type: the
/// division in float, only the result widened for pow (in double, about 90
/// of the 101 coefficients move by up to 35 counts).
fn stock_q31(tenths: i32) -> i64 {
    let exponent = tenths as f32 / 200.0f32;
    (10f64.powf(exponent as f64) * 2147483648.0) as i64
}

/// Worked out once. Index 0 is silence, not the curve's -150 dB (a
/// coefficient of 67 is a signal, and the bottom is where a volume control
/// must be exact).
fn table() -> &'static [i64; 101] {
    static T: OnceLock<[i64; 101]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t: [i64; 101] = std::array::from_fn(|i| stock_q31(SW_HDB[i]));
        t[0] = 0;
        t
    })
}

/// The UI volume index, 0..100.
pub fn set_index(percent: i32) {
    table();
    INDEX.store(percent.clamp(0, 100) as usize, Relaxed);
}

/// The attenuation for an index, in tenths of a dB.
pub fn millibel(percent: i32) -> i32 {
    SW_HDB[percent.clamp(0, 100) as usize]
}

/// The Q31 coefficient for an index; 0 at index 0.
pub fn coefficient(percent: i32) -> i64 {
    table()[percent.clamp(0, 100) as usize]
}

/// The gain for a USB-C device, in hundredths of a dB (0 or below); while set
/// it replaces the index curve.
pub fn set_usb_gain(db100: i64, mute: bool) {
    let q = if mute { 0 } else { (10f64.powf(db100.min(0) as f64 / 2000.0) * 2147483648.0) as i64 };
    USB_GAIN_Q31.store(q.clamp(0, UNITY) as u32, Relaxed);
    USB_GAIN_SET.store(true, Relaxed);
}

pub fn clear_usb_gain() {
    USB_GAIN_SET.store(false, Relaxed);
    USB_GAIN_Q31.store(UNITY as u32, Relaxed);
}

/// Whether the attenuation applies now: only on the USB-C port (Bluetooth is
/// asked first), the gain usbaudio set when below unity, or the curve for a
/// device without a control before usbaudio has set one.
pub fn active() -> bool {
    let route = *ROUTE.lock().unwrap_or_else(|e| e.into_inner());
    let Some((bluetooth, usb_active, usb_has_control)) = route.map(|q| q()) else { return false };
    if bluetooth || !usb_active {
        return false;
    }
    if USB_GAIN_SET.load(Relaxed) {
        return (USB_GAIN_Q31.load(Relaxed) as i64) < UNITY;
    }
    !usb_has_control
}

enum Action {
    Pass,
    Mute,
    Scale(i64),
}

fn gain_now() -> Action {
    if !active() {
        return Action::Pass;
    }
    if USB_GAIN_SET.load(Relaxed) {
        return match USB_GAIN_Q31.load(Relaxed) as i64 {
            0 => Action::Mute,
            q if q >= UNITY => Action::Pass,
            q => Action::Scale(q),
        };
    }
    let idx = INDEX.load(Relaxed);
    if idx == 0 {
        return Action::Mute;
    }
    let q = table()[idx];
    if q == UNITY {
        return Action::Pass; // index 100
    }
    static SAID: AtomicUsize = AtomicUsize::new(usize::MAX);
    if SAID.swap(idx, Relaxed) != idx {
        crate::log_err!("swvolume: index {idx} -> {:.1} dB (Q31 {q})", SW_HDB[idx] as f64 / 10.0);
    }
    Action::Scale(q)
}

/// Truncating, as the stock binary does: nothing added before the shift.
fn scale(sample: i64, gain: i64) -> i64 {
    (sample * gain) >> 31
}

/// Unsigned 8-bit: silence is at 128.
pub fn apply_u8(samples: &mut [u8]) {
    match gain_now() {
        Action::Pass => {}
        Action::Mute => samples.fill(0x80),
        Action::Scale(g) => samples.iter_mut().for_each(|s| *s = (scale(*s as i64 - 128, g) + 128) as u8),
    }
}

pub fn apply_s16(samples: &mut [i16]) {
    match gain_now() {
        Action::Pass => {}
        Action::Mute => samples.fill(0),
        Action::Scale(g) => samples.iter_mut().for_each(|s| *s = scale(*s as i64, g) as i16),
    }
}

/// S24_3LE: three bytes per sample, nothing between them; sign-extended
/// before the multiply, three bytes written back.
pub fn apply_s24_3le(samples: &mut [u8]) {
    match gain_now() {
        Action::Pass => {}
        Action::Mute => samples.fill(0),
        Action::Scale(g) => {
            for p in samples.chunks_exact_mut(3) {
                let v = ((p[0] as i32 | (p[1] as i32) << 8 | (p[2] as i32) << 16) << 8) >> 8;
                let s = scale(v as i64, g) as i32;
                p.copy_from_slice(&s.to_le_bytes()[..3]);
            }
        }
    }
}

pub fn apply_s32(samples: &mut [i32]) {
    match gain_now() {
        Action::Pass => {}
        Action::Mute => samples.fill(0),
        Action::Scale(g) => samples.iter_mut().for_each(|s| *s = scale(*s as i64, g) as i32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curve_and_route() {
        assert_eq!(coefficient(100), UNITY);
        assert_eq!(coefficient(0), 0);
        assert_eq!(millibel(50), -150);
        assert!((coefficient(50) - (UNITY as f64 * 10f64.powf(-0.75)) as i64).abs() < 64);

        // On the jacks nothing happens.
        set_route_query(None);
        set_index(50);
        let mut s = [10000i16, -10000];
        apply_s16(&mut s);
        assert_eq!(s, [10000, -10000]);

        // A USB card without a control: the curve.
        set_route_query(Some(|| (false, true, false)));
        apply_s16(&mut s);
        assert_eq!(s[0] as i64, scale(10000, coefficient(50)));
        let mut b = [0x00, 0x00, 0x80, 0xFF, 0xFF, 0x7F]; // -8388608, +8388607
        apply_s24_3le(&mut b);
        let v = ((b[0] as i32 | (b[1] as i32) << 8 | (b[2] as i32) << 16) << 8) >> 8;
        assert_eq!(v as i64, scale(-8388608, coefficient(50)));
        set_index(0);
        let mut u = [200u8, 10];
        apply_u8(&mut u);
        assert_eq!(u, [128, 128]);

        // usbaudio's own gain replaces the curve.
        set_usb_gain(-600, false);
        set_index(100);
        assert!(active());
        clear_usb_gain();
        set_route_query(None);
    }
}
