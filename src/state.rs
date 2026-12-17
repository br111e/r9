use crate::db::Db;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Session {
    pub created: Instant,
    pub pw_tag: String,
}

#[derive(Default, Clone)]
pub struct LoginState {
    pub fails: u32,
    pub locked_until: Option<Instant>,
}

pub struct CacheEntry {
    pub key: String,
    pub at: Instant,
    pub value: serde_json::Value,
}

pub struct RespCache {
    pub enabled: bool,
    pub ttl: Duration,
    pub max: usize,
    pub entries: Vec<CacheEntry>,
    pub hits: u64,
    pub misses: u64,
}

#[derive(Default)]
pub struct Metrics {
    pub requests: u64,
    pub errors: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub ema_ms: f64,
    pub provider_ema: HashMap<String, f64>,
}

pub struct AppState {
    pub db: Db,
    pub data_dir: PathBuf,
    pub client: reqwest::Client,
    pub started: Instant,
    pub host: String,
    pub port: u16,
    pub sessions: Mutex<HashMap<String, Session>>,
    pub login: Mutex<HashMap<String, LoginState>>,
    pub cache: Mutex<RespCache>,
    pub metrics: Mutex<Metrics>,
    pub rpm: Mutex<HashMap<String, VecDeque<Instant>>>,
    pub rpm_cfg: Mutex<HashMap<String, u64>>,
}

impl AppState {
    pub fn new(db: Db, data_dir: PathBuf, host: String, port: u16) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(64)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .expect("http client");

        // cache config from kv (fallback env)
        let ccfg: serde_json::Value = db
            .kv_get("cache", "config")
            .and_then(|x| serde_json::from_str(&x).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let enabled = ccfg
            .get("enabled")
            .and_then(|x| x.as_bool())
            .unwrap_or_else(|| std::env::var("R9_CACHE").ok().as_deref() == Some("1"));
        let ttl_secs = ccfg
            .get("ttl_secs")
            .and_then(|x| x.as_u64())
            .or_else(|| std::env::var("R9_CACHE_TTL_SECS").ok().and_then(|v| v.parse().ok()))
            .unwrap_or(60)
            .clamp(1, 86_400);
        let max = ccfg
            .get("max_entries")
            .and_then(|x| x.as_u64())
            .or_else(|| std::env::var("R9_CACHE_MAX").ok().and_then(|v| v.parse().ok()))
            .unwrap_or(256)
            .clamp(1, 10_000) as usize;

        // per-key RPM limits from kv
        let mut rpm_cfg: HashMap<String, u64> = HashMap::new();
        if let Some(m) = db
            .kv_get("ratelimit", "config")
            .and_then(|x| serde_json::from_str::<serde_json::Value>(&x).ok())
            .and_then(|v| v.as_object().cloned())
        {
            for (k, v) in m {
                if let Some(n) = v.as_u64() {
                    if n > 0 {
                        rpm_cfg.insert(k, n);
                    }
                }
            }
        }

        AppState {
            db,
            data_dir,
            client,
            started: Instant::now(),
            host,
            port,
            sessions: Mutex::new(HashMap::new()),
            login: Mutex::new(HashMap::new()),
            cache: Mutex::new(RespCache {
                enabled,
                ttl: Duration::from_secs(ttl_secs),
                max,
                entries: Vec::new(),
                hits: 0,
                misses: 0,
            }),
            metrics: Mutex::new(Metrics::default()),
            rpm: Mutex::new(HashMap::new()),
            rpm_cfg: Mutex::new(rpm_cfg),
        }
    }

    /// LRU + TTL response cache lookup.
    pub fn cache_get(&self, key: &str) -> Option<serde_json::Value> {
        let mut c = self.cache.lock().unwrap();
        let now = Instant::now();
        let ttl = c.ttl;
        c.entries.retain(|e| now.duration_since(e.at) < ttl);
        if let Some(pos) = c.entries.iter().position(|e| e.key == key) {
            let e = c.entries.remove(pos);
            let v = e.value.clone();
            c.entries.push(e);
            c.hits += 1;
            let mut m = self.metrics.lock().unwrap();
            m.cache_hits += 1;
            return Some(v);
        }
        c.misses += 1;
        let mut m = self.metrics.lock().unwrap();
        m.cache_misses += 1;
        None
    }

    pub fn cache_put(&self, key: String, value: serde_json::Value) {
        let mut c = self.cache.lock().unwrap();
        if !c.enabled {
            return;
        }
        if let Some(pos) = c.entries.iter().position(|e| e.key == key) {
            c.entries.remove(pos);
        }
        c.entries.push(CacheEntry {
            key,
            at: Instant::now(),
            value,
        });
        while c.entries.len() > c.max {
            c.entries.remove(0);
        }
    }

    pub fn metric_req(&self) {
        self.metrics.lock().unwrap().requests += 1;
    }

    pub fn metric_latency(&self, provider: &str, ms: f64, ok: bool) {
        let mut m = self.metrics.lock().unwrap();
        m.ema_ms = m.ema_ms * 0.9 + ms * 0.1;
        if let Some(v) = m.provider_ema.get_mut(provider) {
            *v = *v * 0.9 + ms * 0.1;
        } else {
            m.provider_ema.insert(provider.to_string(), ms);
        }
        if !ok {
            m.errors += 1;
        }
    }
}

/// Resident set size from /proc/self/statm (pages * page size).
pub fn rss_bytes() -> u64 {
    let txt = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = txt
        .split_whitespace()
        .nth(1)
        .and_then(|x| x.parse().ok())
        .unwrap_or(0);
    pages * 4096
}
