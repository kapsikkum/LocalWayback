//! Authentication policy and credential exchange.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use localwayback_core::config::AuthConfig;
use localwayback_core::domain::UserRole;
use localwayback_core::error::CoreError;
use localwayback_core::repos::users;
use sqlx::AnyPool;
use tokio::task::spawn_blocking;

use crate::limiter::LoginLimiter;
use crate::password::{hash_password, verify_dummy, verify_password};
use crate::principal::{AuthPrincipal, AuthVia};
use crate::session::{self, CreatedSession};
use crate::token;

/// Minimum wall-clock time for one login attempt regardless of outcome. This
/// keeps a missing account, a wrong password and a disabled account
/// indistinguishable from the client's point of view.
const MIN_LOGIN_RESPONSE: Duration = Duration::from_millis(300);

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("authentication required")]
    NotAuthenticated,
    #[error("forbidden")]
    Forbidden,
    #[error("too many login attempts; try again shortly")]
    RateLimited,
    #[error("authentication is disabled in this deployment")]
    AuthDisabled,
    #[error("password must be at least {MIN_PASSWORD_LENGTH} characters", MIN_PASSWORD_LENGTH = crate::password::MIN_PASSWORD_LENGTH)]
    PasswordTooShort,
    #[error("password hashing failed")]
    Hash,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error("database error")]
    Database(#[from] sqlx::Error),
}

/// A successful login: the session cookies to set plus the resolved caller.
#[derive(Debug, Clone)]
pub struct CreatedLogin {
    pub principal: AuthPrincipal,
    pub session: CreatedSession,
}

/// Shared authentication service. Cheap to clone (`Arc` inside `AppState`).
pub struct AuthService {
    pool: AnyPool,
    config: AuthConfig,
    base_url: String,
    public_read: bool,
    limiter: LoginLimiter,
}

impl AuthService {
    pub fn new(
        pool: AnyPool,
        config: AuthConfig,
        base_url: String,
        public_read: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            limiter: LoginLimiter::new(config.login_attempts_per_minute as usize),
            config,
            base_url,
            public_read,
        })
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    pub fn public_read(&self) -> bool {
        self.public_read
    }

    /// Secure cookies are required whenever the configured public URL is TLS,
    /// even if the process itself is behind a TLS-terminating proxy.
    pub fn secure_cookies(&self) -> bool {
        let base = self.base_url.trim().to_ascii_lowercase();
        base.starts_with("https://") || base.starts_with("wss://")
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn idle_duration(&self) -> Duration {
        Duration::from_secs(self.config.session_idle_hours.saturating_mul(3600))
    }

    pub fn absolute_duration(&self) -> Duration {
        Duration::from_secs(
            self.config
                .session_absolute_days
                .saturating_mul(24)
                .saturating_mul(3600),
        )
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    /// Share the login limiter with other password checks, such as the
    /// account page's current-password confirmation.
    pub fn allow_attempt(&self, ip: Option<IpAddr>) -> bool {
        self.limiter.allow(ip)
    }

    /// Authenticate a username and password. Always takes at least
    /// [`MIN_LOGIN_RESPONSE`] and applies the per-IP attempt limiter.
    pub async fn login(
        &self,
        username: &str,
        password: &str,
        ip: Option<IpAddr>,
        user_agent: Option<&str>,
    ) -> Result<CreatedLogin, AuthError> {
        let started = Instant::now();
        let allowed = self.limiter.allow(ip);
        let result = if allowed {
            self.login_inner(username, password, ip, user_agent).await
        } else {
            Err(AuthError::RateLimited)
        };
        let elapsed = started.elapsed();
        if elapsed < MIN_LOGIN_RESPONSE {
            tokio::time::sleep(MIN_LOGIN_RESPONSE - elapsed).await;
        }
        result
    }

    async fn login_inner(
        &self,
        username: &str,
        password: &str,
        ip: Option<IpAddr>,
        user_agent: Option<&str>,
    ) -> Result<CreatedLogin, AuthError> {
        if !self.config.enabled {
            return Err(AuthError::AuthDisabled);
        }

        let user = users::get_by_username(&self.pool, username).await?;
        let password = password.to_string();
        let (valid, user) = match user {
            Some(user) => {
                let stored = user.password_hash.clone().unwrap_or_default();
                let candidate = password.clone();
                let ok = if stored.is_empty() {
                    spawn_blocking(move || verify_dummy(&candidate))
                        .await
                        .unwrap_or(());
                    false
                } else {
                    spawn_blocking(move || verify_password(&candidate, &stored))
                        .await
                        .unwrap_or(false)
                };
                (ok, Some(user))
            }
            None => {
                let candidate = password.clone();
                spawn_blocking(move || verify_dummy(&candidate))
                    .await
                    .unwrap_or(());
                (false, None)
            }
        };

        let Some(user) = user else {
            return Err(AuthError::InvalidCredentials);
        };
        if !valid || *user.disabled {
            return Err(AuthError::InvalidCredentials);
        }

        let ip_text = ip.map(|addr| addr.to_string());
        let created = session::create_session(
            &self.pool,
            &user.id,
            self.idle_duration(),
            self.absolute_duration(),
            user_agent,
            ip_text.as_deref(),
        )
        .await?;
        users::mark_login(&self.pool, &user.id).await?;

        let principal = AuthPrincipal {
            authenticated: true,
            user_id: Some(user.id),
            name: user.username,
            role: user.role.parse::<UserRole>().unwrap_or(UserRole::Viewer),
            scopes: None,
            via: AuthVia::Session,
            csrf: Some(created.csrf.clone()),
            session_id: Some(created.session_id.clone()),
        };
        Ok(CreatedLogin {
            principal,
            session: created,
        })
    }

    /// Resolve a cookie session, refreshing its idle timestamp.
    pub async fn authenticate_cookie(&self, raw: &str) -> Result<Option<AuthPrincipal>, AuthError> {
        if !self.config.enabled {
            return Ok(None);
        }
        let Some(user) =
            session::authenticate_session(&self.pool, raw, self.idle_duration(), now_ms()).await?
        else {
            return Ok(None);
        };
        Ok(Some(AuthPrincipal {
            authenticated: true,
            user_id: Some(user.user_id),
            name: user.username,
            role: user.role,
            scopes: None,
            via: AuthVia::Session,
            csrf: Some(user.csrf),
            session_id: Some(user.session_id),
        }))
    }

    /// Resolve an API bearer token.
    pub async fn authenticate_bearer(&self, raw: &str) -> Result<Option<AuthPrincipal>, AuthError> {
        if !self.config.enabled {
            return Ok(None);
        }
        let Some(user) = token::authenticate_token(&self.pool, raw, now_ms()).await? else {
            return Ok(None);
        };
        Ok(Some(AuthPrincipal {
            authenticated: true,
            user_id: Some(user.user_id),
            name: user.username,
            role: user.role,
            scopes: Some(user.scopes),
            via: AuthVia::Bearer,
            csrf: None,
            session_id: None,
        }))
    }

    /// Destroy a cookie session.
    pub async fn logout(&self, raw: &str) -> Result<(), AuthError> {
        session::delete_session(&self.pool, raw).await
    }

    /// Mint an API token (used by the CLI and the future admin console).
    pub async fn create_token(
        &self,
        user_id: &str,
        name: &str,
        scopes: &[String],
        expires_at: Option<i64>,
    ) -> Result<token::CreatedToken, AuthError> {
        token::create_token(&self.pool, user_id, name, scopes, expires_at).await
    }

    /// Hash a password for the CLI or admin console.
    pub fn hash_password(&self, password: &str) -> Result<String, AuthError> {
        hash_password(password).map(|hash| hash.into_string())
    }
}

fn now_ms() -> i64 {
    localwayback_core::ids::now_ms()
}
