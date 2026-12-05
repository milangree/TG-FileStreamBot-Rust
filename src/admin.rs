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
    /// 各文件类型是否允许接收生成任务；缺省全部开启
    #[serde(default = "default_file_types")]
    pub file_types: BTreeMap<String, bool>,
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
        let (mut settings, source) = match fs::read(&path).await {
            Ok(bytes) => (
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("解析管理员设置失败：{}", path.display()))?,
                "admin_settings_file",
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (defaults, "environment_defaults")
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取管理员设置失败：{}", path.display()));
            }
        };
        let original_chunk_size = settings.stream_chunk_size_bytes;
        settings.stream_chunk_size_bytes = normalize_chunk_size(original_chunk_size);
        if original_chunk_size != settings.stream_chunk_size_bytes {
            tracing::warn!(
                configured_bytes = original_chunk_size,
                effective_bytes = settings.stream_chunk_size_bytes,
                "配置文件中的分片大小已规范化到 Grammers 支持范围"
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
        } else if original_chunk_size != settings.stream_chunk_size_bytes {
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
                let file_types = next.file_types.clone();
                next = auto_tuned_settings().await;
                next.file_types = file_types;
            }
            "reset" => next = AdminSettings::default(),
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
        let control = AdminControl::open(path.clone(), AdminSettings::default())
            .await
            .unwrap();
        assert_eq!(control.snapshot().await.stream_chunk_size_bytes, 512 * 1024);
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
