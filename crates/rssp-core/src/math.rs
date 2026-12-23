use std::fmt::Write;

#[cfg(test)]
#[path = "../../rssp/benches/support/number_edges.rs"]
mod pass_edges;

const POW10: [f64; 19] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18,
];

#[inline(always)]
fn round_sig_figs_6_impl(value: f64, fallback: f64) -> f64 {
    if value == 0.0 || !value.is_finite() {
        return value;
    }
    if let Some(scale) = sig_figs_6_scale(value.abs()) {
        let rounded = (value * scale).round_ties_even() / scale;
        return if rounded.is_finite() {
            rounded
        } else {
            fallback
        };
    }

    let magnitude = value.abs().log10().floor() as i32;
    let power = 5 - magnitude;

    if !(-300..=300).contains(&power) {
        return fallback;
    }

    let scale = 10f64.powi(power);
    let rounded = (value * scale).round_ties_even() / scale;

    if rounded.is_finite() {
        rounded
    } else {
        fallback
    }
}

#[inline(always)]
fn sig_figs_6_scale(abs: f64) -> Option<f64> {
    if !(1.0..1_000_000.0).contains(&abs) {
        return None;
    }
    Some(if abs < 10.0 {
        100_000.0
    } else if abs < 100.0 {
        10_000.0
    } else if abs < 1_000.0 {
        1_000.0
    } else if abs < 10_000.0 {
        100.0
    } else if abs < 100_000.0 {
        10.0
    } else {
        1.0
    })
}

#[inline(always)]
#[must_use]
pub fn round_dp(value: f64, dp: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    if dp < POW10.len() {
        let scale = POW10[dp];
        (value * scale).round_ties_even() / scale
    } else {
        let scale = 10_f64.powi(i32::try_from(dp).unwrap_or(0));
        (value * scale).round_ties_even() / scale
    }
}

#[inline(always)]
#[must_use]
pub fn round_sig_figs_6(value: f64) -> f64 {
    round_sig_figs_6_impl(value, value)
}

#[inline(always)]
#[must_use]
pub fn round_sig_figs_itg(value: f64) -> f64 {
    round_sig_figs_6_impl(f64::from(value as f32), value)
}

#[inline(always)]
#[must_use]
pub fn fmt_dec6_itg(value: f64) -> String {
    let mut out = String::with_capacity(16);
    push_dec6_itg(&mut out, value);
    out
}

#[inline]
pub(crate) fn push_dec6_itg(out: &mut String, value: f64) {
    write!(out, "{:.6}", value as f32).expect("writing to a String cannot fail");
}

pub(crate) fn push_dec3_half_up(out: &mut String, value: f64) {
    let scaled = value.mul_add(1000.0, 0.5).floor();
    if !scaled.is_finite() || scaled <= i64::MIN as f64 || scaled >= i64::MAX as f64 {
        write!(out, "{:.3}", scaled / 1000.0).expect("writing to a String cannot fail");
        return;
    }

    let n = scaled as i64;
    let neg = n < 0;
    let abs = if neg { (-n) as u64 } else { n as u64 };
    let whole = abs / 1000;
    let frac = abs % 1000;

    if neg {
        out.push('-');
    }
    push_u64(out, whole);
    out.push('.');
    out.push(char::from(b'0' + (frac / 100) as u8));
    out.push(char::from(b'0' + ((frac / 10) % 10) as u8));
    out.push(char::from(b'0' + (frac % 10) as u8));
}

pub(crate) fn push_u64(out: &mut String, mut n: u64) {
    if n < 10 {
        out.push(char::from(b'0' + n as u8));
        return;
    }

    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while n != 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    // SAFETY: Every byte in this suffix was written as b'0'..=b'9' above.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[i..]) });
}

#[inline(always)]
#[must_use]
pub const fn lrint_f64(v: f64) -> f64 {
    if v.is_finite() {
        v.round_ties_even()
    } else {
        0.0
    }
}

#[inline(always)]
#[must_use]
pub const fn lrint_f32(v: f32) -> i32 {
    // Adding 1.5 * 2^52 leaves the integer, rounded to nearest even, in the low
    // mantissa bits. Baseline x86-64 would otherwise make a libm call here.
    const BIAS: f64 = 6_755_399_441_055_744.0;
    if v.abs() < 2_147_483_648.0 {
        (v as f64 + BIAS).to_bits() as i32
    } else if v.is_finite() {
        // Already whole, so only saturation remains.
        v as i32
    } else {
        0
    }
}

/// `lrint_f32` for values below 2^31 in magnitude, which compiles to vectors.
#[inline(always)]
pub(crate) const fn lrint_small(v: f32) -> i32 {
    const BIAS: f64 = 6_755_399_441_055_744.0;
    (v as f64 + BIAS).to_bits() as i32
}

/// Appends the fused `row * step + start` for each row of a measure, where `step`
/// divides four beats evenly between the rows.
#[inline(always)]
pub(crate) fn push_row_beats(beats: &mut Vec<f32>, start: f32, step: f32, rows: usize) {
    if rows.is_power_of_two() && rows <= 512 && (0.0..=130_000.0).contains(&start) {
        // Steps down to 1/128 stay exact in f32 here, if the start is a whole beat.
        debug_assert!(start.fract() == 0.0 && step * rows as f32 == 4.0);
        beats.reserve(rows);
        let len = beats.len();
        // SAFETY: `beats` just reserved capacity for `rows` additional elements.
        unsafe {
            let dst = beats.as_mut_ptr().add(len);
            #[cfg(all(
                any(target_arch = "x86", target_arch = "x86_64"),
                target_feature = "sse2"
            ))]
            if rows >= 4 {
                #[cfg(target_arch = "x86")]
                use std::arch::x86 as simd;
                #[cfg(target_arch = "x86_64")]
                use std::arch::x86_64 as simd;
                let v_start = simd::_mm_set1_ps(start);
                let v_step = simd::_mm_set1_ps(step);
                let v_four = simd::_mm_set1_ps(4.0);
                let mut v_idx = simd::_mm_setr_ps(0.0, 1.0, 2.0, 3.0);
                let mut i = 0usize;
                while i < rows {
                    let v = simd::_mm_add_ps(simd::_mm_mul_ps(v_idx, v_step), v_start);
                    simd::_mm_storeu_ps(dst.add(i), v);
                    v_idx = simd::_mm_add_ps(v_idx, v_four);
                    i += 4;
                }
                beats.set_len(len + rows);
                return;
            }
            for i in 0..rows {
                dst.add(i).write(i as f32 * step + start);
            }
            beats.set_len(len + rows);
        }
        return;
    }
    push_row_beats_slow(beats, start, step, rows);
}

#[inline]
fn push_row_beats_slow(beats: &mut Vec<f32>, start: f32, step: f32, rows: usize) {
    // Within these limits the f64 sum is exact, so narrowing it rounds once, as
    // the fused operation does, without a libm call on targets lacking FMA.
    if rows <= 4096 && (0.0..=1_048_576.0).contains(&start) {
        let (start_d, step_d) = (f64::from(start), f64::from(step));
        beats.reserve(rows);
        let len = beats.len();
        // SAFETY: `beats` just reserved capacity for `rows` additional elements.
        unsafe {
            let dst = beats.as_mut_ptr().add(len);
            let mut i = 0usize;
            #[cfg(all(
                any(target_arch = "x86", target_arch = "x86_64"),
                target_feature = "sse2"
            ))]
            {
                #[cfg(target_arch = "x86")]
                use std::arch::x86 as simd;
                #[cfg(target_arch = "x86_64")]
                use std::arch::x86_64 as simd;
                let v_start = simd::_mm_set1_pd(start_d);
                let v_step = simd::_mm_set1_pd(step_d);
                let v_four = simd::_mm_set1_pd(4.0);
                let mut v_i0 = simd::_mm_setr_pd(0.0, 1.0);
                let mut v_i1 = simd::_mm_setr_pd(2.0, 3.0);
                while i + 4 <= rows {
                    let d0 = simd::_mm_add_pd(simd::_mm_mul_pd(v_i0, v_step), v_start);
                    let d1 = simd::_mm_add_pd(simd::_mm_mul_pd(v_i1, v_step), v_start);
                    let f = simd::_mm_movelh_ps(simd::_mm_cvtpd_ps(d0), simd::_mm_cvtpd_ps(d1));
                    simd::_mm_storeu_ps(dst.add(i), f);
                    v_i0 = simd::_mm_add_pd(v_i0, v_four);
                    v_i1 = simd::_mm_add_pd(v_i1, v_four);
                    i += 4;
                }
            }
            while i < rows {
                dst.add(i).write((f64::from(i as i32) * step_d + start_d) as f32);
                i += 1;
            }
            beats.set_len(len + rows);
        }
    } else {
        beats.extend((0..rows).map(|row| (row as f32).mul_add(step, start)));
    }
}

#[inline(always)]
#[must_use]
pub fn roundtrip_bpm_itg(bpm: f64) -> f64 {
    let bpm_f = bpm as f32;
    if bpm_f.is_finite() {
        f64::from(bpm_f / 60.0 * 60.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::{fmt_dec6_itg, push_dec3_half_up, push_row_beats, round_sig_figs_6};

    #[test]
    fn round_sig_figs_common_range() {
        assert_eq!(round_sig_figs_6(1.234_567_8), 1.234_57);
        assert_eq!(round_sig_figs_6(12.345_678), 12.345_7);
        assert_eq!(round_sig_figs_6(123.456_78), 123.457);
        assert_eq!(round_sig_figs_6(1_234.567_8), 1_234.57);
        assert_eq!(round_sig_figs_6(12_345.678), 12_345.7);
        assert_eq!(round_sig_figs_6(123_456.78), 123_457.0);
    }

    #[test]
    fn round_sig_figs_keeps_fallback_range() {
        assert_eq!(round_sig_figs_6(0.123_456_78), 0.123_457);
        assert_eq!(round_sig_figs_6(1_234_567.8), 1_234_570.0);
    }

    #[test]
    fn row_beats_match_fused_steps() {
        let mut beats = Vec::new();
        for rows in [
            1, 3, 4, 7, 12, 16, 48, 64, 192, 512, 1_000, 1_024, 4_095, 4_096, 4_097,
        ] {
            for start in [
                0.0,
                4.0,
                1_020.0,
                65_532.0,
                129_996.0,
                130_004.0,
                1_048_576.0,
                1_048_580.0,
                -4.0,
            ] {
                let step = 4.0 / rows as f32;
                beats.clear();
                push_row_beats(&mut beats, start, step, rows);
                let expected = (0..rows).map(|row| (row as f32).mul_add(step, start).to_bits());
                assert!(beats.iter().map(|beat| beat.to_bits()).eq(expected));
            }
        }
    }

    #[test]
    fn dec3_half_up_matches_format() {
        let values: [f64; 12] = [
            0.0,
            -0.0,
            0.0004,
            0.0005,
            -0.0004,
            -0.0005,
            1.2344,
            1.2345,
            -1.2344,
            -1.2345,
            12_345.678_9,
            -12_345.678_9,
        ];

        for value in values {
            let rounded = (value.mul_add(1000.0, 0.5).floor()) / 1000.0;
            let mut actual = String::new();
            push_dec3_half_up(&mut actual, value);
            assert_eq!(actual, format!("{rounded:.3}"));
        }
    }

    #[test]
    fn dec6_itg_matches_f32_formatting() {
        for value in [
            -12_345.678_9,
            -0.0,
            0.0,
            0.125,
            120.0,
            180.123_456_789,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ] {
            assert_eq!(fmt_dec6_itg(value), format!("{:.6}", value as f32));
        }
    }
}
