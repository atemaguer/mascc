//! Project keys and the short-lived tokens they mint.
//!
//! A project has signing keys ([`SigningKey`]), held server-side or by a host system the project trusts. Each key
//! has a [`KeyScope`]: the capabilities it can hand out at most, which principals it may mint for, and the longest
//! lifetime of its tokens. A token carries the tenant, the principal, an optional profile, its issue and expiry
//! times, a capability map, optionally the boards it is limited to ([`Claims::boards`]) and, for a host system, the
//! host's own identities ([`Claims::ext`]).
//!
//! A verifier holds only the public part of each key ([`KeyRecord`], in a [`Keyring`]): it can check tokens but not
//! mint them. It checks the signature, the tenant, the principal against the key's scope, the lifetime against the
//! key's limit and the expiry against its own clock with a small allowance for skew, and intersects the token's
//! capabilities with the key's, so a token never allows more than its key, whatever its minter wrote in it.
//!
//! ## Why Ed25519
//!
//! Signatures are Ed25519 (RFC 8032), by `ring`, which mascc already builds for TLS. An asymmetric scheme lets the
//! board (or any number of verifiers) hold public keys only, so a leak of a verifier's store mints nothing, and a
//! host system can be given a key of its own that the board can check but not use. Ed25519 signatures are
//! deterministic (no nonce to get wrong), small (64 bytes), fast to verify, and the scheme has one parameter set, so
//! the token names no algorithm and there is nothing to negotiate or confuse (the classic JWT `alg` failures). HMAC
//! would be as sound where the minter and the verifier are one process, but would make every verifier a minter.
//!
//! ## The token's form
//!
//! `mascc1.<key id>.<claims>.<signature>`, where `<claims>` is the claims as JSON and both it and the signature are
//! base64url without padding. The signature covers everything before the last `.`, so the key id is signed too. A
//! token with a few capability entries is about 300 to 400 bytes; one longer than [`MAX_TOKEN`] is refused unread.

use crate::caps::Capabilities;
use crate::principal::{Actor, Principal, ProfileName};
use crate::tenant::{BoardName, Project};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use ring::rand::SecureRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// The prefix of every token, naming its version.
pub const PREFIX: &str = "mascc1";
/// The longest token accepted or minted, in bytes: small enough for an HTTP header.
pub const MAX_TOKEN: usize = 4096;
/// The default allowance for clock skew between minter and verifier, in seconds.
pub const DEFAULT_SKEW: u64 = 30;
/// The default longest lifetime of a key's tokens, in seconds (12 hours).
pub const DEFAULT_MAX_TTL: u64 = 12 * 3600;
/// The most `ext` entries a token carries, and the longest key and value.
pub const MAX_EXT: usize = 16;
pub const MAX_EXT_LEN: usize = 256;

/// Seconds since the Unix epoch, by this machine's clock.
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

crate::name::name_type!(
    /// A key's id, unique in its tenant: how a token names the key that signed it.
    KeyId,
    "key id"
);

/// What a key may mint: the ceiling of every token it signs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyScope {
    /// The capabilities a token of this key can have at most.
    pub caps: Capabilities,
    /// The principals it may mint for; none: any principal of its tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principals: Option<BTreeSet<Principal>>,
    /// The longest lifetime of its tokens, in seconds.
    pub max_ttl: u64,
}

impl KeyScope {
    /// Everything, for any principal, with the default lifetime: a project's own server key.
    pub fn all() -> KeyScope {
        KeyScope { caps: Capabilities::all(), principals: None, max_ttl: DEFAULT_MAX_TTL }
    }

    pub fn new(caps: Capabilities) -> KeyScope {
        KeyScope { caps, principals: None, max_ttl: DEFAULT_MAX_TTL }
    }

    /// Only for these principals.
    pub fn for_principals(mut self, ps: impl IntoIterator<Item = Principal>) -> KeyScope {
        self.principals = Some(ps.into_iter().collect());
        self
    }

    pub fn max_ttl(mut self, secs: u64) -> KeyScope {
        self.max_ttl = secs;
        self
    }

    fn may_mint_for(&self, p: &Principal) -> bool {
        self.principals.as_ref().is_none_or(|ps| ps.contains(p))
    }
}

/// The public part of a key: what a verifier holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRecord {
    pub id: KeyId,
    pub tenant: Project,
    /// The Ed25519 public key, base64url.
    pub public: String,
    pub scope: KeyScope,
}

/// A project's signing key. Its secret never leaves it except by [`SigningKey::seed`], for storing it.
pub struct SigningKey {
    id: KeyId,
    tenant: Project,
    scope: KeyScope,
    seed: [u8; 32],
    pair: Ed25519KeyPair,
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey").field("id", &self.id).field("tenant", &self.tenant).field("scope", &self.scope).finish_non_exhaustive()
    }
}

/// Fill a buffer from the system's random source.
pub(crate) fn random(buf: &mut [u8]) -> Result<(), TokenError> {
    ring::rand::SystemRandom::new().fill(buf).map_err(|_| TokenError::Random)
}

impl SigningKey {
    /// A new key with a random seed and a random id.
    pub fn generate(tenant: Project, scope: KeyScope) -> Result<SigningKey, TokenError> {
        let mut seed = [0u8; 32];
        random(&mut seed)?;
        let mut idb = [0u8; 8];
        random(&mut idb)?;
        let id = KeyId(idb.iter().map(|b| format!("{b:02x}")).collect());
        SigningKey::from_seed(id, tenant, scope, seed)
    }

    /// The key of a stored seed.
    pub fn from_seed(id: KeyId, tenant: Project, scope: KeyScope, seed: [u8; 32]) -> Result<SigningKey, TokenError> {
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| TokenError::BadKey)?;
        Ok(SigningKey { id, tenant, scope, seed, pair })
    }

    /// The secret seed, for storing the key (server-side only).
    pub fn seed(&self) -> [u8; 32] {
        self.seed
    }

    pub fn id(&self) -> &KeyId {
        &self.id
    }

    pub fn tenant(&self) -> &Project {
        &self.tenant
    }

    pub fn scope(&self) -> &KeyScope {
        &self.scope
    }

    /// The public part, for a verifier's [`Keyring`].
    pub fn record(&self) -> KeyRecord {
        KeyRecord { id: self.id.clone(), tenant: self.tenant.clone(), public: B64.encode(self.pair.public_key().as_ref()), scope: self.scope.clone() }
    }

    /// Mint a token at `now` (seconds since the epoch). Its capabilities are the request's intersected with the
    /// key's; a principal the key may not mint for, a lifetime over the key's limit, or an empty result is an error.
    pub fn mint(&self, req: &TokenRequest, now: u64) -> Result<Minted, TokenError> {
        if !self.scope.may_mint_for(&req.principal) {
            return Err(TokenError::PrincipalNotAllowed(req.principal.clone()));
        }
        if req.ttl == 0 {
            return Err(TokenError::Malformed("a token's lifetime is at least one second".into()));
        }
        if req.ttl > self.scope.max_ttl {
            return Err(TokenError::LifetimeTooLong { ttl: req.ttl, max: self.scope.max_ttl });
        }
        check_ext(&req.ext)?;
        let caps = req.caps.intersect(&self.scope.caps);
        if caps.is_empty() {
            return Err(TokenError::NoCapabilities);
        }
        if req.boards.as_ref().is_some_and(BTreeSet::is_empty) {
            return Err(TokenError::NoBoards);
        }
        let mut jti = [0u8; 9];
        random(&mut jti)?;
        let claims = Claims {
            v: 1,
            tenant: self.tenant.clone(),
            principal: req.principal.clone(),
            profile: req.profile.clone(),
            iat: now,
            exp: now.saturating_add(req.ttl),
            caps,
            boards: req.boards.clone(),
            jti: B64.encode(jti),
            ext: req.ext.clone(),
        };
        self.sign(claims)
    }

    /// Mint a narrower token from a verified one (of this key): its capabilities are the parent's intersected with
    /// `caps`, its boards the parent's intersected with `boards` (None: no further limit; a parent with no limit
    /// takes the one given), it expires no later than the parent, and its profile is the parent's, or, if the parent
    /// had none, the one given. The principal and `ext` are the parent's. Nothing can be widened this way.
    pub fn attenuate(&self, parent: &Verified, caps: &Capabilities, boards: Option<&BTreeSet<BoardName>>, profile: Option<ProfileName>, ttl: u64, now: u64) -> Result<Minted, TokenError> {
        if parent.key != self.id || parent.claims.tenant != self.tenant {
            return Err(TokenError::Malformed("a token is narrowed by the key that signed it".into()));
        }
        let profile = match (&parent.claims.profile, profile) {
            (Some(p), Some(q)) if *p != q => return Err(TokenError::ProfileChange { from: p.clone(), to: q }),
            (Some(p), _) => Some(p.clone()),
            (None, q) => q,
        };
        let caps = parent.caps.intersect(caps);
        if caps.is_empty() {
            return Err(TokenError::NoCapabilities);
        }
        let boards = match (&parent.claims.boards, boards) {
            (None, b) => b.cloned(),
            (Some(p), None) => Some(p.clone()),
            (Some(p), Some(b)) => Some(p.intersection(b).cloned().collect()),
        };
        if boards.as_ref().is_some_and(BTreeSet::is_empty) {
            return Err(TokenError::NoBoards);
        }
        let exp = now.saturating_add(ttl).min(parent.claims.exp);
        if exp <= now {
            return Err(TokenError::Expired);
        }
        let mut jti = [0u8; 9];
        random(&mut jti)?;
        let claims = Claims {
            v: 1,
            tenant: self.tenant.clone(),
            principal: parent.claims.principal.clone(),
            profile,
            iat: now,
            exp,
            caps,
            boards,
            jti: B64.encode(jti),
            ext: parent.claims.ext.clone(),
        };
        self.sign(claims)
    }

    fn sign(&self, claims: Claims) -> Result<Minted, TokenError> {
        let json = serde_json::to_vec(&claims).map_err(|e| TokenError::Malformed(e.to_string()))?;
        let signed = format!("{PREFIX}.{}.{}", self.id, B64.encode(json));
        let sig = self.pair.sign(signed.as_bytes());
        let token = format!("{signed}.{}", B64.encode(sig.as_ref()));
        if token.len() > MAX_TOKEN {
            return Err(TokenError::TooLong(token.len()));
        }
        Ok(Minted { token, claims })
    }
}

fn check_ext(ext: &BTreeMap<String, String>) -> Result<(), TokenError> {
    if ext.len() > MAX_EXT || ext.iter().any(|(k, v)| k.is_empty() || k.len() > MAX_EXT_LEN || v.len() > MAX_EXT_LEN) {
        return Err(TokenError::Malformed(format!("ext has at most {MAX_EXT} entries, keys of 1 to {MAX_EXT_LEN} bytes and values of at most {MAX_EXT_LEN}")));
    }
    Ok(())
}

/// What to mint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRequest {
    pub principal: Principal,
    pub profile: Option<ProfileName>,
    pub caps: Capabilities,
    /// The lifetime, in seconds.
    pub ttl: u64,
    /// The boards of the project it is limited to; None: every board.
    pub boards: Option<BTreeSet<BoardName>>,
    /// A host system's own identities for the holder (an attempt id, a session), carried as given.
    pub ext: BTreeMap<String, String>,
}

impl TokenRequest {
    pub fn new(principal: Principal, caps: Capabilities, ttl: u64) -> TokenRequest {
        TokenRequest { principal, profile: None, caps, ttl, boards: None, ext: BTreeMap::new() }
    }

    /// Limit the token to this board too (the first call limits it to this board alone).
    pub fn board(mut self, b: BoardName) -> TokenRequest {
        self.boards.get_or_insert_with(BTreeSet::new).insert(b);
        self
    }

    pub fn profile(mut self, p: ProfileName) -> TokenRequest {
        self.profile = Some(p);
        self
    }

    pub fn ext(mut self, k: impl Into<String>, v: impl Into<String>) -> TokenRequest {
        self.ext.insert(k.into(), v.into());
        self
    }
}

/// What a token says, as signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claims {
    /// The claims' version: 1.
    pub v: u32,
    #[serde(rename = "t")]
    pub tenant: Project,
    #[serde(rename = "sub")]
    pub principal: Principal,
    #[serde(rename = "prf", default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileName>,
    /// Issued at, seconds since the epoch.
    pub iat: u64,
    /// Expires at, seconds since the epoch.
    pub exp: u64,
    #[serde(rename = "cap")]
    pub caps: Capabilities,
    /// The boards of its project it may be used on, by name; None: every board. Never empty.
    #[serde(rename = "brd", default, skip_serializing_if = "Option::is_none")]
    pub boards: Option<BTreeSet<BoardName>>,
    /// The token's own random id (for logs and revocation lists).
    pub jti: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ext: BTreeMap<String, String>,
}

/// A minted token and what it says.
#[derive(Debug, Clone)]
pub struct Minted {
    pub token: String,
    pub claims: Claims,
}

/// A token that passed verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The key that signed it.
    pub key: KeyId,
    /// What it says, as signed.
    pub claims: Claims,
    /// What it allows: its capabilities intersected with its key's.
    pub caps: Capabilities,
    /// Its key's capabilities (for explanations).
    pub key_caps: Capabilities,
}

impl Verified {
    pub fn actor(&self) -> Actor {
        Actor { principal: self.claims.principal.clone(), profile: self.claims.profile.clone() }
    }

    pub fn tenant(&self) -> &Project {
        &self.claims.tenant
    }

    /// Whether it may be used on the board `name` of its project: always, unless it is limited to boards that do not
    /// include it.
    pub fn allows_board(&self, name: &str) -> bool {
        self.claims.boards.as_ref().is_none_or(|bs| bs.iter().any(|b| b.as_str() == name))
    }
}

/// Why a token was refused or not minted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    /// Not a token of this form.
    Malformed(String),
    TooLong(usize),
    /// Signed by a key the verifier does not hold (unknown, or revoked).
    UnknownKey(String),
    BadSignature,
    Expired,
    /// Issued later than the verifier's clock allows.
    NotYetValid,
    /// Its tenant is not its key's.
    WrongTenant,
    PrincipalNotAllowed(Principal),
    LifetimeTooLong { ttl: u64, max: u64 },
    /// It would allow nothing (its request and its key's scope do not meet).
    NoCapabilities,
    /// It would allow no board (its boards and its parent's do not meet, or none were named).
    NoBoards,
    /// A narrowed token cannot change its parent's profile.
    ProfileChange { from: ProfileName, to: ProfileName },
    BadKey,
    Random,
}

impl TokenError {
    /// A short code, for wire errors and logs.
    pub fn code(&self) -> &'static str {
        match self {
            TokenError::Malformed(_) => "malformed",
            TokenError::TooLong(_) => "too_long",
            TokenError::UnknownKey(_) => "unknown_key",
            TokenError::BadSignature => "bad_signature",
            TokenError::Expired => "expired",
            TokenError::NotYetValid => "not_yet_valid",
            TokenError::WrongTenant => "wrong_tenant",
            TokenError::PrincipalNotAllowed(_) => "principal_not_allowed",
            TokenError::LifetimeTooLong { .. } => "lifetime_too_long",
            TokenError::NoCapabilities => "no_capabilities",
            TokenError::NoBoards => "no_boards",
            TokenError::ProfileChange { .. } => "profile_change",
            TokenError::BadKey => "bad_key",
            TokenError::Random => "random",
        }
    }
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenError::Malformed(m) => write!(f, "not a valid token: {m}"),
            TokenError::TooLong(n) => write!(f, "the token has {n} bytes, more than {MAX_TOKEN}"),
            TokenError::UnknownKey(k) => write!(f, "the token's key {k} is not one this verifier holds (unknown or revoked)"),
            TokenError::BadSignature => f.write_str("the token's signature does not match"),
            TokenError::Expired => f.write_str("the token has expired: ask its issuer for a new one"),
            TokenError::NotYetValid => f.write_str("the token is issued in the future (check the clocks)"),
            TokenError::WrongTenant => f.write_str("the token's tenant is not its key's"),
            TokenError::PrincipalNotAllowed(p) => write!(f, "the key may not mint tokens for {p}"),
            TokenError::LifetimeTooLong { ttl, max } => write!(f, "a lifetime of {ttl} s is longer than the key's {max} s"),
            TokenError::NoCapabilities => f.write_str("the token would allow nothing: the capabilities asked for and the key's do not meet"),
            TokenError::NoBoards => f.write_str("the token would allow no board: the boards asked for and its parent's do not meet"),
            TokenError::ProfileChange { from, to } => write!(f, "a token of profile {from} cannot be narrowed to profile {to}"),
            TokenError::BadKey => f.write_str("not a valid Ed25519 key"),
            TokenError::Random => f.write_str("the system's random source failed"),
        }
    }
}

impl std::error::Error for TokenError {}

/// The keys a verifier accepts, by id, and its allowance for clock skew.
#[derive(Debug, Clone)]
pub struct Keyring {
    keys: BTreeMap<KeyId, KeyRecord>,
    skew: u64,
}

impl Default for Keyring {
    fn default() -> Self {
        Keyring::new()
    }
}

impl Keyring {
    pub fn new() -> Keyring {
        Keyring { keys: BTreeMap::new(), skew: DEFAULT_SKEW }
    }

    /// The allowance for skew between the minter's clock and this verifier's, in seconds.
    pub fn with_skew(mut self, secs: u64) -> Keyring {
        self.skew = secs;
        self
    }

    pub fn add(&mut self, k: KeyRecord) {
        self.keys.insert(k.id.clone(), k);
    }

    /// Revoke a key: its tokens are refused from now on.
    pub fn remove(&mut self, id: &KeyId) -> Option<KeyRecord> {
        self.keys.remove(id)
    }

    pub fn get(&self, id: &KeyId) -> Option<&KeyRecord> {
        self.keys.get(id)
    }

    /// Verify a token by this machine's clock.
    pub fn verify(&self, token: &str) -> Result<Verified, TokenError> {
        self.verify_at(token, now())
    }

    /// Verify a token at `now` (seconds since the epoch, the verifier's clock).
    pub fn verify_at(&self, token: &str, now: u64) -> Result<Verified, TokenError> {
        if token.len() > MAX_TOKEN {
            return Err(TokenError::TooLong(token.len()));
        }
        let bad = |m: &str| TokenError::Malformed(m.to_string());
        let (signed, sig) = token.rsplit_once('.').ok_or_else(|| bad("expected mascc1.<key>.<claims>.<signature>"))?;
        let mut parts = signed.split('.');
        let (Some(prefix), Some(kid), Some(body), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return Err(bad("expected mascc1.<key>.<claims>.<signature>"));
        };
        if prefix != PREFIX {
            return Err(bad("not a mascc1 token"));
        }
        let kid = KeyId::new(kid).map_err(|_| bad("the key id is not valid"))?;
        let key = self.keys.get(&kid).ok_or_else(|| TokenError::UnknownKey(kid.to_string()))?;
        let sig = B64.decode(sig).map_err(|_| bad("the signature is not base64url"))?;
        let public = B64.decode(&key.public).map_err(|_| TokenError::BadKey)?;
        UnparsedPublicKey::new(&ED25519, &public).verify(signed.as_bytes(), &sig).map_err(|_| TokenError::BadSignature)?;
        // Only signed bytes are parsed from here on.
        let json = B64.decode(body).map_err(|_| bad("the claims are not base64url"))?;
        let claims: Claims = serde_json::from_slice(&json).map_err(|e| TokenError::Malformed(format!("the claims: {e}")))?;
        if claims.v != 1 {
            return Err(bad("unknown claims version"));
        }
        if claims.tenant != key.tenant {
            return Err(TokenError::WrongTenant);
        }
        if !key.scope.may_mint_for(&claims.principal) {
            return Err(TokenError::PrincipalNotAllowed(claims.principal));
        }
        if claims.exp <= claims.iat {
            return Err(bad("it expires before it is issued"));
        }
        if claims.exp - claims.iat > key.scope.max_ttl {
            return Err(TokenError::LifetimeTooLong { ttl: claims.exp - claims.iat, max: key.scope.max_ttl });
        }
        if claims.iat > now.saturating_add(self.skew) {
            return Err(TokenError::NotYetValid);
        }
        if now >= claims.exp.saturating_add(self.skew) {
            return Err(TokenError::Expired);
        }
        check_ext(&claims.ext)?;
        if claims.boards.as_ref().is_some_and(BTreeSet::is_empty) {
            return Err(bad("brd names at least one board"));
        }
        let caps = claims.caps.intersect(&key.scope.caps);
        Ok(Verified { key: kid, claims, caps, key_caps: key.scope.caps.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::Channel;
    use crate::tenant::{OrgId, ProjectId};
    use crate::verbs::Verb;

    const T0: u64 = 1_800_000_000;

    fn caps(s: &str) -> Capabilities {
        Capabilities::parse(s).unwrap()
    }
    fn ch(s: &str) -> Channel {
        Channel::new(s).unwrap()
    }
    fn ada() -> Principal {
        Principal::person("ada").unwrap()
    }
    fn key(scope: KeyScope) -> SigningKey {
        SigningKey::from_seed(KeyId::new("k1").unwrap(), Project::local(), scope, [7; 32]).unwrap()
    }
    fn ring_of(k: &SigningKey) -> Keyring {
        let mut r = Keyring::new();
        r.add(k.record());
        r
    }

    #[test]
    fn a_minted_token_verifies_and_says_what_it_was_minted_with() {
        let k = key(KeyScope::all());
        let req = TokenRequest::new(ada(), caps("dev/=read,post"), 600).profile(ProfileName::new("fx").unwrap()).ext("attempt", "a-1");
        let m = k.mint(&req, T0).unwrap();
        assert!(m.token.starts_with("mascc1.k1."), "{}", m.token);
        assert!(m.token.len() < 400, "small enough for a header: {} bytes", m.token.len());
        let v = ring_of(&k).verify_at(&m.token, T0 + 1).unwrap();
        assert_eq!(v.claims, m.claims);
        assert_eq!(v.actor().to_string(), "fx via ada");
        assert_eq!(v.claims.exp, T0 + 600);
        assert_eq!(v.claims.ext["attempt"], "a-1");
        assert!(v.caps.allows(&ch("dev/x"), Verb::Post));
        assert!(!v.caps.allows(&ch("ops"), Verb::Read));
        let again = k.mint(&req, T0).unwrap();
        assert_ne!(again.token, m.token, "each token has its own id");
    }

    #[test]
    fn a_token_never_has_more_than_its_key() {
        let k = key(KeyScope::new(caps("team/alpha/=read,post,claim;direct/=read")));
        let m = k.mint(&TokenRequest::new(ada(), caps("*=all"), 60), T0).unwrap();
        assert_eq!(m.claims.caps, caps("team/alpha/=read,post,claim;direct/=read"), "minted: the request ∩ the key");
        let v = ring_of(&k).verify_at(&m.token, T0).unwrap();
        assert!(!v.caps.allows(&ch("dev"), Verb::Read));
        assert!(!v.caps.allows(&ch("team/alpha"), Verb::Manage));
        assert!(matches!(k.mint(&TokenRequest::new(ada(), caps("ops/=read"), 60), T0), Err(TokenError::NoCapabilities)));

        // A minter that writes more than its key into a token (a bug, an old scope): the verifier's key record
        // still bounds it.
        let wide = key(KeyScope::all());
        let m = wide.mint(&TokenRequest::new(ada(), caps("*=all"), 60), T0).unwrap();
        let mut r = Keyring::new();
        r.add(KeyRecord { scope: KeyScope::new(caps("dev/=read")), ..wide.record() });
        let v = r.verify_at(&m.token, T0).unwrap();
        assert_eq!(v.claims.caps, caps("*=all"), "as signed");
        assert_eq!(v.caps, caps("dev/=read"), "as allowed");
        assert!(v.caps.is_within(&v.key_caps));
    }

    #[test]
    fn a_key_mints_only_for_its_principals_and_within_its_lifetime() {
        let st = Principal::service("supertag").unwrap();
        let k = key(KeyScope::all().for_principals([st.clone()]).max_ttl(3600));
        assert!(k.mint(&TokenRequest::new(st.clone(), Capabilities::all(), 3600), T0).is_ok());
        assert_eq!(k.mint(&TokenRequest::new(ada(), Capabilities::all(), 60), T0).unwrap_err(), TokenError::PrincipalNotAllowed(ada()));
        assert_eq!(k.mint(&TokenRequest::new(st.clone(), Capabilities::all(), 3601), T0).unwrap_err(), TokenError::LifetimeTooLong { ttl: 3601, max: 3600 });
        assert!(k.mint(&TokenRequest::new(st, Capabilities::all(), 0), T0).is_err());

        // The verifier checks both too, from its own record of the key.
        let wide = key(KeyScope::all().max_ttl(86400));
        let long = wide.mint(&TokenRequest::new(ada(), Capabilities::all(), 86400), T0).unwrap();
        let mut r = Keyring::new();
        r.add(KeyRecord { scope: KeyScope::all().max_ttl(3600), ..wide.record() });
        assert!(matches!(r.verify_at(&long.token, T0), Err(TokenError::LifetimeTooLong { .. })));
        let mut r = Keyring::new();
        r.add(KeyRecord { scope: KeyScope::all().for_principals([Principal::service("ci").unwrap()]), ..wide.record() });
        let short = wide.mint(&TokenRequest::new(ada(), Capabilities::all(), 60), T0).unwrap();
        assert_eq!(r.verify_at(&short.token, T0).unwrap_err(), TokenError::PrincipalNotAllowed(ada()));
    }

    #[test]
    fn expiry_is_the_verifiers_clock_with_a_small_allowance() {
        let k = key(KeyScope::all());
        let r = ring_of(&k);
        let m = k.mint(&TokenRequest::new(ada(), Capabilities::all(), 300), T0).unwrap();
        assert!(r.verify_at(&m.token, T0).is_ok());
        assert!(r.verify_at(&m.token, T0 + 299).is_ok());
        assert!(r.verify_at(&m.token, T0 + 300 + DEFAULT_SKEW - 1).is_ok(), "within the skew allowance");
        assert_eq!(r.verify_at(&m.token, T0 + 300 + DEFAULT_SKEW).unwrap_err(), TokenError::Expired);
        assert_eq!(r.verify_at(&m.token, T0 + 10_000).unwrap_err(), TokenError::Expired);
        assert!(r.verify_at(&m.token, T0 - DEFAULT_SKEW).is_ok(), "a minter's clock a little ahead");
        assert_eq!(r.verify_at(&m.token, T0 - DEFAULT_SKEW - 1).unwrap_err(), TokenError::NotYetValid);
        let strict = ring_of(&k).with_skew(0);
        assert_eq!(strict.verify_at(&m.token, T0 + 300).unwrap_err(), TokenError::Expired);
        assert!(strict.verify_at(&m.token, T0 + 299).is_ok());
        assert!(r.verify(&m.token).is_err(), "by this machine's clock, long after T0");
        let fresh = k.mint(&TokenRequest::new(ada(), Capabilities::all(), 300), now()).unwrap();
        assert!(r.verify(&fresh.token).is_ok());
    }

    #[test]
    fn a_tampered_token_is_refused() {
        let k = key(KeyScope::new(caps("dev/=read")));
        let r = ring_of(&k);
        let m = k.mint(&TokenRequest::new(ada(), caps("dev/=read"), 300), T0).unwrap();
        let parts: Vec<&str> = m.token.split('.').collect();
        assert_eq!(parts.len(), 4);

        // Rewritten claims (wider capabilities, another principal, a later expiry), signature kept.
        for edit in [
            |c: &mut Claims| c.caps = Capabilities::all(),
            |c: &mut Claims| c.principal = Principal::person("eve").unwrap(),
            |c: &mut Claims| c.exp += 3600,
            |c: &mut Claims| c.profile = Some(ProfileName::new("fx").unwrap()),
            |c: &mut Claims| {
                c.ext.insert("attempt".into(), "other".into());
            },
        ] {
            let mut c = m.claims.clone();
            edit(&mut c);
            let body = B64.encode(serde_json::to_vec(&c).unwrap());
            let t = format!("{}.{}.{}.{}", parts[0], parts[1], body, parts[3]);
            assert_eq!(r.verify_at(&t, T0).unwrap_err(), TokenError::BadSignature);
        }
        // Every single changed character of the claims or the signature.
        let bytes = m.token.as_bytes();
        let start = parts[0].len() + parts[1].len() + 2;
        for i in start..bytes.len() {
            if bytes[i] == b'.' {
                continue;
            }
            let mut b = bytes.to_vec();
            b[i] = if b[i] == b'A' { b'B' } else { b'A' };
            let t = String::from_utf8(b).unwrap();
            assert!(r.verify_at(&t, T0).is_err(), "changed at {i}");
        }
        // Another key's signature, under this key's id.
        let other = SigningKey::from_seed(KeyId::new("k1").unwrap(), Project::local(), KeyScope::all(), [8; 32]).unwrap();
        let forged = other.mint(&TokenRequest::new(ada(), Capabilities::all(), 300), T0).unwrap();
        assert_eq!(r.verify_at(&forged.token, T0).unwrap_err(), TokenError::BadSignature);
        // A swapped key id.
        let mut r2 = r.clone();
        r2.add(KeyRecord { id: KeyId::new("k2").unwrap(), ..k.record() });
        let t = format!("{}.k2.{}.{}", parts[0], parts[2], parts[3]);
        assert_eq!(r2.verify_at(&t, T0).unwrap_err(), TokenError::BadSignature, "the key id is signed");
        // Not a token.
        for t in ["", "mascc1", "mascc1.k1.x", "mascc2.k1.a.b", "mascc1.k1.a.b.c", "mascc1.bad key.a.b"] {
            assert!(matches!(r.verify_at(t, T0), Err(TokenError::Malformed(_))), "{t:?}");
        }
        assert!(matches!(r.verify_at(&"a".repeat(MAX_TOKEN + 1), T0), Err(TokenError::TooLong(_))));
        // A revoked key.
        let mut r3 = r.clone();
        r3.remove(k.id());
        assert!(matches!(r3.verify_at(&m.token, T0), Err(TokenError::UnknownKey(_))));
    }

    #[test]
    fn a_token_is_bound_to_its_keys_tenant() {
        let acme = Project::new(OrgId::new("acme").unwrap(), ProjectId::new("web").unwrap());
        let k = SigningKey::from_seed(KeyId::new("k1").unwrap(), acme.clone(), KeyScope::all(), [7; 32]).unwrap();
        let m = k.mint(&TokenRequest::new(ada(), Capabilities::all(), 60), T0).unwrap();
        assert_eq!(m.claims.tenant, acme);
        let mut r = Keyring::new();
        r.add(KeyRecord { tenant: Project::local(), ..k.record() });
        assert_eq!(r.verify_at(&m.token, T0).unwrap_err(), TokenError::WrongTenant);
    }

    #[test]
    fn a_narrowed_token_never_widens() {
        let k = key(KeyScope::all());
        let r = ring_of(&k);
        let parent = k.mint(&TokenRequest::new(ada(), caps("dev/=read,post,claim"), 600).ext("attempt", "a-1"), T0).unwrap();
        let pv = r.verify_at(&parent.token, T0).unwrap();
        let fx = ProfileName::new("fx").unwrap();

        let child = k.attenuate(&pv, &caps("*=all"), None, Some(fx.clone()), 3600, T0 + 10).unwrap();
        let cv = r.verify_at(&child.token, T0 + 10).unwrap();
        assert_eq!(cv.caps, caps("dev/=read,post,claim"), "asked for everything, got the parent's");
        assert_eq!(cv.claims.exp, T0 + 600, "expires with its parent");
        assert_eq!(cv.claims.ext, pv.claims.ext);
        assert_eq!(cv.actor().to_string(), "fx via ada");

        let gc = k.attenuate(&cv, &caps("dev/a/=read,manage"), None, None, 60, T0 + 20).unwrap();
        let gv = r.verify_at(&gc.token, T0 + 20).unwrap();
        assert_eq!(gv.caps, caps("dev/a/=read"));
        assert_eq!(gv.claims.profile, Some(fx.clone()), "the profile stays");
        assert_eq!(gv.claims.exp, T0 + 80);
        assert!(gv.caps.is_within(&cv.caps) && cv.caps.is_within(&pv.caps));

        assert!(matches!(k.attenuate(&cv, &Capabilities::all(), None, Some(ProfileName::new("other").unwrap()), 60, T0), Err(TokenError::ProfileChange { .. })));
        assert_eq!(k.attenuate(&pv, &caps("ops/=read"), None, None, 60, T0).unwrap_err(), TokenError::NoCapabilities);
        assert_eq!(k.attenuate(&pv, &Capabilities::all(), None, None, 60, T0 + 600).unwrap_err(), TokenError::Expired);
        let other = SigningKey::from_seed(KeyId::new("k9").unwrap(), Project::local(), KeyScope::all(), [9; 32]).unwrap();
        assert!(other.attenuate(&pv, &Capabilities::all(), None, None, 60, T0).is_err(), "only its own key narrows a token");
    }

    fn boards(names: &[&str]) -> BTreeSet<BoardName> {
        names.iter().map(|n| BoardName::new(*n).unwrap()).collect()
    }

    #[test]
    fn a_token_limited_to_boards_says_so_and_a_token_without_is_for_every_board() {
        let k = key(KeyScope::all());
        let r = ring_of(&k);
        let req = TokenRequest::new(ada(), caps("*=read"), 600).board(BoardName::new("wb-2").unwrap()).board(BoardName::new("wb-1").unwrap());
        let m = k.mint(&req, T0).unwrap();
        let body = m.token.split('.').nth(2).unwrap();
        let json = String::from_utf8(B64.decode(body).unwrap()).unwrap();
        assert!(json.contains(r#""cap":{"*":"read"},"brd":["wb-1","wb-2"],"jti":"#), "after cap, by their bytes: {json}");
        let v = r.verify_at(&m.token, T0).unwrap();
        assert_eq!(v.claims.boards, Some(boards(&["wb-1", "wb-2"])));
        assert!(v.allows_board("wb-1") && v.allows_board("wb-2"));
        assert!(!v.allows_board("main") && !v.allows_board("wb-3"));

        let all = r.verify_at(&k.mint(&TokenRequest::new(ada(), caps("*=read"), 600), T0).unwrap().token, T0).unwrap();
        assert_eq!(all.claims.boards, None);
        assert!(!String::from_utf8(B64.decode(k.mint(&TokenRequest::new(ada(), caps("*=read"), 600), T0).unwrap().token.split('.').nth(2).unwrap()).unwrap()).unwrap().contains("brd"), "no brd for no limit");
        assert!(all.allows_board("main") && all.allows_board("anything"));

        // An empty list is refused when minting and when checking; a name that is not a board's is malformed.
        let mut none = TokenRequest::new(ada(), caps("*=read"), 600);
        none.boards = Some(BTreeSet::new());
        assert_eq!(k.mint(&none, T0).unwrap_err(), TokenError::NoBoards);
        let mut c = m.claims.clone();
        c.boards = Some(BTreeSet::new());
        assert!(matches!(r.verify_at(&k.sign(c).unwrap().token, T0), Err(TokenError::Malformed(_))));
        let forged = format!(r#"{{"v":1,"t":{{"org":"local","project":"local"}},"sub":"person:ada","iat":{T0},"exp":{},"cap":{{"*":"read"}},"brd":["Main"],"jti":"x"}}"#, T0 + 60);
        let signed = format!("{PREFIX}.k1.{}", B64.encode(forged));
        let token = format!("{signed}.{}", B64.encode(k.pair.sign(signed.as_bytes()).as_ref()));
        assert!(matches!(r.verify_at(&token, T0), Err(TokenError::Malformed(_))));
    }

    #[test]
    fn a_narrowed_token_never_gains_a_board() {
        let k = key(KeyScope::all());
        let r = ring_of(&k);
        let free = r.verify_at(&k.mint(&TokenRequest::new(ada(), Capabilities::all(), 600), T0).unwrap().token, T0).unwrap();
        let ab = k.attenuate(&free, &Capabilities::all(), Some(&boards(&["a", "b"])), None, 600, T0).unwrap();
        let abv = r.verify_at(&ab.token, T0).unwrap();
        assert_eq!(abv.claims.boards, Some(boards(&["a", "b"])), "a parent with no limit takes the one given");
        let b = r.verify_at(&k.attenuate(&abv, &Capabilities::all(), Some(&boards(&["b", "c"])), None, 600, T0).unwrap().token, T0).unwrap();
        assert_eq!(b.claims.boards, Some(boards(&["b"])), "the parent's boards ∩ the ones asked for");
        let same = r.verify_at(&k.attenuate(&abv, &Capabilities::all(), None, None, 600, T0).unwrap().token, T0).unwrap();
        assert_eq!(same.claims.boards, Some(boards(&["a", "b"])), "none asked: the parent's");
        assert_eq!(k.attenuate(&b, &Capabilities::all(), Some(&boards(&["a"])), None, 600, T0).unwrap_err(), TokenError::NoBoards, "a cannot come back");
    }

    /// The board-limited test vector of spec/board.md §9.6 (the TypeScript SDK checks it too).
    #[test]
    fn the_specs_board_test_vector() {
        const TOKEN: &str = "mascc1.k1.eyJ2IjoxLCJ0Ijp7Im9yZyI6ImxvY2FsIiwicHJvamVjdCI6ImRlbW8ifSwic3ViIjoicGVyc29uOmFkYSIsImlhdCI6MTgwMDAwMDAwMCwiZXhwIjoxODAwMDAwNjAwLCJjYXAiOnsiZGV2LyI6InJlYWQifSwiYnJkIjpbIndiLTciXSwianRpIjoiQUFFQ0F3UUZCZ2NJIn0.uSRSzM0GPAw2I05vmB6m3LJeOxkgb1nLE9OxpSwOnglKDTRyipgPnK9u-Hr04WX2H7vdpEkI15a7qtM1QyI4Bw";
        let demo = Project::new(OrgId::new("local").unwrap(), ProjectId::new("demo").unwrap());
        let k = SigningKey::from_seed(KeyId::new("k1").unwrap(), demo.clone(), KeyScope::new(caps("dev/=all")).max_ttl(3600), [7; 32]).unwrap();
        let claims = Claims {
            v: 1,
            tenant: demo,
            principal: ada(),
            profile: None,
            iat: 1_800_000_000,
            exp: 1_800_000_600,
            caps: caps("dev/=read"),
            boards: Some(boards(&["wb-7"])),
            jti: "AAECAwQFBgcI".into(),
            ext: BTreeMap::new(),
        };
        assert_eq!(k.sign(claims.clone()).unwrap().token, TOKEN);
        let v = ring_of(&k).verify_at(TOKEN, 1_800_000_001).unwrap();
        assert_eq!(v.claims, claims);
        assert!(v.allows_board("wb-7") && !v.allows_board("main"));
    }

    /// The test vector of spec/board.md §9.6, which the TypeScript SDK checks too (sdk/typescript/test/token.test.ts):
    /// the same key and claims sign to the same bytes, and the token verifies.
    #[test]
    fn the_specs_test_vector() {
        const TOKEN: &str = "mascc1.k1.eyJ2IjoxLCJ0Ijp7Im9yZyI6ImxvY2FsIiwicHJvamVjdCI6ImRlbW8ifSwic3ViIjoicGVyc29uOmFkYSIsInByZiI6ImZ4IiwiaWF0IjoxODAwMDAwMDAwLCJleHAiOjE4MDAwMDA2MDAsImNhcCI6eyJkZXYvIjoicmVhZCxwb3N0IiwiZGV2L3Jldmlld3MiOiJsYWJlbCJ9LCJqdGkiOiJBQUVDQXdRRkJnY0kiLCJleHQiOnsiYXR0ZW1wdCI6ImEtMSJ9fQ.wHYf0Kpx8mIfITA9MaAZAiLp70x-OX6QJc80KzSXQ9rSdeNeHGa0IsL0jkoKD_bl9eF_ELoMeLw6GFpzU5HMDw";
        let demo = Project::new(OrgId::new("local").unwrap(), ProjectId::new("demo").unwrap());
        let k = SigningKey::from_seed(KeyId::new("k1").unwrap(), demo.clone(), KeyScope::new(caps("dev/=all")).max_ttl(3600), [7; 32]).unwrap();
        assert_eq!(k.record().public, "6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw");
        let claims = Claims {
            v: 1,
            tenant: demo,
            principal: ada(),
            profile: Some(ProfileName::new("fx").unwrap()),
            iat: 1_800_000_000,
            exp: 1_800_000_600,
            caps: caps("dev/=read,post;dev/reviews=label"),
            boards: None,
            jti: "AAECAwQFBgcI".into(),
            ext: [("attempt".to_string(), "a-1".to_string())].into(),
        };
        assert_eq!(k.sign(claims.clone()).unwrap().token, TOKEN);
        let v = ring_of(&k).verify_at(TOKEN, 1_800_000_001).unwrap();
        assert_eq!(v.claims, claims);
        assert_eq!(v.actor().to_string(), "fx via ada");
        assert_eq!(serde_json::to_string(&k.record()).unwrap(), r#"{"id":"k1","tenant":{"org":"local","project":"demo"},"public":"6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw","scope":{"caps":{"dev/":"all"},"max_ttl":3600}}"#);
    }

    #[test]
    fn keys_round_trip_through_their_seed_and_record() {
        let k = SigningKey::generate(Project::local(), KeyScope::all()).unwrap();
        assert_eq!(k.id().as_str().len(), 16);
        let again = SigningKey::from_seed(k.id().clone(), k.tenant().clone(), k.scope().clone(), k.seed()).unwrap();
        assert_eq!(again.record(), k.record());
        let rec: KeyRecord = serde_json::from_str(&serde_json::to_string(&k.record()).unwrap()).unwrap();
        assert_eq!(rec, k.record());
        assert!(!format!("{k:?}").contains("seed"), "Debug does not show the secret");
        let m = k.mint(&TokenRequest::new(ada(), Capabilities::all(), 60), T0).unwrap();
        let mut r = Keyring::new();
        r.add(rec);
        assert!(r.verify_at(&m.token, T0).is_ok());
        assert_ne!(SigningKey::generate(Project::local(), KeyScope::all()).unwrap().record().public, k.record().public);
    }
}
