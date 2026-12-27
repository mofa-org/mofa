//! Enterprise domain services built on top of [`EnterpriseStore`].
//!
//! Services own business rules (key hashing, price resolution, credit holder
//! selection, budget evaluation, billing state machines and recharge
//! reconciliation); persistence stays behind the kernel store traits.

pub mod billing;
pub mod budget;
pub mod credits;
pub mod identity;
pub mod pricing;
pub mod quota;
pub mod recharge;

pub use billing::BillingService;
pub use budget::BudgetService;
pub use credits::CreditService;
pub use identity::{IdentityService, IssuedApiKey};
pub use pricing::PricingService;
pub use quota::{PlanQuotaStatus, QuotaService, QuotaStatus, QuotaSummary};
pub use recharge::{RechargeCheckout, RechargeService, WebhookOutcome};

use chrono::{DateTime, Utc};
use rand::RngCore;

/// Generate `n` random bytes encoded as lowercase hex.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Constant-time byte equality for small secrets/hashes.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Start of the UTC day containing `now`.
pub fn start_of_utc_day(now: DateTime<Utc>) -> DateTime<Utc> {
    now.date_naive()
        .and_hms_opt(0, 0, 0)
        .map(|naive| naive.and_utc())
        .unwrap_or(now)
}

/// Start of the UTC calendar month containing `now`.
pub fn start_of_utc_month(now: DateTime<Utc>) -> DateTime<Utc> {
    let date = now.date_naive();
    let first = chrono::NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date);
    first
        .and_hms_opt(0, 0, 0)
        .map(|n| n.and_utc())
        .unwrap_or(now)
}

use chrono::Datelike;
