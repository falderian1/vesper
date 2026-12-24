//! Minimal libm replacement so the release binary does not link libm.so
//! (only `sincosf`/`tanf` are referenced by ttf-parser/rustybuzz code paths).

/// Cody-Waite reduction by pi/2 with a three-part constant, followed by
/// degree-15/16 Taylor kernels on [-pi/4, pi/4] (error << 1e-12 for f64,
/// far below f32 precision).
fn sin_cos_f64(x: f64) -> (f64, f64) {
    if !x.is_finite() {
        return (f64::NAN, f64::NAN);
    }
    const PIO2_1: f64 = 1.57079632673412561417e+00;
    const PIO2_2: f64 = 6.07710050630396597660e-11;
    const PIO2_2T: f64 = 2.02226624879595063154e-21;
    let k = (x * core::f64::consts::FRAC_2_PI).round();
    let r = ((x - k * PIO2_1) - k * PIO2_2) - k * PIO2_2T;
    let q = if k.abs() < 9.0e15 {
        ((k as i64) & 3) as u8
    } else {
        (k.rem_euclid(4.0)) as u8
    };
    let r2 = r * r;
    let sp = -1.0 / 6.0
        + r2 * (1.0 / 120.0
            + r2 * (-1.0 / 5040.0
                + r2 * (1.0 / 362880.0
                    + r2 * (-1.0 / 39916800.0
                        + r2 * (1.0 / 6227020800.0 + r2 * (-1.0 / 1307674368000.0))))));
    let s = r + r * r2 * sp;
    let cp = -1.0 / 2.0
        + r2 * (1.0 / 24.0
            + r2 * (-1.0 / 720.0
                + r2 * (1.0 / 40320.0
                    + r2 * (-1.0 / 3628800.0
                        + r2 * (1.0 / 479001600.0
                            + r2 * (-1.0 / 87178291200.0 + r2 * (1.0 / 20922789888000.0)))))));
    let c = 1.0 + r2 * cp;
    match q {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    }
}

#[no_mangle]
pub extern "C" fn sincosf(x: f32, s: *mut f32, c: *mut f32) {
    let (sn, cs) = sin_cos_f64(x as f64);
    unsafe {
        *s = sn as f32;
        *c = cs as f32;
    }
}

#[no_mangle]
pub extern "C" fn tanf(x: f32) -> f32 {
    let (sn, cs) = sin_cos_f64(x as f64);
    (sn / cs) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() < eps
    }

    #[test]
    fn math_accuracy() {
        let cases = [
            (0.0f32, 0.0f32, 1.0f32),
            (0.5, 0.4794255, 0.8775826),
            (1.5707964, 1.0, 0.0),
            (std::f32::consts::PI, 0.0, -1.0),
            (-0.7, -0.6442177, 0.7648422),
        ];
        for (x, s, c) in cases {
            let mut os = 0.0f32;
            let mut oc = 0.0f32;
            sincosf(x, &mut os, &mut oc);
            assert!(close(os, s, 1e-5) && close(oc, c, 1e-5), "x={} got {},{}", x, os, oc);
        }
        assert!(close(tanf(std::f32::consts::FRAC_PI_4), 1.0, 1e-5));
        let (s, c) = 0.4f32.sin_cos();
        assert!(close(s, 0.3894183, 1e-5) && close(c, 0.921061, 1e-5));
        assert!(close(0.3f32.tan(), 0.30933625, 1e-5));
    }

    #[test]
    fn math_large_arguments_and_identities() {
        let cases = [
            (1.0e5f32, 0.035_748_8_f32, -0.9993608f32),
            (-12345.678, 0.7042699, 0.7099323),
            (1.0e6, -0.3499935, 0.93675214),
            (1048576.5, 0.74252087, 0.66982293),
        ];
        for (x, want_s, want_c) in cases {
            let mut os = 0.0f32;
            let mut oc = 0.0f32;
            sincosf(x, &mut os, &mut oc);
            assert!(close(os, want_s, 2e-5) && close(oc, want_c, 2e-5), "x={} got {},{} want {},{}", x, os, oc, want_s, want_c);
            assert!(close(os * os + oc * oc, 1.0, 2e-5));
        }
        let mut s = 0.0;
        let mut c = 0.0;
        sincosf(f32::NAN, &mut s, &mut c);
        assert!(s.is_nan() && c.is_nan());
        assert!(tanf(1.0e6).is_finite());
        assert!(close(tanf(1048576.5), 1.108_533, 5e-5));
    }

    #[test]
    fn sin_cos_f64_direct_accuracy_and_quadrants() {
        let mut max_err = 0.0f64;
        for i in -2000..=2000 {
            let x = i as f64 * 0.0173;
            let (s, c) = sin_cos_f64(x);
            let (ws, wc) = x.sin_cos();
            max_err = max_err.max((s - ws).abs()).max((c - wc).abs());
            assert!(close((s * s + c * c) as f32, 1.0, 1e-5), "x={} s={} c={}", x, s, c);
        }
        assert!(max_err < 1e-12, "max_err={}", max_err);
        let (is, ic) = sin_cos_f64(f64::INFINITY);
        assert!(is.is_nan() && ic.is_nan());
        let (ns, nc) = sin_cos_f64(f64::NEG_INFINITY);
        assert!(ns.is_nan() && nc.is_nan());
        let (nans, nanc) = sin_cos_f64(f64::NAN);
        assert!(nans.is_nan() && nanc.is_nan());
        let (s, c) = sin_cos_f64(0.0);
        assert_eq!((s, c), (0.0, 1.0));
    }
}
