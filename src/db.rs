use anyhow::Result;
use chrono::Local;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub struct Db {
    conn: Mutex<Connection>,
    pub path: PathBuf,
    snap: Mutex<Option<(std::time::Instant, std::sync::Arc<Snap>)>>,
    usage_cache: Mutex<Option<(std::time::Instant, i64, Value)>>,
}

pub struct Snap {
    pub conns: Vec<ConnectionRow>,
    pub nodes: Vec<NodeRow>,
    pub keys: Vec<ApiKeyRow>,
    pub combos: Vec<ComboRow>,
    pub password: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ConnectionRow {
    pub id: String,
    pub provider: String,
    pub auth_type: String,
    pub name: Option<String>,
    pub priority: i64,
    pub is_active: bool,
    pub data: Value,
}

impl ConnectionRow {
    pub fn api_key(&self) -> String {
        self.data
            .get("apiKey")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    }
    pub fn default_model(&self) -> Option<String> {
        self.data
            .get("defaultModel")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }
    pub fn base_url(&self) -> Option<String> {
        self.data
            .get("providerSpecificData")
            .and_then(|v| v.get("baseUrl"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }
}

#[derive(Clone, Debug)]
pub struct NodeRow {
    pub id: String,
    pub typ: String,
    pub name: String,
    pub data: Value,
}

impl NodeRow {
    pub fn prefix(&self) -> Option<String> {
        self.data
            .get("prefix")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }
    pub fn base_url(&self) -> Option<String> {
        self.data
            .get("baseUrl")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }
}

#[derive(Clone, Debug)]
pub struct ApiKeyRow {
    pub id: String,
    pub key: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct ComboRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub models: Value,
}

impl Db {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let dir = data_dir.join("db");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("data.sqlite");
        let conn = Connection::open(&path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-20000;
             PRAGMA mmap_size=268435456;
             PRAGMA wal_autocheckpoint=512;",
        )?;
        let db = Db {
            conn: Mutex::new(conn),
            path,
            snap: Mutex::new(None),
            usage_cache: Mutex::new(None),
        };
        db.ensure_schema()?;
        Ok(db)
    }

    fn ensure_schema(&self) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY CHECK (id = 1), data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS providerConnections (
                id TEXT PRIMARY KEY, provider TEXT NOT NULL, authType TEXT NOT NULL, name TEXT,
                email TEXT, priority INTEGER, isActive INTEGER DEFAULT 1, data TEXT NOT NULL,
                createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS providerNodes (
                id TEXT PRIMARY KEY, type TEXT, name TEXT, data TEXT NOT NULL,
                createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS proxyPools (
                id TEXT PRIMARY KEY, isActive INTEGER DEFAULT 1, testStatus TEXT, data TEXT NOT NULL,
                createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS apiKeys (
                id TEXT PRIMARY KEY, key TEXT UNIQUE NOT NULL, name TEXT, machineId TEXT,
                isActive INTEGER DEFAULT 1, createdAt TEXT NOT NULL,
                accessRestricted INTEGER DEFAULT 0, accessAllow TEXT
            );
            CREATE TABLE IF NOT EXISTS combos (
                id TEXT PRIMARY KEY, name TEXT UNIQUE NOT NULL, kind TEXT, models TEXT NOT NULL,
                createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS kv (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key));
            CREATE TABLE IF NOT EXISTS usageHistory (
                id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp TEXT NOT NULL, provider TEXT,
                model TEXT, connectionId TEXT, apiKey TEXT, endpoint TEXT,
                promptTokens INTEGER DEFAULT 0, completionTokens INTEGER DEFAULT 0,
                cost REAL DEFAULT 0, status TEXT, tokens TEXT, meta TEXT
            );
            CREATE TABLE IF NOT EXISTS usageDaily (dateKey TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS requestDetails (id TEXT PRIMARY KEY, timestamp TEXT NOT NULL, provider TEXT, model TEXT, connectionId TEXT, status TEXT, data TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS idx_usage_ts ON usageHistory(timestamp);
            CREATE INDEX IF NOT EXISTS idx_usage_model ON usageHistory(model);
            CREATE INDEX IF NOT EXISTS idx_usage_provider ON usageHistory(provider);
            "#,
        )?;
        Ok(())
    }

    fn has_table(c: &Connection, name: &str) -> bool {
        c.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
            [name],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .unwrap_or(false)
    }

    fn load_connections(&self) -> Vec<ConnectionRow> {
        let c = self.conn.lock().unwrap();
        if !Self::has_table(&c, "providerConnections") {
            return vec![];
        }
        let mut stmt = match c.prepare(
            "SELECT id, provider, authType, name, priority, isActive, data FROM providerConnections",
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt.query_map([], |r| {
            let data: String = r.get(6)?;
            Ok(ConnectionRow {
                id: r.get(0)?,
                provider: r.get(1)?,
                auth_type: r.get(2)?,
                name: r.get(3)?,
                priority: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                is_active: r.get::<_, Option<i64>>(5)?.unwrap_or(1) != 0,
                data: serde_json::from_str(&data).unwrap_or(Value::Null),
            })
        });
        rows.map(|x| x.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    fn load_nodes(&self) -> Vec<NodeRow> {
        let c = self.conn.lock().unwrap();
        if !Self::has_table(&c, "providerNodes") {
            return vec![];
        }
        let mut stmt = match c.prepare("SELECT id, type, name, data FROM providerNodes") {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt.query_map([], |r| {
            let data: String = r.get(3)?;
            Ok(NodeRow {
                id: r.get(0)?,
                typ: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                data: serde_json::from_str(&data).unwrap_or(Value::Null),
            })
        });
        rows.map(|x| x.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    fn load_keys(&self) -> Vec<ApiKeyRow> {
        let c = self.conn.lock().unwrap();
        let mut stmt = match c.prepare("SELECT id, key, name FROM apiKeys WHERE isActive != 0") {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt.query_map([], |r| {
            Ok(ApiKeyRow {
                id: r.get(0)?,
                key: r.get(1)?,
                name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            })
        });
        rows.map(|x| x.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    fn load_combos(&self) -> Vec<ComboRow> {
        let c = self.conn.lock().unwrap();
        if !Self::has_table(&c, "combos") {
            return vec![];
        }
        let mut stmt = match c.prepare("SELECT id, name, kind, models FROM combos") {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt.query_map([], |r| {
            let models: String = r.get(3)?;
            Ok(ComboRow {
                id: r.get(0)?,
                name: r.get(1)?,
                kind: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                models: serde_json::from_str(&models).unwrap_or(Value::Null),
            })
        });
        rows.map(|x| x.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    pub fn check_key(&self, key: &str) -> Option<ApiKeyRow> {
        self.api_keys().into_iter().find(|k| k.key == key)
    }

    fn load_password_hash(&self) -> Option<String> {
        let c = self.conn.lock().unwrap();
        if !Self::has_table(&c, "settings") {
            return None;
        }
        let data: Option<String> = c
            .query_row("SELECT data FROM settings WHERE id=1", [], |r| r.get(0))
            .ok();
        let v: Value = data.and_then(|s| serde_json::from_str(&s).ok())?;
        v.get("password")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }

    /// Snapshot routing metadata (conns/nodes/keys/combos/password) with a 3s TTL.
    /// Invalidated on every write, so dashboards changes apply instantly.
    pub fn snapshot(&self) -> std::sync::Arc<Snap> {
        {
            let g = self.snap.lock().unwrap();
            if let Some((at, s)) = g.as_ref() {
                if at.elapsed() < Duration::from_secs(3) {
                    return s.clone();
                }
            }
        }
        let s = std::sync::Arc::new(Snap {
            conns: self.load_connections(),
            nodes: self.load_nodes(),
            keys: self.load_keys(),
            combos: self.load_combos(),
            password: self.load_password_hash(),
        });
        *self.snap.lock().unwrap() = Some((std::time::Instant::now(), s.clone()));
        s
    }

    fn invalidate(&self) {
        *self.snap.lock().unwrap() = None;
    }

    pub fn connections(&self) -> Vec<ConnectionRow> {
        self.snapshot().conns.clone()
    }
    pub fn nodes(&self) -> Vec<NodeRow> {
        self.snapshot().nodes.clone()
    }
    pub fn api_keys(&self) -> Vec<ApiKeyRow> {
        self.snapshot().keys.clone()
    }
    pub fn keys_count(&self) -> usize {
        self.snapshot().keys.len()
    }
    /// Look up a single API key with constant-time compare (no Vec clone of all keys).
    pub fn lookup_key(&self, given: &str) -> Option<ApiKeyRow> {
        let snap = self.snapshot();
        snap.keys
            .iter()
            .find(|x| crate::routes::ct_eq(x.key.as_bytes(), given.as_bytes()))
            .cloned()
    }
    pub fn combos(&self) -> Vec<ComboRow> {
        self.snapshot().combos.clone()
    }
    pub fn password_hash(&self) -> Option<String> {
        self.snapshot().password.clone()
    }

    pub fn kv_set(&self, scope: &str, key: &str, value: &str) {
        let c = self.conn.lock().unwrap();
        let _ = c.execute(
            "INSERT INTO kv (scope, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
            rusqlite::params![scope, key, value],
        );
    }

    pub fn kv_get(&self, scope: &str, key: &str) -> Option<String> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT value FROM kv WHERE scope=?1 AND key=?2",
            rusqlite::params![scope, key],
            |r| r.get::<_, String>(0),
        )
        .ok()
    }

    pub fn record_usage(
        &self,
        provider: &str,
        model: &str,
        conn_id: &str,
        api_key: &str,
        endpoint: &str,
        prompt_tokens: i64,
        completion_tokens: i64,
        cost: f64,
        status: &str,
    ) {
        let c = self.conn.lock().unwrap();
        let _ = c.execute(
            "INSERT INTO usageHistory (timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                Local::now().to_rfc3339(),
                provider,
                model,
                conn_id,
                api_key,
                endpoint,
                prompt_tokens,
                completion_tokens,
                cost,
                status,
            ],
        );
        drop(c);
        *self.usage_cache.lock().unwrap() = None;
    }

    pub fn usage_summary(&self, days: i64) -> Value {
        {
            let g = self.usage_cache.lock().unwrap();
            if let Some((at, d, v)) = g.as_ref() {
                if *d == days && at.elapsed() < Duration::from_secs(2) {
                    return v.clone();
                }
            }
        }
        let c = self.conn.lock().unwrap();
        let mut out = json!({
            "days": [], "total": {"requests": 0, "promptTokens": 0, "completionTokens": 0},
            "byModel": []
        });
        // note: total key is "totals" (kept for dashboard compat)
        out["totals"] = json!({"requests": 0, "promptTokens": 0, "completionTokens": 0});
        let mut stmt = match c.prepare(
            "SELECT substr(timestamp, 1, 10) AS d, count(*), sum(promptTokens), sum(completionTokens), coalesce(sum(cost),0)
             FROM usageHistory GROUP BY d ORDER BY d DESC LIMIT ?1",
        ) {
            Ok(s) => s,
            Err(_) => return out,
        };
        let rows = stmt.query_map([days], |r| {
            Ok(json!({
                "date": r.get::<_, String>(0)?,
                "requests": r.get::<_, i64>(1)?,
                "promptTokens": r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                "completionTokens": r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                "cost": r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
            }))
        });
        let list: Vec<Value> = rows.map(|x| x.filter_map(|r| r.ok()).collect()).unwrap_or_default();
        let mut reqs = 0;
        let mut pt = 0;
        let mut ct = 0;
        let mut cost = 0.0f64;
        for d in &list {
            reqs += d["requests"].as_i64().unwrap_or(0);
            pt += d["promptTokens"].as_i64().unwrap_or(0);
            ct += d["completionTokens"].as_i64().unwrap_or(0);
            cost += d["cost"].as_f64().unwrap_or(0.0);
        }
        out["days"] = json!(list);
        out["totals"] = json!({"requests": reqs, "promptTokens": pt, "completionTokens": ct, "cost": cost});

        if let Ok(mut s2) = c.prepare(
            "SELECT model, count(*), sum(promptTokens), sum(completionTokens)
             FROM usageHistory GROUP BY model ORDER BY 2 DESC LIMIT 15",
        ) {
            let rows2 = s2.query_map([], |r| {
                Ok(json!({
                    "model": r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    "requests": r.get::<_, i64>(1)?,
                    "promptTokens": r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    "completionTokens": r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                }))
            });
            out["byModel"] =
                json!(rows2.map(|x| x.filter_map(|r| r.ok()).collect::<Vec<_>>()).unwrap_or_default());
        }
        *self.usage_cache.lock().unwrap() = Some((std::time::Instant::now(), days, out.clone()));
        out
    }

    pub fn logs(&self, limit: i64) -> Vec<Value> {
        let c = self.conn.lock().unwrap();
        let mut stmt = match c.prepare(
            "SELECT timestamp, provider, model, status, promptTokens, completionTokens, endpoint
             FROM usageHistory ORDER BY id DESC LIMIT ?1",
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt.query_map([limit], |r| {
            Ok(json!({
                "timestamp": r.get::<_, String>(0)?,
                "provider": r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                "model": r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                "status": r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                "promptTokens": r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                "completionTokens": r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                "endpoint": r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            }))
        });
        rows.map(|x| x.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    pub fn create_key(&self, name: &str) -> Value {
        let id = uuid::Uuid::new_v4().to_string();
        let key = format!("r9-{}", uuid::Uuid::new_v4().simple());
        let c = self.conn.lock().unwrap();
        let _ = c.execute(
            "INSERT INTO apiKeys (id, key, name, machineId, isActive, createdAt, accessRestricted, accessAllow)
             VALUES (?1, ?2, ?3, '', 1, ?4, 0, '[]')",
            rusqlite::params![id, key, name, Local::now().to_rfc3339()],
        );
        drop(c);
        self.invalidate();
        json!({"id": id, "name": name, "key": key})
    }

    pub fn delete_key(&self, id: &str) {
        let c = self.conn.lock().unwrap();
        let _ = c.execute("DELETE FROM apiKeys WHERE id = ?1", [id]);
        drop(c);
        self.invalidate();
    }

    pub fn add_combo(&self, name: &str, kind: &str, models: &Value) -> Value {
        let id = uuid::Uuid::new_v4().to_string();
        let now = Local::now().to_rfc3339();
        let c = self.conn.lock().unwrap();
        let _ = c.execute(
            "INSERT INTO combos (id, name, kind, models, createdAt, updatedAt) VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(name) DO UPDATE SET kind = excluded.kind, models = excluded.models, updatedAt = excluded.updatedAt",
            rusqlite::params![id, name, kind, models.to_string(), now],
        );
        drop(c);
        self.invalidate();
        json!({"id": id, "name": name, "kind": kind, "models": models})
    }

    pub fn delete_combo(&self, name: &str) {
        let c = self.conn.lock().unwrap();
        let _ = c.execute("DELETE FROM combos WHERE name = ?1 OR id = ?1", [name]);
        drop(c);
        self.invalidate();
    }

    pub fn add_provider(
        &self,
        name: &str,
        prefix: &str,
        base_url: &str,
        model: &str,
        api_key: &str,
    ) -> Value {
        let now = Local::now().to_rfc3339();
        let node_id = format!("openai-compatible-chat-{}", uuid::Uuid::new_v4().simple());
        let conn_id = uuid::Uuid::new_v4().to_string();
        let node = json!({"prefix": prefix, "apiType": "chat", "baseUrl": base_url});
        let conn = json!({
            "defaultModel": model,
            "apiKey": api_key,
            "providerSpecificData": {
                "prefix": prefix, "apiType": "chat", "baseUrl": base_url, "nodeName": name
            }
        });
        let c = self.conn.lock().unwrap();
        let _ = c.execute(
            "INSERT INTO providerNodes (id, type, name, data, createdAt, updatedAt) VALUES (?1, 'openai-compatible', ?2, ?3, ?4, ?4)",
            rusqlite::params![node_id, name, node.to_string(), now],
        );
        let _ = c.execute(
            "INSERT INTO providerConnections (id, provider, authType, name, priority, isActive, data, createdAt, updatedAt)
             VALUES (?1, ?2, 'apikey', ?3, 0, 1, ?4, ?5, ?5)",
            rusqlite::params![conn_id, node_id, name, conn.to_string(), now],
        );
        drop(c);
        self.invalidate();
        json!({"id": conn_id, "nodeId": node_id, "name": name})
    }

    pub fn delete_provider(&self, id: &str) {
        let c = self.conn.lock().unwrap();
        let prov: Option<String> = c
            .query_row("SELECT provider FROM providerConnections WHERE id=?1", [id], |r| r.get(0))
            .ok();
        let _ = c.execute("DELETE FROM providerConnections WHERE id=?1", [id]);
        if let Some(p) = prov {
            let _ = c.execute("DELETE FROM providerNodes WHERE id=?1", [p]);
        }
        drop(c);
        self.invalidate();
    }

    pub fn set_model_lock(&self, conn_id: &str, model: &str, seconds: i64) {
        let until = Local::now() + chrono::Duration::seconds(seconds);
        let c = self.conn.lock().unwrap();
        let data: Option<String> = c
            .query_row("SELECT data FROM providerConnections WHERE id=?1", [conn_id], |r| r.get(0))
            .ok();
        if let Some(d) = data {
            let mut v: Value = serde_json::from_str(&d).unwrap_or(json!({}));
            if let Some(o) = v.as_object_mut() {
                o.insert(format!("modelLock_{}", model), json!(until.to_rfc3339()));
            }
            let _ = c.execute(
                "UPDATE providerConnections SET data=?1, updatedAt=?2 WHERE id=?3",
                rusqlite::params![v.to_string(), Local::now().to_rfc3339(), conn_id],
            );
        }
        drop(c);
        self.invalidate();
    }

    // ---------------- pro: quota / pricing / analytics / settings ----------------

    pub fn set_password_hash(&self, hash: &str) {
        if !Self::has_table(&self.conn.lock().unwrap(), "settings") {
            return;
        }
        let c = self.conn.lock().unwrap();
        let cur: Option<String> = c
            .query_row("SELECT data FROM settings WHERE id=1", [], |r| r.get(0))
            .ok();
        let mut v: Value = cur
            .and_then(|x| serde_json::from_str(&x).ok())
            .unwrap_or_else(|| json!({}));
        if !v.is_object() {
            v = json!({});
        }
        v["password"] = json!(hash);
        v["authMode"] = json!("password");
        let _ = c.execute(
            "INSERT OR REPLACE INTO settings (id, data) VALUES (1, ?1)",
            rusqlite::params![v.to_string()],
        );
        drop(c);
        self.invalidate();
    }

    pub fn raw_settings(&self) -> Value {
        let c = self.conn.lock().unwrap();
        if !Self::has_table(&c, "settings") {
            return json!({});
        }
        c.query_row("SELECT data FROM settings WHERE id=1", [], |r| r.get::<_, String>(0))
            .ok()
            .and_then(|x| serde_json::from_str(&x).ok())
            .unwrap_or_else(|| json!({}))
    }

    pub fn db_info(&self) -> Value {
        let size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let wal = std::fs::metadata(format!("{}-wal", self.path.display()))
            .map(|m| m.len())
            .unwrap_or(0);
        let c = self.conn.lock().unwrap();
        let mut tables = vec![];
        for t in [
            "providerConnections",
            "providerNodes",
            "apiKeys",
            "combos",
            "kv",
            "usageHistory",
            "usageDaily",
            "requestDetails",
            "settings",
            "proxyPools",
        ] {
            let n: i64 = c
                .query_row(&format!("SELECT count(*) FROM {}", t), [], |r| r.get(0))
                .unwrap_or(0);
            tables.push(json!({"table": t, "rows": n}));
        }
        json!({
            "path": self.path.display().to_string(),
            "sizeBytes": size,
            "walBytes": wal,
            "tables": tables
        })
    }

    /// (requests, tokens, cost) for one api key id since a timestamp prefix.
    pub fn usage_since(&self, api_key_id: &str, since: &str) -> (i64, i64, f64) {
        let c = self.conn.lock().unwrap();
        c.query_row(
            "SELECT count(*), coalesce(sum(promptTokens+completionTokens),0), coalesce(sum(cost),0)
             FROM usageHistory WHERE apiKey=?1 AND timestamp>=?2",
            rusqlite::params![api_key_id, since],
            |r| {
                Ok((
                    r.get::<_, i64>(0).unwrap_or(0),
                    r.get::<_, i64>(1).unwrap_or(0),
                    r.get::<_, f64>(2).unwrap_or(0.0),
                ))
            },
        )
        .unwrap_or((0, 0, 0.0))
    }

    /// Price in USD for a call, from kv pricing table (per 1M tokens).
    pub fn price(&self, model: &str, pt: i64, ct: i64) -> f64 {
        let table: Value = self
            .kv_get("pricing", "table")
            .and_then(|x| serde_json::from_str(&x).ok())
            .unwrap_or_else(|| json!({}));
        let p = table
            .get("models")
            .and_then(|m| m.get(model))
            .or_else(|| table.get("default"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let inp = p.get("input").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let outp = p.get("output").and_then(|x| x.as_f64()).unwrap_or(0.0);
        ((pt as f64) * inp + (ct as f64) * outp) / 1_000_000.0
    }

    fn sum_row(c: &rusqlite::Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> (i64, i64, i64, f64) {
        c.query_row(sql, p, |r| {
            Ok((
                r.get::<_, i64>(0).unwrap_or(0),
                r.get::<_, i64>(1).unwrap_or(0),
                r.get::<_, i64>(2).unwrap_or(0),
                r.get::<_, f64>(3).unwrap_or(0.0),
            ))
        })
        .unwrap_or((0, 0, 0, 0.0))
    }

    fn agg_list(
        c: &rusqlite::Connection,
        col: &str,
        limit: i64,
    ) -> Vec<Value> {
        let sql = format!(
            "SELECT coalesce({col},''), count(*), coalesce(sum(promptTokens),0), coalesce(sum(completionTokens),0), coalesce(sum(cost),0)
             FROM usageHistory GROUP BY {col} ORDER BY count(*) DESC LIMIT ?1",
            col = col
        );
        let mut out = vec![];
        if let Ok(mut st) = c.prepare(&sql) {
            if let Ok(rows) = st.query_map([limit], |r| {
                Ok(json!({
                    "name": r.get::<_, String>(0)?,
                    "requests": r.get::<_, i64>(1)?,
                    "promptTokens": r.get::<_, i64>(2)?,
                    "completionTokens": r.get::<_, i64>(3)?,
                    "cost": r.get::<_, f64>(4)?,
                }))
            }) {
                for row in rows.flatten() {
                    out.push(row);
                }
            }
        }
        out
    }

    pub fn usage_analytics(&self) -> Value {
        let c = self.conn.lock().unwrap();
        let day = Local::now().format("%Y-%m-%dT00:00:00").to_string();
        let month = Local::now().format("%Y-%m-01T00:00:00").to_string();
        let base = "SELECT count(*), coalesce(sum(promptTokens),0), coalesce(sum(completionTokens),0), coalesce(sum(cost),0) FROM usageHistory";
        let tot = Self::sum_row(&c, base, &[]);
        let td = Self::sum_row(&c, &format!("{} WHERE timestamp>=?1", base), &[&day]);
        let mo = Self::sum_row(&c, &format!("{} WHERE timestamp>=?1", base), &[&month]);
        let errors: i64 = c
            .query_row(
                "SELECT count(*) FROM usageHistory WHERE status NOT IN ('200','stream 200')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let fmt = |t: (i64, i64, i64, f64)| {
            json!({"requests": t.0, "promptTokens": t.1, "completionTokens": t.2,
                   "tokens": t.1 + t.2, "cost": (t.3 * 1e6).round() / 1e6})
        };
        let tot_j = fmt(tot);
        let rate = if tot.0 > 0 {
            ((errors as f64) / (tot.0 as f64) * 10000.0).round() / 100.0
        } else {
            0.0
        };
        json!({
            "totals": tot_j,
            "today": fmt(td),
            "month": fmt(mo),
            "errors": errors,
            "errorRatePct": rate,
            "byProvider": Self::agg_list(&c, "provider", 50),
            "byModel": Self::agg_list(&c, "model", 50),
            "byEndpoint": Self::agg_list(&c, "endpoint", 50),
            "byKey": Self::agg_list(&c, "apiKey", 50),
            "byStatus": Self::agg_list(&c, "status", 20)
        })
    }

    pub fn usage_history(&self, limit: i64, offset: i64) -> Vec<Value> {
        let c = self.conn.lock().unwrap();
        let mut out = vec![];
        if let Ok(mut st) = c.prepare(
            "SELECT timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status
             FROM usageHistory ORDER BY id DESC LIMIT ?1 OFFSET ?2",
        ) {
            if let Ok(rows) = st.query_map(rusqlite::params![limit, offset], |r| {
                Ok(json!({
                    "timestamp": r.get::<_, String>(0)?,
                    "provider": r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    "model": r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    "connectionId": r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    "apiKey": r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    "endpoint": r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    "promptTokens": r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                    "completionTokens": r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                    "cost": r.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
                    "status": r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                }))
            }) {
                for row in rows.flatten() {
                    out.push(row);
                }
            }
        }
        out
    }

    pub fn request_details(&self, limit: i64) -> Vec<Value> {
        let c = self.conn.lock().unwrap();
        let mut out = vec![];
        if !Self::has_table(&c, "requestDetails") {
            return out;
        }
        if let Ok(mut st) = c.prepare("SELECT * FROM requestDetails ORDER BY rowid DESC LIMIT ?1") {
            let names: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
            if let Ok(rows) = st.query_map([limit], |r| {
                let mut o = serde_json::Map::new();
                for (i, n) in names.iter().enumerate() {
                    let v: Value = match r.get_ref(i) {
                        Ok(rusqlite::types::ValueRef::Null) => Value::Null,
                        Ok(rusqlite::types::ValueRef::Integer(x)) => json!(x),
                        Ok(rusqlite::types::ValueRef::Real(x)) => json!(x),
                        Ok(rusqlite::types::ValueRef::Text(t)) => {
                            json!(String::from_utf8_lossy(t).to_string())
                        }
                        Ok(rusqlite::types::ValueRef::Blob(b)) => json!(format!("<blob {} bytes>", b.len())),
                        Err(_) => Value::Null,
                    };
                    o.insert(n.clone(), v);
                }
                Ok(Value::Object(o))
            }) {
                for row in rows.flatten() {
                    out.push(row);
                }
            }
        }
        out
    }

    pub fn add_node(&self, typ: &str, name: &str, prefix: &str, base_url: &str) -> Value {
        let id = format!("node-{}", uuid::Uuid::new_v4().simple());
        let c = self.conn.lock().unwrap();
        if !Self::has_table(&c, "providerNodes") {
            return json!({"error": "providerNodes table missing"});
        }
        let data = json!({"prefix": prefix, "baseUrl": base_url, "apiType": "chat"});
        let now = Local::now().to_rfc3339();
        let _ = c.execute(
            "INSERT INTO providerNodes (id, type, name, data, createdAt, updatedAt) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            rusqlite::params![id, typ, name, data.to_string(), now],
        );
        drop(c);
        self.invalidate();
        json!({"id": id, "type": typ, "name": name, "prefix": prefix, "baseUrl": base_url})
    }

    pub fn delete_node(&self, id: &str) -> bool {
        let c = self.conn.lock().unwrap();
        let n = c
            .execute("DELETE FROM providerNodes WHERE id=?1", rusqlite::params![id])
            .unwrap_or(0);
        drop(c);
        self.invalidate();
        n > 0
    }
}
