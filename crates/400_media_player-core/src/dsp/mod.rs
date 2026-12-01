//! Audio DSP building blocks. Everything here is allocation-free on the hot path (after
//! construction) and independent from any audio API, so it can run inside a real-time callback.

pub mod biquad;
pub mod compressor;
pub mod eq;
pub mod spectrum;
pub mod tempo;

/// Maps the UI volume (`0.0 ..= 2.0`, `1.0` = unity) to a linear gain.
///
/// Below 100 % the curve is quadratic, which tracks perceived loudness far better than a linear
/// slider. Above 100 % it is cubic, exactly like VLC's software amplification (`gain = volume³`):
/// 125 % is ×1.95 (+5.8 dB) and 200 % is ×8 (+18 dB). A linear ramp up to ×2 (+6 dB) made the same
/// slider position 12 dB quieter than VLC's. The output stage (`soft_clip`) keeps the result under
/// full scale, so the extra gain can saturate a loud track but never overflow the device.
pub fn volume_to_gain(v: f32) -> f32 {
    let v = if v.is_finite() { v.clamp(0.0, 2.0) } else { 1.0 };
    if v <= 1.0 { v * v } else { v * v * v }
}

/// Transparent below the threshold, smoothly saturating above it; never exceeds ±1.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    const T: f32 = 0.85;
    let a = x.abs();
    if a <= T { x } else { x.signum() * (T + (1.0 - T) * ((a - T) / (1.0 - T)).tanh()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_curve() {
        assert_eq!(volume_to_gain(0.0), 0.0);
        assert_eq!(volume_to_gain(1.0), 1.0);
        assert!((volume_to_gain(0.5) - 0.25).abs() < 1e-6);
        assert_eq!(volume_to_gain(f32::NAN), 1.0);
        assert_eq!(volume_to_gain(-3.0), 0.0);
    }

    /// Above 100 % the gain is VLC's: `volume³`, so 200 % is ×8 (+18 dB) and 125 % is ×1.953.
    #[test]
    fn amplification_above_unity_matches_vlc() {
        assert_eq!(volume_to_gain(2.0), 8.0);
        assert_eq!(volume_to_gain(9.0), 8.0, "clamped to the 200 % ceiling");
        assert!((volume_to_gain(1.25) - 1.953_125).abs() < 1e-6);
        assert!((20.0 * volume_to_gain(2.0).log10() - 18.06).abs() < 0.01);
    }

    /// No jump at 100 % and never a louder sound for a lower slider position.
    #[test]
    fn volume_curve_is_continuous_and_monotonic() {
        let below = volume_to_gain(1.0 - 1e-4);
        let above = volume_to_gain(1.0 + 1e-4);
        assert!((above - below).abs() < 1e-3, "{below} -> {above}");
        let mut prev = volume_to_gain(0.0);
        for i in 1..=200 {
            let g = volume_to_gain(i as f32 * 0.01);
            assert!(g > prev, "step {i}: {prev} -> {g}");
            prev = g;
        }
    }

    #[test]
    fn clip_properties() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.5), -0.5);
        for i in 0..2000 {
            let x = (i as f32 - 1000.0) * 0.01;
            let y = soft_clip(x);
            assert!(y.abs() <= 1.0, "{x} -> {y}");
            assert_eq!(y.is_sign_negative(), x.is_sign_negative() && x != 0.0 || (x == 0.0 && y.is_sign_negative()));
        }
        // monotonic
        let mut prev = soft_clip(-10.0);
        for i in -999..=1000 {
            let y = soft_clip(i as f32 * 0.01);
            assert!(y >= prev - 1e-6);
            prev = y;
        }
    }
}
