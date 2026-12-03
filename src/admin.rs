use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};
use tokio::{fs, sync::RwLock};

#[derive(Clone)]
pub struct AdminControl {
    path: PathBuf,
    settings: Arc<RwLock<AdminSettings>>,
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
    }
}

impl AdminControl {
    pub async fn open(path: PathBuf, defaults: AdminSettings) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("创建管理员设置目录失败：{}", parent.display()))?;
        }
        let settings = match fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("解析管理员设置失败：{}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => defaults,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取管理员设置失败：{}", path.display()));
            }
        };
        Ok(Self {
            path,
            settings: Arc::new(RwLock::new(settings)),
        })
    }

    pub async fn snapshot(&self) -> AdminSettings {
        self.settings.read().await.clone()
    }

    pub async fn update(&self, action: &str) -> Result<AdminSettings> {
        let mut current = self.settings.write().await;
        let mut next = current.clone();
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
            "tune" => next = auto_tuned_settings().await,
            "reset" => next = AdminSettings::default(),
            _ => bail!("未知的管理员设置操作"),
        }
        let bytes = serde_json::to_vec_pretty(&next)?;
        let temporary = self.path.with_extension("json.tmp");
        fs::write(&temporary, bytes)
            .await
            .with_context(|| format!("保存管理员设置失败：{}", temporary.display()))?;
        fs::rename(&temporary, &self.path)
            .await
            .with_context(|| format!("更新管理员设置失败：{}", self.path.display()))?;
        *current = next.clone();
        Ok(next)
    }
}
