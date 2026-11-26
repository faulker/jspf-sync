//! The optional web login: one username and password, off by default.
//!
//! The username and an Argon2id hash live in the settings file under keys the
//! settings page can't write. They're read on every check, so `jspf-sync
//! login` works while `serve` runs. Sessions are kept in memory and belong to
//! one login (its name and hash), so changing either signs everyone out.

use anyhow::{anyhow, ensure, Result};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use rand::distributions::{Alphanumeric, DistString};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// Cookie holding the session.
pub const COOKIE: &str = "jspf_sync_session";
/// How long a session lasts, in seconds.
pub const SESSION_SECS: u64 = 30 * 24 * 3600;
/// Shortest password accepted.
pub const MIN_PASSWORD: usize = 8;
/// Longest password hashed, so a huge body can't tie up the CPU.
const MAX_PASSWORD: usize = 1024;

/// The saved login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub user: String,
    pub hash: String,
}

/// The login in `config`, `None` when it's off. On without a name or hash is
/// an error, so a damaged file never leaves the page open.
pub fn login(config: &Map<String, Value>) -> Result<Option<Login>> {
    match config.get("login_enabled") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Bool(true)) => {}
        Some(_) => return Err(anyhow!("login_enabled must be true or false")),
    }
    let text = |k: &str| {
        config
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .ok_or_else(|| anyhow!("login is on but {k} isn't set; run `jspf-sync login set`"))
    };
    Ok(Some(Login {
        user: text("login_user")?,
        hash: text("login_hash")?,
    }))
}

/// Turn the login on with this name and password.
pub fn set(config: &mut Map<String, Value>, user: &str, password: &str) -> Result<()> {
    let user = user.trim();
    ensure!(!user.is_empty(), "enter a username");
    ensure!(
        password.chars().count() >= MIN_PASSWORD,
        "the password must have at least {MIN_PASSWORD} characters"
    );
    ensure!(password.len() <= MAX_PASSWORD, "the password is too long");
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
        .map_err(|e| anyhow!("hashing the password: {e}"))?
        .to_string();
    config.insert("login_enabled".into(), true.into());
    config.insert("login_user".into(), user.into());
    config.insert("login_hash".into(), hash.into());
    Ok(())
}

/// Turn the login off and forget the name and password.
pub fn disable(config: &mut Map<String, Value>) {
    for k in ["login_enabled", "login_user", "login_hash"] {
        config.remove(k);
    }
}

/// Whether `user` and `password` are right. A wrong name costs as much time
/// as a wrong password. Slow on purpose: run it off the async threads.
pub fn verify(login: &Login, user: &str, password: &str) -> bool {
    if password.len() > MAX_PASSWORD {
        return false;
    }
    let right_password = PasswordHash::new(&login.hash).is_ok_and(|h| {
        Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok()
    });
    right_password & (user.trim() == login.user)
}

/// Signed-in browsers, and how many sign-ins failed in a row.
#[derive(Default)]
pub struct Sessions {
    open: Mutex<HashMap<String, (Login, u64)>>,
    /// Failures in a row; held while a password is checked.
    failures: tokio::sync::Mutex<u32>,
}

impl Sessions {
    /// Start a session for `login` and return its token.
    pub fn start(&self, login: &Login, now: u64) -> String {
        let token = Alphanumeric.sample_string(&mut rand::thread_rng(), 48);
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        open.retain(|_, (l, until)| l == login && *until > now);
        open.insert(token.clone(), (login.clone(), now + SESSION_SECS));
        token
    }

    /// Whether `token` is a live session of `login`.
    pub fn valid(&self, token: &str, login: &Login, now: u64) -> bool {
        self.open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .is_some_and(|(l, until)| l == login && *until > now)
    }

    /// End a session.
    pub fn end(&self, token: &str) {
        self.open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token);
    }

    /// Check a name and password. One attempt at a time, each waiting
    /// longer (up to 30s) the more that failed in a row before it.
    pub async fn attempt(&self, login: &Login, user: &str, password: &str) -> Result<bool> {
        let Ok(mut f) = self.failures.try_lock() else {
            return Err(anyhow!("another sign-in is being checked; try again in a moment"));
        };
        // Counted first, so hanging up early doesn't dodge the delay.
        let wait = delay(*f);
        *f = f.saturating_add(1);
        tokio::time::sleep(wait).await;
        let (l, u, p) = (login.clone(), user.to_string(), password.to_string());
        let ok = tokio::task::spawn_blocking(move || verify(&l, &u, &p)).await?;
        if ok {
            *f = 0;
        }
        Ok(ok)
    }
}

/// Wait before checking a password after `failed` failures in a row: none
/// for the first three, then 1s, 2s, 4s and so on up to 30s.
fn delay(failed: u32) -> Duration {
    match failed {
        0..=2 => Duration::ZERO,
        n => Duration::from_secs(1u64 << (n - 3).min(5)).min(Duration::from_secs(30)),
    }
}

/// The session token in a `Cookie` header.
pub fn session_cookie(header: &str) -> Option<&str> {
    header
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn set_verify_and_disable() {
        let mut c = Map::new();
        assert_eq!(login(&c).unwrap(), None);
        assert!(set(&mut c, "rob", "short").is_err());
        assert!(set(&mut c, "  ", "long enough").is_err());
        assert!(c.is_empty());
        set(&mut c, " rob ", "long enough").unwrap();
        let l = login(&c).unwrap().unwrap();
        assert!(l.hash.starts_with("$argon2id$"));
        assert!(verify(&l, "rob", "long enough"));
        assert!(!verify(&l, "rob", "wrong one"));
        assert!(!verify(&l, "bob", "long enough"));
        disable(&mut c);
        assert_eq!(login(&c).unwrap(), None);
    }

    #[test]
    fn a_damaged_login_is_an_error_not_open() {
        for v in [json!({"login_enabled": true}), json!({"login_enabled": "yes"})] {
            assert!(login(v.as_object().unwrap()).is_err(), "{v}");
        }
    }

    #[test]
    fn sessions_end_with_time_sign_out_and_login_changes() {
        let s = Sessions::default();
        let l = Login { user: "rob".into(), hash: "h".into() };
        let t = s.start(&l, 100);
        assert!(s.valid(&t, &l, 101));
        assert!(!s.valid("other", &l, 101));
        assert!(!s.valid(&t, &l, 100 + SESSION_SECS));
        let changed = Login { hash: "h2".into(), ..l.clone() };
        assert!(!s.valid(&t, &changed, 101));
        s.end(&t);
        assert!(!s.valid(&t, &l, 101));
    }

    #[test]
    fn failures_slow_down_up_to_30s() {
        assert_eq!(delay(2), Duration::ZERO);
        assert_eq!(delay(3), Duration::from_secs(1));
        assert_eq!(delay(5), Duration::from_secs(4));
        assert_eq!(delay(u32::MAX), Duration::from_secs(30));
    }

    #[test]
    fn finds_the_session_cookie() {
        assert_eq!(session_cookie("a=1; jspf_sync_session=tok; b=2"), Some("tok"));
        assert_eq!(session_cookie("xjspf_sync_session=tok"), None);
    }
}
