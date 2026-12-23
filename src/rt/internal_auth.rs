//! Port of v1 `server/internal_auth.py`: per-caller tokens for `/api/internal/*`.
//!
//! The secret lives only in memory and is regenerated on every server start. Tokens are
//! `name.hex(hmac_sha256(secret, "anima:" + name))` for animas (set on their processes as
//! `ANIMAWORKS_INTERNAL_AUTH`) and `operator.hex(hmac_sha256(secret, "operator"))` for human CLI
//! runs (written to `DATA/run/internal_api.auth`, mode 0600). The v1 CLIs send the token in the
//! `X-AnimaWorks-Internal-Auth` header (`core/internal_api.py`).
use crate::rt::config::Config;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, io::Read, path::Path};

pub const HEADER: &str = "X-AnimaWorks-Internal-Auth";
pub const ENV: &str = "ANIMAWORKS_INTERNAL_AUTH";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    Anima(String),
    Operator,
}

impl Caller {
    pub fn name(&self) -> &str {
        match self {
            Caller::Anima(name) => name,
            Caller::Operator => "operator",
        }
    }
}

#[derive(Clone)]
pub struct InternalAuth {
    secret: [u8; 32],
}

fn hmac_sha256(key: &[u8; 32], msg: &[u8]) -> String {
    let mut block = [0u8; 64];
    block[..32].copy_from_slice(key);
    let (mut inner, mut outer) = (Sha256::new(), Sha256::new());
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(msg);
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    format!("{:x}", outer.finalize())
}

fn equal(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// v1 `core/anima/factory.py` `validate_anima_name` (valid when it returns None).
pub fn valid_anima_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-'))
}

impl InternalAuth {
    pub fn from_secret(secret: [u8; 32]) -> Self {
        Self { secret }
    }

    pub fn generate() -> Result<Self> {
        let mut secret = [0u8; 32];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut secret))
            .context("read /dev/urandom")?;
        Ok(Self { secret })
    }

    pub fn token_for_anima(&self, name: &str) -> String {
        format!(
            "{name}.{}",
            hmac_sha256(&self.secret, format!("anima:{name}").as_bytes())
        )
    }

    pub fn operator_token(&self) -> String {
        format!("operator.{}", hmac_sha256(&self.secret, b"operator"))
    }

    pub fn verify(&self, header: Option<&str>) -> Option<Caller> {
        let token = header?.trim();
        let (name, digest) = token.split_once('.')?;
        if name.is_empty() {
            return None;
        }
        // An anima may legitimately be named "operator", so fall through on mismatch.
        if name == "operator" && equal(digest, &hmac_sha256(&self.secret, b"operator")) {
            return Some(Caller::Operator);
        }
        if !valid_anima_name(name) {
            return None;
        }
        equal(token, &self.token_for_anima(name)).then(|| Caller::Anima(name.to_string()))
    }

    /// v1 `write_operator_token`: atomic write, owner-only.
    pub fn write_operator_token(&self, path: &Path) -> Result<()> {
        crate::rt::state::atomic_write_bytes(
            path,
            self.operator_token().as_bytes(),
            Some(0o600),
            false,
        )
    }
}

/// v1 `remove_operator_token` (call on shutdown).
pub fn remove_operator_token(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// What a request with a failed check gets, from `config.server.internal_api_auth`.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Allowed(Option<Caller>),
    /// Mode "log": allow but log `internal_api_auth_missing` / `internal_api_authz_denied`.
    AllowedLogged,
    /// 401 `server.internal_auth_required` (authentication) or 403 (authorization).
    Denied,
}

/// v1 `require_internal_caller`; `mode` is `config.server.internal_api_auth`.
pub fn require_caller(auth: &InternalAuth, mode: &str, header: Option<&str>) -> Verdict {
    if mode == "off" {
        return Verdict::Allowed(None);
    }
    match auth.verify(header) {
        Some(caller) => Verdict::Allowed(Some(caller)),
        None if mode == "log" => Verdict::AllowedLogged,
        None => Verdict::Denied,
    }
}

/// v1 `descendants_of(config.animas, root)` (supervisor links, cycle-safe).
pub fn descendants_of(config: &Config, root: &str) -> BTreeSet<String> {
    let children = |parent: &str| -> Vec<String> {
        config
            .animas
            .iter()
            .filter(|(_, cfg)| cfg.supervisor.as_deref() == Some(parent))
            .map(|(name, _)| name.clone())
            .collect()
    };
    let (mut out, mut visited) = (BTreeSet::new(), BTreeSet::from([root.to_string()]));
    let mut queue: std::collections::VecDeque<String> = children(root).into();
    while let Some(current) = queue.pop_front() {
        if !visited.insert(current.clone()) {
            continue;
        }
        out.insert(current.clone());
        queue.extend(children(&current));
    }
    out
}

/// v1 `ensure_self` / `ensure_self_or_descendant`: true when allowed. In mode "log" the caller
/// logs `internal_api_authz_denied` and allows; in "enforce" it answers 403.
pub fn authorized(
    config: &Config,
    caller: Option<&Caller>,
    claimed: Option<&str>,
    descendants: bool,
) -> bool {
    let Some(Caller::Anima(name)) = caller else {
        return true;
    };
    let claimed = claimed.filter(|c| !c.is_empty());
    match claimed {
        Some(c) if c == name => true,
        Some(c) if descendants => descendants_of(config, name).contains(c),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> InternalAuth {
        let mut secret = [0u8; 32];
        secret
            .iter_mut()
            .enumerate()
            .for_each(|(i, b)| *b = i as u8);
        InternalAuth::from_secret(secret)
    }

    #[test]
    fn tokens_match_v1_hmac() {
        // python: "sakura." + hmac.new(bytes(range(32)), b"anima:sakura", "sha256").hexdigest()
        let a = auth();
        assert_eq!(
            a.token_for_anima("sakura"),
            "sakura.30dda49a3fb6982b719d946a86916935de35c438484e76a693f7606248f896bf"
        );
        assert_eq!(
            a.operator_token(),
            "operator.9e404dc2142e4568e50bb481dabeb7f4e0cee8d00bf0f79fe6d377ab11b2155a"
        );
    }

    #[test]
    fn verify_and_modes() {
        let a = auth();
        let tok = a.token_for_anima("rin");
        assert_eq!(
            a.verify(Some(&format!(" {tok} "))),
            Some(Caller::Anima("rin".into()))
        );
        assert_eq!(a.verify(Some(&a.operator_token())), Some(Caller::Operator));
        assert_eq!(a.verify(Some("rin.00")), None);
        assert_eq!(a.verify(Some("Rin.00")), None);
        assert_eq!(a.verify(Some("nodot")), None);
        assert_eq!(a.verify(None), None);
        assert_eq!(require_caller(&a, "off", None), Verdict::Allowed(None));
        assert_eq!(require_caller(&a, "log", None), Verdict::AllowedLogged);
        assert_eq!(require_caller(&a, "enforce", Some("x.y")), Verdict::Denied);
        let other = InternalAuth::generate().unwrap();
        assert_eq!(other.verify(Some(&tok)), None);
    }

    #[test]
    fn authorization_follows_supervisor_links() {
        let config: Config = serde_json::from_value(serde_json::json!({"animas": {
            "boss": {}, "mid": {"supervisor": "boss"}, "leaf": {"supervisor": "mid"},
            "loop": {"supervisor": "loop"}, "other": {}
        }}))
        .unwrap();
        let boss = Caller::Anima("boss".into());
        assert!(authorized(&config, Some(&boss), Some("boss"), false));
        assert!(!authorized(&config, Some(&boss), Some("leaf"), false));
        assert!(authorized(&config, Some(&boss), Some("leaf"), true));
        assert!(!authorized(&config, Some(&boss), Some("other"), true));
        assert!(!authorized(&config, Some(&boss), None, false));
        assert!(authorized(
            &config,
            Some(&Caller::Operator),
            Some("other"),
            false
        ));
        assert!(authorized(&config, None, Some("other"), false));
        assert_eq!(descendants_of(&config, "loop"), BTreeSet::new());
    }

    #[test]
    fn operator_token_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/internal_api.auth");
        auth().write_operator_token(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            auth().operator_token()
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        remove_operator_token(&path);
        assert!(!path.exists());
    }
}
