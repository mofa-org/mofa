//! Tenant, user and API key lifecycle plus request authentication.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    ApiKey, ApiKeyStatus, AuditLog, EnterpriseError, EnterpriseResult, EnterpriseStore, Tenant,
    TenantContext, TenantStatus, UserAccount, UserRole, UserStatus,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{constant_time_eq, random_hex};

/// Result of creating an API key. The plaintext is returned exactly once.
#[derive(Debug, Clone)]
pub struct IssuedApiKey {
    /// Stored key metadata (never includes the plaintext secret).
    pub key: ApiKey,
    /// Full plaintext key in the form `mofa_<prefix>_<secret>`.
    pub plaintext_key: String,
}

/// Identity service: tenants, users, API keys and authentication.
#[derive(Clone)]
pub struct IdentityService {
    store: Arc<dyn EnterpriseStore>,
    bootstrap_admin_key_hash: Option<String>,
}

impl IdentityService {
    /// Create a service backed by `store`.
    pub fn new(store: Arc<dyn EnterpriseStore>) -> Self {
        Self {
            store,
            bootstrap_admin_key_hash: None,
        }
    }

    /// Configure a bootstrap platform-admin API key. Requests presenting this
    /// key authenticate as a platform administrator with all scopes.
    pub fn with_bootstrap_admin_key(mut self, raw_key: impl AsRef<str>) -> Self {
        let hash = hash_api_key(raw_key.as_ref());
        self.bootstrap_admin_key_hash = Some(hash);
        self
    }

    /// Configure the bootstrap admin key from `MOFA_BOOTSTRAP_ADMIN_KEY` if set.
    pub fn from_env_bootstrap(mut self) -> Self {
        if let Ok(key) = std::env::var("MOFA_BOOTSTRAP_ADMIN_KEY")
            && !key.trim().is_empty()
        {
            self = self.with_bootstrap_admin_key(key);
        }
        self
    }

    /// Hash a raw API key with SHA-256 and return lowercase hex.
    pub fn hash_api_key(raw_key: &str) -> String {
        hash_api_key(raw_key)
    }

    /// Create a tenant.
    pub async fn create_tenant(
        &self,
        name: impl Into<String>,
        slug: impl Into<String>,
        billing_currency: mofa_kernel::enterprise::Currency,
    ) -> EnterpriseResult<Tenant> {
        let tenant = Tenant::new(name, slug, billing_currency)?;
        self.store.create_tenant(&tenant).await?;
        Ok(tenant)
    }

    /// Fetch a tenant by ID.
    pub async fn get_tenant(&self, id: Uuid) -> EnterpriseResult<Tenant> {
        self.store
            .get_tenant(id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("tenant {id}")))
    }

    /// List all tenants.
    pub async fn list_tenants(&self) -> EnterpriseResult<Vec<Tenant>> {
        self.store.list_tenants().await
    }

    /// Update a tenant's mutable fields.
    pub async fn update_tenant(&self, tenant: &Tenant) -> EnterpriseResult<()> {
        self.store.update_tenant(tenant).await
    }

    /// Create a user in a tenant.
    pub async fn create_user(
        &self,
        tenant_id: Uuid,
        email: impl Into<String>,
        display_name: impl Into<String>,
        role: UserRole,
    ) -> EnterpriseResult<UserAccount> {
        let tenant = self.get_tenant(tenant_id).await?;
        if tenant.status != TenantStatus::Active {
            return Err(EnterpriseError::Forbidden(
                "tenant is not active".to_string(),
            ));
        }
        let user = UserAccount::new(tenant_id, email, display_name, role)?;
        self.store.create_user(&user).await?;
        Ok(user)
    }

    /// Fetch a user by ID.
    pub async fn get_user(&self, id: Uuid) -> EnterpriseResult<UserAccount> {
        self.store
            .get_user(id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("user {id}")))
    }

    /// List users of a tenant.
    pub async fn list_users(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<UserAccount>> {
        self.store.list_users(tenant_id).await
    }

    /// Update a user.
    pub async fn update_user(&self, user: &UserAccount) -> EnterpriseResult<()> {
        self.store.update_user(user).await
    }

    /// Issue a new API key for a tenant (or user within the tenant).
    ///
    /// The plaintext key is returned exactly once; only the SHA-256 hash and
    /// a public lookup prefix are persisted.
    pub async fn create_api_key(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
        name: impl Into<String>,
        scopes: Vec<String>,
        expires_at: Option<DateTime<Utc>>,
    ) -> EnterpriseResult<IssuedApiKey> {
        let tenant = self.get_tenant(tenant_id).await?;
        if tenant.status != TenantStatus::Active {
            return Err(EnterpriseError::Forbidden(
                "cannot issue keys for a suspended tenant".to_string(),
            ));
        }
        if let Some(uid) = user_id {
            let user = self.get_user(uid).await?;
            if user.tenant_id != tenant_id {
                return Err(EnterpriseError::Forbidden(
                    "user belongs to a different tenant".to_string(),
                ));
            }
            if user.status != UserStatus::Active {
                return Err(EnterpriseError::Forbidden(
                    "cannot issue keys for a disabled user".to_string(),
                ));
            }
        }
        let name = name.into();
        if name.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "API key name must not be empty".to_string(),
            ));
        }
        if let Some(exp) = expires_at
            && exp <= Utc::now()
        {
            return Err(EnterpriseError::InvalidInput(
                "expires_at must be in the future".to_string(),
            ));
        }
        let prefix = random_hex(6);
        let secret = random_hex(24);
        let plaintext_key = format!("mofa_{prefix}_{secret}");
        let now = Utc::now();
        let key = ApiKey {
            id: Uuid::now_v7(),
            tenant_id,
            user_id,
            name,
            key_prefix: prefix,
            key_hash: hash_api_key(&plaintext_key),
            scopes,
            status: ApiKeyStatus::Active,
            expires_at,
            last_used_at: None,
            created_at: now,
            revoked_at: None,
        };
        self.store.create_api_key(&key).await?;
        Ok(IssuedApiKey { key, plaintext_key })
    }

    /// List API keys belonging to a tenant.
    pub async fn list_api_keys(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<ApiKey>> {
        self.store.list_api_keys(tenant_id).await
    }

    /// Revoke an API key. Revoking an already revoked key is idempotent.
    pub async fn revoke_api_key(&self, tenant_id: Uuid, key_id: Uuid) -> EnterpriseResult<ApiKey> {
        let mut key = self
            .store
            .get_api_key(key_id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("api key {key_id}")))?;
        if key.tenant_id != tenant_id {
            return Err(EnterpriseError::Forbidden(
                "API key belongs to a different tenant".to_string(),
            ));
        }
        if key.status == ApiKeyStatus::Revoked {
            return Ok(key);
        }
        key.status = ApiKeyStatus::Revoked;
        key.revoked_at = Some(Utc::now());
        self.store.update_api_key(&key).await?;
        Ok(key)
    }

    /// Authenticate a raw bearer key and build the request [`TenantContext`].
    pub async fn authenticate(&self, raw_key: &str) -> EnterpriseResult<TenantContext> {
        let raw_key = raw_key.trim();
        if raw_key.is_empty() {
            return Err(EnterpriseError::Unauthorized("missing API key".to_string()));
        }

        if let Some(expected_hash) = &self.bootstrap_admin_key_hash {
            let provided_hash = hash_api_key(raw_key);
            if constant_time_eq(provided_hash.as_bytes(), expected_hash.as_bytes()) {
                return Ok(TenantContext {
                    tenant_id: Uuid::nil(),
                    user_id: None,
                    api_key_id: None,
                    roles: vec![UserRole::PlatformAdmin],
                    scopes: vec!["*".to_string()],
                    is_platform_admin: true,
                });
            }
        }

        let Some((prefix, _secret)) = parse_api_key(raw_key) else {
            return Err(EnterpriseError::Unauthorized(
                "malformed API key".to_string(),
            ));
        };

        let key = self
            .store
            .get_api_key_by_prefix(&prefix)
            .await?
            .ok_or_else(|| EnterpriseError::Unauthorized("invalid API key".to_string()))?;

        let provided_hash = hash_api_key(raw_key);
        if !constant_time_eq(provided_hash.as_bytes(), key.key_hash.as_bytes()) {
            return Err(EnterpriseError::Unauthorized("invalid API key".to_string()));
        }
        if key.status != ApiKeyStatus::Active {
            return Err(EnterpriseError::Unauthorized(
                "API key is revoked".to_string(),
            ));
        }
        let now = Utc::now();
        if let Some(expires_at) = key.expires_at
            && expires_at <= now
        {
            return Err(EnterpriseError::Unauthorized(
                "API key has expired".to_string(),
            ));
        }

        let tenant =
            self.store.get_tenant(key.tenant_id).await?.ok_or_else(|| {
                EnterpriseError::Unauthorized("tenant no longer exists".to_string())
            })?;
        if tenant.status != TenantStatus::Active {
            return Err(EnterpriseError::Unauthorized(
                "tenant is suspended".to_string(),
            ));
        }

        let mut roles = Vec::new();
        if let Some(user_id) = key.user_id {
            let user = self.store.get_user(user_id).await?.ok_or_else(|| {
                EnterpriseError::Unauthorized("user no longer exists".to_string())
            })?;
            if user.tenant_id != key.tenant_id {
                return Err(EnterpriseError::Unauthorized(
                    "API key user/tenant mismatch".to_string(),
                ));
            }
            if user.status != UserStatus::Active {
                return Err(EnterpriseError::Unauthorized(
                    "user account is disabled".to_string(),
                ));
            }
            roles.push(user.role);
        }

        self.store.touch_api_key(key.id, now).await?;
        let is_platform_admin = roles.contains(&UserRole::PlatformAdmin);
        Ok(TenantContext {
            tenant_id: key.tenant_id,
            user_id: key.user_id,
            api_key_id: Some(key.id),
            roles,
            scopes: key.scopes,
            is_platform_admin,
        })
    }

    /// Append an audit-log record, filling in defaults for the timestamp.
    #[allow(clippy::too_many_arguments)]
    pub async fn audit(
        &self,
        tenant_id: Option<Uuid>,
        actor_type: &str,
        actor_id: Option<Uuid>,
        action: &str,
        resource_type: &str,
        resource_id: &str,
        request_id: Option<String>,
        ip: Option<String>,
        detail: Option<serde_json::Value>,
    ) -> EnterpriseResult<()> {
        let log = AuditLog {
            id: 0,
            tenant_id,
            actor_type: actor_type.to_string(),
            actor_id,
            action: action.to_string(),
            resource_type: resource_type.to_string(),
            resource_id: resource_id.to_string(),
            request_id,
            ip,
            detail,
            created_at: Utc::now(),
        };
        self.store.append_audit_log(&log).await
    }
}

fn hash_api_key(raw_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_key.as_bytes());
    hex::encode(hasher.finalize())
}

fn parse_api_key(raw_key: &str) -> Option<(String, String)> {
    let rest = raw_key.strip_prefix("mofa_")?;
    let (prefix, secret) = rest.split_once('_')?;
    if prefix.is_empty() || secret.is_empty() {
        return None;
    }
    if !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some((prefix.to_string(), secret.to_string()))
}
