//! In-memory cookie sessions with TTL expiry and a hard size cap (no unbounded growth).

use crate::util::random_hex;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const COOKIE_NAME: &str = "SESSID";

pub struct Session {
    pub visits: u64,
    pub data: HashMap<String, String>,
    pub last_seen: Instant,
}

pub struct SessionStore {
    map: HashMap<String, Session>,
    ttl: Duration,
    max: usize,
}

impl SessionStore {
    pub fn new(ttl: Duration, max: usize) -> Self {
        SessionStore { map: HashMap::new(), ttl, max }
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl.as_secs()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Starts/continues a session. Returns `(id, is_new)`; visits are incremented.
    pub fn begin(&mut self, cookie: Option<&str>) -> (String, bool) {
        let now = Instant::now();
        if let Some(id) = cookie {
            if let Some(s) = self.map.get_mut(id) {
                if now.duration_since(s.last_seen) <= self.ttl {
                    s.last_seen = now;
                    s.visits += 1;
                    return (id.to_string(), false);
                }
                self.map.remove(id);
            }
        }
        if self.map.len() >= self.max {
            self.sweep();
            if self.map.len() >= self.max {
                // evict the least recently used session
                if let Some(oldest) = self
                    .map
                    .iter()
                    .min_by_key(|(_, s)| s.last_seen)
                    .map(|(k, _)| k.clone())
                {
                    self.map.remove(&oldest);
                }
            }
        }
        let id = random_hex(16);
        self.map.insert(
            id.clone(),
            Session { visits: 1, data: HashMap::new(), last_seen: now },
        );
        (id, true)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.map.get_mut(id)
    }

    pub fn destroy(&mut self, id: &str) {
        self.map.remove(id);
    }

    pub fn sweep(&mut self) {
        let now = Instant::now();
        let ttl = self.ttl;
        self.map.retain(|_, s| now.duration_since(s.last_seen) <= ttl);
    }

    pub fn set_cookie_header(&self, id: &str) -> String {
        format!(
            "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
            COOKIE_NAME,
            id,
            self.ttl.as_secs()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_and_continue() {
        let mut s = SessionStore::new(Duration::from_secs(60), 10);
        let (id, new) = s.begin(None);
        assert!(new);
        assert_eq!(id.len(), 32);
        let (id2, new2) = s.begin(Some(&id));
        assert!(!new2);
        assert_eq!(id, id2);
        assert_eq!(s.get_mut(&id).unwrap().visits, 2);
    }

    #[test]
    fn unknown_cookie_creates_fresh_session() {
        let mut s = SessionStore::new(Duration::from_secs(60), 10);
        let (id, new) = s.begin(Some("forged"));
        assert!(new);
        assert_ne!(id, "forged");
    }

    #[test]
    fn expiry_and_cap() {
        let mut s = SessionStore::new(Duration::from_millis(0), 3);
        let (id, _) = s.begin(None);
        std::thread::sleep(Duration::from_millis(5));
        let (_, new) = s.begin(Some(&id));
        assert!(new, "expired session must not be reused");
        let mut s = SessionStore::new(Duration::from_secs(60), 3);
        for _ in 0..10 {
            s.begin(None);
        }
        assert!(s.len() <= 3);
        let (id, _) = s.begin(None);
        s.destroy(&id);
        assert!(s.get_mut(&id).is_none());
    }
}
