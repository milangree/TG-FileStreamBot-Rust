use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use tokio::{fs, sync::RwLock};

pub const SUPPORTED_CHUNK_SIZES: [usize; 4] = [64 * 1024, 128 * 1024, 256 * 1024, 512 * 1024];
pub const MIN_CHUNK_SIZE: usize = 4 * 1024;
pub const MAX_CHUNK_SIZE: usize = 512 * 1024;

pub fn is_supported_chunk_size(size: usize) -> bool {
    (MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&size) && size % MIN_CHUNK_SIZE == 0
}

fn normalize_chunk_size(size: usize) -> usize {
    let bounded = size.clamp(MIN_CHUNK_SIZE, MAX_CHUNK_SIZE);
    let rounded = ((bounded + MIN_CHUNK_SIZE / 2) / MIN_CHUNK_SIZE) * MIN_CHUNK_SIZE;
    rounded.min(MAX_CHUNK_SIZE)
}

/// 可单独开关的文件类型。新增类型时只需在这里加一项并更新默认映射。
pub const FILE_TYPE_KEYS: [&str; 8] = [
    "document",
    "video",
    "audio",
    "archive",
    "image",
    "animation",
    "voice",
    "sticker",
];

pub fn file_type_label(key: &str) -> &'static str {
    match key {
        "document" => "文档",
        "video" => "视频",
        "audio" => "音频",
        "archive" => "压缩包",
        "image" => "图片",
        "animation" => "动画",
        "voice" => "语音",
        "sticker" => "贴纸",
        _ => "未知",
    }
}

pub fn default_file_types() -> BTreeMap<String, bool> {
    FILE_TYPE_KEYS
        .iter()
        .map(|key| ((*key).to_owned(), true))
        .collect()
}

#[derive(Clone)]
pub struct AdminControl {
    path: PathBuf,
    source: &'static str,
    settings: Arc<RwLock<AdminSettings>>,
    // Serializes read-modify-persist updates without holding the settings lock over file I/O.
    persist_lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ManagedDownloadBot {
    pub bot_id: i64,
    pub token: String,
    pub target_chat_id: Option<i64>,
}

impl Default for ManagedDownloadBot {
    fn default() -> Self {
        Self {
            bot_id: 0,
            token: String::new(),
            target_chat_id: None,
        }
    }
}

impl std::fmt::Debug for ManagedDownloadBot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedDownloadBot")
            .field("bot_id", &self.bot_id)
            .field("token", &"[REDACTED]")
            .field("target_chat_id", &self.target_chat_id)
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AdminSettings {
    pub paused: bool,
    pub accepting_uploads: bool,
    pub stream_enabled: bool,
    pub download_enabled: bool,
    pub stream_concurrency: usize,
    pub stream_timeout_sec: u64,
    pub stream_max_retries: usize,
    /// Grammers MTProto 下载分片大小，必须为 4 KiB 的整数倍且不超过 512 KiB。
    pub stream_chunk_size_bytes: usize,
    /// 新归档文件令牌的初始长度（最低 5，无上限）；冲突时令牌分配器会延长。
    pub hash_length: usize,
    /// HMAC link lifetime in seconds. Zero disables signed-link expiry only when signing is absent.
    pub signing_ttl_sec: u64,
    pub signing_bind_user: bool,
    pub allow_legacy_links: bool,
    pub per_user_stream_limit: usize,
    pub per_user_upload_limit: usize,
    pub daily_upload_count_limit: u64,
    pub daily_upload_bytes_limit: u64,
    pub file_expiry_sec: u64,
    /// Persisted child-bot credentials are never rendered into the admin panel.
    pub download_bots: Vec<ManagedDownloadBot>,
    #[serde(default)]
    pub disabled_download_bot_ids: Vec<i64>,
    /// 各文件类型是否允许接收生成任务；缺省全部开启
    #[serde(default = "default_file_types")]
    pub file_types: BTreeMap<String, bool>,
}

fn parse_bounded<T>(raw: &str, min: T, max: T, label: &str) -> Result<T>
where
    T: std::str::FromStr + PartialOrd + Copy + std::fmt::Display,
{
    let value = raw
        .parse::<T>()
        .map_err(|_| anyhow::anyhow!("{label}必须是整数"))?;
    if value < min || value > max {
        bail!("{label}必须介于 {min} 和 {max} 之间");
    }
    Ok(value)
}

fn parse_u64(raw: &str, label: &str) -> Result<u64> {
    raw.parse::<u64>()
        .map_err(|_| anyhow::anyhow!("{label}必须是非负整数"))
}

fn parse_bool(raw: &str) -> Result<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "开启" => Ok(true),
        "false" | "0" | "no" | "off" | "关闭" => Ok(false),
        _ => bail!("布尔值请输入 on/off 或 true/false"),
    }
}

fn parse_hash_length(raw: &str) -> Result<usize> {
    let value = raw
        .parse::<usize>()
        .map_err(|_| anyhow::anyhow!("链接令牌长度必须是整数"))?;
    if value < 5 {
        bail!("链接令牌长度必须至少为 5");
    }
    Ok(value)
}

impl AdminSettings {
    /// 判断某个文件类型键当前是否允许接收。未知键默认允许。
    pub fn type_enabled(&self, key: &str) -> bool {
        self.file_types.get(key).copied().unwrap_or(true)
    }
}

impl Default for AdminSettings {
    fn default() -> Self {
        Self {
            paused: false,
            accepting_uploads: true,
            stream_enabled: true,
            download_enabled: true,
            stream_concurrency: 4,
            stream_timeout_sec: 30,
            stream_max_retries: 3,
            stream_chunk_size_bytes: 512 * 1024,
            hash_length: 6,
            signing_ttl_sec: 86_400,
            signing_bind_user: false,
            allow_legacy_links: true,
            per_user_stream_limit: 0,
            per_user_upload_limit: 0,
            daily_upload_count_limit: 0,
            daily_upload_bytes_limit: 0,
            file_expiry_sec: 0,
            download_bots: Vec::new(),
            disabled_download_bot_ids: Vec::new(),
            file_types: default_file_types(),
        }
    }
}

pub async fn auto_tuned_settings() -> AdminSettings {
    let parallelism = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(2);
    #[cfg(target_os = "linux")]
    let memory_gib = fs::read_to_string("/proc/meminfo")
        .await
        .ok()
        .and_then(|contents| {
            contents.lines().find_map(|line| {
                line.strip_prefix("MemTotal:")
                    .and_then(|value| value.split_whitespace().next())
                    .and_then(|value| value.parse::<u64>().ok())
            })
        })
        .map(|kib| kib / 1024 / 1024)
        .unwrap_or(2);
    #[cfg(not(target_os = "linux"))]
    let memory_gib = 2;

    let memory_cap = (memory_gib as usize).saturating_mul(2).max(1);
    AdminSettings {
        paused: false,
        accepting_uploads: true,
        stream_enabled: true,
        download_enabled: true,
        stream_concurrency: parallelism.saturating_mul(2).clamp(1, 32).min(memory_cap),
        stream_timeout_sec: 30,
        stream_max_retries: 3,
        stream_chunk_size_bytes: 512 * 1024,
        hash_length: 6,
        signing_ttl_sec: 86_400,
        signing_bind_user: false,
        allow_legacy_links: true,
        per_user_stream_limit: 0,
        per_user_upload_limit: 0,
        daily_upload_count_limit: 0,
        daily_upload_bytes_limit: 0,
        file_expiry_sec: 0,
        download_bots: Vec::new(),
        disabled_download_bot_ids: Vec::new(),
        file_types: default_file_types(),
    }
}

impl AdminControl {
    pub async fn open(path: PathBuf, defaults: AdminSettings) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("创建管理员设置目录失败：{}", parent.display()))?;
        }
        let mut settings: AdminSettings = match fs::read(&path).await {
            Ok(bytes) => {
                // Older JSON files deserialize missing fields to AdminSettings::default;
                // preserve the current environment defaults for fields introduced later.
                let mut loaded: serde_json::Value = serde_json::from_slice(&bytes)
                    .with_context(|| format!("解析管理员设置失败：{}", path.display()))?;
                let defaults = serde_json::to_value(&defaults)?;
                let object = loaded
                    .as_object_mut()
                    .context("管理员设置必须是 JSON 对象")?;
                for key in [
                    "signing_ttl_sec",
                    "signing_bind_user",
                    "allow_legacy_links",
                    "per_user_stream_limit",
                    "per_user_upload_limit",
                    "daily_upload_count_limit",
                    "daily_upload_bytes_limit",
                    "file_expiry_sec",
                    "hash_length",
                    "download_bots",
                    "disabled_download_bot_ids",
                ] {
                    if !object.contains_key(key) {
                        if let Some(value) = defaults.get(key) {
                            object.insert(key.to_owned(), value.clone());
                        }
                    }
                }
                serde_json::from_value(loaded)
                    .with_context(|| format!("解析管理员设置失败：{}", path.display()))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let control = Self {
                    path: path.clone(),
                    source: "environment_defaults",
                    settings: Arc::new(RwLock::new(defaults.clone())),
                    persist_lock: Arc::new(tokio::sync::Mutex::new(())),
                };
                control.persist(&defaults).await?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                        .await
                        .with_context(|| {
                            format!("限制管理员设置文件权限失败：{}", path.display())
                        })?;
                }
                return Ok(control);
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取管理员设置失败：{}", path.display()));
            }
        };
        let source = "admin_settings_file";
        let original_chunk_size = settings.stream_chunk_size_bytes;
        settings.stream_chunk_size_bytes = normalize_chunk_size(original_chunk_size);
        let original_hash_length = settings.hash_length;
        settings.hash_length = settings.hash_length.max(5);
        if original_chunk_size != settings.stream_chunk_size_bytes {
            tracing::warn!(
                configured_bytes = original_chunk_size,
                effective_bytes = settings.stream_chunk_size_bytes,
                "配置文件中的分片大小已规范化到 Grammers 支持范围"
            );
        }
        if original_hash_length != settings.hash_length {
            tracing::warn!(
                configured_length = original_hash_length,
                effective_length = settings.hash_length,
                "配置文件中的链接令牌长度已提升到最低值"
            );
        }
        let control = Self {
            path: path.clone(),
            source,
            settings: Arc::new(RwLock::new(settings.clone())),
            persist_lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        if source == "environment_defaults" {
            control.persist(&settings).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .await
                    .with_context(|| format!("限制管理员设置文件权限失败：{}", path.display()))?;
            }
        } else if original_chunk_size != settings.stream_chunk_size_bytes
            || original_hash_length != settings.hash_length
        {
            control.persist(&settings).await?;
        }
        Ok(control)
    }

    pub async fn snapshot(&self) -> AdminSettings {
        self.settings.read().await.clone()
    }

    pub fn settings_source(&self) -> &'static str {
        self.source
    }

    pub async fn update_runtime_value(&self, key: &str, raw: &str) -> Result<AdminSettings> {
        let value = raw.trim();
        let _persist_guard = self.persist_lock.lock().await;
        let mut next = self.settings.read().await.clone();
        match key {
            "concurrency" => next.stream_concurrency = parse_bounded(value, 1, 32, "并发")?,
            "timeout" => next.stream_timeout_sec = parse_bounded(value, 5, 120, "超时")?,
            "retries" => next.stream_max_retries = parse_bounded(value, 0, 10, "重试次数")?,
            "chunk_kib" => {
                let kib = parse_bounded::<usize>(value, 4, 512, "分片大小")?;
                let bytes = kib.checked_mul(1024).context("分片大小超出范围")?;
                if !is_supported_chunk_size(bytes) {
                    bail!("分片大小必须是 4 KiB 的整数倍");
                }
                next.stream_chunk_size_bytes = bytes;
            }
            "hash_length" => next.hash_length = parse_hash_length(value)?,
            "signing_ttl" => next.signing_ttl_sec = parse_u64(value, "签名链接有效期")?,
            "bind_user" => next.signing_bind_user = parse_bool(value)?,
            "legacy_links" => next.allow_legacy_links = parse_bool(value)?,
            "user_stream_limit" => {
                next.per_user_stream_limit = parse_bounded(value, 0, 1000, "用户流并发")?
            }
            "user_upload_limit" => {
                next.per_user_upload_limit = parse_bounded(value, 0, 1000, "用户上传并发")?
            }
            "daily_upload_count" => {
                next.daily_upload_count_limit = parse_u64(value, "每日上传次数")?
            }
            "daily_upload_bytes" => {
                next.daily_upload_bytes_limit = parse_u64(value, "每日上传容量")?
            }
            "file_expiry" => next.file_expiry_sec = parse_u64(value, "文件保留时间")?,
            _ => bail!("未知的运行设置项：{key}"),
        }
        self.persist(&next).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))
                .await
                .with_context(|| format!("限制管理员设置文件权限失败：{}", self.path.display()))?;
        }
        *self.settings.write().await = next.clone();
        Ok(next)
    }

    pub async fn upsert_download_bot(&self, bot: ManagedDownloadBot) -> Result<()> {
        let _persist_guard = self.persist_lock.lock().await;
        let mut next = self.settings.read().await.clone();
        next.disabled_download_bot_ids
            .retain(|id| *id != bot.bot_id);
        if let Some(existing) = next
            .download_bots
            .iter_mut()
            .find(|item| item.bot_id == bot.bot_id)
        {
            *existing = bot;
        } else {
            next.download_bots.push(bot);
        }
        self.persist(&next).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))
                .await
                .with_context(|| format!("限制管理员设置文件权限失败：{}", self.path.display()))?;
        }
        *self.settings.write().await = next;
        Ok(())
    }

    pub async fn set_download_bot_disabled(&self, bot_id: i64, disabled: bool) -> Result<()> {
        let _persist_guard = self.persist_lock.lock().await;
        let mut next = self.settings.read().await.clone();
        if disabled {
            if !next.disabled_download_bot_ids.contains(&bot_id) {
                next.disabled_download_bot_ids.push(bot_id);
            }
        } else {
            next.disabled_download_bot_ids.retain(|id| *id != bot_id);
        }
        self.persist(&next).await?;
        *self.settings.write().await = next;
        Ok(())
    }

    pub async fn remove_download_bot(&self, bot_id: i64) -> Result<Option<ManagedDownloadBot>> {
        let _persist_guard = self.persist_lock.lock().await;
        let mut next = self.settings.read().await.clone();
        let removed = if let Some(position) = next
            .download_bots
            .iter()
            .position(|item| item.bot_id == bot_id)
        {
            Some(next.download_bots.remove(position))
        } else {
            None
        };
        if !next.disabled_download_bot_ids.contains(&bot_id) {
            next.disabled_download_bot_ids.push(bot_id);
        }
        self.persist(&next).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))
                .await
                .with_context(|| format!("限制管理员设置文件权限失败：{}", self.path.display()))?;
        }
        *self.settings.write().await = next;
        Ok(removed)
    }

    pub async fn update(&self, action: &str) -> Result<AdminSettings> {
        // Serialize read-modify-write cycles, while releasing the settings lock during disk I/O.
        let _persist_guard = self.persist_lock.lock().await;
        let mut next = self.settings.read().await.clone();
        match action {
            "pause" => next.paused = !next.paused,
            "uploads" => next.accepting_uploads = !next.accepting_uploads,
            "stream" => next.stream_enabled = !next.stream_enabled,
            "download" => next.download_enabled = !next.download_enabled,
            "retry:+" => next.stream_max_retries = (next.stream_max_retries + 1).min(10),
            "retry:-" => next.stream_max_retries = next.stream_max_retries.saturating_sub(1),
            "concurrency:+" => next.stream_concurrency = (next.stream_concurrency + 1).min(32),
            "concurrency:-" => {
                next.stream_concurrency = next.stream_concurrency.saturating_sub(1).max(1)
            }
            "timeout:+" => next.stream_timeout_sec = (next.stream_timeout_sec + 5).min(120),
            "timeout:-" => {
                next.stream_timeout_sec = next.stream_timeout_sec.saturating_sub(5).max(5)
            }
            "chunk:+" | "chunk:-" => {
                let current = SUPPORTED_CHUNK_SIZES
                    .iter()
                    .position(|size| *size == next.stream_chunk_size_bytes)
                    .unwrap_or(SUPPORTED_CHUNK_SIZES.len() - 1);
                let next_index = if action == "chunk:+" {
                    (current + 1).min(SUPPORTED_CHUNK_SIZES.len() - 1)
                } else {
                    current.saturating_sub(1)
                };
                next.stream_chunk_size_bytes = SUPPORTED_CHUNK_SIZES[next_index];
            }
            "tune" => {
                let mut tuned = auto_tuned_settings().await;
                tuned.paused = next.paused;
                tuned.accepting_uploads = next.accepting_uploads;
                tuned.stream_enabled = next.stream_enabled;
                tuned.download_enabled = next.download_enabled;
                tuned.signing_ttl_sec = next.signing_ttl_sec;
                tuned.signing_bind_user = next.signing_bind_user;
                tuned.allow_legacy_links = next.allow_legacy_links;
                tuned.per_user_stream_limit = next.per_user_stream_limit;
                tuned.per_user_upload_limit = next.per_user_upload_limit;
                tuned.daily_upload_count_limit = next.daily_upload_count_limit;
                tuned.daily_upload_bytes_limit = next.daily_upload_bytes_limit;
                tuned.file_expiry_sec = next.file_expiry_sec;
                tuned.hash_length = next.hash_length;
                tuned.download_bots = next.download_bots.clone();
                tuned.disabled_download_bot_ids = next.disabled_download_bot_ids.clone();
                tuned.file_types = next.file_types.clone();
                next = tuned;
            }
            "reset" => {
                let download_bots = next.download_bots.clone();
                let disabled_download_bot_ids = next.disabled_download_bot_ids.clone();
                next = AdminSettings::default();
                next.download_bots = download_bots;
                next.disabled_download_bot_ids = disabled_download_bot_ids;
            }
            _ => {
                // 文件类型开关：形如 type:document / type:image
                if let Some(raw_size) = action.strip_prefix("chunk:") {
                    let size = raw_size.parse::<usize>().context("分片大小必须是字节数")?;
                    if !is_supported_chunk_size(size) {
                        bail!("分片大小必须介于 4096 和 524288 字节之间，且为 4096 的整数倍");
                    }
                    next.stream_chunk_size_bytes = size;
                } else if let Some(key) = action.strip_prefix("type:") {
                    if !FILE_TYPE_KEYS.contains(&key) {
                        bail!("未知的文件类型：{key}");
                    }
                    let entry = next.file_types.entry(key.to_owned()).or_insert(true);
                    *entry = !*entry;
                } else {
                    bail!("未知的管理员设置操作");
                }
            }
        }
        self.persist(&next).await?;
        *self.settings.write().await = next.clone();
        Ok(next)
    }

    async fn persist(&self, settings: &AdminSettings) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(settings)?;
        let temporary = self.path.with_extension("json.tmp");
        fs::write(&temporary, bytes)
            .await
            .with_context(|| format!("保存管理员设置失败：{}", temporary.display()))?;
        fs::rename(&temporary, &self.path)
            .await
            .with_context(|| format!("更新管理员设置失败：{}", self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{AdminControl, AdminSettings, SUPPORTED_CHUNK_SIZES};

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "tgfsb-admin-{name}-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[tokio::test]
    async fn chunk_actions_follow_supported_sizes_and_persist() {
        let path = temp_path("chunk");
        let control = AdminControl::open(path.clone(), AdminSettings::default())
            .await
            .unwrap();
        control.persist(&control.snapshot().await).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .await
                .unwrap();
        }
        assert_eq!(control.settings_source(), "environment_defaults");
        assert_eq!(control.snapshot().await.stream_chunk_size_bytes, 512 * 1024);
        let updated = control.update("chunk:-").await.unwrap();
        assert_eq!(updated.stream_chunk_size_bytes, SUPPORTED_CHUNK_SIZES[2]);
        let reopened = AdminControl::open(
            path.clone(),
            AdminSettings {
                stream_chunk_size_bytes: 64 * 1024,
                ..AdminSettings::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(reopened.settings_source(), "admin_settings_file");
        assert_eq!(
            reopened.snapshot().await.stream_chunk_size_bytes,
            SUPPORTED_CHUNK_SIZES[2]
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn old_settings_without_chunk_field_use_default() {
        let path = temp_path("legacy");
        std::fs::write(
            &path,
            r#"{"paused":false,"accepting_uploads":true,"stream_enabled":true,"download_enabled":true,"stream_concurrency":4,"stream_timeout_sec":30,"stream_max_retries":3,"file_types":{}}"#,
        )
        .unwrap();
        let defaults = AdminSettings {
            signing_ttl_sec: 777,
            per_user_stream_limit: 12,
            hash_length: 11,
            ..AdminSettings::default()
        };
        let control = AdminControl::open(path.clone(), defaults).await.unwrap();
        assert_eq!(control.snapshot().await.stream_chunk_size_bytes, 512 * 1024);
        assert_eq!(control.snapshot().await.signing_ttl_sec, 777);
        assert_eq!(control.snapshot().await.per_user_stream_limit, 12);
        assert_eq!(control.snapshot().await.hash_length, 11);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn runtime_values_and_managed_bots_persist_without_exposing_tokens() {
        let path = temp_path("runtime");
        let control = AdminControl::open(path.clone(), AdminSettings::default())
            .await
            .unwrap();
        control
            .update_runtime_value("signing_ttl", "3600")
            .await
            .unwrap();
        control
            .update_runtime_value("hash_length", "9")
            .await
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        control
            .update_runtime_value("bind_user", "on")
            .await
            .unwrap();
        control
            .update_runtime_value("daily_upload_count", "25")
            .await
            .unwrap();
        control
            .update_runtime_value("file_expiry", "7200")
            .await
            .unwrap();
        let token = "123456:top-secret".to_owned();
        control
            .upsert_download_bot(super::ManagedDownloadBot {
                bot_id: 123456,
                token: token.clone(),
                target_chat_id: Some(-100987),
            })
            .await
            .unwrap();
        control.remove_download_bot(123456).await.unwrap();
        let snapshot = control.snapshot().await;
        assert_eq!(snapshot.signing_ttl_sec, 3600);
        assert_eq!(snapshot.hash_length, 9);
        assert!(snapshot.signing_bind_user);
        assert_eq!(snapshot.daily_upload_count_limit, 25);
        assert_eq!(snapshot.file_expiry_sec, 7200);
        assert!(snapshot.disabled_download_bot_ids.contains(&123456));
        assert!(!format!("{:?}", snapshot.download_bots).contains("top-secret"));
        let reopened = AdminControl::open(path.clone(), AdminSettings::default())
            .await
            .unwrap();
        assert_eq!(reopened.snapshot().await.signing_ttl_sec, 3600);
        assert!(
            reopened
                .snapshot()
                .await
                .disabled_download_bot_ids
                .contains(&123456)
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn runtime_values_reject_out_of_range_input_without_mutation() {
        let path = temp_path("runtime-invalid");
        let control = AdminControl::open(path.clone(), AdminSettings::default())
            .await
            .unwrap();
        assert!(
            control
                .update_runtime_value("concurrency", "0")
                .await
                .is_err()
        );
        assert!(
            control
                .update_runtime_value("chunk_kib", "7")
                .await
                .is_err()
        );
        assert!(
            control
                .update_runtime_value("hash_length", "4")
                .await
                .is_err()
        );
        control
            .update_runtime_value("hash_length", "33")
            .await
            .unwrap();
        let maximum = usize::MAX.to_string();
        control
            .update_runtime_value("hash_length", &maximum)
            .await
            .unwrap();
        assert_eq!(control.snapshot().await.stream_concurrency, 4);
        assert_eq!(control.snapshot().await.hash_length, usize::MAX);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn concurrent_updates_keep_every_read_modify_write() {
        let path = temp_path("concurrent");
        let control = AdminControl::open(path.clone(), AdminSettings::default())
            .await
            .unwrap();
        let mut tasks = Vec::new();
        for _ in 0..12 {
            let control = control.clone();
            tasks.push(tokio::spawn(async move {
                control.update("concurrency:+").await.unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(control.snapshot().await.stream_concurrency, 16);
        let reopened = AdminControl::open(path.clone(), AdminSettings::default())
            .await
            .unwrap();
        assert_eq!(reopened.snapshot().await.stream_concurrency, 16);
        let _ = std::fs::remove_file(path);
    }
}
