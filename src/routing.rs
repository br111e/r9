use crate::db::{ConnectionRow, Db, NodeRow, Snap};
use chrono::{DateTime, Utc};
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct Target {
    pub node: Option<NodeRow>,
    pub conn: ConnectionRow,
    pub model: String,
    pub requested: String,
}

fn combo_list(v: &Value) -> Vec<String> {
    match v {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|x| match x {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => o
                    .get("model")
                    .or_else(|| o.get("id"))
                    .and_then(|y| y.as_str())
                    .map(|s| s.to_string()),
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

pub fn in_cooldown(conn: &ConnectionRow, model: &str) -> bool {
    let key = format!("modelLock_{}", model);
    if let Some(v) = conn.data.get(&key).and_then(|x| x.as_str()) {
        if let Ok(t) = DateTime::parse_from_rfc3339(v) {
            return t.with_timezone(&Utc) > Utc::now();
        }
    }
    false
}

/// Resolve a single model against a preloaded snapshot (no extra queries).
pub fn resolve_in(snap: &Snap, model: &str) -> Option<Target> {
    let mut conns: Vec<ConnectionRow> = snap
        .conns
        .iter()
        .filter(|c| c.is_active)
        .cloned()
        .collect();
    if conns.is_empty() {
        return None;
    }
    conns.sort_by_key(|c| c.priority);
    if let Some((prefix, rest)) = model.split_once('/') {
        if let Some(n) = snap.nodes.iter().find(|n| n.prefix().as_deref() == Some(prefix)) {
            if let Some(c) = conns.iter().find(|c| c.provider == n.id).cloned() {
                return Some(Target {
                    node: Some(n.clone()),
                    conn: c,
                    model: rest.to_string(),
                    requested: model.to_string(),
                });
            }
        }
    }
    if let Some(c) = conns
        .iter()
        .find(|c| c.default_model().as_deref() == Some(model))
    {
        return Some(Target {
            node: snap.nodes.iter().find(|n| n.id == c.provider).cloned(),
            conn: c.clone(),
            model: model.to_string(),
            requested: model.to_string(),
        });
    }
    let c = conns.into_iter().next()?;
    let node = snap.nodes.iter().find(|n| n.id == c.provider).cloned();
    Some(Target {
        node,
        conn: c,
        model: model.to_string(),
        requested: model.to_string(),
    })
}

/// Expand the requested model into an ordered list of targets (combo aware).
/// One snapshot per call instead of per-candidate queries.
pub fn candidates(db: &Db, requested: &str) -> Vec<Target> {
    let alias_target: Option<String> = db
        .kv_get("models", "alias")
        .and_then(|x| serde_json::from_str::<Value>(&x).ok())
        .and_then(|v| v.get(requested).and_then(|t| t.as_str()).map(|s| s.to_string()));
    let requested: &str = alias_target.as_deref().unwrap_or(requested);
    let snap = db.snapshot();
    if let Some(c) = snap.combos.iter().find(|c| c.name == requested) {
        let mut list = combo_list(&c.models);
        if c.kind == "round-robin" && !list.is_empty() {
            let key = format!("rr:{}", c.name);
            let n: usize = db
                .kv_get("combo", &key)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let shift = n % list.len();
            list.rotate_left(shift);
            db.kv_set("combo", &key, &((n + 1) % list.len()).to_string());
        }
        return list.iter().filter_map(|m| resolve_in(&snap, m)).collect();
    }
    resolve_in(&snap, requested).into_iter().collect()
}

pub fn upstream_url(t: &Target, path: &str) -> Option<String> {
    let base = t
        .conn
        .base_url()
        .or_else(|| t.node.as_ref().and_then(|n| n.base_url()))?;
    Some(format!("{}{}", base.trim_end_matches('/'), path))
}
