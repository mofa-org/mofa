//! Credential reference resolvers.
//!
//! References are resolved lazily at connection time; plaintext secrets are
//! never stored in data source records or included in error messages.

use async_trait::async_trait;
use mofa_kernel::data::{DataError, DataResult, SecretResolver};
use std::collections::HashMap;

/// Resolves `env:VARIABLE_NAME` references from the process environment.
pub struct EnvSecretResolver;

#[async_trait]
impl SecretResolver for EnvSecretResolver {
    async fn resolve(&self, reference: &str) -> DataResult<String> {
        let name = reference.strip_prefix("env:").ok_or_else(|| {
            DataError::InvalidInput(
                "credential_ref must use a supported scheme (e.g. env:VARIABLE_NAME)".to_string(),
            )
        })?;
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(DataError::InvalidInput(
                "invalid environment variable name in credential_ref".to_string(),
            ));
        }
        match std::env::var(name) {
            Ok(value) if !value.is_empty() => Ok(value),
            _ => Err(DataError::Unauthorized(format!(
                "credential reference could not be resolved: {reference}"
            ))),
        }
    }
}

/// In-memory resolver for tests and embedded secret managers.
pub struct MapSecretResolver {
    secrets: HashMap<String, String>,
}

impl MapSecretResolver {
    /// Build a resolver from reference -> secret pairs.
    pub fn new(secrets: HashMap<String, String>) -> Self {
        Self { secrets }
    }
}

#[async_trait]
impl SecretResolver for MapSecretResolver {
    async fn resolve(&self, reference: &str) -> DataResult<String> {
        self.secrets
            .get(reference)
            .filter(|value| !value.is_empty())
            .cloned()
            .ok_or_else(|| {
                DataError::Unauthorized(format!(
                    "credential reference could not be resolved: {reference}"
                ))
            })
    }
}
