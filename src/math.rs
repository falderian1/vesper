//! Minimal libm replacement so the release binary does not link libm.so
//! (only `sincosf`/`tanf` are referenced by ttf-parser/rustybuzz code paths).

fn sin_cos_f64(x: f64) -> (f64, f64) {
    let two_pi = core::f64::consts::TAU;
    let x = x - (x / two_pi).round() * two_pi;
    let x2 = x * x;
    let mut s = x;
    let mut term = x;
    for n in 1..=10 {
        let k = (2 * n) as f64;
        term *= -x2 / (k * (k + 1.0));
        s += term;
    }
    let mut c = 1.0;
    let mut cterm = 1.0;
    for n in 1..=11 {
        let k = (2 * n - 1) as f64;
        cterm *= -x2 / (k * (k + 1.0));
        c += cterm;
    }
    (s, c)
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

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn math_accuracy() {
        let cases = [(0.0f32, 0.0f32, 1.0f32), (0.5, 0.4794255, 0.8775826), (1.5707964, 1.0, 0.0), (3.1415927, 0.0, -1.0), (-0.7, -0.6442177, 0.7648422)];
        for (x, s, c) in cases {
            let mut os = 0.0f32;
            let mut oc = 0.0f32;
            sincosf(x, &mut os, &mut oc);
            assert!(close(os, s) && close(oc, c), "x={} got {},{}", x, os, oc);
        }
        assert!(close(tanf(0.7853982), 1.0));
        let (s, c) = 0.4f32.sin_cos();
        assert!(close(s, 0.3894183) && close(c, 0.9210610));
        assert!(close(0.3f32.tan(), 0.30933625));
    }
}
