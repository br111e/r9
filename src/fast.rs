use crate::routes::{api_guard, json_error};
use crate::state::{rss_bytes, AppState};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/cache", get(api_cache_get).post(api_cache_set))
        .route("/api/cache/clear", post(api_cache_clear))
        .route("/api/metrics", get(api_metrics))
        .route("/api/ratelimit", get(api_rl_get).post(api_rl_set))
        .route("/api/ratelimit/{key_id}", delete(api_rl_del))
        .route("/api/providers/{id}/models", get(api_provider_models))
}

/// Cache key: api key id + requested model + canonical payload (stream fields stripped).
pub fn cache_key(key_id: &str, model: &str, payload: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let mut p = payload.clone();
    if let Some(o) = p.as_object_mut() {
        o.remove("stream");
        o.remove("stream_options");
    }
    let canon = serde_json::to_string(&p).unwrap_or_default();
    let mut h1 = std::collections::hash_map::DefaultHasher::new();
    key_id.hash(&mut h1);
    model.hash(&mut h1);
    canon.hash(&mut h1);
    let mut h2 = std::collections::hash_map::DefaultHasher::new();
    0x9e3779b97f4a7c15u64.hash(&mut h2);
    canon.len().hash(&mut h2);
    canon.hash(&mut h2);
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

/// Per-key sliding-window limit (requests per 60s).
pub fn rpm_check(st: &AppState, key_id: &str) -> Option<Response> {
    let limit = st.rpm_cfg.lock().unwrap().get(key_id).copied().unwrap_or(0);
    if limit == 0 {
        return None;
    }
    let now = Instant::now();
    let mut g = st.rpm.lock().unwrap();
    let dq = g.entry(key_id.to_string()).or_default();
    while let Some(front) = dq.front() {
        if now.duration_since(*front) >= Duration::from_secs(60) {
            dq.pop_front();
        } else {
            break;
        }
    }
    if dq.len() as u64 >= limit {
        let retry = 60u64
            .saturating_sub(now.duration_since(*dq.front().unwrap()).as_secs())
            .max(1);
        return Some(
            (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": {"message": format!("rate limit {} request/menit terlampaui", limit), "type": "rate_limit_error"},
                    "retry_after": retry
                })),
            )
                .into_response(),
        );
    }
    dq.push_back(now);
    None
}

fn persist_cache_cfg(st: &AppState) {
    let (enabled, ttl, max) = {
        let c = st.cache.lock().unwrap();
        (c.enabled, c.ttl.as_secs(), c.max)
    };
    let _ = st.db.kv_set(
        "cache",
        "config",
        &json!({"enabled": enabled, "ttl_secs": ttl, "max_entries": max}).to_string(),
    );
}

async fn api_cache_get(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let c = st.cache.lock().unwrap();
    Json(json!({
        "enabled": c.enabled,
        "ttlSecs": c.ttl.as_secs(),
        "maxEntries": c.max,
        "entries": c.entries.len(),
        "hits": c.hits,
        "misses": c.misses,
    }))
    .into_response()
}

async fn api_cache_set(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    {
        let mut c = st.cache.lock().unwrap();
        if let Some(v) = b.get("enabled").and_then(|x| x.as_bool()) {
            c.enabled = v;
            if !v {
                c.entries.clear();
            }
        }
        if let Some(v) = b.get("ttl_secs").and_then(|x| x.as_u64()) {
            c.ttl = Duration::from_secs(v.clamp(1, 86_400));
        }
        if let Some(v) = b.get("max_entries").and_then(|x| x.as_u64()) {
            c.max = v.clamp(1, 10_000) as usize;
        }
        while c.entries.len() > c.max {
            c.entries.remove(0);
        }
    }
    persist_cache_cfg(&st);
    api_cache_get(State(st), headers).await
}

async fn api_cache_clear(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    {
        let mut c = st.cache.lock().unwrap();
        c.entries.clear();
        c.hits = 0;
        c.misses = 0;
    }
    let mut m = st.metrics.lock().unwrap();
    m.cache_hits = 0;
    m.cache_misses = 0;
    Json(json!({"ok": true, "entries": 0})).into_response()
}

async fn api_metrics(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let (requests, errors, ema_ms, provider_ema, cache_hits, cache_misses) = {
        let m = st.metrics.lock().unwrap();
        (
            m.requests,
            m.errors,
            m.ema_ms,
            m.provider_ema.clone(),
            m.cache_hits,
            m.cache_misses,
        )
    };
    let (enabled, ttl, max, entries) = {
        let c = st.cache.lock().unwrap();
        (c.enabled, c.ttl.as_secs(), c.max, c.entries.len())
    };
    let looks = cache_hits + cache_misses;
    let db_bytes = std::fs::metadata(&st.db.path)
        .map(|x| x.len())
        .unwrap_or(0);
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSecs": st.started.elapsed().as_secs(),
        "rssBytes": rss_bytes(),
        "dbBytes": db_bytes,
        "requests": requests,
        "errors": errors,
        "errorRatePct": if requests > 0 { (errors as f64 * 10000.0 / requests as f64).round() / 100.0 } else { 0.0 },
        "emaLatencyMs": (ema_ms * 100.0).round() / 100.0,
        "providerLatencyMs": provider_ema.iter().map(|(k, v)| (k.clone(), json!((v * 100.0).round() / 100.0))).collect::<serde_json::Map<String, Value>>(),
        "cache": {
            "enabled": enabled,
            "ttlSecs": ttl,
            "maxEntries": max,
            "entries": entries,
            "hits": cache_hits,
            "misses": cache_misses,
            "hitRatePct": if looks > 0 { (cache_hits as f64 * 10000.0 / looks as f64).round() / 100.0 } else { 0.0 },
        },
        "rpmLimits": *st.rpm_cfg.lock().unwrap(),
    }))
    .into_response()
}

async fn api_rl_get(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let limits = st.rpm_cfg.lock().unwrap().clone();
    let keys = st.db.api_keys();
    let list: Vec<Value> = keys
        .iter()
        .map(|k| {
            json!({
                "keyId": k.id,
                "name": k.name,
                "rpm": limits.get(&k.id).copied().unwrap_or(0),
            })
        })
        .collect();
    Json(json!({"limits": limits, "keys": list})).into_response()
}

async fn api_rl_set(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let key_id = b
        .get("key_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if key_id.is_empty() {
        return json_error(400, "key_id required");
    }
    let rpm = b.get("rpm").and_then(|x| x.as_u64()).unwrap_or(0);
    {
        let mut cfg = st.rpm_cfg.lock().unwrap();
        if rpm == 0 {
            cfg.remove(&key_id);
        } else {
            cfg.insert(key_id.clone(), rpm.min(100_000));
        }
        let _ = st.db.kv_set("ratelimit", "config", &json!(*cfg).to_string());
    }
    if rpm == 0 {
        st.rpm.lock().unwrap().remove(&key_id);
    }
    Json(json!({"ok": true, "keyId": key_id, "rpm": rpm})).into_response()
}

async fn api_rl_del(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(key_id): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    {
        let mut cfg = st.rpm_cfg.lock().unwrap();
        cfg.remove(&key_id);
        let _ = st.db.kv_set("ratelimit", "config", &json!(*cfg).to_string());
    }
    st.rpm.lock().unwrap().remove(&key_id);
    Json(json!({"ok": true})).into_response()
}

/// Discover model ids from the provider's upstream /models endpoint.
async fn api_provider_models(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = api_guard(&st, &headers) {
        return r;
    }
    let Some(conn) = st.db.connections().into_iter().find(|c| c.id == id) else {
        return json_error(404, "provider not found");
    };
    let Some(base) = conn.base_url() else {
        return json_error(400, "provider has no baseUrl");
    };
    let url = format!("{}/models", base.trim_end_matches('/'));
    let started = Instant::now();
    let resp = st
        .client
        .get(&url)
        .timeout(Duration::from_secs(10))
        .bearer_auth(&conn.api_key())
        .header("user-agent", "r9/1.0")
        .send()
        .await;
    match resp {
        Ok(r) => {
            let status = r.status();
            let txt = r.text().await.unwrap_or_default();
            let ms = started.elapsed().as_millis();
            if !status.is_success() {
                return json_error(502, &format!("upstream {}: {}", status.as_u16(), txt.chars().take(200).collect::<String>()));
            }
            let v: Value = serde_json::from_str(&txt).unwrap_or(json!({}));
            let mut ids: Vec<String> = v
                .get("data")
                .and_then(|d| d.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            ids.sort();
            ids.dedup();
            ids.truncate(500);
            Json(json!({"ok": true, "provider": conn.provider, "count": ids.len(), "ms": ms, "models": ids}))
                .into_response()
        }
        Err(e) => json_error(502, &format!("fetch models: {}", e)),
    }
}
