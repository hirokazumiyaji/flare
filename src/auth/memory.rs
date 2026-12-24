use std::collections::BTreeMap;
use std::sync::Arc;

use super::{
    validate_email, validate_password, Auth, AuthError, AuthSession, AuthToken, AuthUser,
    DEFAULT_ID_TOKEN_TTL_SECONDS,
};
use crate::domain::memory::{record_bytes, MemoryShare, SharedByteBudget};

/// Clock for Auth session TTL. Returns Unix time in seconds.
///
/// `InMemoryAuth::default()` uses system time; tests inject a closure so
/// they can advance past `expires_at` without `sleep`.
pub type AuthClock = Arc<dyn Fn() -> i64 + Send + Sync + 'static>;

#[derive(Clone)]
struct StoredUser {
    user: AuthUser,
    password: String,
}

impl std::fmt::Debug for StoredUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredUser")
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Estimated heap bytes of `stored`, whose `email` is the key.
fn user_bytes(email: &str, stored: &StoredUser) -> usize {
    let strings = stored.user.strings().chain([email, &stored.password]);
    record_bytes(strings.map(str::len))
}

/// Deterministic, in-process Auth backend used by `run_script` and tests.
///
/// It is a test fake: passwords are kept in plain text for as long as the
/// backend lives, also after `sign_out`. Do not give it real ones.
///
/// It intentionally implements the same observable contract as the emulator
/// adapter, including a local session, token expiry, and typed errors.  The
/// generated token strings are fake and are never printed by the language.
pub struct InMemoryAuth {
    users: BTreeMap<String, StoredUser>,
    session: Option<AuthSession>,
    next_id: u64,
    next_token: u64,
    clock: AuthClock,
    /// The aggregate `user_bytes` of `users`.
    memory: MemoryShare,
}

impl std::fmt::Debug for InMemoryAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryAuth")
            .field("users", &self.users)
            .field("session", &self.session)
            .field("next_id", &self.next_id)
            .field("next_token", &self.next_token)
            .finish()
    }
}

impl Default for InMemoryAuth {
    fn default() -> Self {
        Self::with_clock(super::now_unix)
    }
}

impl InMemoryAuth {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inject a clock for the Auth session lifetime. `clock` returns Unix
    /// time in seconds; tests use this to advance past `expires_at`
    /// without sleeping. Mirrors `InMemoryFirestore::with_clock`.
    pub fn with_clock<F>(clock: F) -> Self
    where
        F: Fn() -> i64 + Send + Sync + 'static,
    {
        Self {
            users: BTreeMap::new(),
            session: None,
            next_id: 0,
            next_token: 0,
            clock: Arc::new(clock),
            memory: MemoryShare::default(),
        }
    }

    /// Seed a user for tests without going through password validation or the
    /// memory limit. This is useful for testing `current_user` and session
    /// expiry while keeping the normal script API focused on email/password
    /// auth.
    pub fn seed_user(&mut self, user: AuthUser, password: impl Into<String>) {
        let email = user.email.to_ascii_lowercase();
        let stored = StoredUser {
            user,
            password: password.into(),
        };
        let replaced = self
            .users
            .get(&email)
            .map_or(0, |previous| user_bytes(&email, previous));
        let held = self.memory.held() - replaced + user_bytes(&email, &stored);
        self.memory.hold_unchecked(held);
        self.users.insert(email, stored);
    }

    pub fn session(&self) -> Option<&AuthSession> {
        self.session.as_ref()
    }

    fn make_session(&mut self, user: &AuthUser) -> Result<AuthSession, AuthError> {
        self.next_token = self.next_token.saturating_add(1);
        let sequence = self.next_token;
        let expires_at = (self.clock)()
            .checked_add(DEFAULT_ID_TOKEN_TTL_SECONDS)
            .ok_or_else(|| {
                AuthError::InvalidResponse("token expiration overflows Unix time".into())
            })?;
        Ok(AuthSession {
            user: user.clone(),
            id_token: AuthToken::new(format!("fake-id-token-{}-{sequence}", user.uid)),
            refresh_token: AuthToken::new(format!("fake-refresh-token-{}-{sequence}", user.uid)),
            expires_at,
        })
    }
}

impl Auth for InMemoryAuth {
    fn set_shared_memory_budget(&mut self, budget: SharedByteBudget) {
        self.memory.move_to(budget);
    }

    fn sign_up(&mut self, email: &str, password: &str) -> Result<AuthSession, AuthError> {
        let email = validate_email(email)?;
        validate_password(password)?;
        if self.users.contains_key(&email) {
            return Err(AuthError::UserAlreadyExists);
        }

        self.next_id = self.next_id.saturating_add(1);
        let user = AuthUser {
            uid: format!("in-memory-user-{}", self.next_id),
            email: email.clone(),
            email_verified: false,
            display_name: None,
            photo_url: None,
            disabled: false,
            created_at: None,
            last_login_at: None,
            provider_id: None,
        };
        let session = self.make_session(&user)?;
        let stored = StoredUser {
            user,
            password: password.to_string(),
        };
        self.memory
            .resize(0, user_bytes(&email, &stored))
            .map_err(AuthError::MemoryLimit)?;
        self.users.insert(email, stored);
        self.session = Some(session.clone());
        Ok(session)
    }

    fn sign_in(&mut self, email: &str, password: &str) -> Result<AuthSession, AuthError> {
        let email = validate_email(email)?;
        validate_password(password)?;
        let Some(stored) = self.users.get(&email) else {
            return Err(AuthError::UserNotFound);
        };
        if stored.password != password || stored.user.disabled {
            return Err(AuthError::InvalidCredentials);
        }
        let user = stored.user.clone();
        let session = self.make_session(&user)?;
        self.session = Some(session.clone());
        Ok(session)
    }

    fn current_user(&self) -> Result<Option<AuthUser>, AuthError> {
        let Some(session) = &self.session else {
            return Ok(None);
        };
        if session.is_expired_at((self.clock)()) {
            return Ok(None);
        }
        Ok(Some(session.user.clone()))
    }

    fn sign_out(&mut self) -> Result<(), AuthError> {
        // Sign-out is intentionally idempotent, matching the local SDK model.
        self.session = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_up_sign_in_and_sign_out_share_a_session() {
        let mut auth = InMemoryAuth::default();
        let session = auth.sign_up("Alice@Example.com", "password").unwrap();
        assert_eq!(session.user.email, "alice@example.com");
        assert_eq!(auth.current_user().unwrap().unwrap().uid, session.user.uid);
        auth.sign_out().unwrap();
        assert!(auth.current_user().unwrap().is_none());
        auth.sign_in("alice@example.com", "password").unwrap();
        assert!(auth.current_user().unwrap().is_some());
    }

    #[test]
    fn typed_errors_are_distinct() {
        let mut auth = InMemoryAuth::default();
        assert_eq!(
            auth.sign_in("nobody@example.com", "password").unwrap_err(),
            AuthError::UserNotFound
        );
        auth.sign_up("person@example.com", "password").unwrap();
        assert_eq!(
            auth.sign_in("person@example.com", "wrongpass").unwrap_err(),
            AuthError::InvalidCredentials
        );
        assert_eq!(
            auth.sign_up("person@example.com", "password").unwrap_err(),
            AuthError::UserAlreadyExists
        );
    }

    #[test]
    fn weak_password_is_rejected_without_creating_a_user() {
        let mut auth = InMemoryAuth::default();
        assert_eq!(
            auth.sign_up("person@example.com", "short").unwrap_err(),
            AuthError::WeakPassword
        );
        assert!(auth.current_user().unwrap().is_none());
    }

    #[test]
    fn a_sign_up_that_fails_leaves_no_user_behind() {
        let mut auth = InMemoryAuth::with_clock(|| i64::MAX);
        assert!(matches!(
            auth.sign_up("person@example.com", "password").unwrap_err(),
            AuthError::InvalidResponse(_)
        ));
        assert_eq!(
            auth.sign_in("person@example.com", "password").unwrap_err(),
            AuthError::UserNotFound
        );

        let mut auth = InMemoryAuth::default();
        auth.set_shared_memory_budget(SharedByteBudget::new(Some(100)));
        assert!(matches!(
            auth.sign_up("person@example.com", "password").unwrap_err(),
            AuthError::MemoryLimit(_)
        ));
        assert!(auth.session().is_none());
        assert_eq!(
            auth.sign_in("person@example.com", "password").unwrap_err(),
            AuthError::UserNotFound
        );
    }

    #[test]
    fn the_memory_share_is_the_sum_over_all_users() {
        let mut auth = InMemoryAuth::default();
        auth.sign_up("person@example.com", "password").unwrap();
        for password in ["password", "a longer password", "short"] {
            auth.seed_user(seeded_user("seeded@example.com", false), password);
            let users = auth.users.iter();
            let expected: usize = users.map(|(email, user)| user_bytes(email, user)).sum();
            assert_eq!(auth.memory.held(), expected);
        }
    }

    fn seeded_user(email: &str, disabled: bool) -> AuthUser {
        AuthUser {
            uid: format!("seed-{email}"),
            email: email.to_string(),
            email_verified: true,
            display_name: None,
            photo_url: None,
            disabled,
            created_at: None,
            last_login_at: None,
            provider_id: Some("password".to_string()),
        }
    }

    #[test]
    fn seeded_disabled_user_sign_in_matches_emulator_contract() {
        let mut auth = InMemoryAuth::default();
        auth.seed_user(seeded_user("disabled@example.com", true), "password");

        assert_eq!(
            auth.sign_in("disabled@example.com", "password")
                .unwrap_err(),
            AuthError::InvalidCredentials
        );
        assert!(auth.session().is_none());
        assert!(auth.current_user().unwrap().is_none());
    }

    #[test]
    fn seeded_enabled_user_can_sign_in() {
        let mut auth = InMemoryAuth::default();
        auth.seed_user(seeded_user("enabled@example.com", false), "password");

        let session = auth.sign_in("enabled@example.com", "password").unwrap();
        assert_eq!(session.user.email, "enabled@example.com");
        assert!(!session.user.disabled);
        assert_eq!(auth.current_user().unwrap().unwrap().uid, session.user.uid);
        assert!(auth.session().is_some());
    }

    #[test]
    fn debug_output_redacts_passwords_from_sign_up_and_seed_user() {
        let mut auth = InMemoryAuth::default();
        auth.sign_up("redact@example.com", "V3ry-S3cret-Passw0rd!")
            .unwrap();
        let debug = format!("{auth:?}");
        assert!(!debug.contains("V3ry-S3cret-Passw0rd!"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");

        let mut seeded = InMemoryAuth::default();
        seeded.seed_user(
            seeded_user("seeded-redact@example.com", false),
            "Seeded-S3cret-Passw0rd!",
        );
        let debug = format!("{seeded:?}");
        assert!(!debug.contains("Seeded-S3cret-Passw0rd!"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }
}
