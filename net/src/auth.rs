//! One-time token, redeemed for a session cookie.
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use subtle::ConstantTimeEq;

const COOKIE_NAME: &str = "tailremote_session";

pub struct Auth {
    token: String,
    cookie: String,
    redeemed: AtomicBool,
}

// Hand-written so the secrets can never reach a log through `{:?}`.
impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Auth").finish_non_exhaustive()
    }
}

pub(crate) fn random_hex() -> io::Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(io::Error::other)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

impl Auth {
    /// Returns the instance and the token to hand to the user.
    pub fn new() -> io::Result<(Auth, String)> {
        // Drawn separately: seeing the token must not reveal the cookie.
        let token = random_hex()?;
        let cookie = random_hex()?;
        let auth = Auth {
            token: token.clone(),
            cookie,
            redeemed: AtomicBool::new(false),
        };
        Ok((auth, token))
    }

    /// The `Set-Cookie` value, for the first correct token only.
    pub fn redeem(&self, token: &str) -> Option<String> {
        if !eq(token, &self.token) {
            return None;
        }
        // Of two racing requests, exactly one flips the flag.
        self.redeemed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(format!(
            "{COOKIE_NAME}={}; Path=/; HttpOnly; SameSite=Strict",
            self.cookie
        ))
    }

    pub fn allowed(&self, cookie_header: Option<&str>) -> bool {
        let Some(h) = cookie_header else { return false };
        // Check every cookie, so timing does not depend on which one matched.
        let mut ok = false;
        for part in h.split(';') {
            if let Some((name, value)) = part.trim().split_once('=') {
                ok |= name == COOKIE_NAME && eq(value, &self.cookie);
            }
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn is_hex32(s: &str) -> bool {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    fn cookie_value(set_cookie: &str) -> &str {
        set_cookie
            .split(';')
            .next()
            .unwrap()
            .split_once('=')
            .unwrap()
            .1
    }

    #[test]
    fn token_is_32_hex_and_unique() {
        let (_, a) = Auth::new().unwrap();
        let (_, b) = Auth::new().unwrap();
        assert!(is_hex32(&a) && is_hex32(&b));
        assert_ne!(a, b);
    }

    #[test]
    fn redeems_once_with_exact_cookie_format() {
        let (auth, token) = Auth::new().unwrap();
        assert_eq!(auth.redeem(&"0".repeat(32)), None);
        let c = auth.redeem(&token).unwrap();
        let v = cookie_value(&c);
        assert!(is_hex32(v));
        assert_eq!(
            c,
            format!("tailremote_session={v}; Path=/; HttpOnly; SameSite=Strict")
        );
        assert_eq!(auth.redeem(&token), None);
    }

    #[test]
    fn wrong_token_does_not_burn_the_real_one() {
        let (auth, token) = Auth::new().unwrap();
        assert_eq!(auth.redeem("nope"), None);
        assert_eq!(auth.redeem(""), None);
        assert!(auth.redeem(&token).is_some());
    }

    #[test]
    fn cookie_differs_from_token() {
        let (auth, token) = Auth::new().unwrap();
        let c = auth.redeem(&token).unwrap();
        assert_ne!(cookie_value(&c), token);
    }

    #[test]
    fn allowed_finds_the_cookie_and_rejects_the_rest() {
        let (auth, token) = Auth::new().unwrap();
        let v = cookie_value(&auth.redeem(&token).unwrap()).to_owned();
        assert!(auth.allowed(Some(&format!("tailremote_session={v}"))));
        assert!(auth.allowed(Some(&format!("a=b; tailremote_session={v}; c=d"))));
        assert!(auth.allowed(Some(&format!("a=b;tailremote_session={v}"))));
        assert!(!auth.allowed(None));
        assert!(!auth.allowed(Some("")));
        assert!(!auth.allowed(Some("tailremote_session=")));
        assert!(!auth.allowed(Some(&format!("tailremote_session={}", &v[..31]))));
        assert!(!auth.allowed(Some(&format!("tailremote_session={v}0"))));
        assert!(!auth.allowed(Some(&format!("tailremote_session={}", "0".repeat(32)))));
        assert!(!auth.allowed(Some(&format!("other_session={v}"))));
        assert!(!auth.allowed(Some(&format!("xtailremote_session={v}"))));
        assert!(!auth.allowed(Some(&v)));
    }

    #[test]
    fn debug_hides_secrets() {
        let (auth, token) = Auth::new().unwrap();
        let c = auth.redeem(&token).unwrap();
        let dbg = format!("{auth:?}");
        assert!(!dbg.contains(&token) && !dbg.contains(cookie_value(&c)));
    }

    #[test]
    fn racing_redeems_have_one_winner() {
        for _ in 0..50 {
            let (auth, token) = Auth::new().unwrap();
            let auth = Arc::new(auth);
            let barrier = Arc::new(std::sync::Barrier::new(8));
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    let (a, t, b) = (auth.clone(), token.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        b.wait();
                        a.redeem(&t).is_some()
                    })
                })
                .collect();
            let wins = hs
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|w| *w)
                .count();
            assert_eq!(wins, 1);
        }
    }
}
