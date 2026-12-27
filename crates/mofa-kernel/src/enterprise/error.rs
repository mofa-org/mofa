//! Unified error type for the enterprise identity, billing and payment domain.

use super::money::Currency;

/// Errors returned by enterprise services and stores.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EnterpriseError {
    /// Requested resource does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// Input failed validation.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// Resource already exists (unique constraint conflict).
    #[error("already exists: {0}")]
    AlreadyExists(String),
    /// Credentials missing, invalid or expired.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    /// Authenticated caller lacks permission.
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// Account cannot cover a hold or settlement.
    #[error("insufficient credits: required {required} microcredits, available {available}")]
    InsufficientCredits {
        /// Microcredits required for the operation.
        required: i64,
        /// Microcredits currently available.
        available: i64,
    },
    /// A persistent budget or quota limit would be exceeded.
    #[error("budget exceeded: {0}")]
    BudgetExceeded(String),
    /// No active price configured for the requested model.
    #[error("price not found for {provider}/{model} in {currency}")]
    PriceNotFound {
        /// Provider identifier.
        provider: String,
        /// Model identifier.
        model: String,
        /// Required currency.
        currency: Currency,
    },
    /// Payment channel or payment lifecycle error.
    #[error("payment error: {0}")]
    Payment(String),
    /// Reused idempotency key with conflicting parameters.
    #[error("idempotency conflict: {0}")]
    IdempotencyConflict(String),
    /// Underlying database/storage failure.
    #[error("storage error: {0}")]
    Storage(String),
}

/// Convenience result alias for the enterprise domain.
pub type EnterpriseResult<T> = Result<T, EnterpriseError>;
