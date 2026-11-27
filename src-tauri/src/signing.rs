use base64::Engine;
use reqwest::Url;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const NONCE_ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const EXPIRY_MARGIN_MS: i64 = 60_000;

#[derive(Clone, PartialEq)]
pub struct Credentials {
    pub access_token: String,
    pub mac_key: String,
    pub diff_ms: i64,
    pub expires_at_ms: Option<i64>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("mac_key", &"<redacted>")
            .field("diff_ms", &self.diff_ms)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

impl Credentials {
    pub fn is_valid_at(&self, now: i64) -> bool {
        !self.access_token.is_empty()
            && !self.mac_key.is_empty()
            && self
                .expires_at_ms
                .map_or(true, |expires| expires - EXPIRY_MARGIN_MS > now)
    }

    pub fn is_valid(&self) -> bool {
        self.is_valid_at(now_ms())
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn parse_json_object(value: &Value) -> Option<serde_json::Map<String, Value>> {
    match value {
        Value::Object(map) => Some(map.clone()),
        Value::String(text) => match serde_json::from_str::<Value>(text).ok()? {
            Value::Object(map) => Some(map),
            _ => None,
        },
        _ => None,
    }
}

pub fn parse_expires_at(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    let text = value.as_str()?.trim();
    let bytes = text.as_bytes();
    let normalized = if bytes.len() > 5
        && matches!(bytes[bytes.len() - 5], b'+' | b'-')
        && bytes[bytes.len() - 4..].iter().all(u8::is_ascii_digit)
    {
        format!("{}:{}", &text[..text.len() - 2], &text[text.len() - 2..])
    } else {
        text.to_string()
    };
    let parsed =
        time::OffsetDateTime::parse(&normalized, &time::format_description::well_known::Rfc3339)
            .ok()?;
    Some((parsed.unix_timestamp_nanos() / 1_000_000) as i64)
}

// The platform stores the token as JSON, sometimes wrapped in {"value": "<json>"}.
pub fn parse_credentials(raw: &str) -> Option<Credentials> {
    let mut current = parse_json_object(&Value::String(raw.to_string()))?;
    for _ in 0..4 {
        let token = current.get("access_token").and_then(Value::as_str);
        let mac_key = current.get("mac_key").and_then(Value::as_str);
        if let (Some(token), Some(mac_key)) = (token, mac_key) {
            if token.is_empty() || mac_key.is_empty() {
                return None;
            }
            let diff_ms = match current.get("diff") {
                Some(Value::Number(number)) => number.as_f64().unwrap_or_default() as i64,
                Some(Value::String(text)) => text.trim().parse().unwrap_or_default(),
                _ => 0,
            };
            return Some(Credentials {
                access_token: token.to_string(),
                mac_key: mac_key.to_string(),
                diff_ms,
                expires_at_ms: current.get("expires_at").and_then(parse_expires_at),
            });
        }
        current = parse_json_object(current.get("value")?)?;
    }
    None
}

pub fn best_credentials<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<Credentials> {
    values
        .into_iter()
        .filter_map(parse_credentials)
        .filter(Credentials::is_valid)
        .max_by_key(|credentials| credentials.expires_at_ms.unwrap_or(i64::MAX))
}

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block_key = [0u8; BLOCK];
    if key.len() > BLOCK {
        block_key[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block_key.map(|byte| byte ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block_key.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

pub fn signing_text(nonce: &str, method: &str, url: &Url) -> String {
    let path = percent_encoding::percent_decode_str(url.path()).decode_utf8_lossy();
    let query = url
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let host = url.host_str().unwrap_or_default();
    format!("{nonce}\n{method}\n{path}{query}\n{host}\n")
}

pub fn auth_header_with_nonce(credentials: &Credentials, url: &Url, nonce: &str) -> String {
    let text = signing_text(nonce, "GET", url);
    let mac = base64::engine::general_purpose::STANDARD
        .encode(hmac_sha256(credentials.mac_key.as_bytes(), text.as_bytes()));
    format!(
        "MAC id=\"{}\",nonce=\"{nonce}\",mac=\"{mac}\"",
        credentials.access_token
    )
}

pub fn new_nonce(diff_ms: i64) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let timestamp = now_ms() + diff_ms;
    let mut seed = Sha256::new();
    seed.update(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_le_bytes(),
    );
    seed.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    seed.update(std::process::id().to_le_bytes());
    let suffix: String = seed.finalize()[..8]
        .iter()
        .map(|byte| NONCE_ALPHABET[*byte as usize % NONCE_ALPHABET.len()] as char)
        .collect();
    format!("{timestamp}:{suffix}")
}

pub fn auth_header(credentials: &Credentials, url: &Url) -> String {
    auth_header_with_nonce(credentials, url, &new_nonce(credentials.diff_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn credentials() -> Credentials {
        Credentials {
            access_token: "token-id".into(),
            mac_key: "test-mac-key".into(),
            diff_ms: 0,
            expires_at_ms: None,
        }
    }

    #[test]
    fn hmac_matches_rfc_4231_vectors() {
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn signs_decoded_path_query_and_host_like_the_platform() {
        let url = Url::parse(
            "https://r1-ndr-private.ykt.cbern.com.cn/edu_product/esp/assets/test.pkg/教材 上册.pdf?x=1",
        )
        .unwrap();
        let nonce = "1700000000000:ABCDEFGH";
        assert_eq!(
            signing_text(nonce, "GET", &url),
            "1700000000000:ABCDEFGH\nGET\n/edu_product/esp/assets/test.pkg/教材 上册.pdf?x=1\nr1-ndr-private.ykt.cbern.com.cn\n"
        );
        assert_eq!(
            auth_header_with_nonce(&credentials(), &url, nonce),
            "MAC id=\"token-id\",nonce=\"1700000000000:ABCDEFGH\",mac=\"i9ssd1jEY/gKTIerWB1iY6cwue9PFOD7eCX5mNdUFoA=\""
        );
    }

    #[test]
    fn host_excludes_port() {
        let url = Url::parse("https://example.com:8443/a.pdf").unwrap();
        assert!(signing_text("n", "GET", &url).ends_with("\nexample.com\n"));
    }

    #[test]
    fn nonce_uses_server_adjusted_millis_and_eight_characters() {
        let before = now_ms() + 600;
        let nonce = new_nonce(600);
        let (timestamp, suffix) = nonce.split_once(':').unwrap();
        let timestamp: i64 = timestamp.parse().unwrap();
        assert!(timestamp >= before && timestamp <= now_ms() + 600);
        assert_eq!(suffix.len(), 8);
        assert!(suffix.bytes().all(|byte| NONCE_ALPHABET.contains(&byte)));
        assert_ne!(new_nonce(0), new_nonce(0));
    }

    #[test]
    fn parses_platform_expiry_without_offset_colon() {
        let expected = time::OffsetDateTime::parse(
            "2026-12-03T12:57:28.646Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        assert_eq!(
            parse_expires_at(&Value::String("2026-12-03T20:57:28.646+0800".into())),
            Some((expected.unix_timestamp_nanos() / 1_000_000) as i64)
        );
        assert_eq!(parse_expires_at(&Value::from(1234)), Some(1234));
        assert_eq!(parse_expires_at(&Value::String("soon".into())), None);
    }

    #[test]
    fn parses_wrapped_tokens_and_rejects_incomplete_ones() {
        let inner = r#"{"access_token":"abc","mac_key":"key","diff":437,"expires_at":"2099-01-01T00:00:00.000+0800","refresh_token":"r"}"#;
        let wrapped = serde_json::json!({ "value": inner }).to_string();
        let parsed = parse_credentials(&wrapped).unwrap();
        assert_eq!(parsed.access_token, "abc");
        assert_eq!(parsed.mac_key, "key");
        assert_eq!(parsed.diff_ms, 437);
        assert!(parsed.is_valid());
        assert!(!format!("{parsed:?}").contains("abc"));
        assert!(parse_credentials(r#"{"access_token":"abc"}"#).is_none());
        assert!(parse_credentials(r#"{"access_token":"","mac_key":"k"}"#).is_none());
        assert!(parse_credentials("not json").is_none());
    }

    #[test]
    fn best_credentials_skips_expired_and_prefers_latest_expiry() {
        let expired =
            r#"{"access_token":"old","mac_key":"k","expires_at":"2020-01-01T00:00:00.000+0800"}"#;
        let soon =
            r#"{"access_token":"soon","mac_key":"k","expires_at":"2098-01-01T00:00:00.000+0800"}"#;
        let later =
            r#"{"access_token":"later","mac_key":"k","expires_at":"2099-01-01T00:00:00.000+0800"}"#;
        assert_eq!(
            best_credentials([expired, soon, later])
                .unwrap()
                .access_token,
            "later"
        );
        assert!(best_credentials([expired]).is_none());
    }
}
