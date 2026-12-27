//! Credit accounts, reservations (holds), settlement and ledger operations.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    ApplyCreditRequest, BillingMode, BillingStatus, CreditAccount, CreditAccountRef, CreditHold,
    CreditOwnerType, CreditTransaction, EnterpriseError, EnterpriseResult, EnterpriseStore,
    HoldRequest, HoldStatus, LedgerType, SettleRequest, TransactionFilter, UsageRecord,
};
use uuid::Uuid;

/// High-level credit service implementing hold/settle/release and holder
/// selection based on a tenant's billing mode.
#[derive(Clone)]
pub struct CreditService {
    store: Arc<dyn EnterpriseStore>,
}

impl CreditService {
    /// Create a credit service backed by `store`.
    pub fn new(store: Arc<dyn EnterpriseStore>) -> Self {
        Self { store }
    }

    /// Ensure the tenant pool account exists and return it.
    pub async fn ensure_tenant_account(&self, tenant_id: Uuid) -> EnterpriseResult<CreditAccount> {
        self.store
            .ensure_credit_account(CreditOwnerType::Tenant, tenant_id, tenant_id)
            .await
    }

    /// Ensure a user account exists and return it.
    pub async fn ensure_user_account(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> EnterpriseResult<CreditAccount> {
        self.store
            .ensure_credit_account(CreditOwnerType::User, user_id, tenant_id)
            .await
    }

    /// Fetch an account balance.
    pub async fn get_account(
        &self,
        owner_type: CreditOwnerType,
        owner_id: Uuid,
    ) -> EnterpriseResult<Option<CreditAccount>> {
        self.store.get_credit_account(owner_type, owner_id).await
    }

    /// Resolve the candidate accounts charged for a call, creating any missing
    /// account records, in priority order.
    async fn candidate_accounts(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
    ) -> EnterpriseResult<Vec<CreditAccountRef>> {
        let tenant = self
            .store
            .get_tenant(tenant_id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("tenant {tenant_id}")))?;
        match tenant.billing_mode {
            BillingMode::TenantPool => {
                self.ensure_tenant_account(tenant_id).await?;
                Ok(vec![CreditAccountRef {
                    owner_type: CreditOwnerType::Tenant,
                    owner_id: tenant_id,
                }])
            }
            BillingMode::UserPrepaid => {
                let Some(user_id) = user_id else {
                    return Err(EnterpriseError::InvalidInput(
                        "tenant billing mode user_prepaid requires a user-scoped API key"
                            .to_string(),
                    ));
                };
                self.ensure_user_account(tenant_id, user_id).await?;
                Ok(vec![CreditAccountRef {
                    owner_type: CreditOwnerType::User,
                    owner_id: user_id,
                }])
            }
            BillingMode::UserThenTenant => {
                let mut accounts = Vec::with_capacity(2);
                if let Some(user_id) = user_id {
                    self.ensure_user_account(tenant_id, user_id).await?;
                    accounts.push(CreditAccountRef {
                        owner_type: CreditOwnerType::User,
                        owner_id: user_id,
                    });
                }
                self.ensure_tenant_account(tenant_id).await?;
                accounts.push(CreditAccountRef {
                    owner_type: CreditOwnerType::Tenant,
                    owner_id: tenant_id,
                });
                Ok(accounts)
            }
            _ => Err(EnterpriseError::InvalidInput(
                "unsupported billing mode".to_string(),
            )),
        }
    }

    /// Reserve estimated credits for an in-flight call.
    ///
    /// Idempotent on `request_id`.
    pub async fn place_hold(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
        request_id: impl Into<String>,
        estimated_microcredits: i64,
        expires_at: DateTime<Utc>,
    ) -> EnterpriseResult<CreditHold> {
        let request_id = request_id.into();
        let accounts = self.candidate_accounts(tenant_id, user_id).await?;
        let request = HoldRequest {
            request_id,
            tenant_id,
            user_id,
            accounts,
            estimated_microcredits,
            expires_at,
        };
        self.store.create_hold(&request).await
    }

    /// Settle a hold against actual usage, writing the usage record and
    /// consumption ledger entry atomically. Idempotent by `usage.request_id`.
    pub async fn settle(
        &self,
        hold_id: Uuid,
        actual_microcredits: i64,
        usage: UsageRecord,
    ) -> EnterpriseResult<CreditTransaction> {
        let request = SettleRequest {
            hold_id,
            actual_microcredits,
            usage,
        };
        self.store.settle_hold(&request).await
    }

    /// Release a hold without charging. Returns the hold when it existed.
    pub async fn release(
        &self,
        hold_id: Uuid,
        reason: &str,
    ) -> EnterpriseResult<Option<CreditHold>> {
        self.store.release_hold(hold_id, reason).await
    }

    /// Record a failed/cancelled call: release its hold (if any) and persist
    /// the usage record without charge.
    pub async fn fail_call(
        &self,
        hold_id: Option<Uuid>,
        mut usage: UsageRecord,
        reason: &str,
    ) -> EnterpriseResult<()> {
        if let Some(id) = hold_id {
            if let Some(hold) = self.store.release_hold(id, reason).await?
                && hold.status == HoldStatus::Settled
            {
                // The call already settled; never overwrite usage/funds.
                return Ok(());
            }
            usage.hold_id = Some(id);
            usage.billing_status = BillingStatus::Released;
        } else if usage.billing_status == BillingStatus::Pending {
            usage.billing_status = BillingStatus::Failed;
        }
        if usage.error_message.is_none() {
            usage.error_message = Some(reason.to_string());
        }
        self.store.insert_usage(&usage).await
    }

    /// Reclaim expired holds. Returns the number of holds released.
    pub async fn expire_holds(&self, now: DateTime<Utc>) -> EnterpriseResult<u64> {
        self.store.expire_holds(now).await
    }

    /// Apply a credit change (grant/topup/refund/adjust/expire) idempotently.
    pub async fn apply_credit(
        &self,
        request: ApplyCreditRequest,
    ) -> EnterpriseResult<CreditTransaction> {
        self.store.apply_credit(&request).await
    }

    /// Grant credits (positive amount) to an account.
    #[allow(clippy::too_many_arguments)]
    pub async fn grant(
        &self,
        tenant_id: Uuid,
        owner_type: CreditOwnerType,
        owner_id: Uuid,
        amount_microcredits: i64,
        idempotency_key: impl Into<String>,
        operator_id: Option<String>,
        note: Option<String>,
    ) -> EnterpriseResult<CreditTransaction> {
        self.apply_credit(ApplyCreditRequest {
            owner_type,
            owner_id,
            tenant_id,
            amount_microcredits,
            tx_type: LedgerType::Grant,
            ref_type: None,
            ref_id: None,
            idempotency_key: idempotency_key.into(),
            operator_id,
            note,
        })
        .await
    }

    /// Adjust credits by a signed amount (negative withdrawals require
    /// sufficient available balance).
    #[allow(clippy::too_many_arguments)]
    pub async fn adjust(
        &self,
        tenant_id: Uuid,
        owner_type: CreditOwnerType,
        owner_id: Uuid,
        amount_microcredits: i64,
        idempotency_key: impl Into<String>,
        operator_id: Option<String>,
        note: Option<String>,
    ) -> EnterpriseResult<CreditTransaction> {
        if amount_microcredits == 0 {
            return Err(EnterpriseError::InvalidInput(
                "adjustment amount must not be zero".to_string(),
            ));
        }
        self.apply_credit(ApplyCreditRequest {
            owner_type,
            owner_id,
            tenant_id,
            amount_microcredits,
            tx_type: LedgerType::Adjust,
            ref_type: None,
            ref_id: None,
            idempotency_key: idempotency_key.into(),
            operator_id,
            note,
        })
        .await
    }

    /// List ledger transactions matching `filter`.
    pub async fn list_transactions(
        &self,
        filter: &TransactionFilter,
    ) -> EnterpriseResult<Vec<CreditTransaction>> {
        self.store.list_transactions(filter).await
    }

    /// Fetch a ledger entry by idempotency key.
    pub async fn get_transaction_by_key(
        &self,
        key: &str,
    ) -> EnterpriseResult<Option<CreditTransaction>> {
        self.store.get_transaction_by_idempotency_key(key).await
    }
}
