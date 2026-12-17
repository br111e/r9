//! Pro features adapted from 9router: quota/budget, pricing, analytics,
//! models extras, settings, translator lab, CLI tools config writer,
//! provider-nodes, combos presets, v1 extras (embeddings/images/web/count).

use crate::db::{ApiKeyRow, Db};
use crate::routes::{api_guard, ct_eq, json_error, require_key, session_ttl};
use crate::routing;
use crate::state::AppState;
use crate::translate;
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Local;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Instant;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        // quota & pricing
        .route("/api/quota", get(api_quota_get).post(api_quota_set))
        .route("/api/quota/{key_id}", delete(api_quota_del))
        .route("/api/pricing", get(api_pricing_get).post(api_pricing_set))
        // usage analytics
        .route("/api/usage/chart", get(api_usage_chart))
        .route("/api/usage/stats", get(api_usage_stats))
        .route("/api/usage/providers", get(api_usage_providers))
        .route("/api/usage/history", get(api_usage_history))
        .route("/api/usage/request-details", get(api_usage_details))
        // models pro
        .route(
            "/api/models/disabled",
            get(api_models_disabled).post(api_models_disabled_set),
        )
        .route("/api/models/alias", get(api_models_alias).post(api_models_alias_set))
        .route("/api/models/custom", get(api_models_custom).post(api_models_custom_add))
        .route("/api/models/test", post(api_models_test))
        .route("/api/models/availability", get(api_models_availability))
        .route("/api/models/catalog", get(api_models_catalog))
        // settings
        .route("/api/settings", get(api_settings_get).post(api_settings_post))
        .route("/api/settings/database", get(api_settings_db))
        // translator lab
        .route("/api/translator/list", get(api_translator_list))
        .route("/api/translator/translate", post(api_translator_translate))
        // cli tools
        .route("/api/cli-tools", get(api_cli_tools))
        .route(
            "/api/cli-tools/{tool}",
            post(api_cli_tools_apply).delete(api_cli_tools_remove),
        )
        // provider nodes / combos presets / misc
        .route("/api/provider-nodes", get(api_nodes_get).post(api_nodes_add))
        .route("/api/provider-nodes/{id}", delete(api_nodes_del))
        .route("/api/combos/presets", get(api_combo_presets))
        .route("/api/version", get(api_version))
        .route("/api/tags", get(api_tags))
        .route("/api/init", get(api_init))
        // v1 extras
        .route("/v1/embeddings", post(v1_embeddings))
        .route("/v1/images/generations", post(v1_images))
        .route("/v1/messages/count_tokens", post(v1_count_tokens))
        .route("/v1/models/info", get(v1_models_info))
        .route("/v1/models/{*model}", get(v1_model_get))
        .route("/v1/responses/compact", post(v1_responses_compact))
        .route("/v1/web/fetch", post(v1_web_fetch))
}

// ================= quota =================

fn quota_cfg(db: &Db) -> serde_json::Map<String, Value> {
    db.kv_get("quota", "config")
        .and_then(|x| serde_json::from_str::<Value>(&x).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn period_since(period: &str) -> String {
    match period {
        "day" => Local::now().format("%Y-%m-%dT00:00:00").to_string(),
        "month" => Local::now().format("%Y-%m-01T00:00:00").to_string(),
        _ => "0".to_string(),
    }
}

/// Called from require_key for every /v1 request with an api key.
pub fn quota_exceeded(st: &AppState, k: &ApiKeyRow) -> Option<Response> {
    let cfg = quota_cfg(&st.db);
    let q = cfg.get(&k.id)?;
    let period = q.get("period").and_then(|x| x.as_str()).unwrap_or("day");
    let limit_tokens = q.get("limit_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
    let limit_req = q.get("limit_requests").and_then(|x| x.as_i64()).unwrap_or(0);
    let limit_cost = q.get("limit_cost").and_then(|x| x.as_f64()).unwrap_or(0.0);
    if limit_tokens <= 0 && limit_req <= 0 && limit_cost <= 0.0 {
        return None;
    }
    let (reqs, toks, cost) = st.db.usage_since(&k.id, &period_since(period));
    let over = (limit_tokens > 0 && toks >= limit_tokens)
        || (limit_req > 0 && reqs >= limit_req)
        || (limit_cost > 0.0 && cost >= limit_cost);
    if !over {
        return None;
    }
    let body = json!({
        "error": {
            "message": format!(
                "quota api key '{}' habis ({}): {} req / {} token / ${:.4}",
                k.name, period, reqs, toks, cost
            ),
            "type": "quota_exceeded"
        },
        "quota": {
            "period": period, "requests": reqs, "tokens": toks,
            "cost": (cost * 1e6).round() / 1e6,
            "limit_requests": limit_req, "limit_tokens": limit_tokens, "limit_cost": limit_cost
        }
    });
    Some((StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response())
}

async fn api_quota_get(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let cfg = quota_cfg(&st.db);
    let mut rows = vec![];
    for k in st.db.api_keys() {
        let q = cfg.get(&k.id).cloned().unwrap_or_else(|| json!({}));
        let period = q.get("period").and_then(|x| x.as_str()).unwrap_or("day");
        let (reqs, toks, cost) = st.db.usage_since(&k.id, &period_since(period));
        let mask = format!(
            "{}...{}",
            k.key.chars().take(4).collect::<String>(),
            k.key.chars().rev().take(4).collect::<String>()
        );
        rows.push(json!({
            "keyId": k.id, "name": k.name, "masked": mask, "period": period,
            "limit_tokens": q.get("limit_tokens").cloned().unwrap_or(json!(0)),
            "limit_requests": q.get("limit_requests").cloned().unwrap_or(json!(0)),
            "limit_cost": q.get("limit_cost").cloned().unwrap_or(json!(0)),
            "used": {"requests": reqs, "tokens": toks, "cost": (cost * 1e6).round() / 1e6}
        }));
    }
    Json(json!({"keys": rows})).into_response()
}

async fn api_quota_set(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let key_id = b.get("key_id").and_then(|x| x.as_str()).unwrap_or("");
    if key_id.is_empty() {
        return json_error(400, "key_id wajib");
    }
    if !st.db.api_keys().iter().any(|k| k.id == key_id) {
        return json_error(404, "api key tidak ditemukan");
    }
    let period = b.get("period").and_then(|x| x.as_str()).unwrap_or("day");
    if !["day", "month", "total"].contains(&period) {
        return json_error(400, "period harus day|month|total");
    }
    let entry = json!({
        "limit_tokens": b.get("limit_tokens").and_then(|x| x.as_i64()).unwrap_or(0).max(0),
        "limit_requests": b.get("limit_requests").and_then(|x| x.as_i64()).unwrap_or(0).max(0),
        "limit_cost": b.get("limit_cost").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0),
        "period": period
    });
    let mut cfg = quota_cfg(&st.db);
    cfg.insert(key_id.to_string(), entry.clone());
    st.db.kv_set("quota", "config", &Value::Object(cfg).to_string());
    Json(json!({"ok": true, "key_id": key_id, "quota": entry})).into_response()
}

async fn api_quota_del(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(key_id): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let mut cfg = quota_cfg(&st.db);
    let removed = cfg.remove(&key_id).is_some();
    st.db.kv_set("quota", "config", &Value::Object(cfg).to_string());
    Json(json!({"ok": true, "removed": removed})).into_response()
}

// ================= pricing =================

async fn api_pricing_get(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let table: Value = st
        .db
        .kv_get("pricing", "table")
        .and_then(|x| serde_json::from_str(&x).ok())
        .unwrap_or_else(|| json!({"default": {"input": 0.0, "output": 0.0}, "models": {}}));
    Json(table).into_response()
}

async fn api_pricing_set(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let mut table: Value = st
        .db
        .kv_get("pricing", "table")
        .and_then(|x| serde_json::from_str(&x).ok())
        .unwrap_or_else(|| json!({"default": {"input": 0.0, "output": 0.0}, "models": {}}));
    let model = b.get("model").and_then(|x| x.as_str()).unwrap_or("").trim();
    let input = b.get("input").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0);
    let output = b.get("output").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0);
    if model.is_empty() {
        table["default"] = json!({"input": input, "output": output});
    } else {
        if !table.get("models").map(|m| m.is_object()).unwrap_or(false) {
            table["models"] = json!({});
        }
        table["models"][model] = json!({"input": input, "output": output});
    }
    st.db.kv_set("pricing", "table", &table.to_string());
    Json(json!({"ok": true, "table": table})).into_response()
}

// ================= usage analytics =================

async fn api_usage_chart(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let days: i64 = q.get("days").and_then(|x| x.parse().ok()).unwrap_or(14).clamp(1, 365);
    Json(st.db.usage_summary(days)).into_response()
}

async fn api_usage_stats(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    Json(st.db.usage_analytics()).into_response()
}

async fn api_usage_providers(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let a = st.db.usage_analytics();
    Json(json!({"providers": a.get("byProvider").cloned().unwrap_or(json!([]))})).into_response()
}

async fn api_usage_history(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let limit: i64 = q.get("limit").and_then(|x| x.parse().ok()).unwrap_or(100).clamp(1, 1000);
    let offset: i64 = q.get("offset").and_then(|x| x.parse().ok()).unwrap_or(0).max(0);
    Json(json!({"rows": st.db.usage_history(limit, offset)})).into_response()
}

async fn api_usage_details(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let limit: i64 = q.get("limit").and_then(|x| x.parse().ok()).unwrap_or(50).clamp(1, 500);
    let rows = st.db.request_details(limit);
    Json(json!({"rows": rows, "count": rows.len()})).into_response()
}

// ================= models pro =================

async fn api_models_disabled(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let v: Value = st
        .db
        .kv_get("models", "disabled")
        .and_then(|x| serde_json::from_str(&x).ok())
        .unwrap_or_else(|| json!([]));
    Json(json!({"ids": v})).into_response()
}

async fn api_models_disabled_set(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let ids: Vec<String> = match b.get("ids").and_then(|x| x.as_array()) {
        Some(a) => a
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .take(500)
            .collect(),
        None => return json_error(400, "ids wajib (array)"),
    };
    st.db
        .kv_set("models", "disabled", &json!(ids.clone()).to_string());
    Json(json!({"ok": true, "disabled": ids})).into_response()
}

async fn api_models_alias(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let v: Value = st
        .db
        .kv_get("models", "alias")
        .and_then(|x| serde_json::from_str(&x).ok())
        .unwrap_or_else(|| json!({}));
    Json(json!({"alias": v})).into_response()
}

async fn api_models_alias_set(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let alias = b.get("alias").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let target = b.get("target").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if alias.is_empty() {
        return json_error(400, "alias wajib");
    }
    let mut map: serde_json::Map<String, Value> = st
        .db
        .kv_get("models", "alias")
        .and_then(|x| serde_json::from_str::<Value>(&x).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if target.is_empty() {
        map.remove(&alias);
    } else {
        map.insert(alias.clone(), json!(target));
    }
    st.db
        .kv_set("models", "alias", &Value::Object(map.clone()).to_string());
    Json(json!({"ok": true, "alias": map})).into_response()
}

async fn api_models_custom(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let v: Value = st
        .db
        .kv_get("models", "custom")
        .and_then(|x| serde_json::from_str(&x).ok())
        .unwrap_or_else(|| json!([]));
    Json(json!({"ids": v})).into_response()
}

async fn api_models_custom_add(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let id = match b.get("id").and_then(|x| x.as_str()) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return json_error(400, "id wajib"),
    };
    let mut list: Vec<String> = st
        .db
        .kv_get("models", "custom")
        .and_then(|x| serde_json::from_str::<Value>(&x).ok())
        .and_then(|v| v.as_array().cloned())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    if !list.contains(&id) {
        list.push(id.clone());
    }
    st.db.kv_set("models", "custom", &json!(list).to_string());
    Json(json!({"ok": true, "ids": list})).into_response()
}

async fn api_models_test(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let model = b.get("model").and_then(|x| x.as_str()).unwrap_or("");
    if model.is_empty() {
        return json_error(400, "model wajib");
    }
    let cands = routing::candidates(&st.db, model);
    let Some(t) = cands.first() else {
        return json_error(404, &format!("no provider for model '{model}'"));
    };
    let Some(url) = routing::upstream_url(t, "/models") else {
        return json_error(400, "provider tanpa baseUrl");
    };
    let started = Instant::now();
    let r = st
        .client
        .get(&url)
        .header("authorization", format!("Bearer {}", t.conn.api_key()))
        .send()
        .await;
    match r {
        Ok(up) => {
            let code = up.status();
            let text = up.text().await.unwrap_or_default();
            let matched = text.contains(&t.model);
            Json(json!({
                "ok": code.is_success(), "status": code.as_u16(), "ms": started.elapsed().as_millis() as u64,
                "provider": t.conn.provider, "upstreamModel": t.model, "modelFound": matched,
                "url": url
            }))
            .into_response()
        }
        Err(e) => Json(json!({"ok": false, "error": e.to_string(), "ms": started.elapsed().as_millis() as u64}))
            .into_response(),
    }
}

async fn api_models_availability(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let mut out = vec![];
    for c in st.db.connections().into_iter().filter(|c| c.is_active) {
        let Some(base) = c.base_url() else { continue };
        let node = st.db.nodes().into_iter().find(|n| n.id == c.provider);
        let url = format!("{}/models", base.trim_end_matches('/'));
        let started = Instant::now();
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            st.client
                .get(&url)
                .header("authorization", format!("Bearer {}", c.api_key()))
                .send(),
        )
        .await;
        let (ok, status, count) = match r {
            Ok(Ok(up)) => {
                let code = up.status();
                let v: Value = up.json().await.unwrap_or_else(|_| json!({}));
                let n = v.get("data").and_then(|d| d.as_array()).map(|a| a.len()).unwrap_or(0);
                (code.is_success(), code.as_u16(), n)
            }
            Ok(Err(_)) => (false, 0, 0),
            Err(_) => (false, 408, 0),
        };
        out.push(json!({
            "provider": c.provider, "name": c.name, "prefix": node.and_then(|n| n.prefix()),
            "ok": ok, "status": status, "models": count, "ms": started.elapsed().as_millis() as u64
        }));
    }
    Json(json!({"providers": out})).into_response()
}

async fn api_models_catalog(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let path = st.data_dir.join("model-catalog.json");
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    if raw.is_empty() {
        return json_error(404, "model-catalog.json tidak ada");
    }
    let v: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
    let (count, providers, version) = match &v {
        Value::Array(a) => (a.len(), vec![], Value::Null),
        Value::Object(o) => {
            let inner = o.get("models").unwrap_or(&v);
            let count = match inner {
                Value::Array(a) => a.len(),
                Value::Object(x) => x.len(),
                _ => 0,
            };
            let provs: Vec<Value> = match inner {
                Value::Array(a) => a
                    .iter()
                    .filter_map(|m| m.get("provider").or_else(|| m.get("providerId")).and_then(|p| p.as_str()))
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .take(40)
                    .map(|k| json!({"id": k}))
                    .collect(),
                Value::Object(x) => x
                    .iter()
                    .take(40)
                    .map(|(k, val)| {
                        json!({"id": k, "models": val.as_array().map(|a| a.len()).unwrap_or_else(|| val.as_object().map(|m| m.len()).unwrap_or(0))})
                    })
                    .collect(),
                _ => vec![],
            };
            (count, provs, v.get("version").cloned().unwrap_or(Value::Null))
        }
        _ => (0, vec![], Value::Null),
    };
    Json(json!({"count": count, "providers": providers, "version": version, "bytes": raw.len()}))
        .into_response()
}

// ================= settings =================

fn cli_home() -> PathBuf {
    if let Ok(h) = std::env::var("R9_CLI_HOME") {
        if !h.trim().is_empty() {
            return PathBuf::from(h);
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
}

async fn api_settings_get(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let require_login = st.db.kv_get("auth", "require_login").as_deref() != Some("0");
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "dataDir": st.data_dir.display().to_string(),
        "authMode": if st.db.password_hash().is_some() {"password"} else {"none"},
        "passwordSet": st.db.password_hash().is_some(),
        "requireLogin": require_login,
        "sessionTtlSecs": session_ttl().as_secs(),
        "corsOrigins": std::env::var("R9_CORS_ORIGINS").unwrap_or_default(),
        "cliHome": cli_home().display().to_string()
    }))
    .into_response()
}

async fn api_settings_post(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if st.db.password_hash().is_some() && !crate::routes::valid_session(&st, &headers) {
        return json_error(401, "login required");
    }
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let mut changed = vec![];
    if let Some(rl) = b.get("require_login").and_then(|x| x.as_bool()) {
        st.db
            .kv_set("auth", "require_login", if rl { "1" } else { "0" });
        changed.push(format!("requireLogin={rl}"));
    }
    if let Some(pw) = b.get("password").and_then(|x| x.as_str()) {
        if pw.len() < 8 {
            return json_error(400, "password minimal 8 karakter");
        }
        match bcrypt::hash(pw, 10) {
            Ok(h) => {
                st.db.set_password_hash(&h);
                st.sessions.lock().unwrap().clear();
                changed.push("password".into());
            }
            Err(e) => return json_error(500, &format!("hash error: {e}")),
        }
    }
    if let Some(k) = b.get("api_key").and_then(|x| x.as_str()) {
        // rotate: touch nothing here (handled by /api/keys)
        let _ = k;
    }
    Json(json!({"ok": true, "changed": changed})).into_response()
}

async fn api_settings_db(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    Json(st.db.db_info()).into_response()
}

// ================= translator lab =================

async fn api_translator_list(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    Json(json!({
        "formats": ["openai", "anthropic", "responses", "gemini"],
        "pairs": [
            {"from":"openai","to":"anthropic"},{"from":"openai","to":"responses"},{"from":"openai","to":"gemini"},
            {"from":"anthropic","to":"openai"},{"from":"responses","to":"openai"},{"from":"gemini","to":"openai"}
        ]
    }))
    .into_response()
}

fn to_openai(from: &str, body: &Value, model: &str) -> Value {
    match from {
        "anthropic" => translate::anthropic_to_openai(body),
        "responses" => translate::responses_to_openai(body),
        "gemini" => translate::gemini_to_openai(body, model),
        _ => body.clone(),
    }
}

async fn api_translator_translate(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let from = b.get("from").and_then(|x| x.as_str()).unwrap_or("openai");
    let to = b.get("to").and_then(|x| x.as_str()).unwrap_or("openai");
    let model = b.get("model").and_then(|x| x.as_str()).unwrap_or("model");
    let body = b.get("body").cloned().unwrap_or_else(|| json!({}));
    let oa = to_openai(from, &body, model);
    let out = match to {
        "openai" => oa,
        "anthropic" => translate::openai_to_anthropic(&oa, model),
        "responses" => translate::openai_to_responses(&oa, model),
        "gemini" => translate::openai_to_gemini(&oa, model),
        _ => return json_error(400, "to harus openai|anthropic|responses|gemini"),
    };
    Json(json!({"from": from, "to": to, "result": out})).into_response()
}

// ================= cli tools =================

struct Tool {
    id: &'static str,
    label: &'static str,
    rel: &'static str,
    kind: &'static str, // claude | codex | opencode | generic
}

const TOOLS: &[Tool] = &[
    Tool { id: "claude-settings", label: "Claude Code", rel: ".claude/settings.json", kind: "claude" },
    Tool { id: "codex-settings", label: "Codex CLI", rel: ".codex/config.toml", kind: "codex" },
    Tool { id: "opencode-settings", label: "OpenCode", rel: ".config/opencode/opencode.json", kind: "opencode" },
    Tool { id: "hermes-settings", label: "Hermes Agent", rel: ".hermes/r9-provider.json", kind: "generic" },
    Tool { id: "cline-settings", label: "Cline", rel: ".config/cline/r9.json", kind: "generic" },
    Tool { id: "copilot-settings", label: "Copilot CLI", rel: ".config/copilot/r9.json", kind: "generic" },
    Tool { id: "crush-settings", label: "Crush", rel: ".config/crush/r9.json", kind: "generic" },
    Tool { id: "droid-settings", label: "Droid", rel: ".config/droid/r9.json", kind: "generic" },
    Tool { id: "devin-settings", label: "Devin CLI", rel: ".config/devin/r9.json", kind: "generic" },
    Tool { id: "codex-profiles", label: "Codex Profiles", rel: ".codex/r9-profiles.json", kind: "generic" },
    Tool { id: "hermes-profiles", label: "Hermes Profiles", rel: ".hermes/r9-profiles.json", kind: "generic" },
    Tool { id: "kilo-settings", label: "Kilo Code", rel: ".config/kilo/r9.json", kind: "generic" },
    Tool { id: "openclaw-settings", label: "OpenClaw", rel: ".config/openclaw/r9.json", kind: "generic" },
    Tool { id: "pi-settings", label: "Pi", rel: ".config/pi/r9.json", kind: "generic" },
    Tool { id: "forge-settings", label: "Forge", rel: ".config/forge/r9.json", kind: "generic" },
    Tool { id: "grok-build-settings", label: "Grok Build", rel: ".config/grok/r9.json", kind: "generic" },
    Tool { id: "codewhale-settings", label: "CodeWhale", rel: ".config/codewhale/r9.json", kind: "generic" },
    Tool { id: "deepseek-tui-settings", label: "DeepSeek TUI", rel: ".config/deepseek-tui/r9.json", kind: "generic" },
    Tool { id: "jcode-settings", label: "JCode", rel: ".config/jcode/r9.json", kind: "generic" },
    Tool { id: "omp-settings", label: "OMP", rel: ".config/omp/r9.json", kind: "generic" },
    Tool { id: "smelt-settings", label: "Smelt", rel: ".config/smelt/r9.json", kind: "generic" },
    Tool { id: "cowork-settings", label: "Cowork", rel: ".config/cowork/r9.json", kind: "generic" },
];

fn tool_by_id(id: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.id == id)
}

fn strip_codex_block(s: &str) -> String {
    let mut out = String::new();
    let mut skip = false;
    for line in s.lines() {
        if line.trim() == "# >>> r9" {
            skip = true;
            continue;
        }
        if line.trim() == "# <<< r9" {
            skip = false;
            continue;
        }
        if !skip {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn apply_tool(
    base: &FsPath,
    t: &Tool,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Result<PathBuf, String> {
    let path = base.join(t.rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if path.exists() {
        let _ = std::fs::copy(&path, path.with_extension("r9bak"));
    }
    match t.kind {
        "codex" => {
            let cur = std::fs::read_to_string(&path).unwrap_or_default();
            let clean = strip_codex_block(&cur);
            let block = format!(
                "# >>> r9\n[model_providers.r9]\nname = \"r9\"\nbase_url = \"{}\"\nenv_key = \"R9_API_KEY\"\nmodel = \"{}\"\n# <<< r9\n",
                base_url.trim_end_matches('/'),
                model
            );
            std::fs::write(&path, format!("{}\n{}", clean.trim_end(), block)).map_err(|e| e.to_string())?;
        }
        kind => {
            let mut v: Value = std::fs::read_to_string(&path)
                .ok()
                .and_then(|x| serde_json::from_str(&x).ok())
                .unwrap_or_else(|| json!({}));
            if !v.is_object() {
                v = json!({});
            }
            match kind {
                "claude" => {
                    if !v.get("env").map(|e| e.is_object()).unwrap_or(false) {
                        v["env"] = json!({});
                    }
                    v["env"]["ANTHROPIC_BASE_URL"] = json!(base_url.trim_end_matches('/'));
                    v["env"]["ANTHROPIC_AUTH_TOKEN"] = json!(api_key);
                    if !model.is_empty() {
                        v["env"]["ANTHROPIC_MODEL"] = json!(model);
                    }
                }
                "opencode" => {
                    if !v.get("provider").map(|e| e.is_object()).unwrap_or(false) {
                        v["provider"] = json!({});
                    }
                    v["provider"]["r9"] = json!({
                        "npm": "@ai-sdk/openai-compatible",
                        "name": "r9",
                        "options": {"baseURL": format!("{}/v1", base_url.trim_end_matches('/')), "apiKey": api_key},
                        "models": if model.is_empty() {json!({})} else {json!({model: {"name": model}})}
                    });
                }
                _ => {
                    v["r9"] = json!({
                        "baseUrl": base_url.trim_end_matches('/'),
                        "apiKey": api_key,
                        "model": model
                    });
                }
            }
            std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default())
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(path)
}

fn remove_tool(base: &FsPath, t: &Tool) -> Result<bool, String> {
    let path = base.join(t.rel);
    if !path.exists() {
        return Ok(false);
    }
    if t.kind == "codex" {
        let cur = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(&path, strip_codex_block(&cur)).map_err(|e| e.to_string())?;
        return Ok(true);
    }
    let mut v: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|x| serde_json::from_str(&x).ok())
        .unwrap_or_else(|| json!({}));
    match t.kind {
        "claude" => {
            if let Some(o) = v.get_mut("env").and_then(|e| e.as_object_mut()) {
                o.remove("ANTHROPIC_BASE_URL");
                o.remove("ANTHROPIC_AUTH_TOKEN");
                o.remove("ANTHROPIC_MODEL");
            }
        }
        "opencode" => {
            if let Some(o) = v.get_mut("provider").and_then(|e| e.as_object_mut()) {
                o.remove("r9");
            }
        }
        _ => {
            if let Some(o) = v.as_object_mut() {
                o.remove("r9");
            }
        }
    }
    std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default())
        .map_err(|e| e.to_string())?;
    Ok(true)
}

async fn api_cli_tools(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let base = cli_home();
    let list: Vec<Value> = TOOLS
        .iter()
        .map(|t| {
            let p = base.join(t.rel);
            let exists = p.exists();
            let configured = std::fs::read_to_string(&p)
                .map(|c| c.contains("r9") || c.contains("ANTHROPIC_BASE_URL"))
                .unwrap_or(false);
            json!({
                "id": t.id, "label": t.label, "kind": t.kind,
                "path": p.display().to_string(), "exists": exists, "configured": configured
            })
        })
        .collect();
    Json(json!({"base": base.display().to_string(), "tools": list})).into_response()
}

async fn api_cli_tools_apply(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(tool): Path<String>,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let Some(t) = tool_by_id(&tool) else {
        return json_error(404, &format!("cli tool '{tool}' tidak dikenal"));
    };
    let base = cli_home();
    let base_url = b
        .get("base_url")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("http://{}:{}", st.host, st.port));
    let api_key = match b.get("api_key").and_then(|x| x.as_str()) {
        Some(k) if !k.trim().is_empty() => k.trim().to_string(),
        _ => {
            let k = st.db.create_key(&format!("cli-{}", t.id));
            k.get("key").and_then(|x| x.as_str()).unwrap_or("").to_string()
        }
    };
    let model = b.get("model").and_then(|x| x.as_str()).unwrap_or("");
    match apply_tool(&base, t, &base_url, &api_key, model) {
        Ok(path) => {
            // remember applied list (id only)
            let mut list: Vec<String> = st
                .db
                .kv_get("cli_tools", "applied")
                .and_then(|x| serde_json::from_str::<Vec<String>>(&x).ok())
                .unwrap_or_default();
            if !list.contains(&tool) {
                list.push(tool.clone());
            }
            st.db
                .kv_set("cli_tools", "applied", &json!(list).to_string());
            let mask = format!(
                "{}...{}",
                api_key.chars().take(4).collect::<String>(),
                api_key.chars().rev().take(4).collect::<String>()
            );
            Json(json!({"ok": true, "tool": t.id, "path": path.display().to_string(),
                        "baseUrl": base_url, "apiKeyMasked": mask}))
            .into_response()
        }
        Err(e) => json_error(500, &format!("tulis config gagal: {e}")),
    }
}

async fn api_cli_tools_remove(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(tool): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let Some(t) = tool_by_id(&tool) else {
        return json_error(404, &format!("cli tool '{tool}' tidak dikenal"));
    };
    let base = cli_home();
    match remove_tool(&base, t) {
        Ok(removed) => {
            let mut list: Vec<String> = st
                .db
                .kv_get("cli_tools", "applied")
                .and_then(|x| serde_json::from_str::<Vec<String>>(&x).ok())
                .unwrap_or_default();
            list.retain(|x| x != &tool);
            st.db
                .kv_set("cli_tools", "applied", &json!(list).to_string());
            Json(json!({"ok": true, "tool": tool, "removed": removed})).into_response()
        }
        Err(e) => json_error(500, &format!("hapus config gagal: {e}")),
    }
}

// ================= nodes / presets / misc =================

async fn api_nodes_get(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let nodes: Vec<Value> = st
        .db
        .nodes()
        .iter()
        .map(|n| {
            json!({"id": n.id, "type": n.typ, "name": n.name,
                   "prefix": n.prefix(), "baseUrl": n.base_url()})
        })
        .collect();
    Json(json!({"nodes": nodes})).into_response()
}

async fn api_nodes_add(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let name = b.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let prefix = b
        .get("prefix")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(16)
        .collect::<String>();
    let base_url = b.get("base_url").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if name.is_empty() || !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return json_error(400, "name wajib & base_url harus http(s)://");
    }
    let typ = b.get("type").and_then(|x| x.as_str()).unwrap_or("openai-compatible");
    let out = st.db.add_node(typ, &name, &prefix, &base_url);
    Json(out).into_response()
}

async fn api_nodes_del(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let ok = st.db.delete_node(&id);
    Json(json!({"ok": ok, "id": id})).into_response()
}

async fn api_combo_presets(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let mut models: Vec<String> = vec![];
    for c in st.db.connections().iter().filter(|c| c.is_active) {
        if let Some(m) = c.default_model() {
            models.push(m);
        }
    }
    models.truncate(4);
    Json(json!({
        "presets": [
            {"name":"fast-fallback","kind":"fallback","models":models,
             "desc":"coba model urut prioritas, failover otomatis kalau error"},
            {"name":"spread","kind":"round-robin","models":models,
             "desc":"rotasi kandidat bergiliran buat bagi beban"}
        ],
        "kinds": ["fallback", "round-robin"]
    }))
    .into_response()
}

async fn api_version(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    Json(json!({
        "name": "r9", "version": env!("CARGO_PKG_VERSION"),
        "runtime": "rust", "protocol": "openai-compatible",
        "uptimeSecs": st.started.elapsed().as_secs()
    }))
    .into_response()
}

async fn api_tags(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let mut tags: Vec<String> = st
        .db
        .connections()
        .into_iter()
        .filter(|c| c.is_active)
        .map(|c| c.provider)
        .collect();
    tags.sort();
    tags.dedup();
    Json(json!({"tags": tags})).into_response()
}

async fn api_init(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    Json(json!({
        "initialized": true,
        "version": env!("CARGO_PKG_VERSION"),
        "providers": st.db.connections().len(),
        "keys": st.db.api_keys().len(),
        "combos": st.db.combos().len(),
        "passwordSet": st.db.password_hash().is_some()
    }))
    .into_response()
}

// ================= v1 extras =================

async fn relay_simple(
    st: Arc<AppState>,
    headers: HeaderMap,
    upstream_path: &str,
    endpoint: &str,
    body: bytes::Bytes,
) -> Response {
    let caller = match require_key(&st, &headers) {
        Ok(k) => k.unwrap_or_default(),
        Err(r) => return r,
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(x) => x,
        Err(e) => return json_error(400, &format!("invalid json: {e}")),
    };
    let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let cands = routing::candidates(&st.db, &model);
    if cands.is_empty() {
        return json_error(400, &format!("no provider for model '{}'", model));
    }
    let mut last = String::from("all providers failed");
    for t in cands {
        let Some(url) = routing::upstream_url(&t, upstream_path) else {
            continue;
        };
        let mut body2 = v.clone();
        body2["model"] = json!(t.model);
        let r = st
            .client
            .post(&url)
            .header("authorization", format!("Bearer {}", t.conn.api_key()))
            .header("content-type", "application/json")
            .json(&body2)
            .send()
            .await;
        match r {
            Ok(up) => {
                let code = up.status();
                let text = up.text().await.unwrap_or_default();
                let mut pt = 0i64;
                let mut ct = 0i64;
                if let Ok(pv) = serde_json::from_str::<Value>(&text) {
                    if let Some(u) = pv.get("usage") {
                        pt = u
                            .get("prompt_tokens")
                            .and_then(|x| x.as_i64())
                            .or_else(|| u.get("total_tokens").and_then(|x| x.as_i64()))
                            .or_else(|| u.get("input_tokens").and_then(|x| x.as_i64()))
                            .unwrap_or(0);
                        ct = u
                            .get("completion_tokens")
                            .and_then(|x| x.as_i64())
                            .or_else(|| u.get("output_tokens").and_then(|x| x.as_i64()))
                            .unwrap_or(0);
                    }
                }
                if code.is_success() {
                    let cost = st.db.price(&t.model, pt, ct);
                    st.db.record_usage(
                        &t.conn.provider,
                        &t.model,
                        &t.conn.id,
                        &caller,
                        endpoint,
                        pt,
                        ct,
                        cost,
                        "200",
                    );
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from(text))
                        .unwrap_or_else(|_| json_error(500, "body error"));
                }
                st.db.record_usage(
                    &t.conn.provider,
                    &t.model,
                    &t.conn.id,
                    &caller,
                    endpoint,
                    0,
                    0,
                    0.0,
                    code.as_str(),
                );
                st.db.set_model_lock(&t.conn.id, &t.model, 60);
                last = format!(
                    "upstream {}: {}",
                    code.as_u16(),
                    text.chars().take(200).collect::<String>()
                );
            }
            Err(e) => {
                last = format!("upstream error: {e}");
            }
        }
    }
    json_error(502, &last)
}

async fn v1_embeddings(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    relay_simple(st, headers, "/embeddings", "/v1/embeddings", body).await
}

async fn v1_images(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    relay_simple(st, headers, "/images/generations", "/v1/images/generations", body).await
}

async fn v1_count_tokens(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Err(r) = require_key(&st, &headers) {
        return r;
    }
    let mut chars = 0usize;
    let mut msgs = 0usize;
    let mut add = |v: &Value| {
        match v {
            Value::String(s) => chars += s.chars().count(),
            Value::Array(a) => {
                for x in a {
                    if let Some(s) = x.get("content").and_then(|c| c.as_str()) {
                        chars += s.chars().count();
                    } else if let Some(s) = x.get("text").and_then(|c| c.as_str()) {
                        chars += s.chars().count();
                    } else if let Some(s) = x.as_str() {
                        chars += s.chars().count();
                    }
                }
            }
            _ => {}
        }
    };
    if let Some(m) = b.get("messages") {
        msgs = m.as_array().map(|a| a.len()).unwrap_or(0);
        add(m);
    }
    if let Some(s) = b.get("system") {
        add(s);
    }
    if let Some(s) = b.get("input") {
        add(s);
    }
    let tokens = (chars / 4).max(1) + msgs * 4;
    Json(json!({"input_tokens": tokens, "estimate": true, "chars": chars})).into_response()
}

fn find_model(st: &AppState, id: &str) -> Option<Value> {
    let nodes = st.db.nodes();
    for c in st.db.connections().into_iter().filter(|c| c.is_active) {
        if let Some(m) = c.default_model() {
            let node = nodes.iter().find(|n| n.id == c.provider);
            let full = match node.and_then(|n| n.prefix()) {
                Some(p) if !p.is_empty() => format!("{}/{}", p, m),
                _ => m.clone(),
            };
            if full == id || m == id {
                return Some(json!({
                    "id": full, "object": "model", "created": 0,
                    "owned_by": format!("r9:{}", c.provider),
                    "provider": c.provider, "upstreamModel": m,
                    "baseUrl": c.base_url()
                }));
            }
        }
    }
    if st.db.combos().iter().any(|c| c.name == id) {
        return Some(json!({"id": id, "object": "model", "created": 0, "owned_by": "r9:combo"}));
    }
    let alias: Value = st
        .db
        .kv_get("models", "alias")
        .and_then(|x| serde_json::from_str(&x).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(t) = alias.get(id).and_then(|x| x.as_str()) {
        return Some(json!({"id": id, "object": "model", "created": 0,
                           "owned_by": format!("r9:alias->{}", t)}));
    }
    None
}

async fn v1_models_info(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = require_key(&st, &headers) {
        return r;
    }
    Json(json!({
        "providers": st.db.connections().into_iter().filter(|c| c.is_active).count(),
        "combos": st.db.combos().len(),
        "endpoints": ["/v1/chat/completions","/v1/messages","/v1/responses","/v1/embeddings","/v1/images/generations","/v1beta/models/{m}:generateContent","/v1/web/fetch"]
    }))
    .into_response()
}

async fn v1_model_get(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(model): Path<String>,
) -> Response {
    if let Err(r) = require_key(&st, &headers) {
        return r;
    }
    match find_model(&st, &model) {
        Some(m) => Json(m).into_response(),
        None => json_error(404, &format!("model '{}' tidak ditemukan", model)),
    }
}

async fn v1_responses_compact(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let caller = match require_key(&st, &headers) {
        Ok(k) => k.unwrap_or_default(),
        Err(r) => return r,
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(x) => x,
        Err(e) => return json_error(400, &format!("invalid json: {e}")),
    };
    let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let openai = translate::responses_to_openai(&v);
    crate::routes::handle_chat(
        st.clone(),
        openai,
        "/v1/responses/compact",
        crate::routes::OutMode::Responses(model),
        &caller,
    )
    .await
}

fn ip_blocked(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || o[0] == 0
        }
        IpAddr::V6(v6) => {
            if let Some(m) = v6.to_ipv4_mapped() {
                return ip_blocked(IpAddr::V4(m));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Parse URL (WHATWG normalizes numeric IP forms), block private/internal targets,
/// and verify DNS answers are all public.
async fn check_url_safe(raw: &str) -> Result<reqwest::Url, String> {
    let block = || "host private/internal diblokir (SSRF guard)".to_string();
    let u = reqwest::Url::parse(raw).map_err(|e| format!("url invalid: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("url harus http(s)://".into());
    }
    let host = u.host_str().ok_or_else(|| "url tanpa host".to_string())?.to_string();
    let h = host.trim_matches(['[', ']']).to_lowercase();
    if h == "localhost" || h.ends_with(".local") || h.ends_with(".internal") || h.ends_with(".localhost") {
        return Err(block());
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        if ip_blocked(ip) {
            return Err(block());
        }
        return Ok(u);
    }
    let port = u.port_or_known_default().unwrap_or(80);
    let addrs = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|e| format!("dns error: {e}"))?;
    let mut any = false;
    for a in addrs {
        any = true;
        if ip_blocked(a.ip()) {
            return Err(block());
        }
    }
    if !any {
        return Err("host tidak resolve".into());
    }
    Ok(u)
}

fn strip_html(raw: &str) -> (String, String) {
    let lower = raw.to_lowercase();
    let title = lower
        .find("<title")
        .and_then(|i| raw[i..].find('>').map(|j| i + j + 1))
        .and_then(|start| {
            lower[start..]
                .find("</title>")
                .map(|end| raw[start..start + end].trim().to_string())
        })
        .unwrap_or_default();
    let mut s = raw.to_string();
    for (open, close) in [("<script", "</script>"), ("<style", "</style>")] {
        loop {
            let l = s.to_lowercase();
            let Some(i) = l.find(open) else { break };
            if let Some(j) = l[i..].find(close) {
                s.replace_range(i..i + j + close.len(), " ");
            } else {
                s.truncate(i);
                break;
            }
        }
    }
    let mut out = String::new();
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    let text: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    (title, text.chars().take(4000).collect())
}

async fn v1_web_fetch(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Err(r) = require_key(&st, &headers) {
        return r;
    }
    let raw = b.get("url").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let url = match check_url_safe(&raw).await {
        Ok(u) => u,
        Err(e) => return json_error(400, &e),
    };
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        st.client.get(url.clone()).header("user-agent", "r9-fetch/1.0").send(),
    )
    .await;
    match r {
        Ok(Ok(up)) => {
            let status = up.status().as_u16();
            let text = up.text().await.unwrap_or_default();
            let (title, body) = strip_html(&text);
            Json(json!({"url": url.to_string(), "status": status, "title": title, "text": body}))
                .into_response()
        }
        Ok(Err(e)) => json_error(502, &format!("fetch error: {e}")),
        Err(_) => json_error(504, "fetch timeout"),
    }
}

// keep ct_eq used (avoid unused import warning if refactored)
#[allow(dead_code)]
fn _ct(a: &[u8], b: &[u8]) -> bool {
    ct_eq(a, b)
}
