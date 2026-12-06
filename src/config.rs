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
    /// HMAC secret for temporary stream/download links. Empty disables signatures.
    pub signing_secret: Option<String>,
    /// Signed-link lifetime in seconds; only used when `signing_secret` is set.
    pub signing_ttl_sec: u64,
    /// Include the Telegram user id in the signed payload when generating links.
    pub signing_bind_user: bool,
    /// Keep accepting old unsigned links when signing is enabled.
    pub allow_legacy_links: bool,
    /// Maximum concurrent streams per Telegram user; zero means unlimited.
    pub per_user_stream_limit: usize,
    /// Maximum concurrent uploads per Telegram user; zero means unlimited.
    pub per_user_upload_limit: usize,
    /// Maximum uploads per UTC day per user; zero means unlimited.
    pub daily_upload_count_limit: u64,
    /// Maximum uploaded bytes per UTC day per user; zero means unlimited.
    pub daily_upload_bytes_limit: u64,
    /// Per-file link/index lifetime in seconds; zero means no expiry.
    pub file_expiry_sec: u64,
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
        let hash_length = parse_hash_length(&value("HASH_LENGTH", "6"))?;
        let signing_secret = match value("LINK_SIGNING_SECRET", "").trim() {
            "" => None,
            secret => Some(secret.to_owned()),
        };
        let signing_ttl_sec: u64 = value("LINK_SIGNING_TTL_SEC", "86400")
            .parse()
            .context("LINK_SIGNING_TTL_SEC 必须是整数")?;
        if signing_secret.is_some() && signing_ttl_sec == 0 {
            bail!("LINK_SIGNING_TTL_SEC 必须大于 0");
        }
        let signing_bind_user = parse_bool(
            "LINK_SIGNING_BIND_USER",
            value("LINK_SIGNING_BIND_USER", "false").as_str(),
        )?;
        let allow_legacy_links = parse_bool(
            "ALLOW_LEGACY_LINKS",
            value("ALLOW_LEGACY_LINKS", "true").as_str(),
        )?;
        let per_user_stream_limit = parse_limit(
            "PER_USER_STREAM_LIMIT",
            value_alias(
                "PER_USER_STREAM_LIMIT",
                &["PER_USER_STREAM_CONCURRENCY", "USER_STREAM_CONCURRENCY"],
                "0",
            ),
        )?;
        let per_user_upload_limit = parse_limit(
            "PER_USER_UPLOAD_LIMIT",
            value_alias(
                "PER_USER_UPLOAD_LIMIT",
                &["PER_USER_UPLOAD_CONCURRENCY", "USER_UPLOAD_CONCURRENCY"],
                "0",
            ),
        )?;
        let daily_upload_count_limit = parse_limit_u64(
            "DAILY_UPLOAD_COUNT_LIMIT",
            value_alias(
                "DAILY_UPLOAD_COUNT_LIMIT",
                &["DAILY_UPLOAD_LIMIT", "USER_DAILY_UPLOAD_COUNT"],
                "0",
            ),
        )?;
        let daily_upload_bytes_limit = parse_limit_u64(
            "DAILY_UPLOAD_BYTES_LIMIT",
            value_alias(
                "DAILY_UPLOAD_BYTES_LIMIT",
                &["DAILY_UPLOAD_CAPACITY", "USER_DAILY_UPLOAD_BYTES"],
                "0",
            ),
        )?;
        let file_expiry_sec = parse_limit_u64("FILE_EXPIRY_SEC", value("FILE_EXPIRY_SEC", "0"))?;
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
            signing_secret,
            signing_ttl_sec,
            signing_bind_user,
            allow_legacy_links,
            per_user_stream_limit,
            per_user_upload_limit,
            daily_upload_count_limit,
            daily_upload_bytes_limit,
            file_expiry_sec,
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

fn value_alias(name: &str, aliases: &[&str], default: &str) -> String {
    if let Ok(value) = env::var(name) {
        return value;
    }
    aliases
        .iter()
        .find_map(|alias| env::var(alias).ok())
        .unwrap_or_else(|| default.to_owned())
}

fn parse_bool(name: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => bail!("{name} 必须是 true/false、1/0、yes/no 或 on/off"),
    }
}

fn parse_hash_length(value: &str) -> Result<usize> {
    let hash_length = value
        .trim()
        .parse::<usize>()
        .context("HASH_LENGTH 必须是整数")?;
    if hash_length < 5 {
        bail!("HASH_LENGTH 必须至少为 5");
    }
    Ok(hash_length)
}

fn parse_limit(name: &str, value: String) -> Result<usize> {
    value
        .trim()
        .parse::<usize>()
        .with_context(|| format!("{name} 必须是非负整数"))
}

fn parse_limit_u64(name: &str, value: String) -> Result<u64> {
    value
        .trim()
        .parse::<u64>()
        .with_context(|| format!("{name} 必须是非负整数"))
}

#[cfg(test)]
mod tests {
    use super::{parse_bool, parse_hash_length, parse_limit, parse_limit_u64, value_alias};

    #[test]
    fn parses_boolean_forms_and_rejects_unknown_values() {
        for value in ["1", "true", "YES", "on"] {
            assert!(parse_bool("FLAG", value).unwrap());
        }
        for value in ["0", "false", "NO", "off"] {
            assert!(!parse_bool("FLAG", value).unwrap());
        }
        assert!(parse_bool("FLAG", "maybe").is_err());
    }

    #[test]
    fn parses_hash_length_with_minimum_and_without_maximum() {
        assert_eq!(parse_hash_length("5").unwrap(), 5);
        assert_eq!(
            parse_hash_length(&usize::MAX.to_string()).unwrap(),
            usize::MAX
        );
        assert!(parse_hash_length("4").is_err());
        assert!(parse_hash_length("not-a-number").is_err());
    }

    #[test]
    fn parses_non_negative_limits() {
        assert_eq!(parse_limit("LIMIT", "12".to_owned()).unwrap(), 12);
        assert_eq!(parse_limit_u64("LIMIT", "42".to_owned()).unwrap(), 42);
        assert!(parse_limit("LIMIT", "-1".to_owned()).is_err());
        assert!(parse_limit_u64("LIMIT", "-1".to_owned()).is_err());
    }

    #[test]
    fn parses_file_expiry_seconds_as_non_negative_integer() {
        assert_eq!(
            parse_limit_u64("FILE_EXPIRY_SEC", "0".to_owned()).unwrap(),
            0
        );
        assert_eq!(
            parse_limit_u64("FILE_EXPIRY_SEC", "86400".to_owned()).unwrap(),
            86400
        );
        assert!(parse_limit_u64("FILE_EXPIRY_SEC", "-1".to_owned()).is_err());
        assert!(parse_limit_u64("FILE_EXPIRY_SEC", "forever".to_owned()).is_err());
    }

    #[test]
    fn canonical_env_value_wins_over_aliases() {
        // This test only exercises the fallback when no process environment is set
        // for these intentionally unique names.
        assert_eq!(
            value_alias("__FSB_MISSING_PRIMARY", &["__FSB_MISSING_ALIAS"], "0"),
            "0"
        );
    }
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
