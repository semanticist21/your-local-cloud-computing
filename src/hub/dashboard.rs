//! Password sign-in for browsers. The refresh credential is never a general API bearer.
use super::*;

pub(super) const PASSWORD_ID: &str = "dashboard-password";
pub(super) const ACCESS_PREFIX: &str = "ylcc_access_";
const PATH: &str = "/v1/dashboard-session";
const IDLE_SECS: u64 = 365 * 24 * 60 * 60;
const ACCESS_SECS: u64 = 15 * 60;

pub(super) struct Access {
    pub password_hash: String,
    pub expires_at: u64,
    session_hash: String,
}

pub(super) fn routes() -> Router<Shared> {
    Router::new().route(PATH, post(login).put(refresh).delete(logout))
}

pub(super) fn remove_password(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute("DELETE FROM tokens WHERE id=?1", [PASSWORD_ID])?;
    tx.execute("DELETE FROM dashboard_sessions", [])?;
    Ok(())
}

fn rejected() -> ApiError {
    ApiError(
        StatusCode::UNAUTHORIZED,
        "Sign in to the dashboard again.".into(),
    )
}

struct Refresh {
    id: String,
    secret: String,
}

impl Refresh {
    // Cookies are shared by ports. The per-origin nonce is also required in a custom
    // header, and its hash gives each sign-in a separate cookie name.
    fn name(id: &str) -> String {
        format!("ylcc_refresh_{}", &token_hash(id)[..16])
    }

    fn from_headers(headers: &HeaderMap) -> ApiResult<Self> {
        let id = headers
            .get("x-ylcc-session")
            .and_then(|v| v.to_str().ok())
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(rejected)?;
        let name = Self::name(id);
        let secret = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find_map(|(key, value)| (key == name).then_some(value))
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(rejected)?;
        Ok(Self {
            id: id.into(),
            secret: secret.into(),
        })
    }

    fn hash(&self) -> String {
        token_hash(&format!("{}.{}", self.id, self.secret))
    }

    fn cookie(&self, headers: &HeaderMap, max_age: u64) -> String {
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<axum::http::Uri>().ok());
        let local_http = origin.is_some_and(|uri| {
            uri.scheme_str() == Some("http")
                && matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"))
        });
        let secure = if local_http { "" } else { "; Secure" };
        let secret = if max_age == 0 { "" } else { &self.secret };
        format!(
            "{}={secret}; Path={PATH}; Max-Age={max_age}; HttpOnly; SameSite=Strict{secure}",
            Self::name(&self.id)
        )
    }

    fn issue(
        &self,
        store: &mut Store,
        headers: &HeaderMap,
        password_hash: String,
        time: u64,
    ) -> Response {
        let access = format!(
            "{ACCESS_PREFIX}{}{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        // Other tabs retain their own short-lived access tokens until logout.
        store
            .dashboard_access
            .retain(|_, grant| grant.expires_at > time);
        store.dashboard_access.insert(
            token_hash(&access),
            Access {
                password_hash,
                expires_at: time + ACCESS_SECS,
                session_hash: self.hash(),
            },
        );
        ([(header::SET_COOKIE, self.cookie(headers, IDLE_SECS)), (header::CACHE_CONTROL, "no-store".into())],
            Json(serde_json::json!({"id": self.id, "access_token": access, "expires_in": ACCESS_SECS}))).into_response()
    }
}

async fn login(State(state): State<Shared>, headers: HeaderMap) -> ApiResult<Response> {
    let mut store = lock(&state)?;
    let password_hash = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(token_hash)
        .filter(|hash| {
            store
                .tokens
                .get(hash)
                .is_some_and(|info| info.id == PASSWORD_ID)
        })
        .ok_or_else(rejected)?;
    let session = Refresh {
        id: Uuid::new_v4().simple().to_string(),
        secret: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
    };
    let time = now();
    store
        .db
        .execute(
            "DELETE FROM dashboard_sessions WHERE expires_at<=?1",
            [time],
        )
        .map_err(anyhow::Error::from)?;
    store
        .db
        .execute(
            "INSERT INTO dashboard_sessions(hash,password_hash,expires_at) VALUES(?1,?2,?3)",
            params![session.hash(), password_hash, time + IDLE_SECS],
        )
        .map_err(anyhow::Error::from)?;
    Ok(session.issue(&mut store, &headers, password_hash, time))
}

async fn refresh(State(state): State<Shared>, headers: HeaderMap) -> ApiResult<Response> {
    let session = Refresh::from_headers(&headers)?;
    let mut store = lock(&state)?;
    let time = now();
    let password_hash: String = store.db.query_row(
        "UPDATE dashboard_sessions SET expires_at=?1 WHERE hash=?2 AND expires_at>?3 RETURNING password_hash",
        params![time + IDLE_SECS, session.hash(), time], |row| row.get(0),
    ).optional().map_err(anyhow::Error::from)?
        .filter(|hash| store.tokens.get(hash).is_some_and(|info| info.id == PASSWORD_ID))
        .ok_or_else(rejected)?;
    Ok(session.issue(&mut store, &headers, password_hash, time))
}

async fn logout(State(state): State<Shared>, headers: HeaderMap) -> ApiResult<Response> {
    let session = Refresh::from_headers(&headers)?;
    let mut store = lock(&state)?;
    let hash = session.hash();
    store
        .db
        .execute("DELETE FROM dashboard_sessions WHERE hash=?1", [&hash])
        .map_err(anyhow::Error::from)?;
    store
        .dashboard_access
        .retain(|_, grant| grant.session_hash != hash);
    Ok((
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, session.cookie(&headers, 0))],
    )
        .into_response())
}
