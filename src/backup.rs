use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// 备份文件保留份数：超过该数量的旧备份会被自动删除。
const KEEP_BACKUPS: usize = 3;

/// 清理目录下形如 `<name>.bak.*` 的备份文件，仅保留最近 `KEEP_BACKUPS` 份。
/// 返回被删除的文件数量。
pub async fn prune_backups(dir: &Path, name_prefix: &str) -> usize {
    let mut matched: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let mut reader = match tokio::fs::read_dir(dir).await {
        Ok(reader) => reader,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                warn!(%error, dir = %dir.display(), "读取备份目录失败");
            }
            return 0;
        }
    };
    while let Ok(Some(entry)) = reader.next_entry().await {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if !file_name.starts_with(name_prefix) || !file_name.contains(".bak.") {
            continue;
        }
        let modified = entry
            .metadata()
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(std::time::UNIX_EPOCH);
        matched.push((modified, entry.path()));
    }
    if matched.len() <= KEEP_BACKUPS {
        return 0;
    }
    // 最新的排在前面，保留前 KEEP_BACKUPS 份
    matched.sort_by(|a, b| b.0.cmp(&a.0));
    let mut removed = 0usize;
    for (_, path) in matched.into_iter().skip(KEEP_BACKUPS) {
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                removed += 1;
                info!(path = %path.display(), "已删除过期备份");
            }
            Err(error) => warn!(%error, path = %path.display(), "删除过期备份失败"),
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::prune_backups;

    #[tokio::test]
    async fn keeps_only_latest_backups() {
        let dir = std::env::temp_dir().join(format!("fsb-backup-test-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        for index in 0..6 {
            let path = dir.join(format!("files.json.bak.{index}"));
            tokio::fs::write(&path, b"x").await.unwrap();
            // 保证修改时间有区分
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        let removed = prune_backups(&dir, "files.json").await;
        assert_eq!(removed, 3, "应删除超出保留份数的 3 个备份");
        let mut remaining = 0;
        let mut reader = tokio::fs::read_dir(&dir).await.unwrap();
        while let Ok(Some(_)) = reader.next_entry().await {
            remaining += 1;
        }
        assert_eq!(remaining, 3);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
