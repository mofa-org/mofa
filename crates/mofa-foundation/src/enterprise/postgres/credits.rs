//! Credit accounts, holds, ledger transactions and settlement.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    ApplyCreditRequest, CreditAccount, CreditHold, CreditOwnerType, CreditStore, CreditTransaction,
    EnterpriseError, EnterpriseResult, HoldRequest, HoldStatus, LedgerType, SettleRequest,
    TransactionFilter,
};
use sqlx::{Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::{PostgresEnterpriseStore, advisory_lock, map_db};

pub(super) fn owner_type_from_str(value: &str) -> EnterpriseResult<CreditOwnerType> {
    match value {
        "tenant" => Ok(CreditOwnerType::Tenant),
        "user" => Ok(CreditOwnerType::User),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown credit owner type: {value}"
        ))),
    }
}

pub(super) fn hold_status_from_str(value: &str) -> EnterpriseResult<HoldStatus> {
    match value {
        "held" => Ok(HoldStatus::Held),
        "settled" => Ok(HoldStatus::Settled),
        "released" => Ok(HoldStatus::Released),
        "expired" => Ok(HoldStatus::Expired),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown hold status: {value}"
        ))),
    }
}

pub(super) fn ledger_type_from_str(value: &str) -> EnterpriseResult<LedgerType> {
    match value {
        "grant" => Ok(LedgerType::Grant),
        "consume" => Ok(LedgerType::Consume),
        "topup" => Ok(LedgerType::Topup),
        "refund" => Ok(LedgerType::Refund),
        "adjust" => Ok(LedgerType::Adjust),
        "expire" => Ok(LedgerType::Expire),
        "plan_grant" => Ok(LedgerType::PlanGrant),
        "plan_expire" => Ok(LedgerType::PlanExpire),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown ledger type: {value}"
        ))),
    }
}

fn account_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<CreditAccount> {
    Ok(CreditAccount {
        id: row.try_get("id").map_err(map_db)?,
        owner_type: owner_type_from_str(
            row.try_get::<String, _>("owner_type")
                .map_err(map_db)?
                .as_str(),
        )?,
        owner_id: row.try_get("owner_id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        balance_microcredits: row.try_get("balance_microcredits").map_err(map_db)?,
        reserved_microcredits: row.try_get("reserved_microcredits").map_err(map_db)?,
        version: row.try_get("version").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn hold_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<CreditHold> {
    Ok(CreditHold {
        id: row.try_get("id").map_err(map_db)?,
        request_id: row.try_get("request_id").map_err(map_db)?,
        account_id: row.try_get("account_id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        user_id: row.try_get("user_id").map_err(map_db)?,
        owner_type: owner_type_from_str(
            row.try_get::<String, _>("owner_type")
                .map_err(map_db)?
                .as_str(),
        )?,
        owner_id: row.try_get("owner_id").map_err(map_db)?,
        estimated_microcredits: row.try_get("estimated_microcredits").map_err(map_db)?,
        settled_microcredits: row.try_get("settled_microcredits").map_err(map_db)?,
        status: hold_status_from_str(row.try_get::<String, _>("status").map_err(map_db)?.as_str())?,
        expires_at: row.try_get("expires_at").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        settled_at: row.try_get("settled_at").map_err(map_db)?,
    })
}

fn tx_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<CreditTransaction> {
    Ok(CreditTransaction {
        id: row.try_get("id").map_err(map_db)?,
        account_id: row.try_get("account_id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        owner_type: owner_type_from_str(
            row.try_get::<String, _>("owner_type")
                .map_err(map_db)?
                .as_str(),
        )?,
        owner_id: row.try_get("owner_id").map_err(map_db)?,
        tx_type: ledger_type_from_str(
            row.try_get::<String, _>("tx_type")
                .map_err(map_db)?
                .as_str(),
        )?,
        amount_microcredits: row.try_get("amount_microcredits").map_err(map_db)?,
        balance_after_microcredits: row.try_get("balance_after_microcredits").map_err(map_db)?,
        ref_type: row.try_get("ref_type").map_err(map_db)?,
        ref_id: row.try_get("ref_id").map_err(map_db)?,
        idempotency_key: row.try_get("idempotency_key").map_err(map_db)?,
        operator_id: row.try_get("operator_id").map_err(map_db)?,
        note: row.try_get("note").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
    })
}

async fn fetch_tx_by_key(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
) -> EnterpriseResult<Option<CreditTransaction>> {
    let row = sqlx::query("SELECT * FROM mofa_credit_transaction WHERE idempotency_key = $1")
        .bind(key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_db)?;
    row.as_ref().map(tx_from_row).transpose()
}

async fn fetch_account_for_update(
    tx: &mut Transaction<'_, Postgres>,
    owner_type: CreditOwnerType,
    owner_id: Uuid,
) -> EnterpriseResult<Option<CreditAccount>> {
    let row = sqlx::query(
        "SELECT * FROM mofa_credit_account
         WHERE owner_type = $1 AND owner_id = $2 FOR UPDATE",
    )
    .bind(owner_type.as_str())
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db)?;
    row.as_ref().map(account_from_row).transpose()
}

async fn insert_account_if_missing(
    tx: &mut Transaction<'_, Postgres>,
    owner_type: CreditOwnerType,
    owner_id: Uuid,
    tenant_id: Uuid,
    now: DateTime<Utc>,
) -> EnterpriseResult<()> {
    sqlx::query(
        "INSERT INTO mofa_credit_account
            (id, owner_type, owner_id, tenant_id, balance_microcredits,
             reserved_microcredits, version, updated_at)
         VALUES ($1, $2, $3, $4, 0, 0, 0, $5)
         ON CONFLICT (owner_type, owner_id) DO NOTHING",
    )
    .bind(Uuid::now_v7())
    .bind(owner_type.as_str())
    .bind(owner_id)
    .bind(tenant_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_db)?;
    Ok(())
}

#[async_trait]
impl CreditStore for PostgresEnterpriseStore {
    async fn ensure_credit_account(
        &self,
        owner_type: CreditOwnerType,
        owner_id: Uuid,
        tenant_id: Uuid,
    ) -> EnterpriseResult<CreditAccount> {
        if owner_type == CreditOwnerType::Tenant && owner_id != tenant_id {
            return Err(EnterpriseError::InvalidInput(
                "tenant credit account owner_id must equal tenant_id".to_string(),
            ));
        }
        let mut tx = self.pool.begin().await.map_err(map_db)?;
        insert_account_if_missing(&mut tx, owner_type, owner_id, tenant_id, Utc::now()).await?;
        let account = fetch_account_for_update(&mut tx, owner_type, owner_id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound("credit account".to_string()))?;
        if account.tenant_id != tenant_id {
            return Err(EnterpriseError::Forbidden(
                "credit account belongs to a different tenant".to_string(),
            ));
        }
        tx.commit().await.map_err(map_db)?;
        Ok(account)
    }

    async fn get_credit_account(
        &self,
        owner_type: CreditOwnerType,
        owner_id: Uuid,
    ) -> EnterpriseResult<Option<CreditAccount>> {
        let row = sqlx::query(
            "SELECT * FROM mofa_credit_account WHERE owner_type = $1 AND owner_id = $2",
        )
        .bind(owner_type.as_str())
        .bind(owner_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(account_from_row).transpose()
    }

    async fn create_hold(&self, request: &HoldRequest) -> EnterpriseResult<CreditHold> {
        request.validate()?;
        let now = Utc::now();
        let mut tx = self.pool.begin().await.map_err(map_db)?;
        advisory_lock(&mut tx, &format!("hold:{}", request.request_id)).await?;

        if let Some(existing) =
            sqlx::query("SELECT * FROM mofa_credit_hold WHERE request_id = $1 FOR UPDATE")
                .bind(&request.request_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_db)?
        {
            let existing = hold_from_row(&existing)?;
            if existing.tenant_id != request.tenant_id
                || existing.estimated_microcredits != request.estimated_microcredits
            {
                return Err(EnterpriseError::IdempotencyConflict(format!(
                    "request_id {} already used with different hold parameters",
                    request.request_id
                )));
            }
            tx.commit().await.map_err(map_db)?;
            return Ok(existing);
        }

        let mut best_available: i64 = 0;
        let mut chosen: Option<(Uuid, CreditOwnerType, Uuid)> = None;
        for candidate in &request.accounts {
            if candidate.owner_type == CreditOwnerType::Tenant
                && candidate.owner_id != request.tenant_id
            {
                continue;
            }
            let available: Option<i64> = sqlx::query_scalar(
                "SELECT balance_microcredits - reserved_microcredits
                 FROM mofa_credit_account
                 WHERE owner_type = $1 AND owner_id = $2 AND tenant_id = $3",
            )
            .bind(candidate.owner_type.as_str())
            .bind(candidate.owner_id)
            .bind(request.tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db)?;
            if let Some(available) = available {
                best_available = best_available.max(available);
            }
            let updated = sqlx::query(
                "UPDATE mofa_credit_account
                 SET reserved_microcredits = reserved_microcredits + $3,
                     version = version + 1,
                     updated_at = $4
                 WHERE owner_type = $1 AND owner_id = $2 AND tenant_id = $5
                   AND balance_microcredits - reserved_microcredits >= $3
                 RETURNING id, owner_type, owner_id",
            )
            .bind(candidate.owner_type.as_str())
            .bind(candidate.owner_id)
            .bind(request.estimated_microcredits)
            .bind(now)
            .bind(request.tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db)?;
            if let Some(row) = updated {
                let owner_type = owner_type_from_str(row.try_get("owner_type").map_err(map_db)?)?;
                let owner_id: Uuid = row.try_get("owner_id").map_err(map_db)?;
                let account_id: Uuid = row.try_get("id").map_err(map_db)?;
                chosen = Some((account_id, owner_type, owner_id));
                break;
            }
        }

        let Some((account_id, owner_type, owner_id)) = chosen else {
            return Err(EnterpriseError::InsufficientCredits {
                required: request.estimated_microcredits,
                available: best_available,
            });
        };

        let hold_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO mofa_credit_hold
                (id, request_id, account_id, tenant_id, user_id, owner_type, owner_id,
                 estimated_microcredits, settled_microcredits, status, expires_at,
                 created_at, settled_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULL, 'held', $9, $10, NULL)",
        )
        .bind(hold_id)
        .bind(&request.request_id)
        .bind(account_id)
        .bind(request.tenant_id)
        .bind(request.user_id)
        .bind(owner_type.as_str())
        .bind(owner_id)
        .bind(request.estimated_microcredits)
        .bind(request.expires_at)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_db)?;

        let row = sqlx::query("SELECT * FROM mofa_credit_hold WHERE id = $1")
            .bind(hold_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_db)?;
        let hold = hold_from_row(&row)?;
        tx.commit().await.map_err(map_db)?;
        Ok(hold)
    }

    async fn get_hold(&self, id: Uuid) -> EnterpriseResult<Option<CreditHold>> {
        let row = sqlx::query("SELECT * FROM mofa_credit_hold WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(hold_from_row).transpose()
    }

    async fn get_hold_by_request_id(
        &self,
        request_id: &str,
    ) -> EnterpriseResult<Option<CreditHold>> {
        let row = sqlx::query("SELECT * FROM mofa_credit_hold WHERE request_id = $1")
            .bind(request_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(hold_from_row).transpose()
    }

    async fn settle_hold(&self, request: &SettleRequest) -> EnterpriseResult<CreditTransaction> {
        if request.actual_microcredits < 0 {
            return Err(EnterpriseError::InvalidInput(
                "actual_microcredits must be non-negative".to_string(),
            ));
        }
        let usage = &request.usage;
        if usage.request_id.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "usage request_id must not be empty".to_string(),
            ));
        }

        let now = Utc::now();
        let ledger_key = format!("hold-settle:{}", usage.request_id);
        let mut tx = self.pool.begin().await.map_err(map_db)?;
        advisory_lock(&mut tx, &format!("settle:{}", usage.request_id)).await?;

        let hold_row = sqlx::query("SELECT * FROM mofa_credit_hold WHERE id = $1 FOR UPDATE")
            .bind(request.hold_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db)?
            .ok_or_else(|| EnterpriseError::NotFound(format!("credit hold {}", request.hold_id)))?;
        let hold = hold_from_row(&hold_row)?;

        if let Some(existing) = fetch_tx_by_key(&mut tx, &ledger_key).await? {
            if hold.status == HoldStatus::Settled {
                tx.commit().await.map_err(map_db)?;
                return Ok(existing);
            }
            return Err(EnterpriseError::IdempotencyConflict(format!(
                "usage request {} already settled on another hold",
                usage.request_id
            )));
        }

        if hold.status != HoldStatus::Held {
            return Err(EnterpriseError::InvalidInput(format!(
                "credit hold {} is not held (status: {})",
                hold.id,
                hold.status.as_str()
            )));
        }

        let existing_usage: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM mofa_usage_record WHERE request_id = $1")
                .bind(&usage.request_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_db)?;
        if existing_usage.is_some() {
            return Err(EnterpriseError::IdempotencyConflict(format!(
                "usage request {} already recorded",
                usage.request_id
            )));
        }

        let account_row = sqlx::query("SELECT * FROM mofa_credit_account WHERE id = $1 FOR UPDATE")
            .bind(hold.account_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db)?
            .ok_or_else(|| {
                EnterpriseError::NotFound(format!("credit account {}", hold.account_id))
            })?;
        let account = account_from_row(&account_row)?;

        let new_reserved = account
            .reserved_microcredits
            .checked_sub(hold.estimated_microcredits)
            .ok_or_else(|| {
                EnterpriseError::Storage("reserved balance underflow on settle".to_string())
            })?
            .max(0);
        let available = account
            .balance_microcredits
            .checked_sub(new_reserved)
            .ok_or_else(|| EnterpriseError::Storage("account available underflow".to_string()))?
            .max(0);
        let actual = request.actual_microcredits;
        let charged = actual.min(available);
        let shortfall = charged < actual;
        let new_balance = account.balance_microcredits - charged;

        sqlx::query(
            "UPDATE mofa_credit_account
             SET balance_microcredits = $2, reserved_microcredits = $3,
                 version = version + 1, updated_at = $4
             WHERE id = $1",
        )
        .bind(account.id)
        .bind(new_balance)
        .bind(new_reserved)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_db)?;

        let tx_row = sqlx::query(
            "INSERT INTO mofa_credit_transaction
                (account_id, tenant_id, owner_type, owner_id, tx_type,
                 amount_microcredits, balance_after_microcredits, ref_type, ref_id,
                 idempotency_key, operator_id, note, created_at)
             VALUES ($1, $2, $3, $4, 'consume', $5, $6, 'usage', $7, $8, NULL, NULL, $9)
             RETURNING *",
        )
        .bind(account.id)
        .bind(account.tenant_id)
        .bind(account.owner_type.as_str())
        .bind(account.owner_id)
        .bind(-charged)
        .bind(new_balance)
        .bind(&usage.request_id)
        .bind(&ledger_key)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db)?;
        let ledger_entry = tx_from_row(&tx_row)?;

        sqlx::query(
            "UPDATE mofa_credit_hold
             SET status = 'settled', settled_microcredits = $2, settled_at = $3
             WHERE id = $1",
        )
        .bind(hold.id)
        .bind(actual)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_db)?;

        let billing_status = if shortfall { "shortfall" } else { "settled" };
        sqlx::query(
            "INSERT INTO mofa_usage_record
                (id, request_id, tenant_id, user_id, agent_id, session_id, provider, model,
                 prompt_tokens, completion_tokens, cached_tokens, reasoning_tokens, total_tokens,
                 price_id, currency, credit_rate_snapshot, input_microcredits, output_microcredits,
                 total_microcredits, token_source, billing_status, status, error_message,
                 hold_id, occurred_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                     $16, $17, $18, $19, $20, $21, $22, $23, $24, $25)",
        )
        .bind(Uuid::now_v7())
        .bind(&usage.request_id)
        .bind(usage.tenant_id)
        .bind(usage.user_id)
        .bind(&usage.agent_id)
        .bind(&usage.session_id)
        .bind(&usage.provider)
        .bind(&usage.model)
        .bind(usage.prompt_tokens as i32)
        .bind(usage.completion_tokens as i32)
        .bind(usage.cached_tokens as i32)
        .bind(usage.reasoning_tokens as i32)
        .bind(usage.total_tokens as i32)
        .bind(usage.price_id)
        .bind(usage.currency.code())
        .bind(usage.credit_rate_snapshot)
        .bind(usage.input_microcredits)
        .bind(usage.output_microcredits)
        .bind(usage.total_microcredits)
        .bind(usage.token_source.as_str())
        .bind(billing_status)
        .bind(usage.status.as_str())
        .bind(&usage.error_message)
        .bind(hold.id)
        .bind(usage.occurred_at)
        .execute(&mut *tx)
        .await
        .map_err(map_db)?;

        tx.commit().await.map_err(map_db)?;
        Ok(ledger_entry)
    }

    async fn release_hold(
        &self,
        hold_id: Uuid,
        _reason: &str,
    ) -> EnterpriseResult<Option<CreditHold>> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await.map_err(map_db)?;
        let hold_row = sqlx::query("SELECT * FROM mofa_credit_hold WHERE id = $1 FOR UPDATE")
            .bind(hold_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db)?;
        let Some(hold_row) = hold_row else {
            tx.commit().await.map_err(map_db)?;
            return Ok(None);
        };
        let hold = hold_from_row(&hold_row)?;
        if hold.status != HoldStatus::Held {
            tx.commit().await.map_err(map_db)?;
            return Ok(Some(hold));
        }

        sqlx::query(
            "UPDATE mofa_credit_account
             SET reserved_microcredits = GREATEST(reserved_microcredits - $2, 0),
                 version = version + 1, updated_at = $3
             WHERE id = $1",
        )
        .bind(hold.account_id)
        .bind(hold.estimated_microcredits)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_db)?;

        let row = sqlx::query(
            "UPDATE mofa_credit_hold
             SET status = 'released', settled_microcredits = NULL, settled_at = $2
             WHERE id = $1
             RETURNING *",
        )
        .bind(hold.id)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db)?;
        let released = hold_from_row(&row)?;
        tx.commit().await.map_err(map_db)?;
        Ok(Some(released))
    }

    async fn expire_holds(&self, now: DateTime<Utc>) -> EnterpriseResult<u64> {
        let mut total = 0u64;
        loop {
            let mut tx = self.pool.begin().await.map_err(map_db)?;
            let rows = sqlx::query(
                "SELECT * FROM mofa_credit_hold
                 WHERE status = 'held' AND expires_at <= $1
                 ORDER BY expires_at
                 LIMIT 200
                 FOR UPDATE SKIP LOCKED",
            )
            .bind(now)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_db)?;
            if rows.is_empty() {
                tx.commit().await.map_err(map_db)?;
                break;
            }
            let batch = rows.len() as u64;
            for row in &rows {
                let hold = hold_from_row(row)?;
                sqlx::query(
                    "UPDATE mofa_credit_account
                     SET reserved_microcredits = GREATEST(reserved_microcredits - $2, 0),
                         version = version + 1, updated_at = $3
                     WHERE id = $1",
                )
                .bind(hold.account_id)
                .bind(hold.estimated_microcredits)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(map_db)?;
                sqlx::query(
                    "UPDATE mofa_credit_hold
                     SET status = 'expired', settled_at = $2
                     WHERE id = $1",
                )
                .bind(hold.id)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(map_db)?;
            }
            tx.commit().await.map_err(map_db)?;
            total += batch;
            if batch < 200 {
                break;
            }
        }
        Ok(total)
    }

    async fn apply_credit(
        &self,
        request: &ApplyCreditRequest,
    ) -> EnterpriseResult<CreditTransaction> {
        request.validate()?;
        if request.owner_type == CreditOwnerType::Tenant && request.owner_id != request.tenant_id {
            return Err(EnterpriseError::InvalidInput(
                "tenant credit account owner_id must equal tenant_id".to_string(),
            ));
        }
        let now = Utc::now();
        let mut tx = self.pool.begin().await.map_err(map_db)?;
        advisory_lock(&mut tx, &format!("ledger:{}", request.idempotency_key)).await?;

        if let Some(existing) = fetch_tx_by_key(&mut tx, &request.idempotency_key).await? {
            if existing.tenant_id == request.tenant_id
                && existing.owner_type == request.owner_type
                && existing.owner_id == request.owner_id
                && existing.amount_microcredits == request.amount_microcredits
                && existing.tx_type == request.tx_type
            {
                tx.commit().await.map_err(map_db)?;
                return Ok(existing);
            }
            return Err(EnterpriseError::IdempotencyConflict(format!(
                "idempotency key {} already used with different parameters",
                request.idempotency_key
            )));
        }

        insert_account_if_missing(
            &mut tx,
            request.owner_type,
            request.owner_id,
            request.tenant_id,
            now,
        )
        .await?;
        let account = fetch_account_for_update(&mut tx, request.owner_type, request.owner_id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound("credit account".to_string()))?;
        if account.tenant_id != request.tenant_id {
            return Err(EnterpriseError::Forbidden(
                "credit account belongs to a different tenant".to_string(),
            ));
        }

        let new_balance = account
            .balance_microcredits
            .checked_add(request.amount_microcredits)
            .ok_or_else(|| EnterpriseError::InvalidInput("balance overflow".to_string()))?;
        if new_balance < 0 || new_balance < account.reserved_microcredits {
            let available = (account.balance_microcredits - account.reserved_microcredits).max(0);
            return Err(EnterpriseError::InsufficientCredits {
                required: request.amount_microcredits.saturating_abs(),
                available,
            });
        }

        sqlx::query(
            "UPDATE mofa_credit_account
             SET balance_microcredits = $2, version = version + 1, updated_at = $3
             WHERE id = $1",
        )
        .bind(account.id)
        .bind(new_balance)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_db)?;

        let row = sqlx::query(
            "INSERT INTO mofa_credit_transaction
                (account_id, tenant_id, owner_type, owner_id, tx_type,
                 amount_microcredits, balance_after_microcredits, ref_type, ref_id,
                 idempotency_key, operator_id, note, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             RETURNING *",
        )
        .bind(account.id)
        .bind(request.tenant_id)
        .bind(request.owner_type.as_str())
        .bind(request.owner_id)
        .bind(request.tx_type.as_str())
        .bind(request.amount_microcredits)
        .bind(new_balance)
        .bind(&request.ref_type)
        .bind(&request.ref_id)
        .bind(&request.idempotency_key)
        .bind(&request.operator_id)
        .bind(&request.note)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db)?;
        let ledger_entry = tx_from_row(&row)?;
        tx.commit().await.map_err(map_db)?;
        Ok(ledger_entry)
    }

    async fn get_transaction_by_idempotency_key(
        &self,
        key: &str,
    ) -> EnterpriseResult<Option<CreditTransaction>> {
        let row = sqlx::query("SELECT * FROM mofa_credit_transaction WHERE idempotency_key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(tx_from_row).transpose()
    }

    async fn list_transactions(
        &self,
        filter: &TransactionFilter,
    ) -> EnterpriseResult<Vec<CreditTransaction>> {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("SELECT * FROM mofa_credit_transaction WHERE 1=1");
        if let Some(tenant_id) = filter.tenant_id {
            qb.push(" AND tenant_id = ").push_bind(tenant_id);
        }
        if let Some(owner_type) = filter.owner_type {
            qb.push(" AND owner_type = ").push_bind(owner_type.as_str());
        }
        if let Some(owner_id) = filter.owner_id {
            qb.push(" AND owner_id = ").push_bind(owner_id);
        }
        if let Some(tx_type) = filter.tx_type {
            qb.push(" AND tx_type = ").push_bind(tx_type.as_str());
        }
        if let Some(from) = filter.from {
            qb.push(" AND created_at >= ").push_bind(from);
        }
        if let Some(to) = filter.to {
            qb.push(" AND created_at < ").push_bind(to);
        }
        qb.push(" ORDER BY id DESC LIMIT ")
            .push_bind(filter.limit.unwrap_or(100).clamp(1, 1000))
            .push(" OFFSET ")
            .push_bind(filter.offset.unwrap_or(0).max(0));
        let rows = qb.build().fetch_all(&self.pool).await.map_err(map_db)?;
        rows.iter().map(tx_from_row).collect()
    }
}
