//! Out-of-band blob upload tokens (backlog efc5549c / 4a1abad4).
//!
//! MCP `attach_blob` can take a file's bytes inline only as base64, through
//! the model's context. In upload mode it instead declares the file (its
//! SHA-256, size and metadata) and receives a short-lived token; the bytes go
//! straight to `PUT /api/v1/eln/blobs/upload` with that token.
//!
//! A token is a signed [`UploadGrant`]:
//!
//! ```text
//! v1.<base64url(grant JSON)>.<base64url(HMAC-SHA256(key, "episcience-upload-v1." || grant JSON))>
//! ```
//!
//! The grant binds the uploading agent, the sample (if any), the declared
//! SHA-256 and size, the blob's metadata and the blob id it will be stored
//! under, and expires within [`MAX_TOKEN_LIFETIME_SECS`]. The server keeps no
//! token state: a replay inside the lifetime can only re-send the same bytes,
//! by the same agent, to the same sample, under the same blob id, which the
//! route treats as idempotent.
//!
//! The key is [`UPLOAD_TOKEN_KEY_VAR`], shared by the REST and MCP processes.
//! Unset, the feature is off: MCP issues no token and the route refuses every
//! upload.
//!
//! MCP `attach_figure` (backlog d2ab4f4e) uses the same format for a second
//! kind of token, a signed [`FigureGrant`] for [`FIGURE_UPLOAD_PATH`], under
//! its own MAC domain and its own key ([`FIGURE_TOKEN_KEY_VAR`], a
//! [`FigureTokenKey`]): neither kind verifies as the other, and setting the
//! blob upload key does not turn figure uploads on. A figure
//! token is a bearer capability (its route takes it as `Authorization: Bearer`,
//! in place of an access token), so it never outlives the MCP access token it was issued under
//! ([`UploadTokenKey::issued_exp_within`]). It has no revocation of its own:
//! its short life is what limits it.

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use episcience_core::{BlobClaimRelation, Visibility};
use hmac::{Hmac, Mac};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::sync::Arc;
use uuid::Uuid;

/// The HMAC key of upload tokens. Both the REST server (which accepts them)
/// and the MCP server (which issues them) read it; unset, neither does.
pub const UPLOAD_TOKEN_KEY_VAR: &str = "EPISCIENCE_UPLOAD_TOKEN_KEY";

/// The HMAC key of figure tokens, a different value from
/// [`UPLOAD_TOKEN_KEY_VAR`]'s. Unset (the default), `attach_figure` issues no
/// token and [`FIGURE_UPLOAD_PATH`] refuses every upload. Whoever holds this
/// key can sign a grant for ANY agent, so it stands for all of them on that
/// route.
pub const FIGURE_TOKEN_KEY_VAR: &str = "EPISCIENCE_FIGURE_UPLOAD_TOKEN_KEY";

/// The REST server's externally reachable origin (e.g. `https://eln.example`),
/// which MCP puts in front of the upload path. Unset, MCP returns the path
/// alone.
pub const UPLOAD_BASE_URL_VAR: &str = "EPISCIENCE_UPLOAD_BASE_URL";

/// Shortest accepted key, as for the kernel's shared token secret.
pub const MIN_KEY_BYTES: usize = 32;

/// Longest lifetime a token may have (10 minutes). A token whose expiry is
/// further out than this is refused even with a valid MAC.
pub const MAX_TOKEN_LIFETIME_SECS: i64 = 600;

/// Clock skew between the issuing (MCP) and verifying (REST) processes that a
/// freshly issued token tolerates: issued tokens live
/// [`ISSUED_TOKEN_LIFETIME_SECS`], this much under the verifier's cap, so a
/// verifier whose clock is up to this far behind the issuer's still accepts
/// them.
pub const CLOCK_SKEW_SLACK_SECS: i64 = 60;

/// The lifetime an issued token gets: the cap less the skew slack.
pub const ISSUED_TOKEN_LIFETIME_SECS: i64 = MAX_TOKEN_LIFETIME_SECS - CLOCK_SKEW_SLACK_SECS;

/// Largest grant (JSON bytes). The token travels in a request header, and
/// proxies commonly refuse header lines past 8 KiB; base64 adds a third.
pub const MAX_GRANT_BYTES: usize = 4096;

/// The header that carries the token on the upload route.
pub const UPLOAD_TOKEN_HEADER: &str = "x-upload-token";

/// The upload route's path.
pub const UPLOAD_PATH: &str = "/api/v1/eln/blobs/upload";

/// The figure upload route's path.
pub const FIGURE_UPLOAD_PATH: &str = "/api/v1/eln/figures/upload";

/// Largest figure grant (JSON bytes). One token covers a batch, so it is
/// larger than [`MAX_GRANT_BYTES`]; encoded, the header line still fits 8 KiB.
pub const MAX_FIGURE_GRANT_BYTES: usize = 6000;

const VERSION: &str = "v1";
const DOMAIN: &[u8] = b"episcience-upload-v1.";
const FIGURE_DOMAIN: &[u8] = b"episcience-figure-v1.";

/// What a token allows: one upload of exactly these bytes, by this agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadGrant {
    /// The id the blob is stored under (a replay finds the same row).
    pub blob_id: Uuid,
    /// The only agent whose bearer may use the token.
    pub agent_id: Uuid,
    /// The sample the blob attaches to; write access is rechecked at upload.
    pub sample_id: Option<Uuid>,
    /// The owner group asked for, if any; write access is checked at upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_group_id: Option<Uuid>,
    /// The visibility asked for, if any; applied at upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    /// SHA-256 of the bytes, 64 lowercase hex digits.
    pub sha256: String,
    /// Exact size of the bytes.
    pub size_bytes: u64,
    /// Expiry, Unix seconds.
    pub exp: i64,
    pub filename: String,
    pub mime_type: String,
    pub labels: Vec<String>,
    pub properties: serde_json::Value,
}

/// One file a figure token allows, with the links it gets. The short field
/// names keep a batch inside one header.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureGrantItem {
    /// SHA-256 of the bytes, 64 lowercase hex digits.
    #[serde(rename = "h")]
    pub sha256: String,
    /// Exact size of the bytes.
    #[serde(rename = "s")]
    pub size_bytes: u64,
    /// The id announced for the blob (`figures::figure_blob_id`). It is derived
    /// from the uploader, the bytes and the owner group and visibility that
    /// were resolved when the token was issued, so it binds all of them.
    #[serde(rename = "d")]
    pub blob_id: Uuid,
    #[serde(rename = "f")]
    pub filename: String,
    #[serde(rename = "m")]
    pub mime_type: String,
    #[serde(flatten)]
    pub source: FigureSource,
    #[serde(rename = "c")]
    pub links: Vec<(Uuid, BlobClaimRelation)>,
}

/// Where a figure comes from, as stored on each of its links.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FigureSource {
    #[serde(rename = "l", default, skip_serializing_if = "Option::is_none")]
    pub figure_label: Option<String>,
    #[serde(rename = "p", default, skip_serializing_if = "Option::is_none")]
    pub source_page: Option<i32>,
    #[serde(rename = "b", default, skip_serializing_if = "Option::is_none")]
    pub bounding_box: Option<[f64; 4]>,
    #[serde(rename = "u", default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

/// What a figure token allows: this agent to store exactly these files and
/// link each to the named claims.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FigureGrant {
    #[serde(rename = "a")]
    pub agent_id: Uuid,
    /// The `jti` of the MCP access token the grant was issued under.
    #[serde(rename = "j")]
    pub session_jti: Uuid,
    /// Expiry, Unix seconds.
    #[serde(rename = "e")]
    pub exp: i64,
    /// The owner group the caller named, if any.
    #[serde(rename = "o", default, skip_serializing_if = "Option::is_none")]
    pub owner_group_id: Option<Uuid>,
    /// The caller's choice for files whose claims are all public, if made.
    #[serde(rename = "v", default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    #[serde(rename = "i")]
    pub items: Vec<FigureGrantItem>,
}

/// Why a token was refused. The route answers each with the same 403 text,
/// so a caller learns nothing about which check failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenRefusal {
    #[error("malformed upload token")]
    Malformed,
    #[error("upload token signature does not verify")]
    BadSignature,
    #[error("upload token expired")]
    Expired,
    #[error("upload token lifetime exceeds the maximum")]
    LifetimeTooLong,
}

/// The HMAC key. `Debug` never prints it.
#[derive(Clone)]
pub struct UploadTokenKey(Arc<[u8]>);

impl std::fmt::Debug for UploadTokenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UploadTokenKey(<redacted>)")
    }
}

type HmacSha256 = Hmac<Sha256>;

impl UploadTokenKey {
    /// A key of at least [`MIN_KEY_BYTES`] bytes.
    ///
    /// # Errors
    /// A shorter key.
    pub fn new(bytes: &[u8]) -> Result<Self, String> {
        Self::named(bytes, UPLOAD_TOKEN_KEY_VAR)
    }

    fn named(bytes: &[u8], var: &str) -> Result<Self, String> {
        if bytes.len() < MIN_KEY_BYTES {
            return Err(format!(
                "{var} is refused: {} bytes, at least {MIN_KEY_BYTES} required",
                bytes.len()
            ));
        }
        Ok(Self(Arc::from(bytes)))
    }

    /// The key from the environment value: `None` when unset or empty (the
    /// feature is off), an error (refuse boot) when set but too short.
    ///
    /// # Errors
    /// A set key shorter than [`MIN_KEY_BYTES`].
    pub fn from_env_value(value: Option<String>) -> Result<Option<Self>, String> {
        match value {
            Some(v) if !v.is_empty() => Self::new(v.as_bytes()).map(Some),
            _ => Ok(None),
        }
    }

    fn mac(&self, domain: &[u8], payload: &[u8]) -> HmacSha256 {
        let mut mac = HmacSha256::new_from_slice(&self.0).expect("HMAC accepts any key length");
        mac.update(domain);
        mac.update(payload);
        mac
    }

    /// The expiry (Unix seconds) to give a token issued at `now`.
    #[must_use]
    pub fn issued_exp(now: i64) -> i64 {
        now + ISSUED_TOKEN_LIFETIME_SECS
    }

    /// [`Self::issued_exp`], but no later than `session_exp`, the expiry of
    /// the access token the caller called with. `None` when that has passed.
    #[must_use]
    pub fn issued_exp_within(now: i64, session_exp: i64) -> Option<i64> {
        Some(Self::issued_exp(now).min(session_exp)).filter(|exp| *exp > now)
    }

    /// Sign `grant` as it is (the caller sets `exp`, normally to
    /// [`Self::issued_exp`]).
    ///
    /// # Errors
    /// A grant larger than [`MAX_GRANT_BYTES`].
    pub fn sign(&self, grant: &UploadGrant) -> Result<String, String> {
        self.sign_payload(
            DOMAIN,
            grant,
            MAX_GRANT_BYTES,
            "shorten filename, labels or properties, or send the bytes inline",
        )
    }

    fn sign_payload<G: Serialize>(
        &self,
        domain: &[u8],
        grant: &G,
        max_bytes: usize,
        remedy: &str,
    ) -> Result<String, String> {
        let payload = serde_json::to_vec(grant).map_err(|e| format!("encode grant: {e}"))?;
        if payload.len() > max_bytes {
            return Err(format!(
                "the upload's metadata is too large for a token: {} bytes of grant, at most \
                 {max_bytes} ({remedy})",
                payload.len()
            ));
        }
        let tag = self.mac(domain, &payload).finalize().into_bytes();
        Ok(format!(
            "{VERSION}.{}.{}",
            B64URL.encode(&payload),
            B64URL.encode(tag)
        ))
    }

    /// The grant a token carries, if its MAC verifies, it has not expired at
    /// `now` (Unix seconds) and its expiry is no more than
    /// [`MAX_TOKEN_LIFETIME_SECS`] after `now`.
    ///
    /// # Errors
    /// The [`TokenRefusal`].
    pub fn verify(&self, token: &str, now: i64) -> Result<UploadGrant, TokenRefusal> {
        self.verify_payload(DOMAIN, token, now, |g: &UploadGrant| g.exp)
    }

    fn verify_payload<G: DeserializeOwned>(
        &self,
        domain: &[u8],
        token: &str,
        now: i64,
        exp_of: impl Fn(&G) -> i64,
    ) -> Result<G, TokenRefusal> {
        let mut parts = token.trim().split('.');
        let (Some(version), Some(payload_b64), Some(tag_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(TokenRefusal::Malformed);
        };
        if version != VERSION {
            return Err(TokenRefusal::Malformed);
        }
        let payload = B64URL
            .decode(payload_b64)
            .map_err(|_| TokenRefusal::Malformed)?;
        let tag = B64URL
            .decode(tag_b64)
            .map_err(|_| TokenRefusal::Malformed)?;
        // Constant-time comparison, before the payload is parsed.
        self.mac(domain, &payload)
            .verify_slice(&tag)
            .map_err(|_| TokenRefusal::BadSignature)?;
        let grant: G = serde_json::from_slice(&payload).map_err(|_| TokenRefusal::Malformed)?;
        let exp = exp_of(&grant);
        if exp <= now {
            return Err(TokenRefusal::Expired);
        }
        if exp.saturating_sub(now) > MAX_TOKEN_LIFETIME_SECS {
            return Err(TokenRefusal::LifetimeTooLong);
        }
        Ok(grant)
    }
}

/// The key of figure tokens ([`FIGURE_TOKEN_KEY_VAR`]); a type of its own, so
/// the blob upload key cannot be passed in its place.
#[derive(Clone, Debug)]
pub struct FigureTokenKey(UploadTokenKey);

impl FigureTokenKey {
    /// A key of at least [`MIN_KEY_BYTES`] bytes.
    ///
    /// # Errors
    /// A shorter key.
    pub fn new(bytes: &[u8]) -> Result<Self, String> {
        UploadTokenKey::named(bytes, FIGURE_TOKEN_KEY_VAR).map(Self)
    }

    /// The key from the environment value: `None` when unset or empty (figure
    /// upload is off).
    ///
    /// # Errors
    /// A set key (refuse boot) that is too short, or is the blob upload key
    /// `blob_key`: a holder of that one must not gain this one's power.
    pub fn from_env_value(
        value: Option<String>,
        blob_key: Option<&UploadTokenKey>,
    ) -> Result<Option<Self>, String> {
        let Some(v) = value.filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        let key = Self::new(v.as_bytes())?;
        if blob_key.is_some_and(|b| b.0 == key.0 .0) {
            return Err(format!(
                "{FIGURE_TOKEN_KEY_VAR} is refused: it must differ from {UPLOAD_TOKEN_KEY_VAR}"
            ));
        }
        Ok(Some(key))
    }

    /// Sign a figure grant as it is.
    ///
    /// # Errors
    /// A grant larger than [`MAX_FIGURE_GRANT_BYTES`].
    pub fn sign_figures(&self, grant: &FigureGrant) -> Result<String, String> {
        self.0.sign_payload(
            FIGURE_DOMAIN,
            grant,
            MAX_FIGURE_GRANT_BYTES,
            "attach fewer figures per call",
        )
    }

    /// As [`UploadTokenKey::verify`], for a figure token.
    ///
    /// # Errors
    /// The [`TokenRefusal`].
    pub fn verify_figures(&self, token: &str, now: i64) -> Result<FigureGrant, TokenRefusal> {
        self.0
            .verify_payload(FIGURE_DOMAIN, token, now, |g: &FigureGrant| g.exp)
    }
}

/// A declared SHA-256: 64 hex digits, returned lowercase.
///
/// # Errors
/// Anything else.
pub fn normalize_sha256_hex(text: &str) -> Result<String, String> {
    let t = text.trim();
    if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "content_hash must be the SHA-256 of the file as 64 hex digits, got {} characters",
            t.len()
        ));
    }
    Ok(t.to_ascii_lowercase())
}

/// The upload URL MCP hands out: `base` (trailing `/` trimmed) and
/// [`UPLOAD_PATH`], or the path alone without a base.
#[must_use]
pub fn upload_url(base: Option<&str>) -> String {
    route_url(base, UPLOAD_PATH)
}

/// [`upload_url`] for [`FIGURE_UPLOAD_PATH`].
#[must_use]
pub fn figure_upload_url(base: Option<&str>) -> String {
    route_url(base, FIGURE_UPLOAD_PATH)
}

fn route_url(base: Option<&str>, path: &str) -> String {
    match base.map(str::trim).filter(|b| !b.is_empty()) {
        Some(b) => format!("{}{path}", b.trim_end_matches('/')),
        None => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn key() -> UploadTokenKey {
        UploadTokenKey::new(&[7u8; 32]).unwrap()
    }

    /// A figure key of the SAME bytes as [`key`], so that only the MAC domain
    /// tells the two kinds of token apart.
    fn figure_key() -> FigureTokenKey {
        FigureTokenKey(key())
    }

    // Kills: the figure key defaulting to the blob key, a short one accepted,
    // or one value accepted for both.
    #[test]
    fn the_figure_key_is_its_own_and_off_by_default() {
        let from = |v: Option<&str>, blob: Option<&UploadTokenKey>| {
            FigureTokenKey::from_env_value(v.map(String::from), blob)
        };
        let shared = "k".repeat(32);
        let blob = UploadTokenKey::new(shared.as_bytes()).unwrap();
        assert!(from(None, Some(&blob)).unwrap().is_none());
        assert!(from(Some(""), Some(&blob)).unwrap().is_none());
        let short = from(Some("short"), None).unwrap_err();
        assert!(short.contains(FIGURE_TOKEN_KEY_VAR), "{short}");
        assert!(from(Some(&shared), None).unwrap().is_some());
        let same = from(Some(&shared), Some(&blob)).unwrap_err();
        assert!(same.contains("must differ"), "{same}");
        assert!(!same.contains(&shared), "the key is not printed");
        assert!(from(Some(&"f".repeat(32)), Some(&blob)).unwrap().is_some());
    }

    fn grant(exp: i64) -> UploadGrant {
        UploadGrant {
            blob_id: Uuid::now_v7(),
            agent_id: Uuid::now_v7(),
            sample_id: Some(Uuid::now_v7()),
            owner_group_id: None,
            visibility: None,
            sha256: "ab".repeat(32),
            size_bytes: 42,
            exp,
            filename: "gel.png".into(),
            mime_type: "image/png".into(),
            labels: vec!["gel".into()],
            properties: serde_json::json!({"lane": 3}),
        }
    }

    #[test]
    fn a_signed_grant_verifies_to_itself() {
        let g = grant(NOW + 300);
        let t = key().sign(&g).unwrap();
        assert_eq!(key().verify(&t, NOW).unwrap(), g);
    }

    /// A grant that asks for no tenancy is spelled as it was before the
    /// fields existed, so the issuing and verifying processes need not be
    /// upgraded together; one that asks keeps what it asked.
    #[test]
    fn requested_tenancy_is_optional_in_the_grant() {
        let mut g = grant(NOW + 300);
        let plain = serde_json::to_value(&g).unwrap();
        assert!(plain.get("visibility").is_none() && plain.get("owner_group_id").is_none());
        g.visibility = Some(Visibility::Group);
        g.owner_group_id = Some(Uuid::now_v7());
        let t = key().sign(&g).unwrap();
        assert_eq!(key().verify(&t, NOW).unwrap(), g);
    }

    // Kills: verify skipping the MAC (a holder could rewrite the declared
    // hash, the agent or the sample).
    #[test]
    fn a_rewritten_grant_is_refused() {
        let g = grant(NOW + 300);
        let t = key().sign(&g).unwrap();
        let mut forged = g.clone();
        forged.sha256 = "cd".repeat(32);
        let payload = B64URL.encode(serde_json::to_vec(&forged).unwrap());
        let parts: Vec<&str> = t.split('.').collect();
        let tampered = format!("{}.{}.{}", parts[0], payload, parts[2]);
        assert_eq!(
            key().verify(&tampered, NOW),
            Err(TokenRefusal::BadSignature)
        );
    }

    #[test]
    fn another_key_does_not_verify() {
        let t = key().sign(&grant(NOW + 300)).unwrap();
        let other = UploadTokenKey::new(&[8u8; 32]).unwrap();
        assert_eq!(other.verify(&t, NOW), Err(TokenRefusal::BadSignature));
    }

    // Kills: the expiry check removed or made inclusive of `now`.
    #[test]
    fn an_expired_token_is_refused() {
        let t = key().sign(&grant(NOW)).unwrap();
        assert_eq!(key().verify(&t, NOW), Err(TokenRefusal::Expired));
        let t = key().sign(&grant(NOW - 1)).unwrap();
        assert_eq!(key().verify(&t, NOW), Err(TokenRefusal::Expired));
    }

    // Kills: the lifetime cap removed (a minting bug, or a leaked key used
    // to mint long-lived tokens, would otherwise be accepted).
    #[test]
    fn a_token_living_past_ten_minutes_is_refused() {
        let ok = key().sign(&grant(NOW + MAX_TOKEN_LIFETIME_SECS)).unwrap();
        assert!(key().verify(&ok, NOW).is_ok());
        let long = key()
            .sign(&grant(NOW + MAX_TOKEN_LIFETIME_SECS + 1))
            .unwrap();
        assert_eq!(key().verify(&long, NOW), Err(TokenRefusal::LifetimeTooLong));
    }

    // A token issued now still verifies on a verifier whose clock is up to
    // CLOCK_SKEW_SLACK_SECS behind the issuer's, and the slack is real.
    // Kills: issuing at the full cap (a verifier 1 s behind would refuse
    // every fresh token as LifetimeTooLong).
    #[test]
    fn an_issued_token_tolerates_a_verifier_clock_behind_the_issuer() {
        const { assert!(CLOCK_SKEW_SLACK_SECS > 0) };
        let t = key().sign(&grant(UploadTokenKey::issued_exp(NOW))).unwrap();
        for behind in [0, 1, CLOCK_SKEW_SLACK_SECS] {
            assert!(key().verify(&t, NOW - behind).is_ok(), "{behind}s behind");
        }
        assert_eq!(
            key().verify(&t, NOW - CLOCK_SKEW_SLACK_SECS - 1),
            Err(TokenRefusal::LifetimeTooLong)
        );
    }

    // Kills: the session's expiry ignored, or a token issued already dead.
    #[test]
    fn a_token_issued_under_a_session_ends_with_it() {
        let within = |s| UploadTokenKey::issued_exp_within(NOW, s);
        assert_eq!(within(NOW + 300), Some(NOW + 300));
        assert_eq!(
            within(NOW + 3600),
            Some(NOW + ISSUED_TOKEN_LIFETIME_SECS),
            "a long session does not lengthen it"
        );
        assert_eq!(within(NOW), None);
    }

    #[test]
    fn malformed_tokens_are_refused() {
        let t = key().sign(&grant(NOW + 300)).unwrap();
        let body = t.strip_prefix("v1.").unwrap();
        for bad in [
            String::new(),
            "v1".to_string(),
            format!("v2.{body}"),
            format!("{t}.extra"),
            "v1.!!!.!!!".to_string(),
        ] {
            assert!(key().verify(&bad, NOW).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn short_or_unset_keys() {
        assert!(UploadTokenKey::new(&[1u8; 31]).is_err());
        assert!(UploadTokenKey::from_env_value(None).unwrap().is_none());
        assert!(UploadTokenKey::from_env_value(Some(String::new()))
            .unwrap()
            .is_none());
        assert!(UploadTokenKey::from_env_value(Some("short".into())).is_err());
        assert!(UploadTokenKey::from_env_value(Some("k".repeat(32)))
            .unwrap()
            .is_some());
        assert_eq!(format!("{:?}", key()), "UploadTokenKey(<redacted>)");
    }

    #[test]
    fn an_oversized_grant_is_not_signed() {
        let mut g = grant(NOW + 300);
        g.properties = serde_json::json!({"blob": "x".repeat(MAX_GRANT_BYTES)});
        assert!(key().sign(&g).is_err());
    }

    fn figure_grant(items: usize) -> FigureGrant {
        FigureGrant {
            agent_id: Uuid::now_v7(),
            session_jti: Uuid::new_v4(),
            exp: NOW + 300,
            owner_group_id: Some(Uuid::now_v7()),
            visibility: Some(Visibility::Group),
            items: (0..items)
                .map(|i| FigureGrantItem {
                    sha256: "ab".repeat(32),
                    size_bytes: 180_000,
                    blob_id: Uuid::now_v7(),
                    filename: format!("page-12-figure-{i}.png"),
                    mime_type: "image/png".into(),
                    source: FigureSource {
                        figure_label: Some(format!("Figure {i}")),
                        source_page: Some(12),
                        bounding_box: Some([10.5, 20.0, 300.25, 410.0]),
                        source_url: None,
                    },
                    links: vec![(Uuid::now_v7(), BlobClaimRelation::IsFigureFor)],
                })
                .collect(),
        }
    }

    // Kills: one MAC domain for both kinds (a blob token, whose route needs a
    // bearer, would then be checked by the bearerless route, and vice versa).
    #[test]
    fn token_kinds_are_not_interchangeable() {
        let g = figure_grant(1);
        let figures = figure_key().sign_figures(&g).unwrap();
        assert_eq!(figure_key().verify_figures(&figures, NOW).unwrap(), g);
        assert_eq!(key().verify(&figures, NOW), Err(TokenRefusal::BadSignature));
        let blob = key().sign(&grant(NOW + 300)).unwrap();
        assert_eq!(
            figure_key().verify_figures(&blob, NOW),
            Err(TokenRefusal::BadSignature)
        );
    }

    // A typical batch fits, the largest token fits an 8 KiB header line, and a
    // larger grant is refused with what to do about it.
    #[test]
    fn a_figure_token_fits_one_header_line() {
        assert!(figure_key().sign_figures(&figure_grant(15)).is_ok());
        let mut n = 1;
        let mut longest = 0;
        let refusal = loop {
            match figure_key().sign_figures(&figure_grant(n)) {
                Ok(t) => longest = longest.max(t.len()),
                Err(e) => break e,
            }
            n += 1;
        };
        assert!(refusal.contains("fewer figures"), "{refusal}");
        assert!(longest > 6000, "the loop reached the cap: {longest}");
        let most = MAX_FIGURE_GRANT_BYTES.div_ceil(3) * 4 + VERSION.len() + 2 + 43;
        assert!(most + "authorization: Bearer \r\n".len() <= 8192, "{most}");
    }

    #[test]
    fn sha256_hex_and_upload_url() {
        assert_eq!(
            normalize_sha256_hex(&"AB".repeat(32)).unwrap(),
            "ab".repeat(32)
        );
        assert!(normalize_sha256_hex(&"ab".repeat(31)).is_err());
        assert!(normalize_sha256_hex(&"zz".repeat(32)).is_err());
        assert_eq!(upload_url(None), UPLOAD_PATH);
        assert_eq!(
            upload_url(Some("https://eln.example/")),
            "https://eln.example/api/v1/eln/blobs/upload"
        );
        assert_eq!(
            figure_upload_url(Some("https://eln.example/")),
            "https://eln.example/api/v1/eln/figures/upload"
        );
    }
}
