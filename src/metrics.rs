use std::{
    fmt::Write as _,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// Low-overhead process metrics exposed by the HTTP `/metrics` endpoint.
///
/// The counters intentionally avoid token, filename, user, and error-string labels. Those
/// values are high-cardinality and remain available in structured logs instead.
#[derive(Default)]
pub struct Metrics {
    stream_requests_total: AtomicU64,
    download_requests_total: AtomicU64,
    metrics_requests_total: AtomicU64,
    player_requests_total: AtomicU64,
    worker_health_checks_total: AtomicU64,
    worker_health_failures_total: AtomicU64,
    worker_failovers_total: AtomicU64,
    http_status_200_total: AtomicU64,
    http_status_206_total: AtomicU64,
    http_status_404_total: AtomicU64,
    http_status_401_total: AtomicU64,
    http_status_410_total: AtomicU64,
    http_status_416_total: AtomicU64,
    http_status_429_total: AtomicU64,
    http_status_503_total: AtomicU64,
    http_status_other_total: AtomicU64,
    range_requests_total: AtomicU64,
    range_bytes_total: AtomicU64,
    range_invalid_total: AtomicU64,
    backend_bot_api_total: AtomicU64,
    backend_mtproto_total: AtomicU64,
    bot_api_fallback_total: AtomicU64,
    first_byte_observations_total: AtomicU64,
    first_byte_seconds_nanos_total: AtomicU64,
    mtproto_chunk_requests_total: AtomicU64,
    mtproto_chunk_retries_total: AtomicU64,
    transfer_completed_bot_api_total: AtomicU64,
    transfer_completed_mtproto_total: AtomicU64,
    transfer_bytes_bot_api_total: AtomicU64,
    transfer_bytes_mtproto_total: AtomicU64,
    transfer_seconds_bot_api_nanos_total: AtomicU64,
    transfer_seconds_mtproto_nanos_total: AtomicU64,
    error_not_found_total: AtomicU64,
    error_unauthorized_total: AtomicU64,
    error_expired_link_total: AtomicU64,
    error_paused_total: AtomicU64,
    error_disabled_total: AtomicU64,
    error_invalid_range_total: AtomicU64,
    error_busy_total: AtomicU64,
    error_backend_total: AtomicU64,
    error_stream_total: AtomicU64,
}

#[derive(Clone, Copy)]
pub enum Endpoint {
    Stream,
    Download,
    Metrics,
    Player,
}

#[derive(Clone, Copy)]
pub enum Backend {
    BotApi,
    MtProto,
}

#[derive(Clone, Copy)]
pub enum ErrorKind {
    NotFound,
    Paused,
    Disabled,
    InvalidRange,
    Unauthorized,
    ExpiredLink,
    Busy,
    Backend,
    Stream,
}

impl Metrics {
    pub fn record_endpoint(&self, endpoint: Endpoint) {
        match endpoint {
            Endpoint::Stream => increment(&self.stream_requests_total),
            Endpoint::Download => increment(&self.download_requests_total),
            Endpoint::Metrics => increment(&self.metrics_requests_total),
            Endpoint::Player => increment(&self.player_requests_total),
        }
    }

    pub fn record_worker_health_check(&self, healthy: bool) {
        increment(&self.worker_health_checks_total);
        if !healthy {
            increment(&self.worker_health_failures_total);
        }
    }

    pub fn record_worker_failover(&self) {
        increment(&self.worker_failovers_total);
    }

    pub fn record_http_status(&self, status: u16) {
        match status {
            200 => increment(&self.http_status_200_total),
            206 => increment(&self.http_status_206_total),
            404 => increment(&self.http_status_404_total),
            401 => increment(&self.http_status_401_total),
            410 => increment(&self.http_status_410_total),
            416 => increment(&self.http_status_416_total),
            429 => increment(&self.http_status_429_total),
            503 => increment(&self.http_status_503_total),
            _ => increment(&self.http_status_other_total),
        }
    }

    pub fn record_range(&self, bytes: u64) {
        increment(&self.range_requests_total);
        self.range_bytes_total.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn record_invalid_range(&self) {
        increment(&self.range_invalid_total);
    }

    pub fn record_backend(&self, backend: Backend) {
        match backend {
            Backend::BotApi => increment(&self.backend_bot_api_total),
            Backend::MtProto => increment(&self.backend_mtproto_total),
        }
    }

    pub fn record_bot_api_fallback(&self) {
        increment(&self.bot_api_fallback_total);
    }

    pub fn record_first_byte(&self, elapsed: Duration) {
        increment(&self.first_byte_observations_total);
        self.first_byte_seconds_nanos_total.fetch_add(
            elapsed.as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }

    pub fn record_mtproto_chunk_request(&self) {
        increment(&self.mtproto_chunk_requests_total);
    }

    pub fn record_mtproto_chunk_retry(&self) {
        increment(&self.mtproto_chunk_retries_total);
    }

    pub fn record_transfer(&self, backend: Backend, bytes: u64, elapsed: Duration) {
        let nanos = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        match backend {
            Backend::BotApi => {
                increment(&self.transfer_completed_bot_api_total);
                self.transfer_bytes_bot_api_total
                    .fetch_add(bytes, Ordering::Relaxed);
                self.transfer_seconds_bot_api_nanos_total
                    .fetch_add(nanos, Ordering::Relaxed);
            }
            Backend::MtProto => {
                increment(&self.transfer_completed_mtproto_total);
                self.transfer_bytes_mtproto_total
                    .fetch_add(bytes, Ordering::Relaxed);
                self.transfer_seconds_mtproto_nanos_total
                    .fetch_add(nanos, Ordering::Relaxed);
            }
        }
    }

    pub fn record_error(&self, kind: ErrorKind) {
        match kind {
            ErrorKind::NotFound => increment(&self.error_not_found_total),
            ErrorKind::Unauthorized => increment(&self.error_unauthorized_total),
            ErrorKind::ExpiredLink => increment(&self.error_expired_link_total),
            ErrorKind::Paused => increment(&self.error_paused_total),
            ErrorKind::Disabled => increment(&self.error_disabled_total),
            ErrorKind::InvalidRange => increment(&self.error_invalid_range_total),
            ErrorKind::Busy => increment(&self.error_busy_total),
            ErrorKind::Backend => increment(&self.error_backend_total),
            ErrorKind::Stream => increment(&self.error_stream_total),
        }
    }

    /// Render Prometheus text exposition. All labels are fixed, keeping this operation
    /// allocation-only and safe to call on every scrape without a registry lock.
    pub fn render(&self, active_streams: u64, media_workers: usize) -> String {
        let mut output = String::with_capacity(4096);
        line(
            &mut output,
            "tg_filestream_stream_active",
            "gauge",
            "当前活跃流响应数",
            active_streams,
        );
        line(
            &mut output,
            "tg_filestream_media_workers",
            "gauge",
            "已配置的媒体工作器数量",
            media_workers as u64,
        );
        line(
            &mut output,
            "tg_filestream_stream_requests_total",
            "counter",
            "在线播放请求数",
            self.stream_requests_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_download_requests_total",
            "counter",
            "下载请求数",
            self.download_requests_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_metrics_requests_total",
            "counter",
            "指标抓取请求数",
            self.metrics_requests_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_player_requests_total",
            "counter",
            "播放器页面请求数",
            self.player_requests_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_worker_health_checks_total",
            "counter",
            "分流 Bot 健康检查次数",
            self.worker_health_checks_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_worker_health_failures_total",
            "counter",
            "分流 Bot 健康检查失败次数",
            self.worker_health_failures_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_worker_failovers_total",
            "counter",
            "流传输切换分流 Bot 次数",
            self.worker_failovers_total.load(Ordering::Relaxed),
        );

        let _ = writeln!(
            output,
            "# HELP tg_filestream_http_responses_total HTTP 响应状态码计数"
        );
        let _ = writeln!(output, "# TYPE tg_filestream_http_responses_total counter");
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "200",
            self.http_status_200_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "206",
            self.http_status_206_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "404",
            self.http_status_404_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "401",
            self.http_status_401_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "410",
            self.http_status_410_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "416",
            self.http_status_416_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "429",
            self.http_status_429_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "503",
            self.http_status_503_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_http_responses_total",
            "status",
            "other",
            self.http_status_other_total.load(Ordering::Relaxed),
        );

        line(
            &mut output,
            "tg_filestream_range_requests_total",
            "counter",
            "有效 HTTP Range 请求数",
            self.range_requests_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_range_bytes_total",
            "counter",
            "有效 HTTP Range 请求的字节数",
            self.range_bytes_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_range_invalid_total",
            "counter",
            "无效 HTTP Range 请求数",
            self.range_invalid_total.load(Ordering::Relaxed),
        );

        let _ = writeln!(
            output,
            "# HELP tg_filestream_download_backend_total 成功选择的下载后端数"
        );
        let _ = writeln!(
            output,
            "# TYPE tg_filestream_download_backend_total counter"
        );
        labeled(
            &mut output,
            "tg_filestream_download_backend_total",
            "backend",
            "bot_api",
            self.backend_bot_api_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_download_backend_total",
            "backend",
            "mtproto",
            self.backend_mtproto_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_bot_api_fallback_total",
            "counter",
            "Bot API 回退到 MTProto 的次数",
            self.bot_api_fallback_total.load(Ordering::Relaxed),
        );

        line(
            &mut output,
            "tg_filestream_first_byte_observations_total",
            "counter",
            "首字节观测次数",
            self.first_byte_observations_total.load(Ordering::Relaxed),
        );
        line_seconds(
            &mut output,
            "tg_filestream_first_byte_seconds_sum",
            "首字节耗时总和（秒）",
            self.first_byte_seconds_nanos_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_mtproto_chunk_requests_total",
            "counter",
            "MTProto 分片读取尝试次数",
            self.mtproto_chunk_requests_total.load(Ordering::Relaxed),
        );
        line(
            &mut output,
            "tg_filestream_mtproto_chunk_retries_total",
            "counter",
            "MTProto 分片重试次数",
            self.mtproto_chunk_retries_total.load(Ordering::Relaxed),
        );

        let _ = writeln!(
            output,
            "# HELP tg_filestream_transfers_completed_total 完成或断开传输数"
        );
        let _ = writeln!(
            output,
            "# TYPE tg_filestream_transfers_completed_total counter"
        );
        labeled(
            &mut output,
            "tg_filestream_transfers_completed_total",
            "backend",
            "bot_api",
            self.transfer_completed_bot_api_total
                .load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_transfers_completed_total",
            "backend",
            "mtproto",
            self.transfer_completed_mtproto_total
                .load(Ordering::Relaxed),
        );
        let _ = writeln!(
            output,
            "# HELP tg_filestream_transfer_bytes_total 传输字节数"
        );
        let _ = writeln!(output, "# TYPE tg_filestream_transfer_bytes_total counter");
        labeled(
            &mut output,
            "tg_filestream_transfer_bytes_total",
            "backend",
            "bot_api",
            self.transfer_bytes_bot_api_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_transfer_bytes_total",
            "backend",
            "mtproto",
            self.transfer_bytes_mtproto_total.load(Ordering::Relaxed),
        );
        let _ = writeln!(
            output,
            "# HELP tg_filestream_transfer_seconds_sum 传输耗时总和（秒）"
        );
        let _ = writeln!(output, "# TYPE tg_filestream_transfer_seconds_sum counter");
        labeled_seconds(
            &mut output,
            "tg_filestream_transfer_seconds_sum",
            "backend",
            "bot_api",
            self.transfer_seconds_bot_api_nanos_total
                .load(Ordering::Relaxed),
        );
        labeled_seconds(
            &mut output,
            "tg_filestream_transfer_seconds_sum",
            "backend",
            "mtproto",
            self.transfer_seconds_mtproto_nanos_total
                .load(Ordering::Relaxed),
        );

        let _ = writeln!(output, "# HELP tg_filestream_errors_total 分类错误数");
        let _ = writeln!(output, "# TYPE tg_filestream_errors_total counter");
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "not_found",
            self.error_not_found_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "unauthorized",
            self.error_unauthorized_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "expired_link",
            self.error_expired_link_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "paused",
            self.error_paused_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "disabled",
            self.error_disabled_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "invalid_range",
            self.error_invalid_range_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "busy",
            self.error_busy_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "backend",
            self.error_backend_total.load(Ordering::Relaxed),
        );
        labeled(
            &mut output,
            "tg_filestream_errors_total",
            "kind",
            "stream",
            self.error_stream_total.load(Ordering::Relaxed),
        );
        output
    }
}

fn increment(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

fn line(output: &mut String, name: &str, kind: &str, help: &str, value: u64) {
    let _ = writeln!(output, "# HELP {name} {help}");
    let _ = writeln!(output, "# TYPE {name} {kind}");
    let _ = writeln!(output, "{name} {value}");
}

fn line_seconds(output: &mut String, name: &str, help: &str, nanos: u64) {
    let _ = writeln!(output, "# HELP {name} {help}");
    let _ = writeln!(output, "# TYPE {name} counter");
    let _ = writeln!(output, "{name} {:.9}", nanos as f64 / 1_000_000_000.0);
}

fn labeled(output: &mut String, name: &str, label: &str, value: &str, count: u64) {
    let _ = writeln!(output, "{name}{{{label}=\"{value}\"}} {count}");
}

fn labeled_seconds(output: &mut String, name: &str, label: &str, value: &str, nanos: u64) {
    let _ = writeln!(
        output,
        "{name}{{{label}=\"{value}\"}} {:.9}",
        nanos as f64 / 1_000_000_000.0
    );
}

#[cfg(test)]
mod tests {
    use super::{Backend, Endpoint, ErrorKind, Metrics};
    use std::time::Duration;

    #[test]
    fn renders_prometheus_metrics_without_high_cardinality_labels() {
        let metrics = Metrics::default();
        metrics.record_endpoint(Endpoint::Download);
        metrics.record_endpoint(Endpoint::Player);
        metrics.record_worker_health_check(false);
        metrics.record_worker_failover();
        metrics.record_http_status(206);
        metrics.record_error(ErrorKind::Unauthorized);
        metrics.record_error(ErrorKind::ExpiredLink);
        metrics.record_http_status(401);
        metrics.record_http_status(401);
        metrics.record_http_status(410);
        metrics.record_http_status(429);
        metrics.record_range(1024);
        metrics.record_backend(Backend::MtProto);
        metrics.record_bot_api_fallback();
        metrics.record_first_byte(Duration::from_millis(5));
        metrics.record_mtproto_chunk_request();
        metrics.record_mtproto_chunk_retry();
        metrics.record_error(ErrorKind::Backend);
        metrics.record_transfer(Backend::MtProto, 1024, Duration::from_secs(1));

        let output = metrics.render(2, 3);
        assert!(output.contains("tg_filestream_stream_active 2"));
        assert!(output.contains("tg_filestream_player_requests_total 1"));
        assert!(output.contains("tg_filestream_worker_health_checks_total 1"));
        assert!(output.contains("tg_filestream_worker_health_failures_total 1"));
        assert!(output.contains("tg_filestream_worker_failovers_total 1"));
        assert!(output.contains("tg_filestream_http_responses_total{status=\"206\"} 1"));
        assert!(output.contains("tg_filestream_http_responses_total{status=\"401\"} 2"));
        assert!(output.contains("tg_filestream_http_responses_total{status=\"410\"} 1"));
        assert!(output.contains("kind=\"unauthorized\""));
        assert!(output.contains("kind=\"expired_link\""));
        assert!(output.contains("tg_filestream_http_responses_total{status=\"429\"} 1"));
        assert!(output.contains("tg_filestream_range_bytes_total 1024"));
        assert!(output.contains("tg_filestream_download_backend_total{backend=\"mtproto\"} 1"));
        assert!(output.contains("tg_filestream_bot_api_fallback_total 1"));
        assert!(output.contains("tg_filestream_mtproto_chunk_retries_total 1"));
        assert!(output.contains("kind=\"backend\""));
        assert!(!output.contains("token"));
    }
}
