use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SecretError {
    #[error("token must not be empty")]
    Empty,
    #[error("ndappx bearer token must be 43 base64url characters decoding to 32 bytes")]
    InvalidNdappxToken,
}

/// An in-memory secret token that never prints its contents in `Debug`
/// and intentionally does not implement `Display` or `Serialize`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(String);

impl SecretToken {
    /// Constructs a generic non-empty secret token (e.g. a Jupyter session token).
    pub fn new(value: impl Into<String>) -> Result<Self, SecretError> {
        let s = value.into();
        if s.trim().is_empty() {
            return Err(SecretError::Empty);
        }
        Ok(Self(s))
    }

    /// Validates an `ndappx` v1 bearer token: exactly 43 unpadded base64url
    /// characters decoding to 32 random bytes (256 bits).
    pub fn parse_ndappx_bearer(value: &str) -> Result<Self, SecretError> {
        if value.len() != 43 {
            return Err(SecretError::InvalidNdappxToken);
        }
        let decoded = URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|_| SecretError::InvalidNdappxToken)?;
        if decoded.len() != 32 {
            return Err(SecretError::InvalidNdappxToken);
        }
        Ok(Self(value.to_owned()))
    }

    /// Exposes the underlying secret only at the transport boundary.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken([REDACTED])")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_secret_contents() {
        let tok = SecretToken::new("super-secret-value").unwrap();
        let rendered = format!("{tok:?}");
        assert_eq!(rendered, "SecretToken([REDACTED])");
        assert!(!rendered.contains("super-secret-value"));
    }

    #[test]
    fn ndappx_bearer_requires_32_decoded_bytes() {
        let valid = URL_SAFE_NO_PAD.encode([7u8; 32]);
        assert_eq!(valid.len(), 43);
        let parsed = SecretToken::parse_ndappx_bearer(&valid).unwrap();
        assert_eq!(parsed.expose(), valid);

        assert_eq!(
            SecretToken::parse_ndappx_bearer("too-short"),
            Err(SecretError::InvalidNdappxToken)
        );
        let padded = format!("{valid}=");
        assert_eq!(
            SecretToken::parse_ndappx_bearer(&padded),
            Err(SecretError::InvalidNdappxToken)
        );
    }
}
