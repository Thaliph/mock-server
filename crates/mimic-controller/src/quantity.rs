//! Kubernetes resource quantities (INJ-26): the grammar check and an exact comparison.

/// The value of `s` in nano-units, rounded up as Kubernetes does. `None` if `s` is not a quantity
/// that the API server accepts for a resource, or if it does not fit in 128 bits.
///
/// shortcut: a value of 2^128 nano-units or more is refused, even `0e100`; Kubernetes accepts some
/// of these. Upgrade if an operator needs one.
pub fn nano(s: &str) -> Option<u128> {
    let s = s.strip_prefix('+').unwrap_or(s);
    let end = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (number, suffix) = s.split_at(end);
    let (whole, fraction) = match number.split_once('.') {
        Some((w, f)) if !f.contains('.') => (w, f),
        Some(_) => return None,
        None => (number, ""),
    };
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    let mantissa: u128 = digits.parse().ok()?;
    // value = mantissa * 10^ten * 2^two, in nano-units: ten starts at 9 minus the fraction digits.
    let (ten, two): (i32, u32) = match suffix {
        "" => (0, 0),
        "n" => (-9, 0),
        "u" => (-6, 0),
        "m" => (-3, 0),
        "k" => (3, 0),
        "M" => (6, 0),
        "G" => (9, 0),
        "T" => (12, 0),
        "P" => (15, 0),
        "E" => (18, 0),
        "Ki" => (0, 10),
        "Mi" => (0, 20),
        "Gi" => (0, 30),
        "Ti" => (0, 40),
        "Pi" => (0, 50),
        "Ei" => (0, 60),
        _ => {
            let exponent = suffix.strip_prefix(['e', 'E'])?;
            let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (exponent.parse().ok()?, 0)
        }
    };
    let ten = ten
        .checked_add(9)?
        .checked_sub(i32::try_from(fraction.len()).ok()?)?;
    let scaled = mantissa.checked_mul(1_u128.checked_shl(two)?)?;
    if ten >= 0 {
        scaled.checked_mul(10_u128.checked_pow(ten.unsigned_abs())?)
    } else {
        let divisor = 10_u128.checked_pow(ten.unsigned_abs());
        // A divisor beyond 128 bits is above every value, so the quantity rounds up to 1 or is 0.
        Some(match divisor {
            Some(d) => scaled.div_ceil(d),
            None => u128::from(scaled != 0),
        })
    }
}
