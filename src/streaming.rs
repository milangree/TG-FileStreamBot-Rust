use crate::{AppState, store::FileEntry};
use async_stream::stream;
use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Method, Response, StatusCode, header},
    routing::get,
};
use bytes::Bytes;
use grammers_client::{media::Media, message::Message};
use grammers_session::types::{PeerId, PeerRef};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::timeout;
use tracing::{error, info, warn};

struct StreamPermit(Arc<AtomicUsize>);

impl Drop for StreamPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/stream/{token}/{filename}",
            get(stream_named_get).head(stream_named_head),
        )
        .route(
            "/download/{token}/{filename}",
            get(download_named_get).head(download_named_head),
        )
        .route("/stream/{token}", get(stream_get).head(stream_head))
        .route("/download/{token}", get(download_get).head(download_head))
        .route("/health", get(|| async { "ok" }))
        .with_state(state)
}

async fn stream_head(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, headers, Method::HEAD, false).await
}
async fn stream_get(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, headers, Method::GET, false).await
}
async fn download_head(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, headers, Method::HEAD, true).await
}

async fn download_get(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, headers, Method::GET, true).await
}

async fn stream_named_head(
    State(state): State<AppState>,
    Path((token, _filename)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, headers, Method::HEAD, false).await
}

async fn stream_named_get(
    State(state): State<AppState>,
    Path((token, _filename)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, headers, Method::GET, false).await
}

async fn download_named_head(
    State(state): State<AppState>,
    Path((token, _filename)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, headers, Method::HEAD, true).await
}

async fn download_named_get(
    State(state): State<AppState>,
    Path((token, _filename)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, headers, Method::GET, true).await
}

async fn serve(
    state: AppState,
    token: String,
    headers: HeaderMap,
    method: Method,
    attachment: bool,
) -> Response<Body> {
    let Some(mut entry) = state.index.get(&token).await else {
        warn!(%token, "索引中不存在该 token");
        return empty(StatusCode::NOT_FOUND);
    };
    let mut settings = state.admin.snapshot().await;
    if settings.paused {
        warn!(token = %token, "服务处于暂停状态，拒绝流式请求");
        return empty(StatusCode::SERVICE_UNAVAILABLE);
    }
    if (attachment && !settings.download_enabled) || (!attachment && !settings.stream_enabled) {
        warn!(token = %token, attachment, "对应的播放/下载功能已被管理员关闭");
        return empty(StatusCode::NOT_FOUND);
    }
    let size = entry.file_size;
    let range = match parse_range(headers.get(header::RANGE), size) {
        Ok(value) => value,
        Err(()) => {
            let mut response = empty(StatusCode::RANGE_NOT_SATISFIABLE);
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return response;
        }
    };
    let (start, end, partial) = range
        .map(|(s, e)| (s, e, true))
        .unwrap_or_else(|| (0, size.saturating_sub(1), false));
    let content_length = if size == 0 {
        0
    } else {
        end.saturating_sub(start).saturating_add(1)
    };
    let mut response = Response::new(Body::empty());
    *response.status_mut() = if partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let headers_out = response.headers_mut();
    headers_out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers_out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&entry.mime_type)
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    if let Ok(value) = HeaderValue::from_str(&content_length.to_string()) {
        headers_out.insert(header::CONTENT_LENGTH, value);
    }
    if partial {
        if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")) {
            headers_out.insert(header::CONTENT_RANGE, value);
        }
    }
    let disposition = if attachment { "attachment" } else { "inline" };
    headers_out.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&content_disposition(disposition, &entry.file_name))
            .unwrap_or(HeaderValue::from_static("inline")),
    );
    if method == Method::HEAD || content_length == 0 {
        return response;
    }

    if entry.source_message_id <= 0 {
        if let Some(message_id) = repair_source_message(&state.client, &entry).await {
            entry.source_chat_id = entry.owner_id;
            entry.source_message_id = message_id;
            if let Err(error) = state.index.insert(entry.clone()).await {
                warn!(%error, token = %entry.token, "回写源消息索引失败");
            } else {
                info!(token = %entry.token, source_message_id = message_id, "已从发送者私聊定位原文件消息");
            }
        }
    }

    let permit = {
        let _gate = state.stream_gate.lock().await;
        let latest = state.admin.snapshot().await;
        if latest.paused {
            return empty(StatusCode::SERVICE_UNAVAILABLE);
        }
        if (attachment && !latest.download_enabled) || (!attachment && !latest.stream_enabled) {
            return empty(StatusCode::NOT_FOUND);
        }
        if state.stream_active.load(Ordering::Acquire) >= latest.stream_concurrency.max(1) {
            return empty(StatusCode::SERVICE_UNAVAILABLE);
        }
        state.stream_active.fetch_add(1, Ordering::AcqRel);
        settings = latest;
        StreamPermit(state.stream_active.clone())
    };
    // 优先使用 Bot API 下载：机器人 MTProto 会话无法解析频道 access_hash，
    // 用 file_id 走 Bot API 可彻底避开 CHANNEL_INVALID。
    // Bot API getFile 上限为 20MB，超过该体积直接走 MTProto。
    const BOT_API_MAX: u64 = 20 * 1024 * 1024;
    if !entry.file_id.is_empty() && entry.file_size <= BOT_API_MAX {
        match serve_via_bot_api(&state, &entry, start, end, partial).await {
            Ok(body) => {
                *response.body_mut() = body;
                info!(token = %entry.token, start, end, partial, "已通过 Bot API 开始传输");
                return response;
            }
            Err(error) => {
                warn!(token = %entry.token, %error, "Bot API 下载失败，回退到 MTProto");
            }
        }
    }

    info!(token = %entry.token, start, end, partial, "开始流式传输");
    let notify_state = state.clone();
    let client = state.client.clone();
    let log_peer = state.log_peer.clone();
    let source_peer = PeerId::user(entry.source_chat_id).map(|peer| peer.to_ambient_ref());
    let (mut read_peer, mut read_message_id) = match (source_peer, entry.source_message_id) {
        (Some(peer), message_id) if message_id > 0 => (peer, message_id),
        _ => {
            warn!(
                token = %entry.token,
                "索引中没有发送者源消息，回退到归档频道；读取失败时将自动从发送者私聊重新定位"
            );
            (log_peer.clone(), entry.channel_message_id)
        }
    };
    let max_retries = settings.stream_max_retries;
    let stream_timeout = Duration::from_secs(settings.stream_timeout_sec.max(1));
    let entry = Arc::new(entry);
    let output = stream! {
        let _permit = permit;
        let mut offset = start;
        let mut retries = 0usize;
        let mut repaired = false;
        while offset <= end {
            let result = timeout(
                stream_timeout,
                load_message_media(&client, read_peer.clone(), read_message_id),
            ).await;
            let media = match result {
                Ok(Ok(media)) => media,
                Ok(Err(error)) => {
                    let text = error.to_string();
                    // 频道 access_hash 不可解析时，尝试从发送者私聊重新定位原消息
                    if text.contains("CHANNEL_INVALID") && !repaired {
                        repaired = true;
                        if let Some(message_id) = repair_source_message(&client, &entry).await {
                            let mut fixed = (*entry).clone();
                            fixed.source_chat_id = fixed.owner_id;
                            fixed.source_message_id = message_id;
                            if let Err(error) = state.index.insert(fixed).await {
                                warn!(%error, token = %entry.token, "回写源消息索引失败");
                            }
                            read_peer = PeerId::user(entry.owner_id)
                                .map(|peer| peer.to_ambient_ref())
                                .unwrap_or(read_peer);
                            read_message_id = message_id;
                            info!(
                                token = %entry.token,
                                source_message_id = message_id,
                                "已在读取失败后从发送者私聊重新定位原文件消息"
                            );
                            continue;
                        }
                    }
                    if retries >= max_retries {
                        let reason = format!("获取归档媒体失败：{error}");
                        error!(token = %entry.token, message_id = read_message_id, %reason, "流式读取终止");
                        notify_owner(&notify_state, &entry, &reason).await;
                        yield Err::<Bytes, io::Error>(io::Error::other(reason));
                        break;
                    }
                    retries += 1;
                    warn!(%error, token = %entry.token, "获取 Telegram 媒体信息失败，正在重试");
                    tokio::time::sleep(backoff(retries)).await;
                    continue;
                }
                Err(_) => {
                    if retries >= max_retries {
                        let reason = "Telegram 媒体信息请求超时".to_owned();
                        error!(token = %entry.token, message_id = read_message_id, %reason, "流式读取终止");
                        notify_owner(&notify_state, &entry, &reason).await;
                        yield Err::<Bytes, io::Error>(io::Error::new(io::ErrorKind::TimedOut, reason));
                        break;
                    }
                    retries += 1;
                    tokio::time::sleep(backoff(retries)).await;
                    continue;
                }
            };
            let downloadable = match media {
                Media::Document(_) | Media::Photo(_) | Media::Sticker(_) => media,
                _ => {
                    let reason = "归档消息中没有可下载的媒体".to_owned();
                    error!(token = %entry.token, message_id = read_message_id, %reason, "流式读取终止");
                    notify_owner(&notify_state, &entry, &reason).await;
                    yield Err::<Bytes, io::Error>(io::Error::other(reason));
                    break;
                }
            };
            let chunk_size = 512 * 1024usize;
            let aligned = (offset / chunk_size as u64) * chunk_size as u64;
            let skip_chunks = (aligned / chunk_size as u64) as i32;
            let discard = (offset - aligned) as usize;
            let mut iter = client.iter_download(&downloadable)
                .chunk_size(chunk_size as i32)
                .skip_chunks(skip_chunks);
            let mut first = true;
            let mut download_error = None;
            loop {
                match timeout(stream_timeout, iter.next()).await {
                    Ok(Ok(Some(mut chunk))) => {
                        if first && discard > 0 {
                            first = false;
                            if discard >= chunk.len() {
                                offset += chunk.len() as u64;
                                continue;
                            }
                            chunk.drain(..discard);
                        } else {
                            first = false;
                        }
                        if chunk.is_empty() { continue; }
                        let remaining = (end - offset + 1) as usize;
                        if chunk.len() > remaining { chunk.truncate(remaining); }
                        offset += chunk.len() as u64;
                        yield Ok::<Bytes, io::Error>(Bytes::from(chunk));
                        if offset > end { break; }
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(error)) => {
                        download_error = Some(error.to_string());
                        break;
                    }
                    Err(_) => {
                        download_error = Some("Telegram 媒体读取超时".to_owned());
                        break;
                    }
                }
            }
            if offset > end { break; }
            if let Some(error) = download_error {
                if retries >= max_retries {
                    let reason = format!("Telegram 媒体下载失败：{error}");
                    error!(token = %entry.token, message_id = read_message_id, offset, %reason, "流式读取终止");
                    notify_owner(&notify_state, &entry, &reason).await;
                    yield Err::<Bytes, io::Error>(io::Error::other(reason));
                    break;
                }
                retries += 1;
                warn!(token = %entry.token, offset, %error, "Telegram 媒体下载失败，正在重试");
                tokio::time::sleep(backoff(retries)).await;
                continue;
            }
            let reason = "Telegram 返回的数据少于索引记录的文件大小";
            error!(token = %entry.token, message_id = read_message_id, offset, %reason, "流式读取终止");
            notify_owner(&notify_state, &entry, &reason).await;
            yield Err::<Bytes, io::Error>(io::Error::new(io::ErrorKind::UnexpectedEof, reason));
            break;
        }
    };
    *response.body_mut() = Body::from_stream(output);
    response
}

fn backoff(attempt: usize) -> Duration {
    Duration::from_millis(100u64.saturating_mul(1 << attempt.min(7)))
}

/// 旧版索引没有记录发送者私聊的消息 id，只有频道副本消息 id。
/// 机器人 MTProto 会话无法解析频道 access_hash（channels.getMessages 会返回
/// CHANNEL_INVALID），而私聊里机器人拥有 ambient 权限，因此在发送者最近 100 条
/// 消息中按文件名与大小找到原始文件消息，并写回索引。
async fn repair_source_message(client: &grammers_client::Client, entry: &FileEntry) -> Option<i32> {
    let owner = PeerId::user(entry.owner_id)?;
    let mut messages = client.iter_messages(owner.to_ambient_ref()).limit(100);
    loop {
        match messages.next().await {
            Ok(Some(message)) => {
                let matched = message
                    .media()
                    .is_some_and(|media| media_matches(entry, &media));
                if matched {
                    return Some(message.id());
                }
            }
            Ok(None) => return None,
            Err(error) => {
                warn!(token = %entry.token, %error, "扫描发送者私聊历史失败，无法自动修复源消息");
                return None;
            }
        }
    }
}

fn media_matches(entry: &FileEntry, media: &Media) -> bool {
    match media {
        Media::Document(document) => {
            document.name() == Some(entry.file_name.as_str())
                && document.size() == Some(entry.file_size as usize)
        }
        Media::Photo(photo) => photo.size() == Some(entry.file_size as usize),
        _ => false,
    }
}

async fn load_message_media(
    client: &grammers_client::Client,
    peer: PeerRef,
    message_id: i32,
) -> anyhow::Result<Media> {
    let messages = client.get_messages_by_id(peer, &[message_id]).await?;
    let message: Message = messages
        .into_iter()
        .next()
        .flatten()
        .ok_or_else(|| anyhow::anyhow!("未找到归档消息 {message_id}"))?;
    message
        .media()
        .ok_or_else(|| anyhow::anyhow!("归档消息 {message_id} 不包含媒体"))
}

fn parse_range(value: Option<&HeaderValue>, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| ())?;
    let range = value.strip_prefix("bytes=").ok_or(())?;
    if range.contains(',') {
        return Err(());
    }
    let (start, end) = range.split_once('-').ok_or(())?;
    if size == 0 {
        return Err(());
    }
    if start.is_empty() {
        let suffix: u64 = end.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        return Ok(Some((size.saturating_sub(suffix), size - 1)));
    }
    let start: u64 = start.parse().map_err(|_| ())?;
    if start >= size {
        return Err(());
    }
    let end = if end.is_empty() {
        size - 1
    } else {
        end.parse::<u64>().map_err(|_| ())?.min(size - 1)
    };
    if end < start {
        return Err(());
    }
    Ok(Some((start, end)))
}

fn content_disposition(kind: &str, filename: &str) -> String {
    // filename= 回退值必须是 ASCII，否则 HeaderValue::from_str 会拒绝整个响应头；
    // 非 ASCII 字符用下划线替代，完整名称通过 filename*=UTF-8'' 传递。
    let safe: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii() && !matches!(c, '\r' | '\n' | '"' | '\\' | '\0') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = urlencoding::encode(filename);
    format!("{kind}; filename=\"{safe}\"; filename*=UTF-8''{encoded}")
}

/// 通过 Bot API 的 getFile + HTTP Range 拉取媒体，避开 MTProto 频道访问限制。
async fn serve_via_bot_api(
    state: &AppState,
    entry: &FileEntry,
    start: u64,
    end: u64,
    partial: bool,
) -> anyhow::Result<Body> {
    let api = format!(
        "https://api.telegram.org/bot{}/getFile",
        state.config.bot_token
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let response: serde_json::Value = client
        .post(&api)
        .json(&serde_json::json!({"file_id": entry.file_id}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if !response
        .get("ok")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        anyhow::bail!(
            "getFile 失败：{}",
            response
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("未知错误")
        );
    }
    let file_path = response
        .get("result")
        .and_then(|r| r.get("file_path"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("getFile 响应缺少 file_path"))?
        .to_owned();
    let url = format!(
        "https://api.telegram.org/file/bot{}/{}",
        state.config.bot_token, file_path
    );
    let last = if partial {
        format!("bytes={start}-{end}")
    } else {
        format!("bytes={start}-")
    };
    let upstream = client.get(&url).header("Range", last).send().await?;
    if !upstream.status().is_success() && upstream.status() != reqwest::StatusCode::PARTIAL_CONTENT
    {
        anyhow::bail!("Bot API 文件下载返回状态 {}", upstream.status());
    }
    let chunks = async_stream::stream! {
        let mut stream = upstream.bytes_stream();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            match chunk {
                Ok(bytes) => yield Ok::<Bytes, io::Error>(bytes),
                Err(error) => {
                    yield Err(io::Error::other(error.to_string()));
                    break;
                }
            }
        }
    };
    Ok(Body::from_stream(chunks))
}

fn empty(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

async fn notify_owner(state: &AppState, entry: &FileEntry, reason: &str) {
    if entry.owner_id == 0 {
        return;
    }
    let text = format!(
        "文件读取失败\n文件：{}\n原因：{}\n下载地址：{}/download/{}",
        entry.file_name, reason, state.config.public_url, entry.token
    );
    let url = format!(
        "https://api.telegram.org/bot{}/sendMessage",
        state.config.bot_token
    );
    let payload = serde_json::json!({
        "chat_id": entry.owner_id,
        "text": text,
        "disable_web_page_preview": true,
    });
    match reqwest::Client::new().post(url).json(&payload).send().await {
        Ok(response) if !response.status().is_success() => {
            warn!(status = %response.status(), "发送失败通知到 Telegram 返回非成功状态");
        }
        Ok(_) => {}
        Err(error) => warn!(%error, "发送失败通知到 Telegram 失败"),
    }
}

#[cfg(test)]
mod tests {
    use super::content_disposition;
    use axum::http::HeaderValue;

    #[test]
    fn content_disposition_is_ascii_safe_for_unicode_names() {
        let name = "出差偷吃的女秘书_爱玩熊熊Telegram@sheshewu.mp4";
        let header = content_disposition("attachment", name);
        // 整个头必须是 ASCII，否则 HeaderValue::from_str 会失败并回退成 inline
        assert!(header.is_ascii(), "响应头含非 ASCII 字符：{header}");
        assert!(HeaderValue::from_str(&header).is_ok());
        assert!(header.starts_with("attachment; filename="));
        // 完整名称通过 filename*=UTF-8'' 保留
        assert!(header.contains("filename*=UTF-8''"));
        assert!(header.contains("@sheshewu.mp4"));
    }
}
