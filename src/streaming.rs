use crate::{
    AppState,
    auth::{LinkError, LinkSigner, LinkVerification, StreamPermit as UserStreamPermit},
    download_bots::{DownloadBotPool, DownloadLease},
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
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::{sleep, timeout};
use tracing::{error, info, warn};

const STREAM_QUEUE_WAIT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamPermitError {
    /// 同一文件的并发连接已达到公平份额。
    PerToken,
    /// 全局流并发已满，排队等待超时。
    Global,
}

/// 全局流并发与单文件公平份额。
///
/// 单个文件（包括被下载器拆成多条 Range 的请求）最多占用约三分之二并发，
/// 且始终为其他资源保留至少一个并发位，避免一个资源把全部许可占满后其他资源只能得到 503。
pub struct StreamTracker {
    active: AtomicUsize,
    per_token: Mutex<HashMap<String, usize>>,
}

impl StreamTracker {
    pub fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            per_token: Mutex::new(HashMap::new()),
        }
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    fn release_token(&self, token: &str) {
        let mut counts = self
            .per_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let remove = match counts.get_mut(token) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if remove {
            counts.remove(token);
        }
    }

    fn try_acquire(
        self: &Arc<Self>,
        token: &str,
        global_limit: usize,
        per_token_limit: usize,
    ) -> Result<StreamPermit, StreamPermitError> {
        let global_limit = global_limit.max(1);
        let per_token_limit = per_token_limit.max(1).min(global_limit);
        {
            let mut counts = self
                .per_token
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let current = counts.get(token).copied().unwrap_or(0);
            if current >= per_token_limit {
                return Err(StreamPermitError::PerToken);
            }
            counts.insert(token.to_owned(), current + 1);
        }
        let mut current = self.active.load(Ordering::Acquire);
        loop {
            if current >= global_limit {
                self.release_token(token);
                return Err(StreamPermitError::Global);
            }
            match self.active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(StreamPermit {
                        tracker: Arc::clone(self),
                        token: token.to_owned(),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

impl Default for StreamTracker {
    fn default() -> Self {
        Self::new()
    }
}

struct StreamPermit {
    tracker: Arc<StreamTracker>,
    token: String,
}

impl Drop for StreamPermit {
    fn drop(&mut self) {
        self.tracker.active.fetch_sub(1, Ordering::AcqRel);
        self.tracker.release_token(&self.token);
    }
}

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
        .route("/player/{token}", get(player_get))
        .route("/metrics", get(metrics_get))
        .route("/health", get(|| async { "ok" }))
        .with_state(state)
}

async fn player_get(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(query): Query<StreamQuery>,
) -> Response<Body> {
    state.metrics.record_endpoint(Endpoint::Player);
    let Some(entry) = state.index.lookup(&token).await else {
        state.metrics.record_error(ErrorKind::NotFound);
        return finish_response(empty(StatusCode::NOT_FOUND), &state.metrics);
    };
    let settings = state.admin.snapshot().await;
    let user_id = query
        .uid
        .as_deref()
        .and_then(|value| value.parse::<i64>().ok());
    if let Some(signer) =
        LinkSigner::from_settings(state.config.signing_secret.as_deref(), &settings)
    {
        if let Err(error) = signer.verify(
            &token,
            query.expires.as_deref(),
            query.sig.as_deref(),
            user_id,
        ) {
            state.metrics.record_error(match error {
                LinkError::Expired | LinkError::InvalidExpiry => ErrorKind::ExpiredLink,
                _ => ErrorKind::Unauthorized,
            });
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
    if !settings.stream_enabled {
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

    let query_string = stream_query_string(&query);
    let stream_url = format!(
        "{}/stream/{token}{query_string}",
        state.config.public_url.trim_end_matches('/')
    );
    let download_url = settings.download_enabled.then(|| {
        format!(
            "{}/download/{token}{query_string}",
            state.config.public_url.trim_end_matches('/')
        )
    });
    let html = player_document(&entry, &token, &stream_url, download_url.as_deref());
    let mut response = Response::new(Body::from(html));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
    );
    finish_entry_response(&state.index, &token, response, 0, &state.metrics).await
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes == 0 {
        return "0 B".to_owned();
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn stream_query_string(query: &StreamQuery) -> String {
    let mut pairs = Vec::new();
    if let Some(expires) = &query.expires {
        pairs.push(format!("expires={}", urlencoding::encode(expires)));
    }
    if let Some(signature) = &query.sig {
        pairs.push(format!("sig={}", urlencoding::encode(signature)));
    }
    if let Some(uid) = &query.uid {
        pairs.push(format!("uid={}", urlencoding::encode(uid)));
    }
    if pairs.is_empty() {
        String::new()
    } else {
        format!("?{}", pairs.join("&"))
    }
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn discard_prefix(chunk: &mut Vec<u8>, pending: &mut usize) -> bool {
    let discard = (*pending).min(chunk.len());
    chunk.drain(..discard);
    *pending -= discard;
    chunk.is_empty()
}

fn player_document(
    entry: &FileEntry,
    token: &str,
    stream_url: &str,
    download_url: Option<&str>,
) -> String {
    let title = html_escape(&entry.file_name);
    let mime = html_escape(&entry.mime_type);
    let source = html_escape(stream_url);
    let token_attr = html_escape(token);
    let download = download_url
        .map(|url| {
            format!(
                "<a class=\"download\" href=\"{}\">下载文件</a>",
                html_escape(url)
            )
        })
        .unwrap_or_default();
    let size = human_size(entry.file_size);
    format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title>
<style>
:root{{color-scheme:dark;font:16px/1.5 system-ui,sans-serif;background:#10131a;color:#f4f6fb}}*{{box-sizing:border-box}}body{{margin:0;min-height:100vh;display:grid;place-items:center;padding:24px}}main{{width:min(100%,960px)}}h1{{font-size:clamp(1.1rem,3vw,1.7rem);overflow-wrap:anywhere}}.meta{{color:#aab3c3;font-size:.9rem;margin:.5rem 0 1rem}}video{{display:block;width:100%;max-height:75vh;background:#000;border-radius:12px}}.controls{{display:flex;align-items:center;gap:12px;flex-wrap:wrap;margin-top:14px}}button,.download{{border:0;border-radius:8px;padding:10px 14px;background:#283246;color:#fff;text-decoration:none;cursor:pointer}}button:focus-visible,.download:focus-visible{{outline:2px solid #8cb4ff}}select{{background:#283246;color:#fff;border:0;border-radius:8px;padding:10px}}#status{{color:#aab3c3;margin-left:auto}}
</style>
</head>
<body><main>
<h1>{title}</h1><p class="meta">{size} · {mime}</p>
<video id="player" controls playsinline preload="metadata" src="{source}" data-token="{token_attr}"></video>
<div class="controls"><button id="back" type="button">后退 10 秒</button><button id="forward" type="button">前进 10 秒</button><label>速度 <select id="speed"><option>0.5</option><option>0.75</option><option selected>1</option><option>1.25</option><option>1.5</option><option>2</option></select></label><button id="fullscreen" type="button">全屏</button>{download}<span id="status" role="status">正在加载媒体信息</span></div>
</main>
<script>
(()=>{{const v=document.getElementById('player'), key='tgfs-player:'+v.dataset.token, status=document.getElementById('status');let restored=false;v.addEventListener('loadedmetadata',()=>{{if(!restored){{restored=true;try{{const p=Number(localStorage.getItem(key));if(Number.isFinite(p)&&p>0&&p<v.duration-2)v.currentTime=p}}catch(_){{}}}}status.textContent=Number.isFinite(v.duration)?'时长 '+Math.floor(v.duration/60)+':'+String(Math.floor(v.duration%60)).padStart(2,'0'):'媒体已就绪'}});let saveTimer;v.addEventListener('timeupdate',()=>{{clearTimeout(saveTimer);saveTimer=setTimeout(()=>{{try{{localStorage.setItem(key,String(v.currentTime))}}catch(_){{}}}},500)}});document.getElementById('speed').addEventListener('change',e=>{{v.playbackRate=Number(e.target.value)}});document.getElementById('back').addEventListener('click',()=>{{v.currentTime=Math.max(0,v.currentTime-10)}});document.getElementById('forward').addEventListener('click',()=>{{v.currentTime=Math.min(v.duration||Infinity,v.currentTime+10)}});document.getElementById('fullscreen').addEventListener('click',()=>{{if(v.requestFullscreen)v.requestFullscreen();else if(v.webkitEnterFullscreen)v.webkitEnterFullscreen()}});v.addEventListener('error',()=>{{status.textContent='播放失败，请稍后重试或下载文件'}});document.addEventListener('keydown',e=>{{if(e.target instanceof HTMLInputElement||e.target instanceof HTMLSelectElement)return;if(e.key==='ArrowLeft')v.currentTime=Math.max(0,v.currentTime-10);if(e.key==='ArrowRight')v.currentTime=Math.min(v.duration||Infinity,v.currentTime+10)}})}})();
</script></body></html>"#
    )
}

async fn metrics_get(State(state): State<AppState>) -> Response<Body> {
    state.metrics.record_endpoint(Endpoint::Metrics);
    let text = state.metrics.render(
        state.stream_active.active() as u64,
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
    let per_token_limit = (settings.stream_concurrency * 2 / 3)
        .max(2)
        .min(settings.stream_concurrency.saturating_sub(1).max(1));
    let global_permit = match acquire_stream_permit(
        &state.stream_active,
        &entry.token,
        settings.stream_concurrency,
        per_token_limit,
    )
    .await
    {
        Ok(permit) => permit,
        Err(StreamPermitError::PerToken) => {
            drop(user_permit);
            warn!(token = %entry.token, limit = per_token_limit, "同一文件的并发连接已达公平份额");
            state.metrics.record_error(ErrorKind::Busy);
            return finish_entry_response(
                &state.index,
                &token,
                busy_response(StatusCode::TOO_MANY_REQUESTS),
                0,
                &state.metrics,
            )
            .await;
        }
        Err(StreamPermitError::Global) => {
            drop(user_permit);
            warn!(token = %entry.token, limit = settings.stream_concurrency, "全局流并发排队超时");
            state.metrics.record_error(ErrorKind::Busy);
            return finish_entry_response(
                &state.index,
                &token,
                busy_response(StatusCode::SERVICE_UNAVAILABLE),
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
    let initial_lease = match state.download_bots.acquire(&entry).await {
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
    let worker_index = initial_lease.index();
    let worker_label = initial_lease.label().to_owned();
    let Some((mut read_peer, mut read_message_id)) = initial_lease.source(&entry).await else {
        drop((permits, initial_lease));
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
        let mut active_lease = Some(initial_lease);
        let mut excluded_bot_ids = vec![active_lease.as_ref().unwrap().bot_id()];
        let mut metrics = TransferMetrics::new(entry.token.clone(), worker_label.clone(), worker_index, backend, metrics_ref.clone());
        let mut offset = start;
        let mut retries = 0usize;
        let mut repaired = false;
        while offset <= end {
            let active = active_lease.as_ref().expect("active worker lease");
            let client = active.client().clone();
            let result = timeout(
                stream_timeout,
                load_message_media(&client, read_peer.clone(), read_message_id),
            ).await;
            let media = match result {
                Ok(Ok(media)) => Arc::new(media),
                Ok(Err(error)) => {
                    let text = error.to_string();
                    if active.index() == 0 && text.contains("CHANNEL_INVALID") && !repaired {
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
                            continue;
                        }
                    }
                    if retries < max_retries {
                        retries += 1;
                        metrics_ref.record_mtproto_chunk_retry();
                        warn!(%error, token = %entry.token, worker = %active.label(), attempt = retries, "获取 Telegram 媒体信息失败，正在重试");
                        tokio::time::sleep(backoff(retries)).await;
                        continue;
                    }
                    active.mark_failed();
                    match acquire_next_source(&notify_state.download_bots, &entry, &mut excluded_bot_ids, &metrics_ref).await {
                        Some((next, peer, message_id)) => {
                            warn!(token = %entry.token, worker = next.label(), offset, "媒体信息读取失败，切换工作器并从当前 Range 偏移续传");
                            read_peer = peer;
                            read_message_id = message_id;
                            retries = 0;
                            repaired = false;
                            active_lease = Some(next);
                            continue;
                        }
                        None => {
                            let reason = format!("所有媒体工作器均已失败：{error}");
                            notify_owner(&notify_state, &entry, &reason).await;
                            metrics_ref.record_error(ErrorKind::Stream);
                            yield Err::<Bytes, io::Error>(io::Error::other(reason));
                            break;
                        }
                    }
                }
                Err(_) => {
                    let error = "Telegram 媒体信息读取超时";
                    if retries < max_retries {
                        retries += 1;
                        metrics_ref.record_mtproto_chunk_retry();
                        tokio::time::sleep(backoff(retries)).await;
                        continue;
                    }
                    active.mark_failed();
                    match acquire_next_source(&notify_state.download_bots, &entry, &mut excluded_bot_ids, &metrics_ref).await {
                        Some((next, peer, message_id)) => {
                            warn!(token = %entry.token, worker = next.label(), offset, "媒体信息读取超时，切换工作器并从当前 Range 偏移续传");
                            read_peer = peer;
                            read_message_id = message_id;
                            retries = 0;
                            repaired = false;
                            active_lease = Some(next);
                            continue;
                        }
                        None => {
                            let reason = format!("所有媒体工作器均已失败：{error}");
                            notify_owner(&notify_state, &entry, &reason).await;
                            metrics_ref.record_error(ErrorKind::Stream);
                            yield Err::<Bytes, io::Error>(io::Error::new(io::ErrorKind::TimedOut, reason));
                            break;
                        }
                    }
                }
            };
            let downloadable = match media.as_ref() {
                Media::Document(_) | Media::Photo(_) | Media::Sticker(_) => media.as_ref(),
                _ => {
                    let reason = "归档消息中没有可下载的媒体";
                    error!(token = %entry.token, worker = %active_lease.as_ref().unwrap().label(), message_id = read_message_id, reason, "流式读取终止");
                    notify_owner(&notify_state, &entry, reason).await;
                    metrics_ref.record_error(ErrorKind::Stream);
                    yield Err::<Bytes, io::Error>(io::Error::other(reason));
                    break;
                }
            };
            let aligned = (offset / chunk_size as u64) * chunk_size as u64;
            let skip_chunks = (aligned / chunk_size as u64) as i32;
            let discard = (offset - aligned) as usize;
            let current_client = active_lease.as_ref().unwrap().client().clone();
            let mut iter = current_client.iter_download(downloadable)
                .chunk_size(chunk_size as i32)
                .skip_chunks(skip_chunks);
            let mut discard_remaining = discard;
            let mut retry_same_worker = false;
            let mut switch_worker = false;
            let mut download_error = None;
            loop {
                metrics_ref.record_mtproto_chunk_request();
                match timeout(stream_timeout, iter.next()).await {
                    Ok(Ok(Some(mut chunk))) => {
                        retries = 0;
                        if discard_prefix(&mut chunk, &mut discard_remaining) {
                            continue;
                        }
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
                        if retries < max_retries {
                            retries += 1;
                            metrics_ref.record_mtproto_chunk_retry();
                            warn!(token = %entry.token, offset, attempt = retries, "Telegram 媒体读取提前结束，正在重试");
                            tokio::time::sleep(backoff(retries)).await;
                            retry_same_worker = true;
                        } else {
                            switch_worker = true;
                        }
                        break;
                    }
                    Ok(Err(error)) => {
                        download_error = Some(error.to_string());
                        if retries < max_retries {
                            retries += 1;
                            metrics_ref.record_mtproto_chunk_retry();
                            warn!(%error, token = %entry.token, offset, attempt = retries, "Telegram 媒体下载失败，正在重试");
                            tokio::time::sleep(backoff(retries)).await;
                            retry_same_worker = true;
                        } else {
                            switch_worker = true;
                        }
                        break;
                    }
                    Err(_) => {
                        download_error = Some("Telegram 媒体读取超时".to_owned());
                        if retries < max_retries {
                            retries += 1;
                            metrics_ref.record_mtproto_chunk_retry();
                            warn!(token = %entry.token, offset, attempt = retries, "Telegram 媒体下载超时，正在重试");
                            tokio::time::sleep(backoff(retries)).await;
                            retry_same_worker = true;
                        } else {
                            switch_worker = true;
                        }
                        break;
                    }
                }
            }
            if offset > end {
                break;
            }
            if retry_same_worker {
                continue;
            }
            if switch_worker {
                if let Some(old) = active_lease.take() { old.mark_failed(); }
                match acquire_next_source(&notify_state.download_bots, &entry, &mut excluded_bot_ids, &metrics_ref).await {
                    Some((next, peer, message_id)) => {
                        warn!(token = %entry.token, worker = next.label(), offset, "媒体分片读取失败，切换工作器并从当前 Range 偏移续传");
                        read_peer = peer;
                        read_message_id = message_id;
                        retries = 0;
                        repaired = false;
                        active_lease = Some(next);
                        continue;
                    }
                    None => {
                        let reason = format!(
                            "所有媒体工作器均已失败：{}",
                            download_error
                                .as_deref()
                                .unwrap_or("Telegram 分片读取失败")
                        );
                        notify_owner(&notify_state, &entry, &reason).await;
                        metrics_ref.record_error(ErrorKind::Stream);
                        yield Err::<Bytes, io::Error>(io::Error::other(reason));
                        break;
                    }
                }
            }
            if let Some(error) = download_error {
                if let Some(active) = active_lease.as_ref() { active.mark_failed(); }
                let reason = format!("Telegram 媒体读取失败：{error}");
                notify_owner(&notify_state, &entry, &reason).await;
                metrics_ref.record_error(ErrorKind::Stream);
                yield Err::<Bytes, io::Error>(io::Error::other(reason));
                break;
            }
            let reason = "Telegram 返回的数据少于索引记录的文件大小";
            if let Some(active) = active_lease.as_ref() { active.mark_failed(); }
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

async fn acquire_next_source(
    pool: &DownloadBotPool,
    entry: &FileEntry,
    excluded_bot_ids: &mut Vec<i64>,
    metrics: &Metrics,
) -> Option<(DownloadLease, PeerRef, i32)> {
    loop {
        let lease = pool.acquire_excluding(entry, excluded_bot_ids).await?;
        let bot_id = lease.bot_id();
        excluded_bot_ids.push(bot_id);
        if let Some((peer, message_id)) = lease.source(entry).await {
            metrics.record_worker_failover();
            return Some((lease, peer, message_id));
        }
        lease.mark_failed();
    }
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

async fn acquire_stream_permit(
    tracker: &Arc<StreamTracker>,
    token: &str,
    global_limit: usize,
    per_token_limit: usize,
) -> Result<StreamPermit, StreamPermitError> {
    let deadline = Instant::now() + STREAM_QUEUE_WAIT;
    loop {
        match tracker.try_acquire(token, global_limit, per_token_limit) {
            Ok(permit) => return Ok(permit),
            // 同一文件的并发请求不排队，避免下载器用大量连接拖住整个队列。
            Err(StreamPermitError::PerToken) => return Err(StreamPermitError::PerToken),
            Err(StreamPermitError::Global) => {
                if Instant::now() >= deadline {
                    return Err(StreamPermitError::Global);
                }
                sleep(Duration::from_millis(50)).await;
            }
        }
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

fn busy_response(status: StatusCode) -> Response<Body> {
    let mut response = empty(status);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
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
    use super::{
        StreamPermitError, StreamQuery, StreamTracker, content_disposition, discard_prefix,
        html_escape, link_error_status, parse_range, player_document, stream_query_string,
    };
    use crate::auth::{LinkError, LinkSigner, LinkVerification};
    use axum::http::{HeaderValue, StatusCode};
    use std::sync::Arc;

    #[test]
    fn range_resume_discards_prefix_across_short_upstream_chunks() {
        let mut pending = 1_000;
        let mut first = vec![1; 500];
        assert!(discard_prefix(&mut first, &mut pending));
        assert!(first.is_empty());
        assert_eq!(pending, 500);

        let mut second = vec![2; 600];
        assert!(!discard_prefix(&mut second, &mut pending));
        assert_eq!(pending, 0);
        assert_eq!(second, vec![2; 100]);
    }

    #[test]
    fn player_page_escapes_metadata_and_keeps_signed_range_sources() {
        let entry = crate::store::FileEntry {
            token: "token-1".to_owned(),
            channel_message_id: 1,
            file_name: "<video>&\".mp4".to_owned(),
            file_size: 2048,
            mime_type: "video/mp4".to_owned(),
            file_unique_id: "unique".to_owned(),
            owner_id: 1,
            source_chat_id: 1,
            source_message_id: 1,
            file_id: String::new(),
            expires_at: None,
            revoked_at: None,
            access: Default::default(),
        };
        let query = StreamQuery {
            expires: Some("1700000000".into()),
            sig: Some("a&b".into()),
            uid: Some("7".into()),
        };
        let query_string = stream_query_string(&query);
        assert_eq!(query_string, "?expires=1700000000&sig=a%26b&uid=7");
        let page = player_document(
            &entry,
            "token-1",
            &format!("https://media.example/stream/token-1{query_string}"),
            Some("https://media.example/download/token-1?sig=a%26b"),
        );
        assert!(page.contains("<video id=\"player\" controls playsinline preload=\"metadata\""));
        assert!(page.contains("&lt;video&gt;&amp;&quot;.mp4"));
        assert!(page.contains("/stream/token-1?expires=1700000000&amp;sig=a%26b&amp;uid=7"));
        assert!(page.contains("localStorage"));
        assert!(page.contains("playbackRate"));
        assert!(page.contains("下载文件"));
        assert!(html_escape("'\"<&>") == "&#39;&quot;&lt;&amp;&gt;");
    }

    #[test]
    fn player_document_omits_disabled_download_link() {
        let entry = crate::store::FileEntry {
            token: "t".into(),
            channel_message_id: 1,
            file_name: "clip.mp4".into(),
            file_size: 0,
            mime_type: "video/mp4".into(),
            file_unique_id: "u".into(),
            owner_id: 1,
            source_chat_id: 1,
            source_message_id: 1,
            file_id: String::new(),
            expires_at: None,
            revoked_at: None,
            access: Default::default(),
        };
        let page = player_document(&entry, "t", "/stream/t", None);
        assert!(!page.contains("class=\"download\""));
        assert!(page.contains("video/mp4"));
    }

    #[test]
    fn signed_query_is_url_encoded_without_losing_fields() {
        let query = StreamQuery {
            expires: Some("100".into()),
            sig: Some("x/y?z".into()),
            uid: None,
        };
        assert_eq!(stream_query_string(&query), "?expires=100&sig=x%2Fy%3Fz");
    }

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
    fn stream_tracker_keeps_one_file_from_starving_others() {
        let tracker = Arc::new(StreamTracker::new());
        let mut first_file = Vec::new();
        for _ in 0..6 {
            first_file.push(tracker.try_acquire("a", 12, 6).unwrap());
        }
        assert_eq!(tracker.active(), 6);
        assert!(matches!(
            tracker.try_acquire("a", 12, 6),
            Err(StreamPermitError::PerToken)
        ));

        // 另一个资源仍能拿到许可，不会被同一文件的 6 条连接拖死。
        let other = tracker.try_acquire("b", 12, 6).unwrap();
        assert_eq!(tracker.active(), 7);

        drop(first_file);
        assert_eq!(tracker.active(), 1);
        drop(other);
        assert_eq!(tracker.active(), 0);
    }

    #[test]
    fn stream_tracker_enforces_global_limit_after_wait() {
        let tracker = Arc::new(StreamTracker::new());
        let _first = tracker.try_acquire("a", 2, 1).unwrap();
        let _second = tracker.try_acquire("b", 2, 1).unwrap();
        assert!(matches!(
            tracker.try_acquire("c", 2, 1),
            Err(StreamPermitError::Global)
        ));
        assert_eq!(tracker.active(), 2);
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
