//! 浮点数学函数（`no_std` 下没有 libm，这里自己算）。
//!
//! 做法：先把参数归约到一个小区间（三角函数按 π/2 分三段的 Cody-Waite 归约，指数按 ln 2，
//! 对数取出二进制指数后用 atanh 级数，反正切按 π/6 平移），再在小区间上用足够多项的级数，
//! 误差在一两个 ulp 以内。三角函数的参数超过大约 1e6 时归约开始丢精度（没有 Payne-Hanek 归约）。
//! 单元测试拿 std 的结果对照。

pub const PI: f64 = core::f64::consts::PI;
const FRAC_PI_2: f64 = core::f64::consts::FRAC_PI_2;
const FRAC_PI_6: f64 = core::f64::consts::FRAC_PI_6;
const SQRT_3: f64 = 1.732_050_807_568_877_2;
const SQRT_2: f64 = core::f64::consts::SQRT_2;
const LN_2: f64 = core::f64::consts::LN_2;
const LN_10: f64 = core::f64::consts::LN_10;
// ln 2 分成高低两段：高的一段末尾 32 位是 0，乘上不大的整数是精确的
const LN2_HI: f64 = 6.931_471_803_691_238_164_9e-1;
const LN2_LO: f64 = 1.908_214_929_270_587_700_02e-10;
// π/2 分成三段，每段 33 位：乘上 2^20 以内的整数是精确的
const PIO2_1: f64 = 1.570_796_326_734_125_614_17;
const PIO2_2: f64 = 6.077_100_506_303_965_976_6e-11;
const PIO2_3: f64 = 2.022_266_248_711_166_455_8e-21;

/// 向零取整（按位清掉小数部分）
pub fn trunc(x: f64) -> f64 {
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i32 - 1023;
    if e >= 52 {
        return x; // 已经是整数（或者 inf / nan）
    }
    if e < 0 {
        return if x.is_sign_negative() { -0.0 } else { 0.0 };
    }
    let mask = (1u64 << (52 - e)) - 1;
    f64::from_bits(bits & !mask)
}

pub fn floor(x: f64) -> f64 {
    let t = trunc(x);
    if t > x {
        t - 1.0
    } else {
        t
    }
}

pub fn ceil(x: f64) -> f64 {
    -floor(-x)
}

/// 四舍五入，正好一半时远离零（和 C 的 `round` 一样）
pub fn round(x: f64) -> f64 {
    let t = trunc(x);
    let d = x - t;
    if d >= 0.5 {
        t + 1.0
    } else if d <= -0.5 {
        t - 1.0
    } else {
        t
    }
}

pub fn sqrt(x: f64) -> f64 {
    if x <= 0.0 || !x.is_finite() {
        return if x == 0.0 || x == f64::INFINITY {
            x
        } else {
            f64::NAN
        };
    }
    // 牛顿迭代，从指数减半的初值开始，最后按平方修正一个 ulp
    let mut g = f64::from_bits(((x.to_bits() >> 1) + (1023u64 << 51)) & 0x7fff_ffff_ffff_ffff);
    for _ in 0..8 {
        g = 0.5 * (g + x / g);
    }
    let up = f64::from_bits(g.to_bits() + 1);
    let down = f64::from_bits(g.to_bits() - 1);
    // c·c - x 精确地算（Dekker 的拆分乘法），挑离得最近的那个
    let err = |c: f64| {
        let split = |a: f64| {
            let t = a * 134_217_729.0; // 2^27 + 1
            let hi = t - (t - a);
            (hi, a - hi)
        };
        let p = c * c;
        let (h, l) = split(c);
        let e = ((h * h - p) + 2.0 * h * l) + l * l;
        ((p - x) + e).abs()
    };
    if err(up) < err(g) {
        g = up;
    } else if err(down) < err(g) {
        g = down;
    }
    g
}

/// 2 的 n 次方（n 在 -1022..=1023 之内）
fn pow2(n: i32) -> f64 {
    f64::from_bits(((n + 1023) as u64) << 52)
}

/// x · 2^n
fn scalbn(mut x: f64, mut n: i32) -> f64 {
    while n > 1023 {
        x *= pow2(1023);
        n -= 1023;
        if x.is_infinite() {
            return x;
        }
    }
    while n < -1022 {
        x *= pow2(-1022);
        n += 1022;
        if x == 0.0 {
            return x;
        }
    }
    x * pow2(n)
}

/// e^r，r = hi - lo，|r| ≤ ln2/2：e^r = 1 + r + r·c/(2-c)，c = r - r²·Q(r²)，
/// Q 是 r·coth(r/2) 的级数（伯努利数），和 fdlibm 一样把 hi、lo 分开加，少一次舍入
fn exp_reduced(hi: f64, lo: f64) -> f64 {
    const Q: [f64; 8] = [
        1.0 / 6.0,
        -1.0 / 360.0,
        1.0 / 15120.0,
        -1.0 / 604800.0,
        1.0 / 23950080.0,
        -691.0 / 653837184000.0,
        1.0 / 37362124800.0,
        -3617.0 / 5335311421440000.0,
    ];
    let r = hi - lo;
    let t = r * r;
    let mut q = 0.0;
    for a in Q.iter().rev() {
        q = a + t * q;
    }
    let c = r - t * q;
    let p = (r * c) / (2.0 - c);
    // 1 + hi 的舍入误差补回来（TwoSum），再加小的部分
    let s = 1.0 + hi;
    let bb = s - 1.0;
    let e = (1.0 - (s - bb)) + (hi - bb);
    s + ((p - lo) + e)
}

pub fn exp(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 709.782_712_893_384 {
        return f64::INFINITY;
    }
    if x < -745.133_219_101_941_1 {
        return 0.0;
    }
    if x.abs() < 1e-300 {
        return 1.0 + x;
    }
    let k = round(x / LN_2);
    scalbn(exp_reduced(x - k * LN2_HI, k * LN2_LO), k as i32)
}

/// 自然对数
pub fn ln(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x == f64::INFINITY {
        return x;
    }
    let mut x = x;
    let mut k: i32 = 0;
    if x < f64::MIN_POSITIVE {
        x *= pow2(54);
        k -= 54;
    }
    let bits = x.to_bits();
    k += ((bits >> 52) & 0x7ff) as i32 - 1023;
    let mut m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | (1023u64 << 52));
    if m > SQRT_2 {
        m *= 0.5;
        k += 1;
    }
    // ln m = 2 atanh(s)，s = (m-1)/(m+1)，|s| ≤ 0.172
    let f = m - 1.0;
    let s = f / (2.0 + f);
    let s2 = s * s;
    let mut p = 0.0;
    let mut n = 25;
    while n >= 3 {
        p = (p + 1.0 / n as f64) * s2;
        n -= 2;
    }
    let lnm = 2.0 * s + 2.0 * s * p;
    let k = k as f64;
    k * LN2_HI + (lnm + k * LN2_LO)
}

pub fn log2(x: f64) -> f64 {
    if !(x > 0.0) || !x.is_finite() {
        return ln(x);
    }
    // 2 的整数次方正好是整数
    let bits = x.to_bits();
    if bits & 0x000f_ffff_ffff_ffff == 0 && (bits >> 52) & 0x7ff != 0 {
        return (((bits >> 52) & 0x7ff) as i32 - 1023) as f64;
    }
    ln(x) / LN_2
}

pub fn log10(x: f64) -> f64 {
    let r = ln(x) / LN_10;
    if r.is_finite() {
        // 10 的整数次方正好是整数（10^22 以内都能精确表示）
        let n = round(r);
        if (r - n).abs() < 1e-9 && (-22.0..=22.0).contains(&n) {
            let mut p = 1.0;
            for _ in 0..(n.abs() as i32) {
                p *= 10.0;
            }
            let exact = if n < 0.0 { 1.0 / p } else { p };
            if exact == x {
                return n;
            }
        }
    }
    r
}

/// 归约到 [-π/4, π/4]：返回 (象限, 余数)
fn rem_pio2(x: f64) -> (i64, f64) {
    if x.abs() <= core::f64::consts::FRAC_PI_4 {
        return (0, x);
    }
    let n = round(x * (2.0 / PI));
    let r = ((x - n * PIO2_1) - n * PIO2_2) - n * PIO2_3;
    (n as i64, r)
}

/// [-π/4, π/4] 上的 sin：奇次项到 r^23
fn ksin(r: f64) -> f64 {
    let r2 = r * r;
    let mut p = 0.0;
    let mut k = 23;
    while k >= 3 {
        // p 是 r^2/(k(k-1)) * (1 - p) 这样嵌套的
        p = r2 / (k * (k - 1)) as f64 * (1.0 - p);
        k -= 2;
    }
    r - r * p
}

/// [-π/4, π/4] 上的 cos：偶次项到 r^22
fn kcos(r: f64) -> f64 {
    let r2 = r * r;
    let mut p = 0.0;
    let mut k = 22;
    while k >= 2 {
        p = r2 / (k * (k - 1)) as f64 * (1.0 - p);
        k -= 2;
    }
    1.0 - p
}

pub fn sin(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    let (n, r) = rem_pio2(x);
    match n.rem_euclid(4) {
        0 => ksin(r),
        1 => kcos(r),
        2 => -ksin(r),
        _ => -kcos(r),
    }
}

pub fn cos(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    let (n, r) = rem_pio2(x);
    match n.rem_euclid(4) {
        0 => kcos(r),
        1 => -ksin(r),
        2 => -kcos(r),
        _ => ksin(r),
    }
}

pub fn tan(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    let (n, r) = rem_pio2(x);
    let (s, c) = (ksin(r), kcos(r));
    if n.rem_euclid(2) == 0 {
        s / c
    } else {
        -c / s
    }
}

/// [-tan(π/12), tan(π/12)] 上的 atan 级数
fn katan(u: f64) -> f64 {
    let u2 = u * u;
    let mut p = 0.0;
    let mut k = 41;
    while k >= 3 {
        p = u2 * (1.0 / k as f64 - p);
        k -= 2;
    }
    u - u * p
}

pub fn atan(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let neg = x < 0.0;
    let a = x.abs();
    let (inv, t) = if a > 1.0 { (true, 1.0 / a) } else { (false, a) };
    let r = if t > 0.267_949_192_431_122_7 {
        FRAC_PI_6 + katan((t * SQRT_3 - 1.0) / (SQRT_3 + t))
    } else {
        katan(t)
    };
    let r = if inv { FRAC_PI_2 - r } else { r };
    if neg {
        -r
    } else {
        r
    }
}

pub fn atan2(y: f64, x: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if x == 0.0 {
        if y == 0.0 {
            return if x.is_sign_negative() {
                if y.is_sign_negative() {
                    -PI
                } else {
                    PI
                }
            } else {
                y
            };
        }
        return if y > 0.0 { FRAC_PI_2 } else { -FRAC_PI_2 };
    }
    if x.is_infinite() {
        let base = if x > 0.0 { 0.0 } else { PI };
        let r = if y.is_infinite() {
            if x > 0.0 {
                core::f64::consts::FRAC_PI_4
            } else {
                3.0 * core::f64::consts::FRAC_PI_4
            }
        } else {
            base
        };
        return if y.is_sign_negative() { -r } else { r };
    }
    if y.is_infinite() {
        return if y > 0.0 { FRAC_PI_2 } else { -FRAC_PI_2 };
    }
    let r = atan((y / x).abs());
    match (x > 0.0, y.is_sign_negative()) {
        (true, false) => r,
        (true, true) => -r,
        (false, false) => PI - r,
        (false, true) => r - PI,
    }
}

pub fn asin(x: f64) -> f64 {
    if !(x.abs() <= 1.0) {
        return f64::NAN;
    }
    atan2(x, sqrt((1.0 - x) * (1.0 + x)))
}

pub fn acos(x: f64) -> f64 {
    if !(x.abs() <= 1.0) {
        return f64::NAN;
    }
    atan2(sqrt((1.0 - x) * (1.0 + x)), x)
}

/// 整数次方：反复平方
fn powi(x: f64, e: i64) -> f64 {
    let mut base = x;
    let mut n = e.unsigned_abs();
    let mut r = 1.0;
    while n > 0 {
        if n & 1 == 1 {
            r *= base;
        }
        base *= base;
        n >>= 1;
    }
    if e < 0 {
        1.0 / r
    } else {
        r
    }
}

/// x 的 y 次方（实数指数）。负数的非整数次方是 NaN
pub fn pow(x: f64, y: f64) -> f64 {
    if y == 0.0 || x == 1.0 {
        return 1.0;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    let yint = trunc(y) == y;
    if yint && y.abs() <= 64.0 {
        return powi(x, y as i64);
    }
    let odd = yint && y.abs() < 9.0e15 && (y as i64) % 2 != 0;
    if x == 0.0 {
        let r = if y > 0.0 { 0.0 } else { f64::INFINITY };
        return if odd && x.is_sign_negative() { -r } else { r };
    }
    if x < 0.0 && !yint {
        return f64::NAN;
    }
    if y == 0.5 && x.is_finite() {
        return sqrt(x);
    }
    let r = exp(y * ln(x.abs()));
    if x < 0.0 && odd {
        -r
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    fn close(a: f64, b: f64, rel: f64) -> bool {
        if a.is_nan() || b.is_nan() {
            return a.is_nan() && b.is_nan();
        }
        if a == b {
            return true;
        }
        (a - b).abs() <= rel * b.abs().max(1e-300)
    }

    #[test]
    fn against_std() {
        let xs = [
            -1000.5, -50.0, -3.7, -1.0, -0.5, -1e-7, 0.0, 1e-9, 0.1, 0.25, 0.5, 0.785, 1.0, 1.5707,
            2.0, 3.14159, 10.0, 123.456, 1e5, 9.99e5,
        ];
        for &x in &xs {
            assert!(
                close(sin(x), x.sin(), 1e-14) || (sin(x) - x.sin()).abs() < 1e-15,
                "sin {x}: {} vs {}",
                sin(x),
                x.sin()
            );
            assert!(
                close(cos(x), x.cos(), 1e-14) || (cos(x) - x.cos()).abs() < 1e-15,
                "cos {x}: {} vs {}",
                cos(x),
                x.cos()
            );
            assert!(
                close(tan(x), x.tan(), 1e-13) || (tan(x) - x.tan()).abs() < 1e-15,
                "tan {x}"
            );
            assert!(
                close(atan(x), x.atan(), 1e-15),
                "atan {x}: {} vs {}",
                atan(x),
                x.atan()
            );
            assert!(
                close(exp(x / 10.0), (x / 10.0).exp(), 1e-15),
                "exp {x}: {} vs {}",
                exp(x / 10.0),
                (x / 10.0).exp()
            );
            assert_eq!(trunc(x), x.trunc());
            assert_eq!(floor(x), x.floor());
            assert_eq!(ceil(x), x.ceil());
            assert_eq!(round(x), x.round(), "round {x}");
            let a = x.abs() + 1e-3;
            assert!(
                close(ln(a), a.ln(), 1e-15),
                "ln {a}: {} vs {}",
                ln(a),
                a.ln()
            );
            assert!(close(log10(a), a.log10(), 1e-15), "log10 {a}");
            assert!(close(log2(a), a.log2(), 1e-15), "log2 {a}");
            assert!(
                close(sqrt(a), a.sqrt(), 0.0),
                "sqrt {a}: {} vs {}",
                sqrt(a),
                a.sqrt()
            );
            for &y in &[-2.5, -1.0, 0.5, 1.5, 3.0, 7.25] {
                assert!(
                    close(pow(a, y), a.powf(y), 1e-13),
                    "pow {a} {y}: {} vs {}",
                    pow(a, y),
                    a.powf(y)
                );
                assert!(close(atan2(x, y), x.atan2(y), 1e-15), "atan2 {x} {y}");
            }
        }
        for &x in &[-1.0, -0.99, -0.5, 0.0, 0.3, 0.7071, 0.999, 1.0] {
            assert!(
                close(asin(x), f64::asin(x), 1e-14),
                "asin {x}: {} vs {}",
                asin(x),
                f64::asin(x)
            );
            assert!(
                close(acos(x), f64::acos(x), 1e-14),
                "acos {x}: {} vs {}",
                acos(x),
                f64::acos(x)
            );
        }
        assert_eq!(log10(1000.0), 3.0);
        assert_eq!(log10(1e-5), -5.0);
        assert_eq!(log2(1024.0), 10.0);
        assert_eq!(exp(0.0), 1.0);
        assert!(close(exp(709.0), 709f64.exp(), 1e-14));
        assert!(close(exp(-700.0), (-700f64).exp(), 1e-14));
        assert_eq!(exp(1000.0), f64::INFINITY);
        assert!(close(ln(1e-310), (1e-310f64).ln(), 1e-15));
        assert!(pow(-8.0, 1.0 / 3.0).is_nan());
        assert_eq!(pow(-2.0, 3.0), -8.0);
        assert!(close(pow(2.0, 0.5), core::f64::consts::SQRT_2, 1e-16));
        assert!(close(pow(10.0, 300.5), 10f64.powf(300.5), 1e-13));
        assert!(ln(-1.0).is_nan());
        assert_eq!(atan2(0.0, -1.0), PI);
        assert_eq!(atan2(-0.0, -1.0), -PI);
    }
}
