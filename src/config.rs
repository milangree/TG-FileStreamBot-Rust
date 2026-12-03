use anyhow::{Context, Result, bail};
use std::{collections::HashSet, env, net::SocketAddr, path::PathBuf, time::Duration};

#[derive(Clone, Debug)]
pub struct Config {
    pub api_id: i32,
    pub api_hash: String,
    pub bot_token: String,
    pub log_channel: i64,
    pub log_channel_username: Option<String>,
    pub bind: SocketAddr,
    pub public_url: String,
    pub hash_length: usize,
    pub session_path: PathBuf,
    pub index_path: PathBuf,
    pub admin_settings_path: PathBuf,
    pub auth_settings_path: PathBuf,
    pub allowed_users: HashSet<i64>,
    pub admin_ids: HashSet<i64>,
    pub stream_concurrency: usize,
    pub stream_timeout: Duration,
    pub stream_max_retries: usize,
    pub stream_chunk_size_bytes: usize,
    pub download_bot_tokens: Vec<String>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        dotenvy::dotenv().ok();
        let api_id = required("API_ID")?.parse().context("API_ID 必须是整数")?;
        let api_hash = required("API_HASH")?;
        let bot_token = required("BOT_TOKEN")?;
        let log_channel = required("LOG_CHANNEL")?
            .parse()
            .context("LOG_CHANNEL 必须是 Bot API 聊天 ID")?;
        let log_channel_username = match value("LOG_CHANNEL_USERNAME", "").trim() {
            "" => None,
            username => Some(username.trim_start_matches('@').to_owned()),
        };
        let host = value("HOST", "0.0.0.0");
        let port: u16 = value("PORT", "8080")
            .parse()
            .context("PORT 必须是有效的 TCP 端口")?;
        let bind = format!("{host}:{port}")
            .parse()
            .context("HOST/PORT 必须组成有效的套接字地址")?;
        let public_url = value("PUBLIC_URL", &format!("http://localhost:{port}"))
            .trim_end_matches('/')
            .to_owned();
        let hash_length: usize = value("HASH_LENGTH", "6")
            .parse()
            .context("HASH_LENGTH 必须是整数")?;
        if !(1..=32).contains(&hash_length) {
            bail!("HASH_LENGTH 必须介于 1 和 32 之间");
        }
        let session_path = PathBuf::from(value("SESSION_FILE", "data/bot.session"));
        let index_path = PathBuf::from(value("INDEX_FILE", "data/files.json"));
        let admin_settings_path =
            PathBuf::from(value("ADMIN_SETTINGS_FILE", "data/admin-settings.json"));
        let auth_settings_path = PathBuf::from(value("AUTH_SETTINGS_FILE", "data/auth.json"));
        let allowed_users = parse_ids("ALLOWED_USERS")?;
        let admin_ids = parse_ids("ADMIN_IDS")?;
        let stream_concurrency = value("STREAM_CONCURRENCY", "4")
            .parse()
            .context("STREAM_CONCURRENCY 必须是整数")?;
        let stream_timeout = Duration::from_secs(
            value("STREAM_TIMEOUT_SEC", "30")
                .parse()
                .context("STREAM_TIMEOUT_SEC 必须是整数")?,
        );
        let stream_max_retries = value("STREAM_MAX_RETRIES", "3")
            .parse()
            .context("STREAM_MAX_RETRIES 必须是整数")?;
        let stream_chunk_size_bytes = value("STREAM_CHUNK_SIZE_BYTES", "524288")
            .parse()
            .context("STREAM_CHUNK_SIZE_BYTES 必须是整数")?;
        if !(4096..=524288).contains(&stream_chunk_size_bytes)
            || stream_chunk_size_bytes % 4096 != 0
        {
            bail!("STREAM_CHUNK_SIZE_BYTES 必须介于 4096 和 524288 字节之间，且为 4096 的整数倍");
        }
        let download_bot_tokens = value("DOWNLOAD_BOT_TOKENS", "")
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty() && *token != bot_token)
            .fold(Vec::new(), |mut tokens, token| {
                if !tokens.iter().any(|existing| existing == token) {
                    tokens.push(token.to_owned());
                }
                tokens
            });
        Ok(Self {
            api_id,
            api_hash,
            bot_token,
            log_channel,
            log_channel_username,
            bind,
            public_url,
            hash_length,
            session_path,
            index_path,
            admin_settings_path,
            auth_settings_path,
            allowed_users,
            admin_ids,
            stream_concurrency,
            stream_timeout,
            stream_max_retries,
            stream_chunk_size_bytes,
            download_bot_tokens,
        })
    }
}

fn parse_ids(name: &str) -> Result<HashSet<i64>> {
    value(name, "")
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| {
            id.parse::<i64>().with_context(|| {
                format!("{name} 中的条目 {id:?} 必须是数字形式的 Telegram 用户 ID")
            })
        })
        .collect()
}

fn required(name: &str) -> Result<String> {
    env::var(name).with_context(|| format!("缺少必需的环境变量 {name}"))
}

fn value(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_owned())
}

impl Config {
    pub fn public_url_is_loopback(&self) -> bool {
        let authority = self
            .public_url
            .split("://")
            .nth(1)
            .unwrap_or(&self.public_url);
        let host = authority.split(['/', ':']).next().unwrap_or_default();
        matches!(
            host.to_ascii_lowercase().as_str(),
            "localhost" | "127.0.0.1" | "0.0.0.0"
        )
    }
}
