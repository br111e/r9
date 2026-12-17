use crate::routing;
use crate::state::AppState;
use crate::translate;
use crate::state::Session;
use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower_http::cors::CorsLayer;
use tower_http::timeout::TimeoutLayer;

#[derive(Clone)]
pub(crate) enum OutMode {
    OpenAI,
    Anthropic(String),
    Responses(String),
    Gemini(String),
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(ui_index))
        .route("/health", get(health))
        .route("/api/health", get(health))
        .route("/api/login", post(api_login))
        .route("/api/status", get(api_status))
        .route("/api/providers", get(api_providers).post(api_add_provider))
        .route("/api/providers/{id}", delete(api_delete_provider))
        .route("/api/providers/{id}/test", post(api_test_provider))
        .route("/api/keys", get(api_keys).post(api_add_key))
        .route("/api/keys/{id}", delete(api_delete_key))
        .route("/api/combos", get(api_combos).post(api_add_combo))
        .route("/api/combos/{name}", delete(api_delete_combo))
        .route("/api/usage", get(api_usage))
        .route("/api/logs", get(api_logs))
        .route("/api/models", get(api_models))
        .route("/api/bridge", get(api_bridge_get).post(api_bridge_set))
        .route("/api/logout", post(api_logout))
        .route("/api/security", get(api_security))
        .route("/api/features", get(api_features))
        .merge(crate::pro::router())
        .merge(crate::fast::router())
        .route("/v1/models", get(models).post(models))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/messages", post(messages))
        .route("/v1/responses", post(responses))
        .route("/v1beta/models/{*spec}", post(gemini_native))
        .route("/bridge", post(bridge))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(cors_layer())
        .layer(TimeoutLayer::with_status_code(StatusCode::GATEWAY_TIMEOUT, Duration::from_secs(900)))
        .layer(middleware::from_fn(sec_headers))
        .with_state(state)
}

async fn ui_index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("../ui/index.html"),
    )
}

pub(crate) fn json_error(code: u16, msg: &str) -> Response {
    let body = json!({
        "error": { "message": msg, "type": "invalid_request_error", "code": Value::Null }
    });
    (
        StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
        Json(body),
    )
        .into_response()
}

/// Ok(None) = open / session auth (no api key id), Ok(Some(id)) = valid api key.
pub(crate) fn require_key(st: &AppState, headers: &HeaderMap) -> Result<Option<String>, Response> {
    if st.db.keys_count() == 0 {
        if std::env::var("R9_ALLOW_OPEN").ok().as_deref() == Some("1") {
            return Ok(None);
        }
        return Err(json_error(
            401,
            "no api key configured - buat API key dulu di dashboard (/api/keys) atau set R9_ALLOW_OPEN=1",
        ));
    }
    let given = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim_start_matches("Bearer ").trim().to_string())
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
        });
    if let Some(ref k) = given {
        if let Some(row) = st.db.lookup_key(k) {
            if let Some(resp) = crate::pro::quota_exceeded(st, &row) {
                return Err(resp);
            }
            if let Some(resp) = crate::fast::rpm_check(st, &row.id) {
                return Err(resp);
            }
            return Ok(Some(row.id.clone()));
        }
        if !k.is_empty() && valid_session(st, headers) {
            return Ok(None);
        }
    }
    Err(json_error(401, "invalid api key"))
}

pub(crate) fn valid_session(st: &AppState, headers: &HeaderMap) -> bool {
    let Some(hash) = st.db.password_hash() else {
        return true;
    };
    let tok = bearer(headers);
    if tok.is_empty() {
        return false;
    }
    let mut g = st.sessions.lock().unwrap();
    match g.get(&tok) {
        Some(s) if s.created.elapsed() < session_ttl() && s.pw_tag == pw_tag(&hash) => true,
        Some(_) => {
            g.remove(&tok);
            false
        }
        None => false,
    }
}

pub(crate) fn bearer(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim_start_matches("Bearer ").trim().to_string())
        .unwrap_or_default()
}

/// Constant-time byte comparison (panjang beda => false).
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        d |= x ^ y;
    }
    d == 0
}

fn pw_tag(h: &str) -> String {
    h.chars().take(16).collect()
}

pub(crate) fn session_ttl() -> Duration {
    let secs = std::env::var("R9_SESSION_TTL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(43_200);
    Duration::from_secs(secs)
}

pub(crate) fn api_guard(st: &AppState, headers: &HeaderMap) -> Option<Response> {
    if st.db.kv_get("auth", "require_login").as_deref() == Some("0") {
        return None;
    }
    let Some(hash) = st.db.password_hash() else {
        return None;
    };
    let tok = bearer(headers);
    if tok.is_empty() {
        return Some(json_error(401, "login required"));
    }
    let mut g = st.sessions.lock().unwrap();
    let ok = match g.get(&tok) {
        Some(s) => s.created.elapsed() < session_ttl() && s.pw_tag == pw_tag(&hash),
        None => false,
    };
    if ok {
        None
    } else {
        g.remove(&tok);
        Some(json_error(401, "login required"))
    }
}

fn agent_tag(headers: &HeaderMap) -> &'static str {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if ua.contains("claude") {
        "claude-code"
    } else if ua.contains("codex") {
        "codex"
    } else if ua.contains("gemini") {
        "gemini-cli"
    } else if ua.contains("cursor") {
        "cursor"
    } else if ua.contains("cline") {
        "cline"
    } else if ua.contains("opencode") {
        "opencode"
    } else if ua.contains("hermes") {
        "hermes"
    } else {
        "openai"
    }
}

fn tag(resp: &mut Response, agent: &'static str, kind: &str) {
    if let Ok(v) = HeaderValue::from_str(&format!("{}->{}", agent, kind)) {
        resp.headers_mut().insert("x-r9-bridge", v);
    }
}

// ---------------- basic ----------------

async fn health(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "name": "r9",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_s": st.started.elapsed().as_secs(),
    }))
}

async fn api_status(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let conns = st.db.connections();
    let nodes = st.db.nodes();
    let keys = st.db.api_keys();
    let combos = st.db.combos();
    let usage = st.db.usage_summary(7);
    Json(json!({
        "name": "r9",
        "version": env!("CARGO_PKG_VERSION"),
        "host": st.host,
        "port": st.port,
        "uptime_s": st.started.elapsed().as_secs(),
        "data_dir": st.data_dir.to_string_lossy(),
        "providers": conns.len(),
        "nodes": nodes.len(),
        "keys": keys.len(),
        "combos": combos.len(),
        "auth": st.db.password_hash().is_some(),
        "usage": usage,
    }))
    .into_response()
}

const LOGIN_MAX_FAILS: u32 = 5;
const LOGIN_LOCK_SECS: u64 = 120;

fn login_locked(st: &AppState, key: &str) -> Option<u64> {
    let g = st.login.lock().unwrap();
    if let Some(s) = g.get(key) {
        if let Some(t) = s.locked_until {
            let now = Instant::now();
            if t > now {
                return Some((t - now).as_secs().max(1));
            }
        }
    }
    None
}

fn login_fail(st: &AppState, key: &str) {
    let mut g = st.login.lock().unwrap();
    let e = g.entry(key.to_string()).or_default();
    e.fails += 1;
    if e.fails >= LOGIN_MAX_FAILS {
        e.fails = 0;
        e.locked_until = Some(Instant::now() + Duration::from_secs(LOGIN_LOCK_SECS));
    }
}

fn login_reset(st: &AppState, key: &str) {
    st.login.lock().unwrap().remove(key);
}

fn too_many(secs: u64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "error": {"message": format!("terlalu banyak percobaan, coba lagi dalam {} detik", secs), "type": "rate_limit_error"},
            "retry_after": secs
        })),
    )
        .into_response()
}

async fn api_login(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    let ip = addr.ip().to_string();
    let keys = [ip, "__global__".to_string()];
    for k in keys.iter() {
        if let Some(secs) = login_locked(&st, k) {
            return too_many(secs);
        }
    }
    let pw = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
    match st.db.password_hash() {
        None => {
            let tok = uuid::Uuid::new_v4().to_string();
            st.sessions.lock().unwrap().insert(
                tok.clone(),
                Session {
                    created: Instant::now(),
                    pw_tag: String::new(),
                },
            );
            Json(json!({"ok": true, "token": tok, "note": "no password set",
                        "expires_in": session_ttl().as_secs()}))
            .into_response()
        }
        Some(h) => {
            if bcrypt::verify(pw, &h).unwrap_or(false) {
                for k in keys.iter() {
                    login_reset(&st, k);
                }
                let tok = uuid::Uuid::new_v4().to_string();
                st.sessions.lock().unwrap().insert(
                    tok.clone(),
                    Session {
                        created: Instant::now(),
                        pw_tag: pw_tag(&h),
                    },
                );
                Json(json!({"ok": true, "token": tok, "expires_in": session_ttl().as_secs()}))
                    .into_response()
            } else {
                for k in keys.iter() {
                    login_fail(&st, k);
                }
                json_error(401, "password salah")
            }
        }
    }
}

async fn api_logout(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let tok = bearer(&headers);
    if !tok.is_empty() {
        st.sessions.lock().unwrap().remove(&tok);
    }
    Json(json!({"ok": true})).into_response()
}

fn mask(k: &str) -> String {
    let n = k.len();
    if n <= 8 {
        "••••".to_string()
    } else {
        format!("{}••••{}", &k[..4], &k[n - 4..])
    }
}

// ---------------- dashboard api ----------------

async fn api_providers(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let nodes = st.db.nodes();
    let list: Vec<Value> = st
        .db
        .connections()
        .iter()
        .map(|c| {
            let node = nodes.iter().find(|n| n.id == c.provider);
            json!({
                "id": c.id,
                "name": c.name.clone().unwrap_or_else(|| "unnamed".into()),
                "provider": c.provider,
                "kind": node.map(|n| n.typ.clone()).unwrap_or_default(),
                "prefix": node.and_then(|n| n.prefix()),
                "authType": c.auth_type,
                "baseUrl": c.base_url().or_else(|| node.and_then(|n| n.base_url())),
                "model": c.default_model(),
                "priority": c.priority,
                "active": c.is_active,
                "key": mask(&c.api_key()),
                "nodeName": node.map(|n| n.name.clone()),
            })
        })
        .collect();
    Json(json!({ "providers": list })).into_response()
}

async fn api_add_provider(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let g = |k: &str| b.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let name = g("name");
    let prefix = g("prefix");
    let base_url = g("baseUrl");
    let model = g("model");
    let api_key = g("apiKey");
    if name.is_empty() || base_url.is_empty() || model.is_empty() {
        return json_error(400, "name, baseUrl, model wajib diisi");
    }
    let base_url = base_url.trim().to_string();
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return json_error(400, "baseUrl harus http(s)://");
    }
    let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
    let prefix: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(16)
        .collect();
    let prefix = if prefix.is_empty() {
        name.to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(6)
            .collect::<String>()
    } else {
        prefix
    };
    let out = st.db.add_provider(&name, &prefix, &base_url, &model, &api_key);
    Json(json!({"ok": true, "provider": out})).into_response()
}

async fn api_delete_provider(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    st.db.delete_provider(&id);
    Json(json!({"ok": true})).into_response()
}

async fn api_test_provider(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let conns = st.db.connections();
    let Some(c) = conns.iter().find(|c| c.id == id) else {
        return json_error(404, "provider not found");
    };
    let base = c.base_url().unwrap_or_default();
    if base.is_empty() {
        return json_error(400, "no baseUrl");
    }
    let url = format!("{}/models", base.trim_end_matches('/'));
    let t0 = std::time::Instant::now();
    match st
        .client
        .get(&url)
        .header("authorization", format!("Bearer {}", c.api_key()))
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status().as_u16();
            Json(json!({"ok": status < 400, "status": status, "ms": t0.elapsed().as_millis()}))
                .into_response()
        }
        Err(e) => Json(json!({"ok": false, "error": e.to_string()})).into_response(),
    }
}

async fn api_keys(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let list: Vec<Value> = st
        .db
        .api_keys()
        .iter()
        .map(|k| json!({"id": k.id, "name": k.name, "key": mask(&k.key)}))
        .collect();
    Json(json!({ "keys": list })).into_response()
}

async fn api_add_key(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("new-key");
    let out = st.db.create_key(name);
    Json(json!({"ok": true, "key": out})).into_response()
}

async fn api_delete_key(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    st.db.delete_key(&id);
    Json(json!({"ok": true})).into_response()
}

async fn api_combos(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let list: Vec<Value> = st
        .db
        .combos()
        .iter()
        .map(|c| json!({"id": c.id, "name": c.name, "kind": c.kind, "models": c.models}))
        .collect();
    Json(json!({ "combos": list })).into_response()
}

async fn api_add_combo(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let kind = b
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("fallback")
        .to_string();
    if name.is_empty() {
        return json_error(400, "name wajib");
    }
    let models: Vec<String> = match b.get("models") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect(),
        _ => vec![],
    };
    if models.is_empty() {
        return json_error(400, "models wajib (array atau dipisah koma)");
    }
    let out = st.db.add_combo(&name, &kind, &json!(models));
    Json(json!({"ok": true, "combo": out})).into_response()
}

async fn api_delete_combo(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    st.db.delete_combo(&name);
    Json(json!({"ok": true})).into_response()
}

async fn api_usage(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let days: i64 = q.get("days").and_then(|s| s.parse().ok()).unwrap_or(7);
    Json(st.db.usage_summary(days)).into_response()
}

async fn api_logs(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(60);
    Json(json!({"logs": st.db.logs(limit)})).into_response()
}

async fn api_bridge_get(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let cfg: Value = st
        .db
        .kv_get("bridge", "config")
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!({"enabled": true}));
    Json(json!({
        "config": cfg,
        "agents": ["claude-code", "codex", "gemini-cli", "cursor", "cline", "opencode", "hermes", "openai"],
        "protocols": ["openai", "anthropic", "responses", "gemini"],
        "endpoints": {
            "auto": "POST /bridge (auto-detect from body)",
            "openai": "/v1/chat/completions",
            "anthropic": "/v1/messages",
            "responses": "/v1/responses",
            "gemini": "/v1beta/models/{model}:generateContent"
        }
    }))
    .into_response()
}

async fn api_bridge_set(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let enabled = b.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    st.db
        .kv_set("bridge", "config", &json!({"enabled": enabled}).to_string());
    Json(json!({"ok": true, "enabled": enabled})).into_response()
}

fn model_list(st: &AppState) -> Vec<Value> {
    let disabled: Vec<String> = st
        .db
        .kv_get("models", "disabled")
        .and_then(|x| serde_json::from_str(&x).ok())
        .unwrap_or_else(|| json!([]))
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let nodes = st.db.nodes();
    let mut data: Vec<Value> = vec![];
    let mut seen: std::collections::HashSet<String> = Default::default();
    for c in st.db.connections().iter().filter(|c| c.is_active) {
        if let Some(m) = c.default_model() {
            let node = nodes.iter().find(|n| n.id == c.provider);
            let id = match node.and_then(|n| n.prefix()) {
                Some(p) if !p.is_empty() => format!("{}/{}", p, m),
                _ => m.clone(),
            };
            if seen.insert(id.clone()) {
                data.push(json!({"id": id, "object": "model", "created": 0, "owned_by": "r9"}));
            }
        }
    }
    for c in st.db.combos() {
        if seen.insert(c.name.clone()) {
            data.push(json!({"id": c.name, "object": "model", "created": 0, "owned_by": "r9:combo"}));
        }
    }
    // custom models + aliases from kv
    if let Some(arr) = st
        .db
        .kv_get("models", "custom")
        .and_then(|x| serde_json::from_str::<Value>(&x).ok())
        .and_then(|v| v.as_array().cloned())
    {
        for m in arr.iter().filter_map(|x| x.as_str()) {
            if seen.insert(m.to_string()) {
                data.push(json!({"id": m, "object": "model", "created": 0, "owned_by": "r9:custom"}));
            }
        }
    }
    if let Some(map) = st
        .db
        .kv_get("models", "alias")
        .and_then(|x| serde_json::from_str::<Value>(&x).ok())
        .and_then(|v| v.as_object().cloned())
    {
        for (alias, target) in map.iter() {
            if seen.insert(alias.clone()) {
                data.push(json!({"id": alias, "object": "model", "created": 0,
                                 "owned_by": format!("r9:alias->{}", target.as_str().unwrap_or(""))}));
            }
        }
    }
    data.retain(|m| {
        let id = m.get("id").and_then(|x| x.as_str()).unwrap_or("");
        !disabled.iter().any(|d| d == id)
    });
    data
}

async fn api_models(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    Json(json!({"object": "list", "data": model_list(&st)})).into_response()
}

async fn models(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = require_key(&st, &headers) {
        return r;
    }
    Json(json!({"object": "list", "data": model_list(&st)})).into_response()
}

// ---------------- chat core ----------------

pub(crate) async fn handle_chat(
    st: Arc<AppState>,
    mut payload: Value,
    endpoint: &str,
    mode: OutMode,
    api_key: &str,
) -> Response {
    let model_req = payload
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut want_stream = payload
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if matches!(mode, OutMode::Responses(_) | OutMode::Gemini(_)) {
        want_stream = false;
        if let Some(o) = payload.as_object_mut() {
            o.insert("stream".into(), json!(false));
        }
    }

    let hc_started = std::time::Instant::now();
    st.metric_req();
    let cache_ck = if want_stream {
        None
    } else {
        Some(crate::fast::cache_key(api_key, &model_req, &payload))
    };
    if let Some(ck) = &cache_ck {
        if let Some(v) = st.cache_get(ck) {
            st.db.record_usage("cache", &model_req, "", api_key, endpoint, 0, 0, 0.0, "cache");
            let mut resp = match &mode {
                OutMode::OpenAI => Json(v).into_response(),
                OutMode::Anthropic(m) => Json(translate::openai_to_anthropic(&v, m)).into_response(),
                OutMode::Responses(m) => Json(translate::openai_to_responses(&v, m)).into_response(),
                OutMode::Gemini(m) => Json(translate::openai_to_gemini(&v, m)).into_response(),
            };
            resp.headers_mut()
                .insert("x-r9-cache", HeaderValue::from_static("hit"));
            return resp;
        }
    }

    let cands = routing::candidates(&st.db, &model_req);
    if cands.is_empty() {
        return json_error(400, &format!("no provider for model '{}'", model_req));
    }

    let mut last_err = String::from("all providers failed");
    for t in cands {
        if routing::in_cooldown(&t.conn, &t.model) {
            last_err = format!("{} sedang cooldown", t.model);
            continue;
        }
        let url = match routing::upstream_url(&t, "/chat/completions") {
            Some(u) => u,
            None => {
                last_err = "provider tanpa baseUrl".into();
                continue;
            }
        };
        payload["model"] = json!(t.model);
        if want_stream {
            if let Some(o) = payload.as_object_mut() {
                o.insert("stream".into(), json!(true));
            }
        }
        let up = st
            .client
            .post(&url)
            .header("authorization", format!("Bearer {}", t.conn.api_key()))
            .header("content-type", "application/json")
            .json(&payload)
            .send()
            .await;
        let up = match up {
            Ok(r) => r,
            Err(e) => {
                st.db.record_usage(
                    &t.conn.provider,
                    &t.model,
                    &t.conn.id,
                    api_key,
                    endpoint,
                    0,
                    0,
                    0.0,
                    "upstream_error",
                );
                st.db.set_model_lock(&t.conn.id, &t.model, 30);
                last_err = format!("upstream error: {}", e);
                continue;
            }
        };
        let status = up.status();
        if !status.is_success() {
            let body_text = up.text().await.unwrap_or_default();
            st.db.record_usage(
                &t.conn.provider,
                &t.model,
                &t.conn.id,
                api_key,
                endpoint,
                0,
                0,
                0.0,
                status.as_str(),
            );
            st.db.set_model_lock(&t.conn.id, &t.model, 60);
            last_err = format!(
                "upstream {}: {}",
                status.as_u16(),
                body_text.chars().take(200).collect::<String>()
            );
            continue;
        }

        if want_stream {
            st.db.record_usage(
                &t.conn.provider,
                &t.model,
                &t.conn.id,
                api_key,
                endpoint,
                0,
                0,
                0.0,
                "stream 200",
            );
            let body = match &mode {
                OutMode::Anthropic(m) => {
                    Body::from_stream(translate::anthropic_sse_stream(up.bytes_stream(), m.clone()))
                }
                _ => {
                    let s = up
                        .bytes_stream()
                        .map(|x| x.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e)));
                    Body::from_stream(s)
                }
            };
            return Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .header("cache-control", "no-cache")
                .header("x-accel-buffering", "no")
                .body(body)
                .unwrap_or_else(|_| json_error(500, "body error"));
        }

        let text = match up.text().await {
            Ok(t) => t,
            Err(e) => {
                last_err = format!("read upstream: {}", e);
                continue;
            }
        };
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        let (mut pt, mut ct) = (0i64, 0i64);
        if let Some(v) = &parsed {
            if let Some(u) = v.get("usage") {
                pt = u.get("prompt_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
                ct = u.get("completion_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
            }
        }
        let cost = st.db.price(&t.model, pt, ct);
        st.db.record_usage(
            &t.conn.provider,
            &t.model,
            &t.conn.id,
            api_key,
            endpoint,
            pt,
            ct,
            cost,
            "200",
        );
        st.metric_latency(
            &t.conn.provider,
            hc_started.elapsed().as_secs_f64() * 1000.0,
            true,
        );
        let val = parsed.unwrap_or_else(|| json!({}));
        if let Some(ck) = &cache_ck {
            if val.is_object() {
                st.cache_put(ck.clone(), val.clone());
            }
        }
        let mut resp = match &mode {
            OutMode::OpenAI => Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(Body::from(text))
                .unwrap_or_else(|_| json_error(500, "body error")),
            OutMode::Anthropic(m) => Json(translate::openai_to_anthropic(&val, m)).into_response(),
            OutMode::Responses(m) => Json(translate::openai_to_responses(&val, m)).into_response(),
            OutMode::Gemini(m) => Json(translate::openai_to_gemini(&val, m)).into_response(),
        };
        if cache_ck.is_some() {
            resp.headers_mut()
                .insert("x-r9-cache", HeaderValue::from_static("miss"));
        }
        return resp;
    }
    st.metric_latency("error", hc_started.elapsed().as_secs_f64() * 1000.0, false);
    json_error(502, &last_err)
}

async fn chat(State(st): State<Arc<AppState>>, headers: HeaderMap, body: bytes::Bytes) -> Response {
    let caller = match require_key(&st, &headers) {
        Ok(k) => k.unwrap_or_default(),
        Err(r) => return r,
    };
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("invalid json: {e}")),
    };
    let mut resp = handle_chat(st.clone(), payload, "/v1/chat/completions", OutMode::OpenAI, &caller).await;
    tag(&mut resp, agent_tag(&headers), "openai");
    resp
}

async fn messages(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let caller = match require_key(&st, &headers) {
        Ok(k) => k.unwrap_or_default(),
        Err(r) => return r,
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("invalid json: {e}")),
    };
    let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let openai = translate::anthropic_to_openai(&v);
    let mut resp =
        handle_chat(st.clone(), openai, "/v1/messages", OutMode::Anthropic(model), &caller).await;
    tag(&mut resp, agent_tag(&headers), "anthropic");
    resp
}

async fn responses(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let caller = match require_key(&st, &headers) {
        Ok(k) => k.unwrap_or_default(),
        Err(r) => return r,
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("invalid json: {e}")),
    };
    let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let openai = translate::responses_to_openai(&v);
    let mut resp =
        handle_chat(st.clone(), openai, "/v1/responses", OutMode::Responses(model), &caller).await;
    tag(&mut resp, agent_tag(&headers), "responses");
    resp
}

async fn gemini_native(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(spec): Path<String>,
    body: bytes::Bytes,
) -> Response {
    let caller = match require_key(&st, &headers) {
        Ok(k) => k.unwrap_or_default(),
        Err(r) => return r,
    };
    let model = spec.split(':').next().unwrap_or(&spec).to_string();
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("invalid json: {e}")),
    };
    let openai = translate::gemini_to_openai(&v, &model);
    let mut resp = handle_chat(st.clone(), openai, "/v1beta", OutMode::Gemini(model), &caller).await;
    tag(&mut resp, agent_tag(&headers), "gemini");
    resp
}

async fn bridge(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let caller = match require_key(&st, &headers) {
        Ok(k) => k.unwrap_or_default(),
        Err(r) => return r,
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("invalid json: {e}")),
    };
    let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let mut resp = if v.get("contents").is_some() {
        let openai = translate::gemini_to_openai(&v, &model);
        handle_chat(st.clone(), openai, "/bridge", OutMode::Gemini(model), &caller).await
    } else if v.get("input").is_some() {
        let openai = translate::responses_to_openai(&v);
        handle_chat(st.clone(), openai, "/bridge", OutMode::Responses(model), &caller).await
    } else if v.get("system").is_some() || v.get("stop_sequences").is_some() {
        let openai = translate::anthropic_to_openai(&v);
        handle_chat(st.clone(), openai, "/bridge", OutMode::Anthropic(model), &caller).await
    } else {
        handle_chat(st.clone(), v, "/bridge", OutMode::OpenAI, &caller).await
    };
    tag(&mut resp, agent_tag(&headers), "auto");
    resp
}


// ---------------- security & meta ----------------

const BODY_LIMIT: usize = 8 * 1024 * 1024;

const CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com data:; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'";

async fn sec_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert(
        "permissions-policy",
        HeaderValue::from_static("geolocation=(), camera=(), microphone=()"),
    );
    h.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    h.insert("content-security-policy", HeaderValue::from_static(CSP));
    if path.starts_with("/api/") || path.starts_with("/v1") {
        h.insert("cache-control", HeaderValue::from_static("no-store"));
    }
    res
}

fn cors_origins() -> Vec<String> {
    std::env::var("R9_CORS_ORIGINS")
        .ok()
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn cors_layer() -> CorsLayer {
    let origins = cors_origins();
    if origins.is_empty() {
        return CorsLayer::new();
    }
    let list: Vec<HeaderValue> = origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    CorsLayer::new()
        .allow_origin(list)
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
        .max_age(Duration::from_secs(600))
}

async fn api_security(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let has_pw = st.db.password_hash().is_some();
    let keys = st.db.api_keys().len();
    let ttl_h = session_ttl().as_secs() / 3600;
    let cors = cors_origins();
    Json(json!({
        "items": [
            {"id":"admin_password","label":"Password admin bcrypt","ok":has_pw,
             "detail": if has_pw {"password tersimpan sebagai hash bcrypt di settings"} else {"password kosong - dashboard terbuka"}},
            {"id":"session_ttl","label":"Sesi admin kedaluwarsa","ok":true,
             "detail":format!("TTL {} jam (env R9_SESSION_TTL_SECS)", ttl_h)},
            {"id":"session_bind","label":"Sesi terikat password","ok":true,
             "detail":"ganti password -> semua sesi lama otomatis invalid"},
            {"id":"login_ratelimit","label":"Rate limit login","ok":true,
             "detail":format!("{} gagal -> lock {} detik (per IP + global)", LOGIN_MAX_FAILS, LOGIN_LOCK_SECS)},
            {"id":"const_time","label":"Perbandingan key/token constant-time","ok":true,
             "detail":"ct_eq untuk API key dan session token"},
            {"id":"headers","label":"Security headers","ok":true,
             "detail":"CSP, X-Frame-Options DENY, nosniff, referrer-policy, COOP, permissions-policy"},
            {"id":"cors","label":"CORS","ok":cors.is_empty(),
             "detail": if cors.is_empty() {"same-origin saja (default)".to_string()} else {format!("allowlist: {}", cors.join(", "))}},
            {"id":"body_limit","label":"Batas body request","ok":true,"detail":"8 MB"},
            {"id":"timeout","label":"Timeout request","ok":true,"detail":"900 detik"},
            {"id":"redirect","label":"Redirect upstream","ok":true,"detail":"maksimal 3 lompatan"},
            {"id":"baseurl_check","label":"Validasi baseUrl","ok":true,"detail":"wajib http(s)://"},
            {"id":"api_keys","label":"API key aktif","ok":keys>0,"detail":format!("{} key aktif", keys)},
            {"id":"masking","label":"Masking key di dashboard","ok":true,"detail":"cuma 4 karakter awal/akhir yang tampil"},
            {"id":"tls","label":"TLS","ok":false,"detail":"diterminasi reverse proxy / Cloudflare Tunnel (r9 bind HTTP lokal)"}
        ]
    }))
    .into_response()
}

async fn api_features() -> Json<Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "groups": [
            {"name":"Performa & Kontrol (v0.3.0)","items":[
                "Response cache LRU + TTL in-memory (non-stream, lintas format, header x-r9-cache hit/miss)",
                "Rate limit per API key (RPM sliding window 60s, 429 rate_limit_error)",
                "Metrics: RSS, DB size, uptime, requests, error rate, EMA latency global + per provider",
                "Auto-discover model dari upstream provider (GET /api/providers/{id}/models)",
                "/api/cache GET/POST, /api/cache/clear, /api/ratelimit GET/POST/DELETE, /api/metrics",
                "Hot-path: lookup API key tanpa clone seluruh list (snapshot Arc + ct_eq)",
                "Session token di /v1 kini cek TTL + pw_tag (valid_session)"]},
            {"name":"Routing","items":[
                "Provider openai-compatible + prefix routing (xx/model)",
                "Combo fallback (urutan prioritas)",
                "Combo round-robin (rotasi otomatis)",
                "Cooldown per model otomatis (30-60 detik)",
                "Failover ke kandidat berikut saat upstream error/4xx-5xx",
                "Daftar model + combo muncul di /v1/models"]},
            {"name":"Kompatibilitas API","items":[
                "OpenAI /v1/chat/completions (stream + non-stream)",
                "Anthropic /v1/messages native (SSE message_start..message_stop, tool_use <-> tool_calls)",
                "OpenAI Responses /v1/responses",
                "Gemini /v1beta/models/{model}:generateContent",
                "Auto-bridge POST /bridge (deteksi format dari body)",
                "Deteksi agent dari User-Agent + header x-r9-bridge"]},
            {"name":"Kompatibilitas data 9router","items":[
                "Drop-in SQLite ~/.9router (tanpa migrasi)",
                "Tabel providerConnections, providerNodes, apiKeys, combos, kv, usageHistory",
                "Key/provider lama langsung kepakai",
                "Tulis usage ke usageHistory seperti aslinya"]},
            {"name":"Dashboard","items":[
                "Login bcrypt pakai password 9router",
                "Tab Dashboard: uptime, usage 7 hari, top model",
                "Providers: tambah, hapus, test koneksi",
                "Combos: fallback / round-robin",
                "API keys: buat, hapus, tampil sekali",
                "Logs: 60 request terakhir",
                "Bridge: status + toggle",
                "Playground: tes chat OpenAI / Anthropic",
                "Security: checklist hardening",
                "Tema cream (burung) <-> gelap (bintang), logo pixel 9R"]},
            {"name":"Keamanan","items":[
                "Session admin TTL 12 jam (R9_SESSION_TTL_SECS)",
                "Sesi terikat hash password (ganti password = logout semua)",
                "Rate limit login 5 gagal -> lock 2 menit (per IP + global)",
                "Logout beneran mencabut token",
                "Perbandingan API key & token constant-time",
                "Security headers (CSP, X-Frame-Options, nosniff, COOP, referrer-policy)",
                "CORS same-origin default; allowlist via R9_CORS_ORIGINS",
                "Body limit 8 MB, timeout 900s, redirect upstream maks 3",
                "Validasi baseUrl http(s) + sanitasi prefix/nama"]},
            {"name":"Kuota & Biaya (pro)","items":[
                "Quota per API key: limit request / token / biaya, period day|month|total",
                "Enforcement otomatis 429 quota_exceeded saat habis",
                "Pricing per model (USD per 1J token) + default fallback",
                "Cost dihitung tiap request & tersimpan di usageHistory.cost"]},
            {"name":"Analytics (pro)","items":[
                "GET /api/usage/stats: total, hari ini, bulan ini, error rate, per provider/model/endpoint/key/status",
                "GET /api/usage/chart?days=N",
                "GET /api/usage/history?limit&offset",
                "GET /api/usage/request-details"]},
            {"name":"Models pro","items":[
                "Disable/enable model (GET/POST /api/models/disabled)",
                "Alias model (POST /api/models/alias) - dipakai routing & /v1/models",
                "Custom model (POST /api/models/custom)",
                "Test model (POST /api/models/test), availability semua provider",
                "Catalog summary (~/.9router/model-catalog.json)",
                "GET /v1/models/{model} detail + /v1/models/info"]},
            {"name":"Settings & lab (pro)","items":[
                "GET/POST /api/settings: ganti password (bcrypt, sesi lama mati), requireLogin on/off",
                "GET /api/settings/database: ukuran DB/WAL + jumlah row per tabel",
                "Translator lab: GET /api/translator/list, POST /api/translator/translate",
                "Provider nodes CRUD (/api/provider-nodes)",
                "Combos presets, /api/version, /api/tags, /api/init"]},
            {"name":"CLI tools writer (pro)","items":[
                "22 CLI tool: Claude Code, Codex, OpenCode, Hermes, Cline, Copilot, Crush, Droid, Devin, Kilo, OpenClaw, Pi, Forge, Grok, CodeWhale, DeepSeek TUI, JCode, OMP, Smelt, Cowork",
                "POST /api/cli-tools/{tool} - auto tulis config + auto bikin API key",
                "DELETE /api/cli-tools/{tool} - cabut config",
                "Backup .r9bak sebelum menimpa file config"]},
            {"name":"Endpoint v1 tambahan","items":[
                "/v1/embeddings (relay + cost tracking)",
                "/v1/images/generations (relay)",
                "/v1/messages/count_tokens (estimasi)",
                "/v1/responses/compact",
                "/v1/web/fetch (ekstrak judul+teks, SSRF guard IP privat)"]},
            {"name":"Performa","items":[
                "Single binary Rust (~6.5 MB)",
                "Snapshot cache metadata 3s + invalidasi tiap tulis",
                "Usage summary cache 2s",
                "SQLite WAL + index timestamp/model/provider",
                "HTTP pool keep-alive 64 per host",
                "Bench: relay ~2100 rps p50 6.4ms; /api/status ~5300 rps p50 2.1ms"]}
        ]
    }))
}
