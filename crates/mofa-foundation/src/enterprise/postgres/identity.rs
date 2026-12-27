//! Identity and audit persistence for [`PostgresEnterpriseStore`].

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    ApiKey, ApiKeyStatus, AuditLog, BillingMode, EnterpriseError, EnterpriseResult, IdentityStore,
    Tenant, TenantStatus, UserAccount, UserRole, UserStatus,
};
use sqlx::Row;
use uuid::Uuid;

use super::{PostgresEnterpriseStore, map_db, parse_currency_str};

pub(super) fn tenant_status_from_str(value: &str) -> EnterpriseResult<TenantStatus> {
    match value {
        "active" => Ok(TenantStatus::Active),
        "suspended" => Ok(TenantStatus::Suspended),
        other => Err(EnterpriseError::Storage(format!(
            "unknown tenant status: {other}"
        ))),
    }
}

pub(super) fn billing_mode_from_str(value: &str) -> EnterpriseResult<BillingMode> {
    match value {
        "user_prepaid" => Ok(BillingMode::UserPrepaid),
        "user_then_tenant" => Ok(BillingMode::UserThenTenant),
        "tenant_pool" => Ok(BillingMode::TenantPool),
        other => Err(EnterpriseError::Storage(format!(
            "unknown billing mode: {other}"
        ))),
    }
}

pub(super) fn user_status_from_str(value: &str) -> EnterpriseResult<UserStatus> {
    match value {
        "active" => Ok(UserStatus::Active),
        "disabled" => Ok(UserStatus::Disabled),
        other => Err(EnterpriseError::Storage(format!(
            "unknown user status: {other}"
        ))),
    }
}

pub(super) fn user_role_from_str(value: &str) -> EnterpriseResult<UserRole> {
    match value {
        "platform_admin" => Ok(UserRole::PlatformAdmin),
        "tenant_admin" => Ok(UserRole::TenantAdmin),
        "member" => Ok(UserRole::Member),
        other => Err(EnterpriseError::Storage(format!(
            "unknown user role: {other}"
        ))),
    }
}

pub(super) fn api_key_status_from_str(value: &str) -> EnterpriseResult<ApiKeyStatus> {
    match value {
        "active" => Ok(ApiKeyStatus::Active),
        "revoked" => Ok(ApiKeyStatus::Revoked),
        "expired" => Ok(ApiKeyStatus::Expired),
        other => Err(EnterpriseError::Storage(format!(
            "unknown api key status: {other}"
        ))),
    }
}

fn tenant_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<Tenant> {
    Ok(Tenant {
        id: row.try_get("id").map_err(map_db)?,
        name: row.try_get("name").map_err(map_db)?,
        slug: row.try_get("slug").map_err(map_db)?,
        status: tenant_status_from_str(
            row.try_get::<String, _>("status").map_err(map_db)?.as_str(),
        )?,
        billing_currency: parse_currency_str(
            row.try_get::<String, _>("billing_currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        billing_mode: billing_mode_from_str(
            row.try_get::<String, _>("billing_mode")
                .map_err(map_db)?
                .as_str(),
        )?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn user_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<UserAccount> {
    Ok(UserAccount {
        id: row.try_get("id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        email: row.try_get("email").map_err(map_db)?,
        display_name: row.try_get("display_name").map_err(map_db)?,
        role: user_role_from_str(row.try_get::<String, _>("role").map_err(map_db)?.as_str())?,
        status: user_status_from_str(row.try_get::<String, _>("status").map_err(map_db)?.as_str())?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn api_key_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<ApiKey> {
    Ok(ApiKey {
        id: row.try_get("id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        user_id: row.try_get("user_id").map_err(map_db)?,
        name: row.try_get("name").map_err(map_db)?,
        key_prefix: row.try_get("key_prefix").map_err(map_db)?,
        key_hash: row.try_get("key_hash").map_err(map_db)?,
        scopes: row.try_get("scopes").map_err(map_db)?,
        status: api_key_status_from_str(
            row.try_get::<String, _>("status").map_err(map_db)?.as_str(),
        )?,
        expires_at: row.try_get("expires_at").map_err(map_db)?,
        last_used_at: row.try_get("last_used_at").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        revoked_at: row.try_get("revoked_at").map_err(map_db)?,
    })
}

fn audit_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<AuditLog> {
    Ok(AuditLog {
        id: row.try_get("id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        actor_type: row.try_get("actor_type").map_err(map_db)?,
        actor_id: row.try_get("actor_id").map_err(map_db)?,
        action: row.try_get("action").map_err(map_db)?,
        resource_type: row.try_get("resource_type").map_err(map_db)?,
        resource_id: row.try_get("resource_id").map_err(map_db)?,
        request_id: row.try_get("request_id").map_err(map_db)?,
        ip: row.try_get("ip").map_err(map_db)?,
        detail: row.try_get("detail").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
    })
}

#[async_trait]
impl IdentityStore for PostgresEnterpriseStore {
    async fn create_tenant(&self, tenant: &Tenant) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_tenant
                (id, name, slug, status, billing_currency, billing_mode, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(tenant.id)
        .bind(&tenant.name)
        .bind(&tenant.slug)
        .bind(tenant.status.as_str())
        .bind(tenant.billing_currency.code())
        .bind(tenant.billing_mode.as_str())
        .bind(tenant.created_at)
        .bind(tenant.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_tenant(&self, id: Uuid) -> EnterpriseResult<Option<Tenant>> {
        let row = sqlx::query("SELECT * FROM mofa_tenant WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(tenant_from_row).transpose()
    }

    async fn get_tenant_by_slug(&self, slug: &str) -> EnterpriseResult<Option<Tenant>> {
        let row = sqlx::query("SELECT * FROM mofa_tenant WHERE slug = $1")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(tenant_from_row).transpose()
    }

    async fn list_tenants(&self) -> EnterpriseResult<Vec<Tenant>> {
        let rows = sqlx::query("SELECT * FROM mofa_tenant ORDER BY created_at DESC")
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?;
        rows.iter().map(tenant_from_row).collect()
    }

    async fn update_tenant(&self, tenant: &Tenant) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_tenant
             SET name = $2, slug = $3, status = $4, billing_currency = $5,
                 billing_mode = $6, updated_at = $7
             WHERE id = $1",
        )
        .bind(tenant.id)
        .bind(&tenant.name)
        .bind(&tenant.slug)
        .bind(tenant.status.as_str())
        .bind(tenant.billing_currency.code())
        .bind(tenant.billing_mode.as_str())
        .bind(tenant.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!("tenant {}", tenant.id)));
        }
        Ok(())
    }

    async fn create_user(&self, user: &UserAccount) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_user
                (id, tenant_id, email, display_name, role, status, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(user.id)
        .bind(user.tenant_id)
        .bind(&user.email)
        .bind(&user.display_name)
        .bind(user.role.as_str())
        .bind(user.status.as_str())
        .bind(user.created_at)
        .bind(user.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_user(&self, id: Uuid) -> EnterpriseResult<Option<UserAccount>> {
        let row = sqlx::query("SELECT * FROM mofa_user WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(user_from_row).transpose()
    }

    async fn get_user_by_email(
        &self,
        tenant_id: Uuid,
        email: &str,
    ) -> EnterpriseResult<Option<UserAccount>> {
        let row = sqlx::query("SELECT * FROM mofa_user WHERE tenant_id = $1 AND email = $2")
            .bind(tenant_id)
            .bind(email.trim().to_lowercase())
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(user_from_row).transpose()
    }

    async fn list_users(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<UserAccount>> {
        let rows = sqlx::query("SELECT * FROM mofa_user WHERE tenant_id = $1 ORDER BY created_at")
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?;
        rows.iter().map(user_from_row).collect()
    }

    async fn update_user(&self, user: &UserAccount) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_user
             SET email = $2, display_name = $3, role = $4, status = $5, updated_at = $6
             WHERE id = $1",
        )
        .bind(user.id)
        .bind(&user.email)
        .bind(&user.display_name)
        .bind(user.role.as_str())
        .bind(user.status.as_str())
        .bind(user.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!("user {}", user.id)));
        }
        Ok(())
    }

    async fn create_api_key(&self, key: &ApiKey) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_api_key
                (id, tenant_id, user_id, name, key_prefix, key_hash, scopes, status,
                 expires_at, last_used_at, created_at, revoked_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(key.id)
        .bind(key.tenant_id)
        .bind(key.user_id)
        .bind(&key.name)
        .bind(&key.key_prefix)
        .bind(&key.key_hash)
        .bind(&key.scopes)
        .bind(key.status.as_str())
        .bind(key.expires_at)
        .bind(key.last_used_at)
        .bind(key.created_at)
        .bind(key.revoked_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_api_key_by_prefix(&self, prefix: &str) -> EnterpriseResult<Option<ApiKey>> {
        let row = sqlx::query("SELECT * FROM mofa_api_key WHERE key_prefix = $1")
            .bind(prefix)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(api_key_from_row).transpose()
    }

    async fn get_api_key(&self, id: Uuid) -> EnterpriseResult<Option<ApiKey>> {
        let row = sqlx::query("SELECT * FROM mofa_api_key WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(api_key_from_row).transpose()
    }

    async fn list_api_keys(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<ApiKey>> {
        let rows =
            sqlx::query("SELECT * FROM mofa_api_key WHERE tenant_id = $1 ORDER BY created_at DESC")
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .map_err(map_db)?;
        rows.iter().map(api_key_from_row).collect()
    }

    async fn update_api_key(&self, key: &ApiKey) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_api_key
             SET name = $2, scopes = $3, status = $4, expires_at = $5, revoked_at = $6
             WHERE id = $1",
        )
        .bind(key.id)
        .bind(&key.name)
        .bind(&key.scopes)
        .bind(key.status.as_str())
        .bind(key.expires_at)
        .bind(key.revoked_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!("api key {}", key.id)));
        }
        Ok(())
    }

    async fn touch_api_key(&self, id: Uuid, at: DateTime<Utc>) -> EnterpriseResult<()> {
        sqlx::query("UPDATE mofa_api_key SET last_used_at = $2 WHERE id = $1")
            .bind(id)
            .bind(at)
            .execute(&self.pool)
            .await
            .map_err(map_db)?;
        Ok(())
    }

    async fn append_audit_log(&self, log: &AuditLog) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_audit_log
                (tenant_id, actor_type, actor_id, action, resource_type, resource_id,
                 request_id, ip, detail, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(log.tenant_id)
        .bind(&log.actor_type)
        .bind(log.actor_id)
        .bind(&log.action)
        .bind(&log.resource_type)
        .bind(&log.resource_id)
        .bind(&log.request_id)
        .bind(&log.ip)
        .bind(&log.detail)
        .bind(log.created_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn list_audit_logs(
        &self,
        tenant_id: Option<Uuid>,
        limit: i64,
        offset: i64,
    ) -> EnterpriseResult<Vec<AuditLog>> {
        let rows = if let Some(tenant_id) = tenant_id {
            sqlx::query(
                "SELECT * FROM mofa_audit_log WHERE tenant_id = $1
                 ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3",
            )
            .bind(tenant_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?
        } else {
            sqlx::query(
                "SELECT * FROM mofa_audit_log ORDER BY created_at DESC, id DESC LIMIT $1 OFFSET $2",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?
        };
        rows.iter().map(audit_from_row).collect()
    }
}
