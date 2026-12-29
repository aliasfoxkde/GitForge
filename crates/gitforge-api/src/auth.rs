//! API authentication

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::Utc;
use gitforge_common::{Error, UserId};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// JWT bearer lifetime (7 days). The separate 30-day refresh credential
/// remains revocable and rotates on use; the longer access window reduces
/// reauthentication churn for API clients that cannot refresh automatically.
pub const ACCESS_TTL_SECS: i64 = 7 * 86_400;

/// Refresh-credential lifetime (30 days). Stored server-side as a SHA-256
/// digest and rotated on every use, so the plaintext lives only on the
/// client and revocation is immediate.
pub const REFRESH_TTL_SECS: i64 = 30 * 86_400;

/// JWT claims for API authentication
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    /// Subject (user ID)
    pub sub: String,
    /// User ID
    pub user_id: UserId,
    /// Username
    pub username: String,
    /// Role
    pub role: String,
    /// Expiration time (as UTC timestamp)
    pub exp: i64,
    /// Issued at
    pub iat: i64,
}

impl Claims {
    /// Create new claims
    pub fn new(user_id: UserId, username: &str, role: &str, expiry_hours: i64) -> Self {
        let now = Utc::now();
        Self {
            sub: user_id.to_string(),
            user_id,
            username: username.to_string(),
            role: role.to_string(),
            exp: now.timestamp() + (expiry_hours * 3600),
            iat: now.timestamp(),
        }
    }

    /// Check if the token is expired
    pub fn is_expired(&self) -> bool {
        Utc::now().timestamp() > self.exp
    }
}

/// Failed-attempt budget before an account is locked out.
pub const MAX_LOGIN_FAILURES: u32 = 5;
/// How long an account stays locked after the budget is exhausted.
pub const LOGIN_LOCKOUT_SECS: u64 = 300;

#[derive(Debug, Default)]
struct LockoutEntry {
    failures: u32,
    locked_until_ms: Option<i64>,
}

/// In-memory per-account login lockout, shared across request handlers via
/// `ApiAuth` (the map is a `Mutex<HashMap<..>>` behind `Arc`, so `Clone` on
/// `ApiAuth` clones the handle, not the map).
///
/// Failure counting is limited to accounts that exist: a password check
/// against an unknown username must not turn into a lockout for that name
/// (the F9 rate limiter still bounds the spray at the transport level).
/// Entries are cleared on success and reset when the lockout expires; the
/// map holds only live targeted accounts.
pub struct LoginLockout {
    entries: Mutex<HashMap<String, LockoutEntry>>,
}

impl Default for LoginLockout {
    fn default() -> Self {
        Self::new()
    }
}

impl LoginLockout {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn now_ms() -> i64 {
        Utc::now().timestamp_millis()
    }

    /// Remaining lockout in seconds for `username`, or None when not locked.
    /// An expired lockout is reset in place so the counter restarts clean.
    fn remaining(&self, username: &str) -> Option<u64> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Self::now_ms();
        let entry = entries.entry(username.to_string()).or_default();
        if let Some(locked_until) = entry.locked_until_ms {
            if locked_until > now {
                return Some(((locked_until - now) as u64).div_ceil(1000));
            }
            entry.failures = 0;
            entry.locked_until_ms = None;
        }
        None
    }

    /// Record a failed verification for an existing account.
    fn record_failure(&self, username: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.entry(username.to_string()).or_default();
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= MAX_LOGIN_FAILURES && entry.locked_until_ms.is_none() {
            entry.locked_until_ms = Some(Self::now_ms() + LOGIN_LOCKOUT_SECS as i64 * 1000);
        }
    }

    /// Clear failure state after a successful login.
    fn record_success(&self, username: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.remove(username);
    }
}

/// API authentication handler
#[derive(Clone)]
pub struct ApiAuth {
    #[allow(dead_code)]
    jwt_secret: String,
    encoding_key: EncodingKey,
    decoding_key: DecodingKey,
    lockout: std::sync::Arc<LoginLockout>,
}

impl ApiAuth {
    /// Create a new API authenticator
    ///
    /// # Panics
    ///
    /// Panics if `jwt_secret` is empty. In production, the secret is
    /// validated by `require_strong_jwt_secret` before `ApiServer::new` is
    /// called; tests always use non-empty secrets.
    #[allow(clippy::expect_used)]
    pub fn new(jwt_secret: &str) -> Self {
        let encoding_key = EncodingKey::from_secret(jwt_secret.as_bytes())
            .expect("JWT secret must be non-empty (validated at startup)");
        let decoding_key = DecodingKey::from_secret(jwt_secret.as_bytes())
            .expect("JWT secret must be non-empty (validated at startup)");

        Self {
            jwt_secret: jwt_secret.to_string(),
            encoding_key,
            decoding_key,
            lockout: std::sync::Arc::new(LoginLockout::new()),
        }
    }

    /// Remaining seconds an account is locked (None = not locked).
    pub fn lockout_remaining(&self, username: &str) -> Option<u64> {
        self.lockout.remaining(username)
    }

    /// Record a failed verification for an existing account.
    pub fn record_login_failure(&self, username: &str) {
        self.lockout.record_failure(username);
    }

    /// Clear failure state after a successful login.
    pub fn record_login_success(&self, username: &str) {
        self.lockout.record_success(username);
    }

    /// Generate a JWT token for a user
    pub fn generate_token(
        &self,
        user_id: UserId,
        username: &str,
        role: &str,
    ) -> Result<String, Error> {
        let claims = Claims::new(user_id, username, role, ACCESS_TTL_SECS / 3600);

        let token = encode(&Header::default(), &claims, &self.encoding_key)
            .map_err(|e| Error::auth(format!("failed to generate token: {e}")))?;

        Ok(token)
    }

    /// Validate and decode a JWT token
    pub fn validate_token(&self, token: &str) -> Result<Claims, Error> {
        let token_data = decode::<Claims>(token, &self.decoding_key, &Validation::default())
            .map_err(|e| Error::auth(format!("invalid token: {e}")))?;

        let claims = token_data.claims;

        if claims.is_expired() {
            return Err(Error::auth("token expired".to_string()));
        }

        Ok(claims)
    }

    /// Extract token from Authorization header
    pub fn extract_token(auth_header: &str) -> Option<&str> {
        auth_header.strip_prefix("Bearer ")
    }

    /// Cheap pre-check that can only ever short-circuit a rejection.
    ///
    /// Rejects a token for structural reasons (not 3 segments) or when the
    /// base64url payload is decodable and its `exp` is already past — both
    /// cases `validate_token` would reject too. A token that passes this
    /// check still goes through the signature-verified `validate_token`;
    /// nothing here ever grants access. The middleware uses it to keep
    /// malformed/expired requests off the full decode path.
    pub fn fast_path_precheck(&self, token: &str) -> Result<(), Error> {
        let mut segments = token.split('.');
        let header = segments.next().unwrap_or_default();
        let payload_b64 = segments.next().unwrap_or_default();
        let signature = segments.next().unwrap_or_default();
        if header.is_empty()
            || payload_b64.is_empty()
            || signature.is_empty()
            || segments.next().is_some()
        {
            return Err(Error::auth("invalid token: not a JWT".to_string()));
        }
        if URL_SAFE_NO_PAD.decode(header).is_err() {
            return Err(Error::auth("invalid token: bad header".to_string()));
        }
        // Cheap exp scan. Anything not statically provable to be expired
        // falls through to the full decode.
        if let Some(exp) = extract_exp_from_payload_b64(payload_b64) {
            if Utc::now().timestamp() > exp {
                return Err(Error::auth("token expired".to_string()));
            }
        }
        Ok(())
    }
}

/// Extract the `exp` value from a base64url JWT payload without decoding
/// the rest of the JSON. Deliberately naive: it only feeds the rejection
/// fast-path, which never grants access, so a false negative (no exp found)
/// is safe and a false positive is caught by `validate_token`.
fn extract_exp_from_payload_b64(payload_b64: &str) -> Option<i64> {
    let payload = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let text = String::from_utf8_lossy(&payload);
    let key = "\"exp\"";
    let start = text.find(key)?;
    let rest = &text[start + key.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let end = after
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(after.len());
    after[..end].parse::<i64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_claims_creation() {
        let user_id = UserId::new();
        let claims = Claims::new(user_id, "user1", "developer", 2);
        assert_eq!(claims.username, "user1");
        assert_eq!(claims.role, "developer");
    }

    #[test]
    fn test_claims_expiry() {
        let claims = Claims::new(UserId::new(), "test", "admin", 1);
        assert!(!claims.is_expired());

        let expired_claims = Claims {
            exp: Utc::now().timestamp() - 3600,
            iat: Utc::now().timestamp() - 7200,
            ..claims
        };
        assert!(expired_claims.is_expired());
    }

    #[test]
    fn test_token_generation_and_validation() {
        let auth = ApiAuth::new("test-secret");
        let user_id = UserId::new();

        let token = auth.generate_token(user_id, "testuser", "admin").unwrap();
        assert!(!token.is_empty());

        let claims = auth.validate_token(&token).unwrap();
        assert_eq!(claims.username, "testuser");
        assert_eq!(claims.role, "admin");
        assert_eq!(claims.exp - claims.iat, ACCESS_TTL_SECS);
    }

    #[test]
    fn test_extract_token() {
        assert_eq!(ApiAuth::extract_token("Bearer abc123"), Some("abc123"));
        assert_eq!(ApiAuth::extract_token("abc123"), None);
        assert_eq!(ApiAuth::extract_token("Basic abc"), None);
    }

    #[test]
    fn test_invalid_token() {
        let auth = ApiAuth::new("test-secret");
        let result = auth.validate_token("invalid.token.here");
        assert!(result.is_err());
    }

    #[test]
    fn test_wrong_secret_validation() {
        let auth1 = ApiAuth::new("secret1");
        let auth2 = ApiAuth::new("secret2");
        let user_id = UserId::new();
        let token = auth1.generate_token(user_id, "testuser", "admin").unwrap();
        let result = auth2.validate_token(&token);
        assert!(result.is_err());
    }

    #[test]
    fn test_claims_with_different_roles() {
        let user_id = UserId::new();
        let admin_claims = Claims::new(user_id, "admin", "admin", 24);
        let user_claims = Claims::new(user_id, "user", "user", 24);
        assert_eq!(admin_claims.role, "admin");
        assert_eq!(user_claims.role, "user");
    }

    #[test]
    fn test_claims_debug() {
        let claims = Claims::new(UserId::new(), "test", "admin", 1);
        let debug_str = format!("{claims:?}");
        assert!(debug_str.contains("test"));
    }

    #[test]
    fn test_token_with_long_expiry() {
        let auth = ApiAuth::new("test-secret");
        let user_id = UserId::new();
        let token = auth.generate_token(user_id, "user", "admin").unwrap();
        let claims = auth.validate_token(&token).unwrap();
        // Token should be valid and not expired
        assert!(!claims.is_expired());
    }

    #[test]
    fn test_fast_path_precheck_accepts_valid_token() {
        let auth = ApiAuth::new("test-secret");
        let token = auth
            .generate_token(UserId::new(), "testuser", "admin")
            .unwrap();
        assert!(auth.fast_path_precheck(&token).is_ok());
    }

    #[test]
    fn test_fast_path_precheck_rejects_malformed() {
        let auth = ApiAuth::new("test-secret");
        // Too few segments
        assert!(auth.fast_path_precheck("only-one-segment").is_err());
        // Too many segments
        assert!(auth.fast_path_precheck("a.b.c.d").is_err());
        // Empty signature
        assert!(auth.fast_path_precheck("a.b.").is_err());
        // Header does not base64url-decode
        assert!(auth.fast_path_precheck("!!!.b.c").is_err());
    }

    #[test]
    fn test_fast_path_precheck_rejects_expired_token() {
        let auth = ApiAuth::new("test-secret");
        let user_id = UserId::new();
        // Forge a structurally valid, definitely-expired token. The full
        // validator will reject it too; the fast-path must get there
        // without a full decode.
        let claims = Claims {
            sub: user_id.to_string(),
            user_id,
            username: "expired-user".to_string(),
            role: "developer".to_string(),
            exp: Utc::now().timestamp() - 60,
            iat: Utc::now().timestamp() - 3600,
        };
        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret("test-secret".as_bytes())
                .expect("test secret is non-empty"),
        )
        .unwrap();
        assert!(auth.fast_path_precheck(&token).is_err());
    }

    #[test]
    fn test_fast_path_precheck_falls_through_when_exp_unreadable() {
        // A payload that decodes but has no readable exp must pass the
        // pre-check so the full decode decides — never reject on the
        // hope of a bad scan.
        let auth = ApiAuth::new("test-secret");
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":"x","iat":123}"#);
        let token = format!("{payload}.{payload}.{payload}");
        assert!(auth.fast_path_precheck(&token).is_ok());
    }

    #[test]
    fn test_lockout_locks_after_budget_and_clears_on_success() {
        let auth = ApiAuth::new("test-secret");
        assert_eq!(auth.lockout_remaining("user1"), None);
        for _ in 0..MAX_LOGIN_FAILURES - 1 {
            auth.record_login_failure("user1");
        }
        // Budget not exhausted yet — still not locked.
        assert_eq!(auth.lockout_remaining("user1"), None);
        auth.record_login_failure("user1");
        let remaining = auth
            .lockout_remaining("user1")
            .expect("account must be locked");
        assert!(remaining > 0 && remaining <= LOGIN_LOCKOUT_SECS);
        // Success clears the budget and the lock.
        auth.record_login_success("user1");
        assert_eq!(auth.lockout_remaining("user1"), None);
    }

    #[test]
    fn test_lockout_is_per_account() {
        let auth = ApiAuth::new("test-secret");
        for _ in 0..MAX_LOGIN_FAILURES {
            auth.record_login_failure("attacker-target");
        }
        assert!(auth.lockout_remaining("attacker-target").is_some());
        // A different account is untouched.
        assert_eq!(auth.lockout_remaining("other-user"), None);
    }

    #[test]
    fn test_claims_iat_and_exp() {
        let before = Utc::now().timestamp();
        let claims = Claims::new(UserId::new(), "test", "admin", 2);
        let after = Utc::now().timestamp();
        // iat should be current time
        assert!(claims.iat >= before);
        assert!(claims.iat <= after);
        // exp should be iat + 2 hours
        assert_eq!(claims.exp, claims.iat + (2 * 3600));
    }
}
