use std::{
    collections::HashMap,
    net::IpAddr,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

const SESSION_PREFIX: &str = "ec_v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionClaims {
    pub sub: String,
    pub iat: u64,
    pub exp: u64,
}

/// Per-device token registry loaded from JSON (`{ "device_id": "sha256_hex" }`)
/// with an optional fallback shared device token for local/dev setups.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub device_hashes: HashMap<String, String>,
    pub fallback_device_token: Option<String>,
    pub access_token: String,
    pub session_secret: Vec<u8>,
    pub session_ttl_secs: u64,
}

impl AuthConfig {
    pub fn load_device_hashes(path: &Path) -> anyhow::Result<HashMap<String, String>> {
        let raw = std::fs::read_to_string(path)?;
        let map: HashMap<String, String> = serde_json::from_str(&raw)?;
        Ok(map
            .into_iter()
            .map(|(k, v)| (k, v.trim().to_lowercase()))
            .collect())
    }

    pub fn verify_device(&self, device_id: &str, candidate_token: &str) -> bool {
        if let Some(expected_hash) = self.device_hashes.get(device_id) {
            let candidate_hash = sha256_hex(candidate_token);
            return constant_time_eq(expected_hash.as_bytes(), candidate_hash.as_bytes());
        }
        if let Some(ref fallback) = self.fallback_device_token {
            return constant_time_eq(fallback.as_bytes(), candidate_token.as_bytes());
        }
        false
    }

    pub fn verify_access_token(&self, candidate: &str) -> bool {
        constant_time_eq(self.access_token.as_bytes(), candidate.as_bytes())
    }

    /// Verifies either a signed short-lived session token (`ec_v1.<payload>.<sig>`)
    /// or the raw access token.
    pub fn verify_browser_credential(&self, credential: &str) -> bool {
        if credential.starts_with(SESSION_PREFIX) {
            return self.verify_session_token(credential).is_ok();
        }
        self.verify_access_token(credential)
    }

    pub fn issue_session_token(&self, subject: &str) -> anyhow::Result<(String, u64)> {
        let now = unix_now_secs();
        let exp = now + self.session_ttl_secs;
        let claims = SessionClaims {
            sub: subject.to_string(),
            iat: now,
            exp,
        };
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?);
        let sig = self.sign_payload(&payload_b64)?;
        Ok((format!("{SESSION_PREFIX}.{payload_b64}.{sig}"), exp))
    }

    pub fn verify_session_token(&self, token: &str) -> Result<SessionClaims, &'static str> {
        let mut parts = token.split('.');
        let prefix = parts.next().ok_or("missing prefix")?;
        let payload_b64 = parts.next().ok_or("missing payload")?;
        let sig_b64 = parts.next().ok_or("missing signature")?;
        if parts.next().is_some() || prefix != SESSION_PREFIX {
            return Err("malformed token");
        }

        let expected_sig = self
            .sign_payload(payload_b64)
            .map_err(|_| "signing error")?;
        if !constant_time_eq(expected_sig.as_bytes(), sig_b64.as_bytes()) {
            return Err("invalid signature");
        }

        let payload_bytes = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| "invalid base64")?;
        let claims: SessionClaims =
            serde_json::from_slice(&payload_bytes).map_err(|_| "invalid claims")?;

        if unix_now_secs() > claims.exp {
            return Err("session expired");
        }
        Ok(claims)
    }

    fn sign_payload(&self, payload_b64: &str) -> anyhow::Result<String> {
        let mut mac = HmacSha256::new_from_slice(&self.session_secret)?;
        mac.update(payload_b64.as_bytes());
        Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
    }
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Simple sliding-window failed-attempt rate limiter per client IP.
pub struct AuthRateLimiter {
    max_failures: u32,
    window: Duration,
    entries: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

impl AuthRateLimiter {
    pub fn new(max_failures: u32, window: Duration) -> Self {
        Self {
            max_failures,
            window,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_blocked(&self, ip: IpAddr) -> bool {
        let mut map = self.entries.lock().unwrap();
        if let Some((count, started)) = map.get(&ip) {
            if started.elapsed() > self.window {
                map.remove(&ip);
                return false;
            }
            return *count >= self.max_failures;
        }
        false
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let mut map = self.entries.lock().unwrap();
        let entry = map.entry(ip).or_insert((0, Instant::now()));
        if entry.1.elapsed() > self.window {
            *entry = (1, Instant::now());
        } else {
            entry.0 += 1;
        }
    }

    pub fn clear(&self, ip: IpAddr) {
        self.entries.lock().unwrap().remove(&ip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn test_auth() -> AuthConfig {
        let mut hashes = HashMap::new();
        hashes.insert("jetson-1".into(), sha256_hex("secret-j1"));
        AuthConfig {
            device_hashes: hashes,
            fallback_device_token: Some("shared-fallback".into()),
            access_token: "browser-master-token".into(),
            session_secret: b"0123456789abcdef0123456789abcdef".to_vec(),
            session_ttl_secs: 60,
        }
    }

    #[test]
    fn per_device_hash_enforces_device_isolation() {
        let auth = test_auth();
        assert!(auth.verify_device("jetson-1", "secret-j1"));
        // Fallback shared secret must NOT bypass an explicitly registered device
        assert!(!auth.verify_device("jetson-1", "shared-fallback"));
        assert!(!auth.verify_device("jetson-1", "wrong"));
        // Unlisted device falls back to shared token if configured
        assert!(auth.verify_device("ubuntu-2", "shared-fallback"));
    }

    #[test]
    fn session_token_issue_verify_and_tamper_check() {
        let auth = test_auth();
        let (token, _) = auth.issue_session_token("browser").unwrap();
        assert!(auth.verify_browser_credential(&token));

        let tampered = format!("{token}x");
        assert!(auth.verify_session_token(&tampered).is_err());
        assert!(!auth.verify_browser_credential(&tampered));
    }

    #[test]
    fn rate_limiter_blocks_after_threshold() {
        let limiter = AuthRateLimiter::new(3, Duration::from_secs(60));
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
        assert!(!limiter.is_blocked(ip));
        limiter.record_failure(ip);
        limiter.record_failure(ip);
        assert!(!limiter.is_blocked(ip));
        limiter.record_failure(ip);
        assert!(limiter.is_blocked(ip));
        limiter.clear(ip);
        assert!(!limiter.is_blocked(ip));
    }
}
