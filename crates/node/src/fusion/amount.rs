//! Preserve Fusion's decimal amounts until the one conversion to zatoshis.

use fluxd_consensus::money::COIN;
use serde::de::IgnoredAny;
use serde_json::{Deserializer, Value};

const MAX_ZAT: i64 = 100_000_000 * COIN;
const INVALID: &str = "Fusion returned non-numeric FLUX amount";
const RANGE: &str = "Fusion returned out-of-range FLUX amount";

/// A JSON number in a Value may already have lost digits. Use serde_json's
/// token boundaries to quote only numeric amount fields before decoding the
/// document. IgnoredAny validates the number syntax without converting to f64.
pub(super) fn parse_response(body: &[u8]) -> serde_json::Result<Value> {
    let mut preserved = Vec::new();
    let mut copied = 0;
    let mut rest = body;
    while let Some(start) = rest.iter().position(|&b| b == b'"') {
        rest = &rest[start..];
        let mut string = Deserializer::from_slice(rest).into_iter::<String>();
        let key = string.next().expect("opening quote")?;
        rest = &rest[string.byte_offset()..];
        if !matches!(
            key.as_str(),
            "totalClaim"
                | "totalMiningFees"
                | "totalSwapFees"
                | "totalFee"
                | "totalReward"
                | "amount"
                | "reward"
        ) {
            continue;
        }
        let Some(value) = rest.trim_ascii_start().strip_prefix(b":") else {
            continue;
        };
        let value = value.trim_ascii_start();
        if !matches!(value.first(), Some(b'-' | b'0'..=b'9')) {
            continue;
        }
        let mut number = Deserializer::from_slice(value).into_iter::<IgnoredAny>();
        number.next().expect("number prefix")?;
        let start = body.len() - value.len();
        let end = start + number.byte_offset();
        preserved.extend_from_slice(&body[copied..start]);
        preserved.push(b'"');
        preserved.extend_from_slice(&body[start..end]);
        preserved.push(b'"');
        copied = end;
        rest = &body[end..];
    }
    if copied == 0 {
        return serde_json::from_slice(body);
    }
    preserved.extend_from_slice(&body[copied..]);
    serde_json::from_slice(&preserved)
}

// Show at least four decimal places and never round a positive claim to zero.
pub(crate) fn display_amount(zat: i64) -> String {
    let mut s = crate::format_amount(zat.into());
    for _ in 0..4 {
        if !s.ends_with('0') {
            break;
        }
        s.pop();
    }
    s
}

#[derive(Default)]
pub(super) struct Amount {
    pub(super) zat: i64,
    // Keep the original numeric RPC display, including sub-zatoshi
    // precision. Only the integer field is used for totals and claimability.
    pub(super) flux: f64,
}

pub(super) fn read(value: Option<&Value>) -> Result<Amount, &'static str> {
    let Some(value) = value else {
        return Ok(Amount::default());
    };
    let text = value
        .as_str()
        .ok_or("Fusion returned invalid FLUX amount type")?
        .trim();
    let zat = zatoshis(text)?;
    let flux = text.parse::<f64>().map_err(|_| INVALID)?;
    let flux = if flux == 0.0 { 0.0 } else { flux };
    Ok(Amount { zat, flux })
}

fn zatoshis(text: &str) -> Result<i64, &'static str> {
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((base, power)) => (base, power.parse::<i32>().map_err(|_| INVALID)?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = whole.chars().chain(fraction.chars());
    if mantissa.is_empty() || mantissa == "." || !digits.clone().all(|c| c.is_ascii_digit()) {
        return Err(INVALID);
    }
    let Some(leading) = digits.clone().position(|c| c != '0') else {
        return Ok(0);
    };
    // Move the point relative to the first significant digit. Bound the
    // expansion before padding, even for extreme exponents and long mantissas.
    let point = whole.len() as i64 - leading as i64 + i64::from(exponent);
    if text.starts_with('-') || point > 9 {
        return Err(RANGE);
    }
    if point < -8 {
        return Ok(0);
    }
    let mut digits =
        std::iter::repeat_n('0', (1 - point).max(0) as usize).chain(digits.skip(leading));
    let mut fixed = String::with_capacity(18);
    for _ in 0..point.max(1) {
        fixed.push(digits.next().unwrap_or('0'));
    }
    fixed.push('.');
    fixed.extend(digits.by_ref().take(8));
    let zat = crate::parse_amount_zat(&fixed).map_err(|_| RANGE)?;
    if zat > MAX_ZAT || (zat == MAX_ZAT && digits.clone().any(|c| c != '0')) {
        return Err(RANGE);
    }
    // Preserve nearest-zatoshi rounding with exact half ties rounded up.
    Ok(zat + i64::from(digits.next().is_some_and(|c| c >= '5')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_uses_four_to_eight_places_and_normalizes_negative_zero() {
        for (raw, want) in [
            ("-0.0", "0.0000"),
            ("4e-9", "0.0000"),
            ("1e-8", "0.00000001"),
            ("1.2", "1.2000"),
            ("90071992.54740993", "90071992.54740993"),
        ] {
            let value = read(Some(&Value::String(raw.into()))).unwrap();
            assert!(value.flux.is_sign_positive());
            assert_eq!(display_amount(value.zat), want);
        }
    }

    #[test]
    fn decimal_scaling_handles_extremes_without_expanding_the_exponent() {
        for (input, expected) in [
            ("-0.0", 0),
            ("+.015", 1_500_000),
            ("0000123.", 123 * COIN),
            ("1.234567895e+1", 1_234_567_895),
            ("0.00000001", 1),
            ("1e-2147483648", 0),
            ("0e2147483647", 0),
            ("99999999.999999995", MAX_ZAT),
            ("100000000.0000000000000", MAX_ZAT),
            ("1E+8", MAX_ZAT),
        ] {
            assert_eq!(zatoshis(input), Ok(expected), "{input}");
        }
        let long = format!("15{}e-10009", "0".repeat(10_000));
        assert_eq!(zatoshis(&long), Ok(2));
    }

    #[test]
    fn rejects_invalid_amounts_and_overflow_before_rounding() {
        for input in [
            "",
            ".",
            "+",
            "1.2.3",
            "1e",
            "1e+",
            "1e2e3",
            "NaN",
            "inf",
            "1_0",
            "0.-1",
            "-1e-999",
            "-0.000000001",
            "1.0000000000000000001e8",
            "1e2147483647",
            "1e2147483648",
            "1e-2147483649",
            "9223372036854775808",
        ] {
            assert!(zatoshis(input).is_err(), "{input}");
        }
    }

    #[test]
    fn response_preserves_only_amount_tokens_and_respects_json_escaping() {
        let response = parse_response(
            br#"{"message":"\"amount\":42","timestamp":123,"other":0.01,
                "total\u0052eward" : 9.007199254740993e7, "amount":"1\u002e25", "reward":null}"#,
        )
        .unwrap();
        assert_eq!(response["message"], r#""amount":42"#);
        assert_eq!(response["timestamp"].as_u64(), Some(123));
        assert!(response["other"].is_number());
        assert_eq!(response["totalReward"], "9.007199254740993e7");
        assert_eq!(
            read(response.get("totalReward")).unwrap().zat,
            9_007_199_254_740_993
        );
        assert_eq!(read(response.get("amount")).unwrap().zat, 125_000_000);
        assert!(read(response.get("reward")).is_err());
        for malformed in ["01", "1.", "1e", "--2", "1e+", "+1", ".1", "1,"] {
            let body = format!(r#"{{"amount":{malformed}}}"#);
            assert!(parse_response(body.as_bytes()).is_err(), "{malformed}");
        }
    }
}
