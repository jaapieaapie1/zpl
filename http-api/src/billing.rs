//! API keys and usage, with zpl-console (github.com/jaapieaapie1/zpl-console).
//!
//! Enabled by `ZPL_KEYS_PUBLIC_KEYS` (the console's `kid:key` public keys). Then:
//! - `POST /render` needs `Authorization: Bearer zpl_live_…` (or `X-API-Key`). Keys are
//!   verified offline; the console is never asked per request.
//! - Every 30 s the revocation list is fetched from `ZPL_CONSOLE_INTERNAL_URL` with
//!   `ZPL_CONSOLE_TOKEN`: revoked keys get 401, live keys of suspended organisations 402.
//!   When the console is unreachable the last list stays in force. At startup the server
//!   waits for the first fetch before it accepts requests, at most [`FIRST_FETCH_WAIT`]
//!   (see [`BillingSetup::first_revocations`]), so a pod normally starts with the list in
//!   force. If that fetch fails (a new pod while the console is down), it starts anyway:
//!   requests are served, as availability comes first, but not billed until a list loads:
//!   no usage is recorded for them and `X-Labels-Billed` is 0, since a revoked key may be
//!   among them.
//! - Rendered requests are added up per key and format in memory and published to the
//!   `zpl.usage` exchange on `ZPL_AMQP_URL` once per window (`ZPL_USAGE_WINDOW_MS`,
//!   default 1000), one message per key and format, see [`crate::usage`]. The response
//!   never waits for RabbitMQ, and usage is kept (adding up) while RabbitMQ is away.
//! - Test keys render free, with a watermark on every label.
//! - Each key is rate limited (`ZPL_RATE_LIMIT_PER_SECOND`, `ZPL_RATE_LIMIT_BURST`), see
//!   [`crate::rate_limit`]: over it, 429 with `Retry-After`.
//!
//! `ZPL_CONSOLE_URL` is the console's public address, named in error messages.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use crate::console::{Claims, KeyEnv, RevocationList, TokenError, Verifier, LEEWAY};
use crate::rate_limit::{Decision, RateLimiter, DEFAULT_BURST, DEFAULT_PER_SECOND};
use crate::usage::{Publisher, Usage, DEFAULT_WINDOW};

const REVOCATION_INTERVAL: Duration = Duration::from_secs(30);
/// HTTP timeout of a revocation list fetch.
pub const REVOCATION_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest startup waits for the first revocation list: the fetch's timeout, and a little
/// for the client to start.
pub const FIRST_FETCH_WAIT: Duration = Duration::from_secs(11);
/// Verified keys remembered, so a caller's next request skips the signature check.
const VERIFIED_CAPACITY: usize = 4096;
/// Namespace for request ids derived from `Idempotency-Key` and the request's content,
/// so a retried request maps to the same id and the console counts it once.
const IDEMPOTENCY_NAMESPACE: Uuid = Uuid::from_u128(0x7a3c_51f0_9d6e_4b8a_a2f1_3e5c_7d9b_0c14);

pub struct Billing {
    verifier: Verifier,
    /// Claims of tokens that passed [`Verifier::verify`], by the token's BLAKE3. A token
    /// only ever verifies one way, so only `exp` needs checking again.
    verified: RwLock<HashMap<blake3::Hash, Claims>>,
    revoked: RwLock<Revoked>,
    /// Whether a revocation list is in force. False from startup until the console's first
    /// list loads, when the console is configured: meanwhile requests are not billed.
    revocations_loaded: AtomicBool,
    usage: Option<Arc<Usage>>,
    rate_limit: Option<RateLimiter>,
    console_url: String,
}

/// What [`Billing::from_env`] starts.
pub struct BillingSetup {
    pub billing: Arc<Billing>,
    /// Publishes usage to RabbitMQ; finish it at shutdown.
    pub publisher: Option<Publisher>,
    /// Resolves once the first revocation list fetch is done (`true`: it loaded); `None`
    /// without a console. See [`wait_for_first_revocations`].
    pub first_revocations: Option<tokio::sync::oneshot::Receiver<bool>>,
}

/// Waits for the first revocation list fetch, at most `max_wait`; whether a list loaded.
/// Never fails startup: without a list, requests are served unbilled until one loads.
pub async fn wait_for_first_revocations(first: tokio::sync::oneshot::Receiver<bool>, max_wait: Duration) -> bool {
    match tokio::time::timeout(max_wait, first).await {
        Ok(Ok(true)) => {
            tracing::info!("revocation list loaded");
            true
        }
        Ok(Ok(false) | Err(_)) => {
            tracing::warn!("no revocation list at startup: serving requests without billing them until one loads");
            false
        }
        Err(_) => {
            tracing::warn!(
                "the revocation list did not load within {} s of startup: serving requests without billing them \
                 until one loads",
                max_wait.as_secs()
            );
            false
        }
    }
}

#[derive(Default)]
struct Revoked {
    keys: HashSet<Uuid>,
    orgs: HashSet<Uuid>,
}

/// The authenticated key behind a request.
#[derive(Clone, Debug)]
pub struct Caller {
    pub key_id: Uuid,
    pub org_id: Uuid,
    pub env: KeyEnv,
    pub idempotency_key: Option<String>,
}

impl Caller {
    pub fn is_test(&self) -> bool {
        self.env == KeyEnv::Test
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

impl Billing {
    /// From the environment; `None` when `ZPL_KEYS_PUBLIC_KEYS` is unset (no API keys,
    /// as for local use). Starts the revocation and usage tasks; the server finishes the
    /// usage publisher (when there is one) at shutdown to publish what is left, and waits
    /// for [`BillingSetup::first_revocations`] before it accepts requests.
    pub fn from_env() -> Result<Option<BillingSetup>, String> {
        let Some(keys) = var("ZPL_KEYS_PUBLIC_KEYS") else { return Ok(None) };
        let verifier = Verifier::from_config(&keys).map_err(|e| format!("ZPL_KEYS_PUBLIC_KEYS: {e}"))?;
        let console_url = var("ZPL_CONSOLE_URL").unwrap_or_else(|| "https://caretly.dev/console".into());
        let rate_limit = RateLimiter::from_env()?;
        if rate_limit.is_none() {
            tracing::warn!("ZPL_RATE_LIMIT_PER_SECOND or ZPL_RATE_LIMIT_BURST is 0: API keys are not rate limited");
        }

        let window = match var("ZPL_USAGE_WINDOW_MS") {
            None => DEFAULT_WINDOW,
            Some(v) => v
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 0)
                .map(Duration::from_millis)
                .ok_or_else(|| format!("ZPL_USAGE_WINDOW_MS: expected a positive whole number, got {v:?}"))?,
        };
        let (usage, publisher) = match var("ZPL_AMQP_URL") {
            Some(url) => {
                let usage = Usage::new();
                (Some(usage.clone()), Some(Publisher::start(url, usage, window)))
            }
            None => {
                tracing::warn!("ZPL_AMQP_URL is not set: usage is not reported");
                (None, None)
            }
        };
        let billing = Arc::new(Billing::new(verifier, usage, rate_limit, console_url));
        let first_revocations = match (var("ZPL_CONSOLE_INTERNAL_URL"), var("ZPL_CONSOLE_TOKEN")) {
            (Some(url), Some(token)) => Some(billing.poll_revocations(url, token, REVOCATION_FETCH_TIMEOUT)),
            _ => {
                tracing::warn!("ZPL_CONSOLE_INTERNAL_URL / ZPL_CONSOLE_TOKEN not set: revoked keys keep working");
                None
            }
        };
        Ok(Some(BillingSetup { billing, publisher, first_revocations }))
    }

    /// Polls the console's revocation list at `url` every [`REVOCATION_INTERVAL`], each
    /// fetch timing out after `fetch_timeout`; requests are not billed until a list has
    /// loaded. The receiver resolves when the first fetch is done: `true` if it loaded.
    pub fn poll_revocations(
        self: &Arc<Self>,
        url: String,
        token: String,
        fetch_timeout: Duration,
    ) -> tokio::sync::oneshot::Receiver<bool> {
        self.await_revocations();
        let (first, first_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(poll_revocations(Arc::downgrade(self), url, token, fetch_timeout, first));
        first_rx
    }

    /// For tests: keys only, no console or RabbitMQ, the default rate limit.
    pub fn with_verifier(verifier: Verifier, usage: Option<Arc<Usage>>) -> Arc<Billing> {
        Self::with_rate_limit(verifier, usage, RateLimiter::new(DEFAULT_PER_SECOND, DEFAULT_BURST))
    }

    /// For tests: like [`with_verifier`](Self::with_verifier) with the given rate limit.
    pub fn with_rate_limit(
        verifier: Verifier,
        usage: Option<Arc<Usage>>,
        rate_limit: Option<RateLimiter>,
    ) -> Arc<Billing> {
        Arc::new(Billing::new(verifier, usage, rate_limit, "https://console.test".into()))
    }

    fn new(verifier: Verifier, usage: Option<Arc<Usage>>, rate_limit: Option<RateLimiter>, console_url: String) -> Billing {
        Billing {
            verifier,
            verified: RwLock::default(),
            revoked: RwLock::default(),
            revocations_loaded: AtomicBool::new(true),
            usage,
            rate_limit,
            console_url,
        }
    }

    /// Marks the revocation list as unknown until [`set_revocations`](Self::set_revocations)
    /// first runs: requests are served but not billed meanwhile. Called when the console is
    /// polled; without a console, there is no list to wait for and requests are billed.
    pub fn await_revocations(&self) {
        self.revocations_loaded.store(false, Ordering::Release);
    }

    /// Whether a revocation list is in force (one atomic load).
    pub fn revocations_loaded(&self) -> bool {
        self.revocations_loaded.load(Ordering::Acquire)
    }

    /// Takes one request from the caller's rate limit: what is left of it (`None` without
    /// a limit), or [`Denied::RateLimited`].
    pub fn take_token(&self, caller: &Caller) -> Result<Option<Quota>, Denied> {
        let Some(limiter) = &self.rate_limit else { return Ok(None) };
        let limit = limiter.burst();
        match limiter.check(caller.key_id) {
            Decision::Allowed { remaining } => Ok(Some(Quota { limit, remaining })),
            Decision::Limited { retry_after } => {
                let per_second = limiter.per_second();
                Err(Denied::RateLimited {
                    message: format!(
                        "Too many requests for this API key: the limit is {per_second} per second, with bursts of {limit}. \
                         Retry after {retry_after} s."
                    ),
                    retry_after,
                    limit,
                })
            }
        }
    }

    /// [`take_token`](Self::take_token) for HTTP: the `RateLimit-Limit` and
    /// `RateLimit-Remaining` headers for the response (none without a limit), or the 429
    /// to send instead.
    pub fn rate_limit(&self, caller: &Caller) -> Result<HeaderMap, Response> {
        self.take_token(caller).map(|quota| quota.map(Quota::headers).unwrap_or_default()).map_err(Denied::into_response)
    }

    /// Replaces the revocation list (from the console, or in tests).
    pub fn set_revocations(&self, list: &RevocationList) {
        let revoked = Revoked {
            keys: list.revoked.iter().map(|r| r.key_id).collect(),
            orgs: list.suspended_orgs.iter().copied().collect(),
        };
        *self.revoked.write().expect("revocation lock") = revoked;
        self.revocations_loaded.store(true, Ordering::Release);
    }

    /// The caller's key, or the error response to send instead.
    pub fn authenticate(&self, headers: &HeaderMap) -> Result<Caller, Response> {
        self.check_key(headers).map_err(Denied::into_response)
    }

    /// The caller's key from `Authorization: Bearer` or `X-API-Key` (HTTP headers or gRPC
    /// metadata), or why it is turned away.
    pub fn check_key(&self, headers: &HeaderMap) -> Result<Caller, Denied> {
        let console = &self.console_url;
        let Some(token) = api_key(headers) else {
            return Err(Denied::Unauthorized(format!(
                "An API key is required. Create one at {console}/keys and send it as \
                 `Authorization: Bearer <key>`."
            )));
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let claims = match self.verify(token, now) {
            Ok(claims) => claims,
            Err(TokenError::Expired) => {
                return Err(Denied::Unauthorized(format!("This API key has expired. Renew it at {console}/keys.")))
            }
            Err(_) => {
                return Err(Denied::Unauthorized(format!(
                    "This API key is not valid. Check that it was copied completely, or create a new one at {console}/keys."
                )))
            }
        };
        let revoked = self.revoked.read().expect("revocation lock");
        if revoked.keys.contains(&claims.sub) {
            return Err(Denied::Unauthorized(format!("This API key was revoked. Create a new one at {console}/keys.")));
        }
        if claims.env == KeyEnv::Live && revoked.orgs.contains(&claims.org) {
            return Err(Denied::PaymentRequired(format!(
                "Billing for this account is not active, so live keys are paused. Update it at {console}/billing; \
                 test keys keep working."
            )));
        }
        let idempotency_key = headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.chars().take(255).collect());
        Ok(Caller { key_id: claims.sub, org_id: claims.org, env: claims.env, idempotency_key })
    }

    fn verify(&self, token: &str, now: i64) -> Result<Claims, TokenError> {
        let hash = blake3::hash(token.as_bytes());
        let cached = self.verified.read().expect("verified keys lock").get(&hash).cloned();
        if let Some(claims) = cached {
            return match claims.exp {
                Some(exp) if exp + LEEWAY < now => Err(TokenError::Expired),
                _ => Ok(claims),
            };
        }
        let claims = self.verifier.verify(token, now)?;
        let mut verified = self.verified.write().expect("verified keys lock");
        if verified.len() >= VERIFIED_CAPACITY {
            verified.clear();
        }
        verified.insert(hash, claims.clone());
        Ok(claims)
    }

    /// Reports a rendered request; returns the `X-Labels-Billed` value (0 for test keys,
    /// and 0 with nothing recorded while no revocation list has loaded yet).
    /// `fingerprint` hashes the rendered content and settings; with an `Idempotency-Key`
    /// it goes into the request id, so reusing the key for other labels is billed again.
    /// Only adds to the usage in memory: never waits.
    pub fn record(&self, caller: &Caller, labels: usize, format: &'static str, fingerprint: Option<&blake3::Hash>) -> usize {
        if !self.revocations_loaded() {
            return 0;
        }
        let labels = labels.min(u32::MAX as usize);
        if let Some(usage) = &self.usage {
            let idempotent = match (&caller.idempotency_key, fingerprint) {
                (Some(key), Some(fingerprint)) => {
                    Some((request_id(caller, key, fingerprint), key.clone()))
                }
                _ => None,
            };
            usage.add(crate::usage::Request {
                org_id: caller.org_id,
                key_id: caller.key_id,
                env: caller.env,
                format,
                labels: labels as u32,
                idempotent,
                at_ms: crate::usage::now_ms(),
            });
        }
        if caller.is_test() { 0 } else { labels }
    }
}

/// The request id of a request with an `Idempotency-Key`: the same for a retry, different
/// for another key, environment (a free, watermarked test render must not stand for a
/// billed live one) or content (`fingerprint`, which covers the watermark too).
fn request_id(caller: &Caller, idempotency_key: &str, fingerprint: &blake3::Hash) -> Uuid {
    let env = match caller.env {
        KeyEnv::Live => "live",
        KeyEnv::Test => "test",
    };
    let watermark = u8::from(caller.is_test());
    let name = format!("{}:{env}:{watermark}:{idempotency_key}:{}", caller.key_id, fingerprint.to_hex());
    Uuid::new_v5(&IDEMPOTENCY_NAMESPACE, name.as_bytes())
}

/// `Authorization: Bearer <key>` (scheme case-insensitive) or `X-API-Key: <key>`.
fn api_key(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let (scheme, key) = value.trim().split_once(' ')?;
        return scheme.eq_ignore_ascii_case("bearer").then(|| key.trim()).filter(|k| !k.is_empty());
    }
    headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(str::trim).filter(|k| !k.is_empty())
}

/// Why a request is turned away before rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denied {
    /// No key, or an invalid, expired or revoked one.
    Unauthorized(String),
    /// A live key of an organisation whose billing is not active.
    PaymentRequired(String),
    /// Over the key's rate limit; `limit` is the burst.
    RateLimited { message: String, retry_after: u64, limit: u32 },
}

impl Denied {
    pub fn into_response(self) -> Response {
        match self {
            Denied::Unauthorized(message) => {
                let mut response = (StatusCode::UNAUTHORIZED, message).into_response();
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer realm=\"zpl\""));
                response
            }
            Denied::PaymentRequired(message) => (StatusCode::PAYMENT_REQUIRED, message).into_response(),
            Denied::RateLimited { message, retry_after, limit } => {
                let mut response = (StatusCode::TOO_MANY_REQUESTS, message).into_response();
                let headers = response.headers_mut();
                headers.extend(Quota { limit, remaining: 0 }.headers());
                headers.insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
                response
            }
        }
    }
}

/// A key's rate limit after a request: the burst and what is left of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quota {
    pub limit: u32,
    pub remaining: u32,
}

impl Quota {
    /// `RateLimit-Limit` and `RateLimit-Remaining`.
    pub fn headers(self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("ratelimit-limit", HeaderValue::from(self.limit));
        headers.insert("ratelimit-remaining", HeaderValue::from(self.remaining));
        headers
    }
}

async fn poll_revocations(
    billing: std::sync::Weak<Billing>,
    url: String,
    token: String,
    fetch_timeout: Duration,
    first: tokio::sync::oneshot::Sender<bool>,
) {
    let url = format!("{}/internal/revocations", url.trim_end_matches('/'));
    let http = match reqwest::Client::builder().timeout(fetch_timeout).build() {
        Ok(http) => http,
        Err(e) => {
            let _ = first.send(false);
            return tracing::error!("revocation client: {e}");
        }
    };
    let mut first = Some(first);
    let mut tick = tokio::time::interval(REVOCATION_INTERVAL);
    let mut failing = false;
    loop {
        tick.tick().await;
        let Some(billing) = billing.upgrade() else { return };
        let result = async {
            let response = http.get(&url).bearer_auth(&token).send().await?.error_for_status()?;
            response.json::<RevocationList>().await
        }
        .await;
        match result {
            Ok(list) => {
                billing.set_revocations(&list);
                if failing {
                    tracing::info!("revocation list available again");
                    failing = false;
                }
            }
            Err(e) if !failing => {
                if billing.revocations_loaded() {
                    tracing::warn!("fetching revocations failed, keeping the last list: {e}");
                } else {
                    tracing::warn!(
                        "fetching revocations failed and no list has loaded yet: serving requests without billing \
                         them until one does: {e}"
                    );
                }
                failing = true;
            }
            Err(_) => {}
        }
        if let Some(first) = first.take() {
            let _ = first.send(billing.revocations_loaded());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_headers() {
        let mut h = HeaderMap::new();
        assert_eq!(api_key(&h), None);
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("bearer  zpl_test_x "));
        assert_eq!(api_key(&h), Some("zpl_test_x"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(api_key(&h), None);
        let mut h = HeaderMap::new();
        h.insert("x-api-key", HeaderValue::from_static("zpl_live_y"));
        assert_eq!(api_key(&h), Some("zpl_live_y"));
    }

    fn caller(env: KeyEnv) -> Caller {
        Caller { key_id: Uuid::from_u128(0xb), org_id: Uuid::from_u128(0xa), env, idempotency_key: Some("k".into()) }
    }

    #[test]
    fn request_ids_differ_by_env() {
        let fingerprint = blake3::hash(b"label");
        let live = request_id(&caller(KeyEnv::Live), "k", &fingerprint);
        assert_eq!(live, request_id(&caller(KeyEnv::Live), "k", &fingerprint), "a retry keeps its id");
        assert_ne!(live, request_id(&caller(KeyEnv::Test), "k", &fingerprint));
        assert_ne!(live, request_id(&caller(KeyEnv::Live), "k2", &fingerprint));
    }

    #[test]
    fn unbilled_until_revocations_load() {
        use crate::console::tests::KEYS;
        let usage = Usage::new();
        let billing = Billing::with_verifier(Verifier::from_config(KEYS).unwrap(), Some(usage.clone()));
        assert!(billing.revocations_loaded(), "without a console there is nothing to wait for");
        billing.await_revocations();
        let live = caller(KeyEnv::Live);
        assert_eq!(billing.record(&live, 3, "pdf", None), 0);
        assert!(usage.is_empty(), "nothing recorded while revocations are unknown");
        billing.set_revocations(&RevocationList::default());
        assert_eq!(billing.record(&live, 3, "pdf", None), 3);
        assert!(!usage.is_empty());
    }

    #[test]
    fn remembered_keys_still_expire() {
        use crate::console::tests::{EXPIRED, KEYS, LIVE};
        let billing = Billing::with_verifier(Verifier::from_config(KEYS).unwrap(), None);
        assert!(billing.verify(EXPIRED, 900_000_000).is_ok());
        assert_eq!(billing.verify(EXPIRED, 1_800_000_000), Err(TokenError::Expired));
        assert_eq!(billing.verify(LIVE, 0).unwrap().sub, Uuid::from_u128(0xb));
        assert_eq!(billing.verify(LIVE, 0).unwrap().sub, Uuid::from_u128(0xb));
        let mut forged = LIVE.to_string();
        forged.pop();
        forged.push(if LIVE.ends_with('A') { 'B' } else { 'A' });
        assert!(billing.verify(&forged, 0).is_err());
        assert_eq!(billing.verified.read().unwrap().len(), 2);
    }
}
