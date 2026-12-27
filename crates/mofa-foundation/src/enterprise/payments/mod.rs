//! Payment channel integrations: Alipay (RSA2) and WeChat Pay v3.
//!
//! Secrets are always loaded from environment variables or key files and are
//! never written to the database or logs. Cryptographic primitives come from
//! the `rsa` and `aes-gcm` crates.

pub mod alipay;
pub mod wechat;

pub use alipay::{AlipayChannel, AlipayConfig};
pub use wechat::{WechatPayChannel, WechatPayConfig};

#[cfg(test)]
mod tests;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use mofa_kernel::enterprise::PaymentChannelError;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::{Signature, SigningKey, VerifyingKey};
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey};
use rsa::signature::{SignatureEncoding, Signer, Verifier};
use rsa::{RsaPrivateKey, RsaPublicKey};
use sha2::Sha256;

/// Parse an RSA private key PEM (PKCS#8 or PKCS#1).
pub(crate) fn parse_rsa_private_key(pem: &str) -> Result<RsaPrivateKey, PaymentChannelError> {
    let pem = normalize_pem(pem);
    RsaPrivateKey::from_pkcs8_pem(&pem)
        .or_else(|_| RsaPrivateKey::from_pkcs1_pem(&pem))
        .map_err(|e| PaymentChannelError::Config(format!("invalid RSA private key: {e}")))
}

/// Parse an RSA public key PEM (SubjectPublicKeyInfo or PKCS#1).
pub(crate) fn parse_rsa_public_key(pem: &str) -> Result<RsaPublicKey, PaymentChannelError> {
    let pem = normalize_pem(pem);
    RsaPublicKey::from_public_key_pem(&pem)
        .or_else(|_| {
            use rsa::pkcs1::DecodeRsaPublicKey;
            RsaPublicKey::from_pkcs1_pem(&pem)
        })
        .map_err(|e| PaymentChannelError::Config(format!("invalid RSA public key: {e}")))
}

fn normalize_pem(pem: &str) -> String {
    // Environment variables often contain literal `\n` sequences.
    pem.trim().replace("\\n", "\n")
}

/// Sign `message` with RSA-SHA256 (PKCS#1 v1.5) and return base64.
pub(crate) fn rsa_sign_sha256_b64(
    private_key_pem: &str,
    message: &[u8],
) -> Result<String, PaymentChannelError> {
    let key = parse_rsa_private_key(private_key_pem)?;
    let signing_key = SigningKey::<Sha256>::new(key);
    let signature: Signature = signing_key.sign(message);
    Ok(STANDARD.encode(signature.to_bytes()))
}

/// Verify a base64 RSA-SHA256 (PKCS#1 v1.5) signature.
pub(crate) fn rsa_verify_sha256_b64(
    public_key_pem: &str,
    message: &[u8],
    signature_b64: &str,
) -> Result<(), PaymentChannelError> {
    let key = parse_rsa_public_key(public_key_pem)?;
    let verifying_key = VerifyingKey::<Sha256>::new(key);
    let signature_bytes = STANDARD
        .decode(signature_b64.trim())
        .map_err(|e| PaymentChannelError::Signature(format!("invalid base64 signature: {e}")))?;
    let signature = Signature::try_from(signature_bytes.as_slice())
        .map_err(|e| PaymentChannelError::Signature(format!("invalid signature encoding: {e}")))?;
    verifying_key
        .verify(message, &signature)
        .map_err(|_| PaymentChannelError::Signature("signature mismatch".to_string()))
}

/// Parse a decimal fiat string (e.g. `"12.34"`) into minor units without
/// floating point arithmetic.
pub(crate) fn parse_fiat_to_minor(input: &str) -> Result<i64, PaymentChannelError> {
    let value = input.trim();
    if value.is_empty() || value.starts_with('-') || value.starts_with('+') {
        return Err(PaymentChannelError::InvalidCallback(format!(
            "invalid fiat amount: {input}"
        )));
    }
    let mut parts = value.split('.');
    let integer_part = parts.next().unwrap_or("");
    let fraction_part = parts.next();
    if parts.next().is_some() {
        return Err(PaymentChannelError::InvalidCallback(format!(
            "invalid fiat amount: {input}"
        )));
    }
    if integer_part.is_empty() || !integer_part.chars().all(|c| c.is_ascii_digit()) {
        return Err(PaymentChannelError::InvalidCallback(format!(
            "invalid fiat amount: {input}"
        )));
    }
    let integer: i64 = integer_part.parse().map_err(|_| {
        PaymentChannelError::InvalidCallback(format!("fiat amount overflow: {input}"))
    })?;
    let fraction_minor: i64 = match fraction_part {
        None | Some("") => 0,
        Some(frac) => {
            if !frac.chars().all(|c| c.is_ascii_digit()) || frac.len() > 2 {
                return Err(PaymentChannelError::InvalidCallback(format!(
                    "invalid fiat fraction: {input}"
                )));
            }
            let padded = format!("{frac:0<2}");
            padded.parse::<i64>().map_err(|_| {
                PaymentChannelError::InvalidCallback(format!("invalid amount: {input}"))
            })?
        }
    };
    integer
        .checked_mul(100)
        .and_then(|v| v.checked_add(fraction_minor))
        .ok_or_else(|| {
            PaymentChannelError::InvalidCallback(format!("fiat amount overflow: {input}"))
        })
}

/// Format minor units as a two-decimal fiat string.
pub(crate) fn minor_to_fiat(minor: i64) -> String {
    format!("{}.{:02}", minor / 100, minor % 100)
}

/// Parse `application/x-www-form-urlencoded` form data into decoded key/value
/// pairs. When `lowercase_keys` is true, header names are normalized.
pub(crate) fn parse_form_body(body: &str) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        // `application/x-www-form-urlencoded` encodes spaces as `+`.
        let key = key.replace('+', " ");
        let value = value.replace('+', " ");
        let key = urlencoding::decode(&key)
            .map(|c| c.into_owned())
            .unwrap_or(key);
        let value = urlencoding::decode(&value)
            .map(|c| c.into_owned())
            .unwrap_or(value);
        map.insert(key, value);
    }
    map
}

/// Read a PEM/secret value from `value_env`, falling back to the contents of
/// the file path in `path_env`. Returns `None` when neither is set.
pub(crate) fn env_secret(value_env: &str, path_env: &str) -> Option<String> {
    if let Ok(value) = std::env::var(value_env)
        && !value.trim().is_empty()
    {
        return Some(value);
    }
    if let Ok(path) = std::env::var(path_env)
        && !path.trim().is_empty()
        && let Ok(contents) = std::fs::read_to_string(&path)
    {
        return Some(contents);
    }
    None
}

/// Normalize callback headers to lowercase names.
pub(crate) fn lowercase_headers(
    headers: &std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect()
}
