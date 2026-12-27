//! Currency and credit amount primitives for enterprise billing.
//!
//! All monetary arithmetic is integer based. Fiat amounts are stored in
//! micro-units (1 unit = 1_000_000 micros) and credits are stored in
//! micro-credits (1 credit = 1_000_000 micro-credits). Floating point is
//! deliberately avoided on the billing path.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use super::error::EnterpriseError;

/// Number of micro-credits in one credit.
pub const MICRO_PER_CREDIT: i64 = 1_000_000;
/// Number of micro-units in one fiat currency unit.
pub const MICRO_PER_FIAT_UNIT: i64 = 1_000_000;

/// Supported billing currencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
#[non_exhaustive]
pub enum Currency {
    /// United States Dollar.
    Usd,
    /// Chinese Yuan (Renminbi).
    Cny,
}

impl Currency {
    /// Parse a currency from its three-letter code (case-insensitive).
    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_uppercase().as_str() {
            "USD" => Some(Self::Usd),
            "CNY" => Some(Self::Cny),
            _ => None,
        }
    }

    /// Three-letter uppercase currency code.
    pub fn code(self) -> &'static str {
        match self {
            Self::Usd => "USD",
            Self::Cny => "CNY",
        }
    }

    /// Parse and validate a currency code.
    pub fn parse(code: &str) -> Result<Self, EnterpriseError> {
        Self::from_code(code)
            .ok_or_else(|| EnterpriseError::InvalidInput(format!("unsupported currency: {code}")))
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl FromStr for Currency {
    type Err = EnterpriseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Amount of credits in micro-credits (1 credit = 1_000_000).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MicroCredits(i64);

impl MicroCredits {
    /// Zero credits.
    pub const ZERO: Self = Self(0);

    /// Create from raw micro-credits.
    pub const fn from_micros(value: i64) -> Self {
        Self(value)
    }

    /// Create from whole credits, returning `None` on overflow.
    pub fn from_credits(credits: i64) -> Option<Self> {
        credits.checked_mul(MICRO_PER_CREDIT).map(Self)
    }

    /// Raw micro-credit value.
    pub const fn as_micros(self) -> i64 {
        self.0
    }

    /// Checked addition.
    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    /// Checked subtraction.
    pub fn checked_sub(self, other: Self) -> Option<Self> {
        self.0.checked_sub(other.0).map(Self)
    }

    /// Whether the amount is strictly positive.
    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    /// Whether the amount is zero.
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }
}

impl fmt::Display for MicroCredits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / MICRO_PER_CREDIT;
        let frac = (self.0 % MICRO_PER_CREDIT).abs();
        if frac == 0 {
            write!(f, "{whole}")
        } else {
            let frac_str = format!("{frac:06}");
            write!(f, "{whole}.{}", frac_str.trim_end_matches('0'))
        }
    }
}

/// Fiat amount in micro-units (1 currency unit = 1_000_000).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MicroFiat(i64);

impl MicroFiat {
    /// Zero fiat amount.
    pub const ZERO: Self = Self(0);

    /// Create from raw micro-units.
    pub const fn from_micros(value: i64) -> Self {
        Self(value)
    }

    /// Create from minor units (cents / fen), e.g. 12.50 USD = 1250 minor -> 12_500_000 micros.
    pub fn from_minor(minor: i64) -> Option<Self> {
        minor.checked_mul(10_000).map(Self)
    }

    /// Raw micro-unit value.
    pub const fn as_micros(self) -> i64 {
        self.0
    }

    /// Convert to minor units, rounding down.
    pub const fn as_minor(self) -> i64 {
        self.0 / 10_000
    }

    /// Whether the amount is strictly positive.
    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }
}

impl fmt::Display for MicroFiat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / MICRO_PER_FIAT_UNIT;
        let frac = (self.0 % MICRO_PER_FIAT_UNIT).abs();
        if frac == 0 {
            write!(f, "{whole}")
        } else {
            let frac_str = format!("{frac:06}");
            write!(f, "{whole}.{}", frac_str.trim_end_matches('0'))
        }
    }
}

/// Per-call credit cost breakdown, all values in micro-credits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CreditCost {
    /// Cost attributed to prompt tokens.
    pub input_microcredits: MicroCredits,
    /// Cost attributed to completion tokens.
    pub output_microcredits: MicroCredits,
    /// Total cost (sum of input and output).
    pub total_microcredits: MicroCredits,
}

/// Compute a single component cost with ceiling rounding.
///
/// `tokens * price_per_1k_micros * microcredits_per_fiat_unit / (1000 * 1_000_000)`.
/// Uses `i128` intermediates and rounds up so a billable call is never undercharged.
fn component_cost_microcredits(
    tokens: u32,
    price_micros_per_1k: i64,
    microcredits_per_fiat_unit: i64,
) -> Result<i64, EnterpriseError> {
    if price_micros_per_1k < 0 || microcredits_per_fiat_unit < 0 {
        return Err(EnterpriseError::InvalidInput(
            "price and credit rate must be non-negative".to_string(),
        ));
    }
    if tokens == 0 || price_micros_per_1k == 0 || microcredits_per_fiat_unit == 0 {
        return Ok(0);
    }
    let numerator = (tokens as i128)
        .checked_mul(price_micros_per_1k as i128)
        .and_then(|v| v.checked_mul(microcredits_per_fiat_unit as i128))
        .ok_or_else(|| EnterpriseError::InvalidInput("credit cost overflow".to_string()))?;
    let denominator: i128 = 1_000 * 1_000_000;
    let result = numerator
        .checked_add(denominator - 1)
        .ok_or_else(|| EnterpriseError::InvalidInput("credit cost overflow".to_string()))?
        / denominator;
    i64::try_from(result)
        .map_err(|_| EnterpriseError::InvalidInput("credit cost exceeds i64 range".to_string()))
}

/// Calculate the input/output/total credit cost for a call.
///
/// Prices are expressed in fiat micro-units per 1,000 tokens and are converted
/// to micro-credits using `microcredits_per_fiat_unit` (for example, if 1 USD
/// equals 1 credit, this value is `1_000_000`). Each component is rounded up.
pub fn calculate_credit_cost(
    prompt_tokens: u32,
    completion_tokens: u32,
    input_price_micros_per_1k: i64,
    output_price_micros_per_1k: i64,
    microcredits_per_fiat_unit: i64,
) -> Result<CreditCost, EnterpriseError> {
    let input = component_cost_microcredits(
        prompt_tokens,
        input_price_micros_per_1k,
        microcredits_per_fiat_unit,
    )?;
    let output = component_cost_microcredits(
        completion_tokens,
        output_price_micros_per_1k,
        microcredits_per_fiat_unit,
    )?;
    let total = input
        .checked_add(output)
        .ok_or_else(|| EnterpriseError::InvalidInput("total credit cost overflow".to_string()))?;
    Ok(CreditCost {
        input_microcredits: MicroCredits::from_micros(input),
        output_microcredits: MicroCredits::from_micros(output),
        total_microcredits: MicroCredits::from_micros(total),
    })
}

/// Convert a fiat micro amount to minor units using ceiling rounding.
pub fn fiat_micros_to_minor_ceil(micros: MicroFiat) -> i64 {
    let value = micros.as_micros();
    if value <= 0 {
        return 0;
    }
    (value + 9_999) / 10_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn currency_roundtrip() {
        for code in ["USD", "usd", " CNY "] {
            let currency = Currency::from_code(code).unwrap();
            assert_eq!(Currency::from_code(currency.code()), Some(currency));
        }
        assert!(Currency::from_code("EUR").is_none());
        assert!(Currency::parse("EUR").is_err());
    }

    #[test]
    fn micro_credits_display_and_math() {
        let whole = MicroCredits::from_credits(3).unwrap();
        assert_eq!(whole.to_string(), "3");
        let fractional = MicroCredits::from_micros(1_500_000);
        assert_eq!(fractional.to_string(), "1.5");
        let sum = whole.checked_add(fractional).unwrap();
        assert_eq!(sum.as_micros(), 4_500_000);
        assert_eq!(sum.checked_sub(whole).unwrap(), fractional);
    }

    #[test]
    fn credit_cost_exact_and_ceiling() {
        // $2.50/1k input, $10/1k output, 1 USD = 1 credit (1_000_000 microcredits).
        let cost = calculate_credit_cost(1000, 500, 2_500_000, 10_000_000, 1_000_000).unwrap();
        assert_eq!(cost.input_microcredits.as_micros(), 2_500_000);
        assert_eq!(cost.output_microcredits.as_micros(), 5_000_000);
        assert_eq!(cost.total_microcredits.as_micros(), 7_500_000);

        // 1 token at $0.01/1k -> 0.01 micro-USD -> 10 micro-credits at 1 USD = 1 credit.
        let tiny = calculate_credit_cost(1, 0, 10_000, 0, 1_000_000).unwrap();
        assert_eq!(tiny.total_microcredits.as_micros(), 10);

        // A sub-microcredit fraction rounds up to 1.
        let fraction = calculate_credit_cost(1, 0, 1, 0, 1_000_000).unwrap();
        assert_eq!(fraction.total_microcredits.as_micros(), 1);
    }

    #[test]
    fn credit_cost_zero_and_negative_rejected() {
        assert_eq!(
            calculate_credit_cost(100, 100, 0, 0, 1_000_000)
                .unwrap()
                .total_microcredits
                .as_micros(),
            0
        );
        assert!(calculate_credit_cost(1, 1, -1, 0, 1_000_000).is_err());
        assert!(calculate_credit_cost(1, 1, 0, 0, -1).is_err());
    }

    #[test]
    fn fiat_minor_conversion() {
        assert_eq!(MicroFiat::from_minor(1250).unwrap().as_micros(), 12_500_000);
        assert_eq!(MicroFiat::from_minor(1250).unwrap().as_minor(), 1250);
        assert_eq!(fiat_micros_to_minor_ceil(MicroFiat::from_micros(10_001)), 2);
        assert_eq!(fiat_micros_to_minor_ceil(MicroFiat::from_micros(0)), 0);
    }
}
