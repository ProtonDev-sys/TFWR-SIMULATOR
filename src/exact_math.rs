//! Exact operation-order port of the AMD win-libm FMA3 backend used by the audited
//! Windows Mono runtime. All fused operations are explicit; host pow/log are unused.
//! Copyright (c) 2002-2019 Advanced Micro Devices, Inc.; MIT, see LICENSE-THIRD-PARTY.
use crate::exact_math_tables::*;
use crate::numeric::round_even;
const SIGN: u64 = 0x8000000000000000;
const MANT: u64 = 0x000fffffffffffff;
const INF: u64 = 0x7ff0000000000000;
const NEG_NAN: u64 = 0xfff8000000000000;
const HEAD: u64 = 0xfffffffff8000000;
const fn f(b: u64) -> f64 {
    f64::from_bits(b)
}
const L2H: f64 = f(0x3fe62e42e0000000);
const L2T: f64 = f(0x3e6efa39ef35793c);
const C2: f64 = 0.5;
const C3: f64 = f(0x3fd5555555555555);
const C4: f64 = 0.25;
const C5: f64 = f(0x3fc999999999999a);
const C6: f64 = f(0x3fc5555555555555);
const C7: f64 = f(0x3fc2492492492494);
fn parts(x: f64) -> (f64, usize, f64, f64) {
    let mut bits = x.to_bits();
    let mut e = ((bits >> 52) as i32) - 1023;
    if e == -1023 {
        bits = (f((bits & MANT) | 1.0_f64.to_bits()) - 1.0).to_bits();
        e = ((bits >> 52) as i32) - 2045;
    }
    let mant = bits & MANT;
    let indexbits = (mant & 0x000ff00000000000) + ((mant & 0x0000080000000000) << 1);
    (
        e as f64,
        (indexbits >> 44) as usize,
        f(indexbits | 0x3fe0000000000000),
        f(mant | 0x3fe0000000000000),
    )
}
fn quiet(bits: u64) -> f64 {
    f(bits | 0x0008000000000000)
}
fn unary_special(x: f64) -> Option<f64> {
    let bits = x.to_bits();
    if bits & !SIGN > INF {
        Some(quiet(bits))
    } else if x == 0.0 {
        Some(f(INF | SIGN))
    } else if bits & SIGN != 0 {
        Some(f(NEG_NAN))
    } else if bits == INF {
        Some(x)
    } else {
        None
    }
}
fn near_log(x: f64, base10: bool) -> f64 {
    let r = x - 1.0;
    let half = r / (2.0 + r);
    let correction = r * half;
    let u = half + half;
    let u2 = u * u;
    let lo = f(0x3f89999999bac6d4).mul_add(u2, f(0x3fb55555555554e6));
    let hi = f(0x3f3c8034c85dfff0).mul_add(u2, f(0x3f62492307f1519f));
    let u3 = u2 * u;
    let mut low = lo * u3;
    let u7 = (u3 * u3) * u;
    if base10 {
        low += hi * u7;
    } else {
        low = hi.mul_add(u7, low);
    }
    low -= correction;
    if !base10 {
        return r + low;
    }
    let rh = f(r.to_bits() & 0xffffffff00000000);
    low += r - rh;
    let a = low * f(0x3fdbcb7800000000);
    let b = low * f(0x3ea8a93728719535);
    let c = rh * f(0x3ea8a93728719535);
    let d = rh * f(0x3fdbcb7800000000);
    ((c + b) + a) + d
}
fn log_impl(x: f64, base10: bool) -> f64 {
    if let Some(v) = unary_special(x) {
        return v;
    }
    if (x - 1.0).abs() < 0.0625 {
        return near_log(x, base10);
    }
    let (e, i, ff, yy) = parts(x);
    let r = (ff - yy) * INV[i];
    let r2 = r * r;
    let r4 = r2 * r2;
    let p3 = C6.mul_add(r, C5).mul_add(r, C4);
    let p5 = C3.mul_add(r, C2);
    let mut poly = p3.mul_add(r4, p5.mul_add(r2, r));
    if base10 {
        poly *= f(0x3fdbcb7b1526e50e);
        let tail = LOG10_TAIL[i] + f(0x3e03ef3fde623e25).mul_add(e, -poly);
        e.mul_add(f(0x3fd3441350000000), LOG10_HEAD[i]) + tail
    } else {
        let tail = LOG_TAIL[i] + L2T.mul_add(e, -poly);
        e.mul_add(L2H, LOG_HEAD[i]) + tail
    }
}
pub fn ln(x: f64) -> f64 {
    log_impl(x, false)
}
pub fn log10(x: f64) -> f64 {
    log_impl(x, true)
}
/// Matches the managed System.Math.Log(value, base) boundary rules.
pub fn log(value: f64, base: f64) -> f64 {
    if value.is_nan() {
        return value;
    }
    if base.is_nan() {
        return base;
    }
    if base == 1.0 || (value != 1.0 && (base == 0.0 || base == f64::INFINITY)) {
        return f(NEG_NAN);
    }
    ln(value) / ln(base)
}
fn nan_pair(x: u64, y: u64) -> f64 {
    let mut a = x;
    let mut b = y;
    if a == NEG_NAN {
        a = b;
    } else {
        if b == NEG_NAN {
            b = a;
        }
        if b & SIGN != 0 {
            b = a;
        }
        if a & SIGN != 0 {
            a = b;
        }
    }
    quiet(a)
}
fn odd_integer(y: f64) -> Option<bool> {
    let bits = y.to_bits() & !SIGN;
    let exponent = (bits >> 52) as i32 - 1023;
    if exponent < 0 {
        return None;
    }
    if exponent > 52 {
        return Some(false);
    }
    let fraction_mask = MANT >> (exponent as u32);
    if bits & fraction_mask != 0 {
        None
    } else {
        Some(bits & (0x0010000000000000 >> (exponent as u32)) != 0)
    }
}
pub fn pow(x: f64, y: f64) -> f64 {
    let xb = x.to_bits();
    let yb = y.to_bits();
    let ax = xb & !SIGN;
    let ay = yb & !SIGN;
    if ax > INF && ay > INF {
        return nan_pair(xb, yb);
    }
    if ax > INF && xb & 0x0008000000000000 == 0 {
        return quiet(xb);
    }
    if ay > INF && yb & 0x0008000000000000 == 0 {
        return quiet(yb);
    }
    if ay == 0 || xb == 1.0_f64.to_bits() {
        return 1.0;
    }
    if yb == 1.0_f64.to_bits() {
        return if ax > INF { quiet(xb) } else { x };
    }
    if ax > INF {
        return if ay > INF {
            nan_pair(xb, yb)
        } else {
            quiet(xb)
        };
    }
    if ay > INF {
        return quiet(yb);
    }
    if ay == INF {
        if ax == 1.0_f64.to_bits() {
            return 1.0;
        }
        return if (ax > 1.0_f64.to_bits()) == (yb & SIGN == 0) {
            f(INF)
        } else {
            0.0
        };
    }
    let integer = odd_integer(y);
    let sign = if xb & SIGN != 0 && integer == Some(true) {
        SIGN
    } else {
        0
    };
    if ax == 0 {
        return f(if yb & SIGN != 0 { INF | sign } else { sign });
    }
    if ax == INF {
        return f(if yb & SIGN == 0 { INF | sign } else { sign });
    }
    if xb & SIGN != 0 && integer.is_none() {
        return f(NEG_NAN);
    }
    if ax == 1.0_f64.to_bits() {
        return f(1.0_f64.to_bits() | sign);
    }
    if ay & INF > 0x43e0000000000000 {
        return f(if (ax > 1.0_f64.to_bits()) == (yb & SIGN == 0) {
            INF
        } else {
            0
        });
    }
    if ay & INF < 0x3c00000000000000 {
        return 1.0 + y;
    }
    let absx = f(ax);
    let (e, i, ff, yy) = parts(absx);
    let delta = ff - yy;
    // The audited CRT variant uses the seventh-degree far polynomial for all x;
    // it has no near-one branch. Retaining the newer source branch changes result bits.
    let rh = delta * INV_HEAD[i];
    let rt = delta * INV_TAIL[i];
    let r = rh + rt;
    let correction = (rh - r) + rt;
    let r2 = r * r;
    let poly = C7
        .mul_add(r, C6)
        .mul_add(r, C5)
        .mul_add(r, C4)
        .mul_add(r, C3)
        .mul_add(r, C2)
        .mul_add(r2, correction);
    let tt = L2T.mul_add(e, -poly) + LOG_TAIL[i];
    let head = e.mul_add(L2H, LOG_HEAD[i]);
    let tail = tt - r;
    let negative_tail_head = r;

    let res = head + tail;
    let h = f(res.to_bits() & HEAD);
    let v2 = negative_tail_head + tail;
    let temp = (head - res) + tail;
    let t = (temp + (tt - v2)) + (res - h);
    let yh = f(yb & HEAD);
    let yt = y - yh;
    let cross = ((yt * t) + (yt * h)) + (t * yh);
    let hh = h * yh;
    let v = hh + cross;
    let vt = (hh - v) + cross;
    exp_pow(v, vt, sign)
}
fn exp_pow(v: f64, vt: f64, sign: u64) -> f64 {
    let scale = v * f(0x40571547652b82fe);
    if scale > 65536.0 {
        return f(INF | sign);
    }
    if scale < -68800.0 {
        return f(sign);
    }
    let n = round_even(scale) as i32;
    let j = (n & 63) as usize;
    let m = (n - j as i32) >> 6;
    let nf = n as f64;
    let r1 = (-nf).mul_add(f(0x3f862e42f0000000), v);
    let r2 = nf * f(0xbdfdf473de6af278);
    let r = (r1 + r2) + vt;
    let q = f(0x3f56c16c16c16c17)
        .mul_add(r, f(0x3f81111111111111))
        .mul_add(r, f(0x3fa5555555555555))
        .mul_add(r, C6)
        .mul_add(r, C2)
        .mul_add(r, 1.0)
        * r;
    let low = q * EXP_TAIL[j];
    let high = q * EXP_HEAD[j];
    let low = low + EXP_TAIL[j];
    let high = high + low;
    let fraction = high + EXP_HEAD[j];
    if m == 1024 {
        return if fraction >= 1.0 {
            f(INF | sign)
        } else {
            f(fraction.to_bits() | 0x7fe0000000000000 | sign)
        };
    }
    if m <= -1022 && !(m == -1022 && fraction >= 1.0) {
        if (v.to_bits() as i64) > (0xc0874046dfefd9d0_u64 as i64) {
            return f(1 | sign);
        }
        let factor = f(1_u64 << ((m + 1074).max(0) & 63));
        return f((fraction * factor).to_bits() | sign);
    }
    f((fraction * f(((m + 1023) as u64) << 52)).to_bits() | sign)
}
#[derive(Clone, Copy, Debug, Default)]
pub struct FmaMath;
impl crate::farm::Math for FmaMath {
    fn pow(&self, x: f64, y: f64) -> crate::farm::Result<f64> {
        Ok(pow(x, y))
    }
    fn log10(&self, x: f64) -> crate::farm::Result<f64> {
        Ok(log10(x))
    }
    fn log(&self, x: f64, y: f64) -> crate::farm::Result<f64> {
        Ok(log(x, y))
    }
}
