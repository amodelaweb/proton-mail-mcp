//! The OAuth 2.1 resource server half of `mcp --http` (ADR-016): bearer JWTs from any OpenID Connect provider,
//! checked against the issuer's JWKS (RS256, ES256), the audience, the clock and the allow-lists. The scopes pick the
//! token's safety mode. Tokens are never logged. Sources: research/remote-mcp-oauth.md.

use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pmb_core::logger::logger;
use pmb_core::types::{ModeSource, OAuthResourceConfig, SafetyMode};
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// Clock skew allowed on `exp`, `nbf` and `iat`.
const LEEWAY_SECONDS: i64 = 60;
/// A token naming a key the cache does not have refetches the JWKS at most this often.
const UNKNOWN_KEY_REFETCH: Duration = Duration::from_secs(30);
/// Keys are refetched after this long even when every kid is known.
const JWKS_MAX_AGE: Duration = Duration::from_secs(3600);
const MAX_TOKEN_BYTES: usize = 16 * 1024;

/// Who a valid token speaks for, and what it may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub subject: String,
    pub mode: SafetyMode,
    /// The mode came from scopes: a call that needs more can be answered with a scope step-up.
    pub scoped: bool,
}

/// Why a request was refused. The text goes into `error_description`: it never contains the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// No bearer token: 401 without an error code (RFC 6750 §3.1).
    Missing,
    /// 401 `invalid_token`.
    Invalid(String),
    /// 403 `insufficient_scope`: the token grants no mail scope.
    InsufficientScope,
    /// 403: a valid token for a user the allow-lists leave out.
    Forbidden,
    /// 403 `insufficient_scope` for one call: the scopes it needs (MCP runtime step-up).
    StepUp(String),
    /// The issuer's keys could not be loaded: 503, the token may be fine.
    Unavailable(String),
}

#[derive(Debug, Deserialize)]
struct Jwk {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default, rename = "use")]
    key_use: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
    #[serde(default)]
    crv: Option<String>,
    #[serde(default)]
    x: Option<String>,
    #[serde(default)]
    y: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwkSet {
    keys: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct Header {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
}

/// A verification key from the JWKS.
#[derive(Debug, Clone)]
enum Key {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    P256(Vec<u8>),
}

#[derive(Debug, Clone)]
struct CachedKey {
    kid: Option<String>,
    key: Key,
}

impl CachedKey {
    fn from_jwk(jwk: &Jwk) -> Option<Self> {
        if jwk.key_use.as_deref().is_some_and(|u| u != "sig") {
            return None;
        }
        let decode =
            |part: &Option<String>| part.as_deref().and_then(|p| URL_SAFE_NO_PAD.decode(p).ok());
        let key = match (jwk.kty.as_str(), jwk.alg.as_deref()) {
            ("RSA", None | Some("RS256")) => Key::Rsa {
                n: decode(&jwk.n)?,
                e: decode(&jwk.e)?,
            },
            ("EC", None | Some("ES256")) if jwk.crv.as_deref() == Some("P-256") => {
                let (x, y) = (decode(&jwk.x)?, decode(&jwk.y)?);
                if x.len() != 32 || y.len() != 32 {
                    return None;
                }
                Key::P256([&[4u8][..], &x, &y].concat())
            }
            _ => return None,
        };
        Some(Self {
            kid: jwk.kid.clone(),
            key,
        })
    }

    fn verify(&self, alg: &str, message: &[u8], signature: &[u8]) -> bool {
        match (&self.key, alg) {
            (Key::Rsa { n, e }, "RS256") => RsaPublicKeyComponents { n, e }
                .verify(&signature::RSA_PKCS1_2048_8192_SHA256, message, signature)
                .is_ok(),
            (Key::P256(point), "ES256") => {
                UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                    .verify(message, signature)
                    .is_ok()
            }
            _ => false,
        }
    }
}

#[derive(Default)]
struct KeyCache {
    jwks_url: Option<String>,
    keys: Vec<CachedKey>,
    fetched: Option<Instant>,
}

/// The issuer's OpenID / RFC 8414 document, kept for the JWKS URL and the authorization-server metadata (ADR-021).
#[derive(Default)]
struct DiscoveryCache {
    document: Option<Value>,
    fetched: Option<Instant>,
}

/// Checks bearer tokens for one resource. Shared by every request.
pub struct Verifier {
    config: OAuthResourceConfig,
    http: reqwest::Client,
    cache: Mutex<KeyCache>,
    discovery: Mutex<DiscoveryCache>,
}

impl Verifier {
    pub fn new(config: OAuthResourceConfig) -> anyhow::Result<Self> {
        pmb_core::tls::install_default_provider();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            // Metadata and keys come from the configured issuer only.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            cache: Mutex::new(KeyCache {
                jwks_url: config.jwks_url.clone(),
                ..KeyCache::default()
            }),
            discovery: Mutex::default(),
            config,
            http,
        })
    }

    pub fn config(&self) -> &OAuthResourceConfig {
        &self.config
    }

    /// The `Authorization` header of a request, checked.
    pub async fn verify_header(&self, header: Option<&str>) -> Result<Grant, AuthError> {
        let token = header
            .and_then(|value| {
                let (scheme, token) = value.trim().split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
            })
            .filter(|token| !token.is_empty())
            .ok_or(AuthError::Missing)?;
        self.verify(token).await
    }

    pub async fn verify(&self, token: &str) -> Result<Grant, AuthError> {
        let invalid = |why: &str| AuthError::Invalid(why.to_owned());
        if token.len() > MAX_TOKEN_BYTES {
            return Err(invalid("The token is too long."));
        }
        let mut parts = token.split('.');
        let (Some(header_b64), Some(claims_b64), Some(signature_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid("The token is not a signed JWT."));
        };
        let decode = |part: &str| {
            URL_SAFE_NO_PAD
                .decode(part)
                .map_err(|_| invalid("The token is not a signed JWT."))
        };
        let header: Header = serde_json::from_slice(&decode(header_b64)?)
            .map_err(|_| invalid("The token header is malformed."))?;
        if header.alg.starts_with("HS") {
            // Authentik does this when its provider has no Signing Key: the secret is the client secret, and the
            // JWKS publishes no key to check it with.
            logger().warn(
                "A token signed with a shared secret (HS*) was refused: give the IdP's OAuth provider a signing key (certificate) so it signs with RS256 or ES256",
                "HTTP",
                Some(json!({ "alg": header.alg })),
            );
            return Err(invalid(
                "The token is signed with a shared secret (HS*); this server only accepts RS256 or ES256 tokens. Set a signing key (certificate) on the IdP's OAuth provider.",
            ));
        }
        if header.alg != "RS256" && header.alg != "ES256" {
            return Err(invalid(
                "The token is signed with an algorithm this server does not accept.",
            ));
        }
        let signature = decode(signature_b64)?;
        let message = &token.as_bytes()[..header_b64.len() + 1 + claims_b64.len()];
        self.check_signature(&header, message, &signature).await?;
        let claims: Value = serde_json::from_slice(&decode(claims_b64)?)
            .map_err(|_| invalid("The token claims are malformed."))?;
        self.check_claims(&claims)
    }

    async fn check_signature(
        &self,
        header: &Header,
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), AuthError> {
        let mut cache = self.cache.lock().await;
        let stale = cache.fetched.is_none_or(|at| at.elapsed() >= JWKS_MAX_AGE);
        if stale {
            self.refresh(&mut cache).await?;
        }
        let candidates = |cache: &KeyCache| -> Vec<CachedKey> {
            cache
                .keys
                .iter()
                .filter(|key| header.kid.is_none() || key.kid == header.kid)
                .cloned()
                .collect()
        };
        let mut keys = candidates(&cache);
        // Key rotation: an unknown kid refetches the set, at most every UNKNOWN_KEY_REFETCH.
        if keys.is_empty()
            && !stale
            && cache
                .fetched
                .is_none_or(|at| at.elapsed() >= UNKNOWN_KEY_REFETCH)
        {
            self.refresh(&mut cache).await?;
            keys = candidates(&cache);
        }
        drop(cache);
        if keys.is_empty() {
            return Err(AuthError::Invalid(
                "The token is signed with a key the issuer does not publish.".into(),
            ));
        }
        if keys
            .iter()
            .any(|key| key.verify(&header.alg, message, signature))
        {
            Ok(())
        } else {
            Err(AuthError::Invalid(
                "The token signature is not valid.".into(),
            ))
        }
    }

    async fn refresh(&self, cache: &mut KeyCache) -> Result<(), AuthError> {
        // A failed fetch also counts, so a down IdP is not asked again for every request.
        cache.fetched = Some(Instant::now());
        let jwks_url = match &cache.jwks_url {
            Some(url) => url.clone(),
            None => {
                let document = self.issuer_metadata().await?;
                let url = document["jwks_uri"].as_str().ok_or_else(|| {
                    AuthError::Unavailable("The OAuth issuer's metadata has no jwks_uri".into())
                })?;
                cache.jwks_url = Some(url.to_owned());
                url.to_owned()
            }
        };
        let set: JwkSet = self.get_json(&jwks_url).await?;
        cache.keys = set
            .keys
            .iter()
            .filter_map(|value| serde_json::from_value::<Jwk>(value.clone()).ok())
            .filter_map(|jwk| CachedKey::from_jwk(&jwk))
            .collect();
        logger().info(
            "Loaded the OAuth issuer's signing keys",
            "HTTP",
            Some(json!({ "keys": cache.keys.len(), "jwksUrl": jwks_url })),
        );
        Ok(())
    }

    /// The issuer's metadata document, cached like the keys: refetched after [`JWKS_MAX_AGE`] (the old one is kept if
    /// that fails), and after a failure not asked again for [`UNKNOWN_KEY_REFETCH`], so unauthenticated requests for
    /// this server's own metadata cannot make it hammer a down IdP.
    pub async fn issuer_metadata(&self) -> Result<Value, AuthError> {
        let mut cache = self.discovery.lock().await;
        let max_age = if cache.document.is_some() {
            JWKS_MAX_AGE
        } else {
            UNKNOWN_KEY_REFETCH
        };
        if cache.fetched.is_none_or(|at| at.elapsed() >= max_age) {
            cache.fetched = Some(Instant::now());
            match self.discover().await {
                Ok(document) => cache.document = Some(document),
                Err(error) if cache.document.is_none() => return Err(error),
                Err(_) => {}
            }
        }
        cache.document.clone().ok_or_else(|| {
            AuthError::Unavailable(
                "The OAuth issuer's metadata could not be loaded; retrying shortly".into(),
            )
        })
    }

    /// OpenID Connect discovery, then RFC 8414. The document must name the configured issuer.
    async fn discover(&self) -> Result<Value, AuthError> {
        let issuer = &self.config.issuer;
        let trimmed = issuer.trim_end_matches('/');
        let mut candidates = vec![format!("{trimmed}/.well-known/openid-configuration")];
        if let Ok(parsed) = url::Url::parse(issuer) {
            let path = parsed.path().trim_end_matches('/');
            let mut origin = parsed.clone();
            origin.set_path(&format!("/.well-known/oauth-authorization-server{path}"));
            candidates.push(origin.to_string());
        }
        let mut last = String::new();
        for candidate in candidates {
            match self.get_json::<Value>(&candidate).await {
                Ok(document) => {
                    if document["issuer"].as_str() == Some(issuer.as_str()) {
                        return Ok(document);
                    }
                    last = format!("{candidate} names another issuer");
                }
                Err(AuthError::Unavailable(why)) => last = why,
                Err(other) => return Err(other),
            }
        }
        Err(AuthError::Unavailable(format!(
            "The OAuth issuer's metadata could not be used: {last}"
        )))
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T, AuthError> {
        let unavailable = |why: String| {
            logger().warn(
                "OAuth issuer request failed",
                "HTTP",
                Some(json!({ "url": url, "message": why })),
            );
            AuthError::Unavailable(format!("{url}: {why}"))
        };
        let response = self
            .http
            .get(url)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| unavailable(e.to_string()))?;
        if !response.status().is_success() {
            return Err(unavailable(format!("HTTP {}", response.status())));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| unavailable(e.to_string()))?;
        serde_json::from_slice(&bytes).map_err(|e| unavailable(e.to_string()))
    }

    fn check_claims(&self, claims: &Value) -> Result<Grant, AuthError> {
        let invalid = |why: &str| Err(AuthError::Invalid(why.to_owned()));
        let config = &self.config;
        if claims["iss"].as_str() != Some(config.issuer.as_str()) {
            return invalid("The token was issued by another issuer.");
        }
        let accepted = |aud: &str| config.audiences.iter().any(|wanted| wanted == aud);
        let audience_matches = match &claims["aud"] {
            Value::String(aud) => accepted(aud),
            Value::Array(auds) => auds.iter().filter_map(Value::as_str).any(accepted),
            _ => false,
        };
        if !audience_matches {
            return invalid("The token is for another audience.");
        }
        let now = chrono::Utc::now().timestamp();
        let Some(exp) = claims["exp"].as_i64() else {
            return invalid("The token has no expiry.");
        };
        if exp + LEEWAY_SECONDS <= now {
            return invalid("The token has expired.");
        }
        for name in ["nbf", "iat"] {
            if claims[name]
                .as_i64()
                .is_some_and(|at| at - LEEWAY_SECONDS > now)
            {
                return invalid("The token is not valid yet.");
            }
        }
        let Some(subject) = claims["sub"].as_str().filter(|s| !s.is_empty()) else {
            return invalid("The token has no subject.");
        };
        let group_claim = match &config.mode_from {
            ModeSource::Groups { claim, .. } => claim.as_str(),
            ModeSource::Scope => "groups",
        };
        let groups: Vec<&str> = claims[group_claim]
            .as_array()
            .map(|groups| groups.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let listed = !config.allowed_subjects.is_empty() || !config.allowed_groups.is_empty();
        if listed
            && !config
                .allowed_subjects
                .iter()
                .any(|allowed| allowed == subject)
            && !config
                .allowed_groups
                .iter()
                .any(|allowed| groups.contains(&allowed.as_str()))
        {
            logger().warn(
                "A valid token for a user outside the allow-lists was refused",
                "HTTP",
                Some(json!({ "subject": subject })),
            );
            return Err(AuthError::Forbidden);
        }
        if let ModeSource::Groups { groups: modes, .. } = &config.mode_from {
            let mode = modes
                .iter()
                .filter(|(group, _)| groups.contains(&group.as_str()))
                .map(|(_, mode)| *mode)
                .max()
                .ok_or(AuthError::Forbidden)?;
            return Ok(Grant {
                subject: subject.to_owned(),
                mode,
                scoped: false,
            });
        }
        // `scope` (RFC 9068, space-separated) or `scp` (an array, some providers).
        let scopes: Vec<&str> = match (&claims["scope"], &claims["scp"]) {
            (Value::String(scope), _) => scope.split_whitespace().collect(),
            (_, Value::Array(scp)) => scp.iter().filter_map(Value::as_str).collect(),
            (_, Value::String(scp)) => scp.split_whitespace().collect(),
            _ => Vec::new(),
        };
        let mode = config
            .scopes
            .by_mode()
            .into_iter()
            .filter(|(scope, _)| scopes.contains(scope))
            .map(|(_, mode)| mode)
            .max()
            .ok_or(AuthError::InsufficientScope)?;
        Ok(Grant {
            subject: subject.to_owned(),
            mode,
            scoped: true,
        })
    }
}
