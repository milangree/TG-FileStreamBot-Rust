use crate::AppState;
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
use grammers_session::types::PeerRef;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::timeout;
use tracing::warn;

struct StreamPermit(Arc<AtomicUsize>);

impl Drop for StreamPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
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

async fn serve(
    state: AppState,
    token: String,
    headers: HeaderMap,
    method: Method,
    attachment: bool,
) -> Response<Body> {
    let Some(entry) = state.index.get(&token).await else {
        return empty(StatusCode::NOT_FOUND);
    };
    let mut settings = state.admin.snapshot().await;
    if settings.paused {
        return empty(StatusCode::SERVICE_UNAVAILABLE);
    }
    if (attachment && !settings.download_enabled) || (!attachment && !settings.stream_enabled) {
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
    let client = state.client.clone();
    let log_peer = state.log_peer.clone();
    let max_retries = settings.stream_max_retries;
    let stream_timeout = Duration::from_secs(settings.stream_timeout_sec.max(1));
    let entry = Arc::new(entry);
    let output = stream! {
        let _permit = permit;
        let mut offset = start;
        let mut retries = 0usize;
        while offset <= end {
            let result = timeout(
                stream_timeout,
                load_message_media(&client, log_peer.clone(), entry.channel_message_id),
            ).await;
            let media = match result {
                Ok(Ok(media)) => media,
                Ok(Err(error)) => {
                    if retries >= max_retries {
                        yield Err::<Bytes, io::Error>(io::Error::other(error.to_string()));
                        break;
                    }
                    retries += 1;
                    warn!(%error, token = %entry.token, "获取 Telegram 媒体信息失败，正在重试");
                    tokio::time::sleep(backoff(retries)).await;
                    continue;
                }
                Err(_) => {
                    if retries >= max_retries {
                        yield Err::<Bytes, io::Error>(io::Error::new(io::ErrorKind::TimedOut, "Telegram 媒体信息请求超时"));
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
                    yield Err::<Bytes, io::Error>(io::Error::other("归档消息中没有可下载的媒体"));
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
                    yield Err::<Bytes, io::Error>(io::Error::other(error));
                    break;
                }
                retries += 1;
                warn!(token = %entry.token, offset, %error, "Telegram 媒体下载失败，正在重试");
                tokio::time::sleep(backoff(retries)).await;
                continue;
            }
            yield Err::<Bytes, io::Error>(io::Error::new(io::ErrorKind::UnexpectedEof, "Telegram 返回的数据少于索引记录的文件大小"));
            break;
        }
    };
    *response.body_mut() = Body::from_stream(output);
    response
}

fn backoff(attempt: usize) -> Duration {
    Duration::from_millis(100u64.saturating_mul(1 << attempt.min(7)))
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
    let safe = filename.replace(['\r', '\n', '"', '\\'], "_");
    let encoded = urlencoding::encode(filename);
    format!("{kind}; filename=\"{safe}\"; filename*=UTF-8''{encoded}")
}

fn empty(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}
