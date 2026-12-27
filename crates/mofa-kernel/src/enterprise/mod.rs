//! Enterprise identity, metering, credits and billing contracts.
//!
//! This module contains only traits and core data types. Concrete
//! implementations (PostgreSQL stores, credit services, payment channels)
//! live in `mofa-foundation::enterprise`.

pub mod error;
pub mod money;
pub mod payment;
pub mod store;
pub mod types;

pub use error::{EnterpriseError, EnterpriseResult};
pub use money::{
    CreditCost, Currency, MICRO_PER_CREDIT, MICRO_PER_FIAT_UNIT, MicroCredits, MicroFiat,
    calculate_credit_cost, fiat_micros_to_minor_ceil,
};
pub use payment::{
    ChannelPaymentStatus, CreatePaymentRequest, PaymentChannel, PaymentChannelError, PaymentIntent,
    PaymentQueryResult, RefundRequest, RefundResult, VerifiedPaymentEvent,
};
pub use store::{
    BillingStore, CreditStore, EnterpriseStore, IdentityStore, PaymentStore, PricingStore,
    UsageStore,
};
pub use types::*;
