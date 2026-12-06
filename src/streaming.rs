use crate::{
    AppState,
    auth::{LinkError, LinkSigner, LinkVerification, StreamPermit as UserStreamPermit},
    metrics::{Backend, Endpoint, ErrorKind, Metrics},
    store::{FileEntry, FileIndex},
};
use async_stream::stream;
use axum::{
    Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, Method, Response, StatusCode, header},
    routing::get,
};
use bytes::Bytes;
use futures_util::StreamExt as _;
use grammers_client::{media::Media, message::Message};
use grammers_session::types::{PeerId, PeerRef};
use serde::Deserialize;
use std::{
    io,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::timeout;
use tracing::{error, info, warn};

struct StreamPermit(Arc<AtomicUsize>);

struct StreamPermits {
    _global: StreamPermit,
    _user: UserStreamPermit,
}

#[derive(Debug, Default, Deserialize)]
struct StreamQuery {
    expires: Option<String>,
    sig: Option<String>,
    #[serde(alias = "user_id")]
    uid: Option<String>,
}

struct TransferMetrics {
    token: String,
    worker: String,
    worker_index: usize,
    backend: Backend,
    metrics: Arc<Metrics>,
    started: std::time::Instant,
    bytes: u64,
    first_byte_recorded: bool,
}

impl TransferMetrics {
    fn new(
        token: String,
        worker: String,
        worker_index: usize,
        backend: Backend,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self {
            token,
            worker,
            worker_index,
            backend,
            metrics,
            started: std::time::Instant::now(),
            bytes: 0,
            first_byte_recorded: false,
        }
    }

    fn observe_first_byte(&mut self) {
        if !self.first_byte_recorded {
            self.first_byte_recorded = true;
            self.metrics.record_first_byte(self.started.elapsed());
        }
    }
}

impl Drop for TransferMetrics {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        let seconds = elapsed.as_secs_f64().max(0.001);
        info!(
            token = %self.token,
            worker = %self.worker,
            worker_index = self.worker_index,
            bytes = self.bytes,
            elapsed_ms = elapsed.as_millis() as u64,
            average_bytes_per_sec = (self.bytes as f64 / seconds) as u64,
            "媒体传输结束"
        );
        self.metrics
            .record_transfer(self.backend, self.bytes, elapsed);
    }
}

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
        .route("/metrics", get(metrics_get))
        .route("/health", get(|| async { "ok" }))
        .with_state(state)
}

async fn metrics_get(State(state): State<AppState>) -> Response<Body> {
    state.metrics.record_endpoint(Endpoint::Metrics);
    let text = state.metrics.render(
        state.stream_active.load(Ordering::Acquire) as u64,
        state.download_bots.len().await,
    );
    let mut response = Response::new(Body::from(text));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    finish_response(response, &state.metrics)
}

fn finish_response(response: Response<Body>, metrics: &Metrics) -> Response<Body> {
    metrics.record_http_status(response.status().as_u16());
    response
}

async fn finish_entry_response(
    index: &FileIndex,
    token: &str,
    response: Response<Body>,
    bytes: u64,
    metrics: &Metrics,
) -> Response<Body> {
    index
        .record_access(token, response.status().as_u16(), bytes, unix_now())
        .await;
    finish_response(response, metrics)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

async fn stream_head(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, query, headers, Method::HEAD, false).await
}
async fn stream_get(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, query, headers, Method::GET, false).await
}
async fn download_head(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, query, headers, Method::HEAD, true).await
}

async fn download_get(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, query, headers, Method::GET, true).await
}

async fn stream_named_head(
    State(state): State<AppState>,
    Path((token, _filename)): Path<(String, String)>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, query, headers, Method::HEAD, false).await
}

async fn stream_named_get(
    State(state): State<AppState>,
    Path((token, _filename)): Path<(String, String)>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, query, headers, Method::GET, false).await
}

async fn download_named_head(
    State(state): State<AppState>,
    Path((token, _filename)): Path<(String, String)>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, query, headers, Method::HEAD, true).await
}

async fn download_named_get(
    State(state): State<AppState>,
    Path((token, _filename)): Path<(String, String)>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    serve(state, token, query, headers, Method::GET, true).await
}

async fn serve(
    state: AppState,
    token: String,
    query: StreamQuery,
    headers: HeaderMap,
    method: Method,
    attachment: bool,
) -> Response<Body> {
    let endpoint = if attachment {
        Endpoint::Download
    } else {
        Endpoint::Stream
    };
    state.metrics.record_endpoint(endpoint);
    let Some(entry) = state.index.lookup(&token).await else {
        warn!(%token, "索引中不存在该 token");
        state.metrics.record_error(ErrorKind::NotFound);
        return finish_response(empty(StatusCode::NOT_FOUND), &state.metrics);
    };
    let settings = state.admin.snapshot().await;
    let signer = LinkSigner::from_settings(state.config.signing_secret.as_deref(), &settings);
    let user_id = query
        .uid
        .as_deref()
        .and_then(|value| value.parse::<i64>().ok());
    if let Some(signer) = signer {
        match signer.verify(
            &token,
            query.expires.as_deref(),
            query.sig.as_deref(),
            user_id,
        ) {
            Ok(LinkVerification::Valid | LinkVerification::Legacy) => {}
            Err(error) => {
                state.metrics.record_error(match error {
                    LinkError::Expired | LinkError::InvalidExpiry => ErrorKind::ExpiredLink,
                    _ => ErrorKind::Unauthorized,
                });
                warn!(%token, %error, "拒绝无效或过期的签名链接");
                return finish_entry_response(
                    &state.index,
                    &token,
                    empty(link_error_status(error)),
                    0,
                    &state.metrics,
                )
                .await;
            }
        }
    }
    if entry.revoked_at.is_some() {
        state.metrics.record_error(ErrorKind::ExpiredLink);
        return finish_entry_response(
            &state.index,
            &token,
            empty(StatusCode::GONE),
            0,
            &state.metrics,
        )
        .await;
    }
    if entry
        .expires_at
        .is_some_and(|expires_at| expires_at <= unix_now())
    {
        state.metrics.record_error(ErrorKind::NotFound);
        return finish_entry_response(
            &state.index,
            &token,
            empty(StatusCode::NOT_FOUND),
            0,
            &state.metrics,
        )
        .await;
    }
    if settings.paused {
        warn!(token = %token, "服务处于暂停状态，拒绝流式请求");
        state.metrics.record_error(ErrorKind::Paused);
        return finish_entry_response(
            &state.index,
            &token,
            empty(StatusCode::SERVICE_UNAVAILABLE),
            0,
            &state.metrics,
        )
        .await;
    }
    if (attachment && !settings.download_enabled) || (!attachment && !settings.stream_enabled) {
        warn!(token = %token, attachment, "对应的播放/下载功能已被管理员关闭");
        state.metrics.record_error(ErrorKind::Disabled);
        return finish_entry_response(
            &state.index,
            &token,
            empty(StatusCode::NOT_FOUND),
            0,
            &state.metrics,
        )
        .await;
    }
    let size = entry.file_size;
    let range = match parse_range(headers.get(header::RANGE), size) {
        Ok(value) => value,
        Err(()) => {
            let mut response = empty(StatusCode::RANGE_NOT_SATISFIABLE);
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            state.metrics.record_invalid_range();
            state.metrics.record_error(ErrorKind::InvalidRange);
            return finish_entry_response(&state.index, &token, response, 0, &state.metrics).await;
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
        state.metrics.record_range(content_length);
    }
    let disposition = if attachment { "attachment" } else { "inline" };
    headers_out.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&content_disposition(disposition, &entry.file_name))
            .unwrap_or(HeaderValue::from_static("inline")),
    );
    let range_label = if partial {
        format!("bytes={start}-{end}")
    } else {
        format!("bytes=0-{}", size.saturating_sub(1))
    };
    headers_out.insert(
        "x-tgfs-range",
        HeaderValue::from_str(&range_label).unwrap_or(HeaderValue::from_static("bytes=0-0")),
    );
    headers_out.insert(
        "x-tgfs-chunk-size",
        HeaderValue::from_str(&settings.stream_chunk_size_bytes.to_string())
            .unwrap_or(HeaderValue::from_static("0")),
    );
    if method == Method::HEAD || content_length == 0 {
        return finish_entry_response(
            &state.index,
            &token,
            response,
            if method == Method::HEAD {
                0
            } else {
                content_length
            },
            &state.metrics,
        )
        .await;
    }

    let user_permit = match state
        .auth
        .try_acquire_stream_with_limits(entry.owner_id, settings.per_user_stream_limit)
    {
        Ok(permit) => permit,
        Err(error) => {
            warn!(token = %entry.token, %error, "用户流式并发已达上限");
            state.metrics.record_error(ErrorKind::Busy);
            return finish_entry_response(
                &state.index,
                &token,
                empty(StatusCode::TOO_MANY_REQUESTS),
                0,
                &state.metrics,
            )
            .await;
        }
    };
    let global_permit =
        match acquire_stream_permit(&state.stream_active, settings.stream_concurrency) {
            Some(permit) => permit,
            None => {
                drop(user_permit);
                state.metrics.record_error(ErrorKind::Busy);
                return finish_entry_response(
                    &state.index,
                    &token,
                    empty(StatusCode::SERVICE_UNAVAILABLE),
                    0,
                    &state.metrics,
                )
                .await;
            }
        };
    let permits = StreamPermits {
        _global: global_permit,
        _user: user_permit,
    };
    let mtproto = entry.file_id.is_empty() || entry.file_size > BOT_API_MAX;
    if !mtproto {
        match serve_via_bot_api(&state, &entry, start, end, partial).await {
            Ok(upstream_body) => {
                state.metrics.record_backend(Backend::BotApi);
                response
                    .headers_mut()
                    .insert("x-tgfs-backend", HeaderValue::from_static("bot-api"));
                let metrics = Arc::clone(&state.metrics);
                let output = async_stream::stream! {
                    let mut stream = upstream_body.into_data_stream();
                    let started = std::time::Instant::now();
                    let mut bytes = 0u64;
                    let mut first = true;
                    let _permits = permits;
                    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                        match chunk {
                            Ok(data) => {
                                if first {
                                    first = false;
                                    metrics.record_first_byte(started.elapsed());
                                }
                                bytes = bytes.saturating_add(data.len() as u64);
                                yield Ok::<Bytes, io::Error>(data);
                            }
                            Err(error) => {
                                metrics.record_error(ErrorKind::Backend);
                                yield Err(io::Error::other(error.to_string()));
                                break;
                            }
                        }
                    }
                    metrics.record_transfer(Backend::BotApi, bytes, started.elapsed());
                };
                *response.body_mut() = Body::from_stream(output);
                state
                    .index
                    .record_access(
                        &token,
                        response.status().as_u16(),
                        content_length,
                        unix_now(),
                    )
                    .await;
                state.metrics.record_http_status(response.status().as_u16());
                info!(token = %entry.token, start, end, partial, "已通过 Bot API 开始传输");
                return response;
            }
            Err(error) => {
                warn!(token = %entry.token, %error, "Bot API 下载失败，回退到 MTProto");
                state.metrics.record_bot_api_fallback();
                state.metrics.record_error(ErrorKind::Backend);
            }
        }
    }
    let backend = Backend::MtProto;
    state.metrics.record_backend(backend);
    response
        .headers_mut()
        .insert("x-tgfs-backend", HeaderValue::from_static("mtproto"));
    let lease = match state.download_bots.acquire(&entry).await {
        Some(lease) => lease,
        None => {
            drop(permits);
            state.metrics.record_error(ErrorKind::Busy);
            return finish_entry_response(
                &state.index,
                &token,
                empty(StatusCode::SERVICE_UNAVAILABLE),
                0,
                &state.metrics,
            )
            .await;
        }
    };
    let client = lease.client().clone();
    let worker_index = lease.index();
    let worker_label = lease.label().to_owned();
    let Some((mut read_peer, mut read_message_id)) = lease.source(&entry).await else {
        drop((permits, lease));
        state.metrics.record_error(ErrorKind::Busy);
        return finish_entry_response(
            &state.index,
            &token,
            empty(StatusCode::SERVICE_UNAVAILABLE),
            0,
            &state.metrics,
        )
        .await;
    };
    info!(token = %entry.token, worker = %worker_label, start, end, partial, "开始流式传输");
    let notify_state = state.clone();
    let metrics_ref = Arc::clone(&state.metrics);
    let max_retries = settings.stream_max_retries;
    let stream_timeout = Duration::from_secs(settings.stream_timeout_sec.max(1));
    let chunk_size = settings.stream_chunk_size_bytes;
    let entry = Arc::new(entry);
    let output = stream! {
        let _permits = permits;
        let _lease = lease;
        let mut metrics = TransferMetrics::new(entry.token.clone(), worker_label.clone(), worker_index, backend, metrics_ref.clone());
        let mut offset = start;
        let mut retries = 0usize;
        let mut repaired = false;
        let mut cached_media: Option<Arc<Media>> = None;
        while offset <= end {
            let media = if let Some(media) = cached_media.as_ref() {
                Arc::clone(media)
            } else {
                let result = timeout(
                    stream_timeout,
                    load_message_media(&client, read_peer.clone(), read_message_id),
                ).await;
                match result {
                    Ok(Ok(media)) => {
                        retries = 0;
                        let media = Arc::new(media);
                        cached_media = Some(Arc::clone(&media));
                        media
                    }
                    Ok(Err(error)) => {
                        let text = error.to_string();
                        if worker_index == 0 && text.contains("CHANNEL_INVALID") && !repaired {
                            repaired = true;
                            if let Some(message_id) = repair_source_message(&client, &entry).await {
                                let mut fixed = (*entry).clone();
                                fixed.source_chat_id = fixed.owner_id;
                                fixed.source_message_id = message_id;
                                if let Err(error) = notify_state.index.insert(fixed).await {
                                    warn!(%error, token = %entry.token, "回写源消息索引失败");
                                }
                                read_peer = PeerId::user(entry.owner_id)
                                    .map(|peer| peer.to_ambient_ref())
                                    .unwrap_or(read_peer);
                                read_message_id = message_id;
                                cached_media = None;
                                info!(token = %entry.token, source_message_id = message_id, "已在读取失败后从发送者私聊重新定位原文件消息");
                                continue;
                            }
                        }
                        if retries >= max_retries {
                            let reason = format!("获取归档媒体失败：{error}");
                            error!(token = %entry.token, worker = %worker_label, message_id = read_message_id, %reason, "流式读取终止");
                            notify_owner(&notify_state, &entry, &reason).await;
                            metrics_ref.record_error(ErrorKind::Stream);
                            yield Err::<Bytes, io::Error>(io::Error::other(reason));
                            break;
                        }
                        retries += 1;
                        metrics_ref.record_mtproto_chunk_retry();
                        warn!(%error, token = %entry.token, worker = %worker_label, attempt = retries, "获取 Telegram 媒体信息失败，正在重试");
                        tokio::time::sleep(backoff(retries)).await;
                        continue;
                    }
                    Err(_) => {
                        if retries >= max_retries {
                            let reason = "Telegram 媒体信息请求超时".to_owned();
                            error!(token = %entry.token, worker = %worker_label, message_id = read_message_id, %reason, "流式读取终止");
                            notify_owner(&notify_state, &entry, &reason).await;
                            metrics_ref.record_error(ErrorKind::Stream);
                            yield Err::<Bytes, io::Error>(io::Error::new(io::ErrorKind::TimedOut, reason));
                            break;
                        }
                        retries += 1;
                        metrics_ref.record_mtproto_chunk_retry();
                        tokio::time::sleep(backoff(retries)).await;
                        continue;
                    }
                }
            };
            let downloadable = match media.as_ref() {
                Media::Document(_) | Media::Photo(_) | Media::Sticker(_) => media.as_ref(),
                _ => {
                    let reason = "归档消息中没有可下载的媒体";
                    error!(token = %entry.token, worker = %worker_label, message_id = read_message_id, reason, "流式读取终止");
                    notify_owner(&notify_state, &entry, reason).await;
                    metrics_ref.record_error(ErrorKind::Stream);
                    yield Err::<Bytes, io::Error>(io::Error::other(reason));
                    break;
                }
            };
            let aligned = (offset / chunk_size as u64) * chunk_size as u64;
            let skip_chunks = (aligned / chunk_size as u64) as i32;
            let discard = (offset - aligned) as usize;
            let mut iter = client.iter_download(downloadable)
                .chunk_size(chunk_size as i32)
                .skip_chunks(skip_chunks);
            let mut first = true;
            let mut download_error = None;
            loop {
                metrics_ref.record_mtproto_chunk_request();
                match timeout(stream_timeout, iter.next()).await {
                    Ok(Ok(Some(mut chunk))) => {
                        retries = 0;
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
                        metrics.bytes += chunk.len() as u64;
                        metrics.observe_first_byte();
                        yield Ok::<Bytes, io::Error>(Bytes::from(chunk));
                        if offset > end { break; }
                    }
                    Ok(Ok(None)) => {
                        download_error = Some("Telegram 媒体读取提前结束".to_owned());
                        break;
                    }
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
                    error!(token = %entry.token, worker = %worker_label, message_id = read_message_id, offset, %reason, "流式读取终止");
                    notify_owner(&notify_state, &entry, &reason).await;
                    metrics_ref.record_error(ErrorKind::Stream);
                    yield Err::<Bytes, io::Error>(io::Error::other(reason));
                    break;
                }
                retries += 1;
                metrics_ref.record_mtproto_chunk_retry();
                warn!(token = %entry.token, worker = %worker_label, offset, attempt = retries, %error, "Telegram 媒体下载失败，正在重试");
                tokio::time::sleep(backoff(retries)).await;
                continue;
            }
            let reason = "Telegram 返回的数据少于索引记录的文件大小";
            error!(token = %entry.token, worker = %worker_label, message_id = read_message_id, offset, reason, "流式读取终止");
            notify_owner(&notify_state, &entry, reason).await;
            metrics_ref.record_error(ErrorKind::Stream);
            yield Err::<Bytes, io::Error>(io::Error::new(io::ErrorKind::UnexpectedEof, reason));
            break;
        }
    };
    *response.body_mut() = Body::from_stream(output);
    state
        .index
        .record_access(
            &token,
            response.status().as_u16(),
            content_length,
            unix_now(),
        )
        .await;
    state.metrics.record_http_status(response.status().as_u16());
    response
}

fn link_error_status(error: LinkError) -> StatusCode {
    match error {
        LinkError::Expired => StatusCode::GONE,
        _ => StatusCode::UNAUTHORIZED,
    }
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

const BOT_API_MAX: u64 = 20 * 1024 * 1024;

static HTTP_CLIENT: OnceLock<Result<reqwest::Client, reqwest::Error>> = OnceLock::new();

fn shared_http_client() -> anyhow::Result<&'static reqwest::Client> {
    HTTP_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
        })
        .as_ref()
        .map_err(|error| anyhow::anyhow!("初始化 HTTP 客户端失败：{error}"))
}

fn acquire_stream_permit(
    active: &Arc<AtomicUsize>,
    configured_limit: usize,
) -> Option<StreamPermit> {
    let limit = configured_limit.max(1);
    loop {
        let current = active.load(Ordering::Acquire);
        if current >= limit {
            return None;
        }
        if active
            .compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(StreamPermit(Arc::clone(active)));
        }
        std::hint::spin_loop();
    }
}

/// 通过 Bot API 的 getFile + HTTP Range 拉取小文件，兼容旧索引中的 file_id。
/// 该路径只使用主 Bot 的 file_id；大文件仍统一走 MTProto 分片下载。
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
    let client = shared_http_client()?;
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
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        anyhow::bail!(
            "getFile 失败：{}",
            response
                .get("description")
                .and_then(|value| value.as_str())
                .unwrap_or("未知错误")
        );
    }
    let file_path = response
        .get("result")
        .and_then(|result| result.get("file_path"))
        .and_then(|value| value.as_str())
        .ok_or_else(|| anyhow::anyhow!("getFile 响应缺少 file_path"))?;
    let url = format!(
        "https://api.telegram.org/file/bot{}/{}",
        state.config.bot_token, file_path
    );
    let request = client.get(url);
    let request = if partial {
        request.header("Range", format!("bytes={start}-{end}"))
    } else {
        request
    };
    let upstream = request.send().await?;
    let expected_len = end.saturating_sub(start).saturating_add(1);
    let expected_status = if partial {
        reqwest::StatusCode::PARTIAL_CONTENT
    } else {
        reqwest::StatusCode::OK
    };
    if upstream.status() != expected_status {
        anyhow::bail!(
            "Bot API 文件下载返回状态 {}，期望 {}",
            upstream.status(),
            expected_status
        );
    }
    if partial {
        let expected_range = format!("bytes {start}-{end}/{}", entry.file_size);
        let actual_range = upstream
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok());
        if actual_range != Some(expected_range.as_str()) {
            anyhow::bail!(
                "Bot API 文件下载 Content-Range {:?}，期望 {}",
                actual_range,
                expected_range
            );
        }
    }
    if let Some(content_length) = upstream.content_length()
        && content_length != expected_len
    {
        anyhow::bail!(
            "Bot API 文件下载长度 {}，期望 {}",
            content_length,
            expected_len
        );
    }
    Ok(Body::from_stream(upstream.bytes_stream().map(|chunk| {
        chunk.map_err(|error| io::Error::other(error.to_string()))
    })))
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
    let client = match shared_http_client() {
        Ok(client) => client,
        Err(error) => {
            warn!(%error, "初始化失败通知 HTTP 客户端失败");
            return;
        }
    };
    match client.post(url).json(&payload).send().await {
        Ok(response) if !response.status().is_success() => {
            warn!(status = %response.status(), "发送失败通知到 Telegram 返回非成功状态");
        }
        Ok(_) => {}
        Err(error) => warn!(%error, "发送失败通知到 Telegram 失败"),
    }
}

#[cfg(test)]
mod tests {
    use super::{StreamQuery, content_disposition, link_error_status, parse_range};
    use crate::auth::{LinkError, LinkSigner, LinkVerification};
    use axum::http::{HeaderValue, StatusCode};

    #[test]
    fn signed_query_requires_valid_user_binding() {
        let signer = LinkSigner::new("stream-test-secret", 60, true, false).unwrap();
        let issued = signer.issue_at("token-1", Some(77), 1_000).unwrap();
        let query = StreamQuery {
            expires: Some(issued.expires_at.to_string()),
            sig: Some(issued.signature),
            uid: Some("77".to_owned()),
        };
        assert_eq!(
            signer.verify_at(
                "token-1",
                query.expires.as_deref(),
                query.sig.as_deref(),
                query.uid.as_deref().and_then(|id| id.parse().ok()),
                1_010,
            ),
            Ok(LinkVerification::Valid)
        );
        assert_eq!(
            signer.verify_at(
                "token-1",
                query.expires.as_deref(),
                query.sig.as_deref(),
                Some(78),
                1_010,
            ),
            Err(LinkError::InvalidSignature)
        );
        assert_eq!(link_error_status(LinkError::Expired), StatusCode::GONE);
        assert_eq!(
            link_error_status(LinkError::InvalidSignature),
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn range_diagnostics_preserve_single_range_semantics() {
        assert_eq!(
            parse_range(Some(&HeaderValue::from_static("bytes=4-9")), 10),
            Ok(Some((4, 9)))
        );
        assert_eq!(
            parse_range(Some(&HeaderValue::from_static("bytes=-3")), 10),
            Ok(Some((7, 9)))
        );
        assert!(parse_range(Some(&HeaderValue::from_static("bytes=0-1,4-5")), 10).is_err());
        assert!(parse_range(Some(&HeaderValue::from_static("bytes=10-")), 10).is_err());
    }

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
