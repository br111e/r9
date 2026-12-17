use crate::db::Db;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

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

pub struct AppState {
    pub db: Db,
    pub data_dir: PathBuf,
    pub client: reqwest::Client,
    pub started: Instant,
    pub host: String,
    pub port: u16,
    pub sessions: Mutex<HashMap<String, Session>>,
    pub login: Mutex<HashMap<String, LoginState>>,
}

impl AppState {
    pub fn new(db: Db, data_dir: PathBuf, host: String, port: u16) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .pool_max_idle_per_host(64)
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .tcp_nodelay(true)
            .tcp_keepalive(std::time::Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .expect("http client");
        AppState {
            db,
            data_dir,
            client,
            started: Instant::now(),
            host,
            port,
            sessions: Mutex::new(HashMap::new()),
            login: Mutex::new(HashMap::new()),
        }
    }
}
