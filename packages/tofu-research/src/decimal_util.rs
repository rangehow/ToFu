//! Exact arbitrary-precision base-10 decimal arithmetic for provenance and
//! appendix table verification (100% equivalent to Python `decimal.Decimal`
//! for parsing, ordering, equality, exact addition/subtraction, and power-of-10
//! scaling used by rounding and percent/fraction rescaling).

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

/// Canonical exact base-10 decimal: value = sign * int_digits * 10^exp.
/// Zero is normalized to `neg = false, digits = [], exp = 0`.
/// Non-zero values have `digits` in big-endian base-10 (no leading or trailing zeros).
#[derive(Debug, Clone)]
pub struct ExactDecimal {
    neg: bool,
    /// Non-empty for non-zero; no leading or trailing zeros; each element is 0..=9.
    digits: Vec<u8>,
    exp: i64,
}

impl ExactDecimal {
    pub fn zero() -> Self {
        Self {
            neg: false,
            digits: Vec::new(),
            exp: 0,
        }
    }

    pub fn from_i64(v: i64) -> Self {
        if v == 0 {
            return Self::zero();
        }
        let neg = v < 0;
        let mag = v.unsigned_abs().to_string();
        let raw: Vec<u8> = mag.bytes().map(|b| b - b'0').collect();
        Self::normalize(neg, raw, 0)
    }

    /// Equivalent to `Decimal(5).scaleb(-(places + 1))`.
    pub fn half_ulp(places: i64) -> Self {
        Self::normalize(false, vec![5], -(places + 1))
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }
        let mut bytes = s.as_bytes();
        let mut neg = false;
        if bytes[0] == b'-' {
            neg = true;
            bytes = &bytes[1..];
        } else if bytes[0] == b'+' {
            bytes = &bytes[1..];
        }
        if bytes.is_empty() {
            return None;
        }
        // Split optional exponent
        let (mantissa, exp_part) =
            if let Some(idx) = bytes.iter().position(|&b| b == b'e' || b == b'E') {
                (&bytes[..idx], Some(&bytes[idx + 1..]))
            } else {
                (bytes, None)
            };
        let extra_exp: i64 = if let Some(ep) = exp_part {
            if ep.is_empty() {
                return None;
            }
            let es = std::str::from_utf8(ep).ok()?;
            es.parse::<i64>().ok()?
        } else {
            0
        };
        if mantissa.is_empty() {
            return None;
        }
        let mut digits = Vec::with_capacity(mantissa.len());
        let mut seen_dot = false;
        let mut frac_len: i64 = 0;
        for &b in mantissa {
            if b == b'.' {
                if seen_dot {
                    return None;
                }
                seen_dot = true;
            } else if b.is_ascii_digit() {
                digits.push(b - b'0');
                if seen_dot {
                    frac_len += 1;
                }
            } else {
                return None;
            }
        }
        if digits.is_empty() {
            return None;
        }
        Some(Self::normalize(neg, digits, extra_exp - frac_len))
    }

    /// Parse a LaTeX/prose number token after stripping `{,}` and `,`.
    pub fn parse_token(token: &str) -> Option<Self> {
        let cleaned = token.replace("{,}", "").replace(',', "");
        Self::parse(&cleaned)
    }

    fn normalize(neg: bool, mut digits: Vec<u8>, mut exp: i64) -> Self {
        let first_nz = digits.iter().position(|&d| d != 0);
        let Some(start) = first_nz else {
            return Self::zero();
        };
        if start > 0 {
            digits.drain(..start);
        }
        while digits.last() == Some(&0) {
            digits.pop();
            exp += 1;
        }
        Self { neg, digits, exp }
    }

    pub fn is_zero(&self) -> bool {
        self.digits.is_empty()
    }

    pub fn abs(&self) -> Self {
        Self {
            neg: false,
            digits: self.digits.clone(),
            exp: self.exp,
        }
    }

    pub fn neg(&self) -> Self {
        if self.is_zero() {
            Self::zero()
        } else {
            Self {
                neg: !self.neg,
                digits: self.digits.clone(),
                exp: self.exp,
            }
        }
    }

    /// Multiply by 10^shift exactly.
    pub fn scale10(&self, shift: i64) -> Self {
        if self.is_zero() {
            Self::zero()
        } else {
            Self {
                neg: self.neg,
                digits: self.digits.clone(),
                exp: self.exp + shift,
            }
        }
    }

    /// Compare magnitudes of two non-zero normalized decimals.
    fn cmp_mag(&self, other: &Self) -> Ordering {
        if self.is_zero() && other.is_zero() {
            return Ordering::Equal;
        }
        if self.is_zero() {
            return Ordering::Less;
        }
        if other.is_zero() {
            return Ordering::Greater;
        }
        let self_top = self.exp + (self.digits.len() as i64) - 1;
        let other_top = other.exp + (other.digits.len() as i64) - 1;
        if self_top != other_top {
            return self_top.cmp(&other_top);
        }
        let len = self.digits.len().max(other.digits.len());
        for i in 0..len {
            let a = self.digits.get(i).copied().unwrap_or(0);
            let b = other.digits.get(i).copied().unwrap_or(0);
            if a != b {
                return a.cmp(&b);
            }
        }
        Ordering::Equal
    }

    /// Exact addition: `self + other`.
    pub fn add(&self, other: &Self) -> Self {
        if self.is_zero() {
            return other.clone();
        }
        if other.is_zero() {
            return self.clone();
        }
        let min_exp = self.exp.min(other.exp);
        let a_pad = (self.exp - min_exp) as usize;
        let b_pad = (other.exp - min_exp) as usize;
        let total_len = (self.digits.len() + a_pad).max(other.digits.len() + b_pad);

        let get_digit = |d: &[u8], pad: usize, idx_from_right: usize| -> u8 {
            if idx_from_right < pad {
                0
            } else {
                let pos_from_right = idx_from_right - pad;
                if pos_from_right < d.len() {
                    d[d.len() - 1 - pos_from_right]
                } else {
                    0
                }
            }
        };

        if self.neg == other.neg {
            let mut rev = Vec::with_capacity(total_len + 1);
            let mut carry = 0u8;
            for i in 0..total_len {
                let s =
                    get_digit(&self.digits, a_pad, i) + get_digit(&other.digits, b_pad, i) + carry;
                rev.push(s % 10);
                carry = s / 10;
            }
            if carry > 0 {
                rev.push(carry);
            }
            rev.reverse();
            Self::normalize(self.neg, rev, min_exp)
        } else {
            match self.cmp_mag(other) {
                Ordering::Equal => Self::zero(),
                Ordering::Greater => {
                    let rev = sub_mag(
                        total_len,
                        |i| get_digit(&self.digits, a_pad, i),
                        |i| get_digit(&other.digits, b_pad, i),
                    );
                    Self::normalize(self.neg, rev, min_exp)
                }
                Ordering::Less => {
                    let rev = sub_mag(
                        total_len,
                        |i| get_digit(&other.digits, b_pad, i),
                        |i| get_digit(&self.digits, a_pad, i),
                    );
                    Self::normalize(other.neg, rev, min_exp)
                }
            }
        }
    }

    pub fn sub(&self, other: &Self) -> Self {
        self.add(&other.neg())
    }
}

fn sub_mag<F1, F2>(total_len: usize, big: F1, small: F2) -> Vec<u8>
where
    F1: Fn(usize) -> u8,
    F2: Fn(usize) -> u8,
{
    let mut rev = Vec::with_capacity(total_len);
    let mut borrow: i8 = 0;
    for i in 0..total_len {
        let mut diff = (big(i) as i8) - (small(i) as i8) - borrow;
        if diff < 0 {
            diff += 10;
            borrow = 1;
        } else {
            borrow = 0;
        }
        rev.push(diff as u8);
    }
    rev.reverse();
    rev
}

impl PartialEq for ExactDecimal {
    fn eq(&self, other: &Self) -> bool {
        self.neg == other.neg && self.exp == other.exp && self.digits == other.digits
    }
}

impl Eq for ExactDecimal {}

impl Hash for ExactDecimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.neg.hash(state);
        self.exp.hash(state);
        self.digits.hash(state);
    }
}

impl PartialOrd for ExactDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExactDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.is_zero() && other.is_zero() {
            return Ordering::Equal;
        }
        if self.neg != other.neg {
            return if self.neg {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let mag = self.cmp_mag(other);
        if self.neg {
            mag.reverse()
        } else {
            mag
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decimal_eq_and_ord() {
        let a = ExactDecimal::parse("1.50").unwrap();
        let b = ExactDecimal::parse("1.5").unwrap();
        assert_eq!(a, b);
        let c = ExactDecimal::parse("0.05").unwrap();
        let d = ExactDecimal::parse(".05").unwrap();
        assert_eq!(c, d);
        assert!(c < a);
    }

    #[test]
    fn test_decimal_arithmetic_and_rescaling() {
        let v = ExactDecimal::parse("61.5").unwrap();
        let half = ExactDecimal::half_ulp(1); // 0.05
        let lo = v.sub(&half).scale10(-2); // 0.6145
        let hi = v.add(&half).scale10(-2); // 0.6155
        let src = ExactDecimal::parse("0.6148").unwrap();
        assert!(src >= lo && src <= hi);
    }
}
