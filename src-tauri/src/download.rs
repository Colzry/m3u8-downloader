//! M3U8 分片下载模块，支持：
//! - 标准 MPEG-TS 与 #EXT-X-MAP (fMP4) 初始化头
//! - #EXT-X-BYTERANGE 字节范围分片与初始化头
//! - Master Playlist 多码率、独立音轨（#EXT-X-MEDIA:TYPE=AUDIO）与外挂字幕轨（TYPE=SUBTITLES）
//! - #EXT-X-DISCONTINUITY 分组标记
//! - 无 #EXT-X-ENDLIST 直播流/未完结流实时录制与停止合并
//! - Token 过期时刷新播放列表续传（保留已完成分片）
//! - 全局令牌桶下载限速、多线程并发下载、未加密流式落盘
//! - AES-128 解密、DRM 识别提示、任意伪装头剥离、代理/Cookie/Gzip/Brotli
//! - Data URI、离线 #EXTM3U 文本、本地 .m3u8 文件

#![allow(deprecated)]
use crate::download_monitor::{run_monitor_task, DownloadMetrics};
use crate::merge::{merge_files, MergeItem, MergeTrack, OutputFormat};
use aes::Aes128;
use anyhow::{anyhow, Result};
use cbc::Decryptor;
use cipher::generic_array::GenericArray;
use cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use rand::{rngs::SmallRng, Rng, SeedableRng};
use reqwest::header::{HeaderName, HeaderValue, RANGE};
use reqwest::{Client, Proxy, StatusCode};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Url};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader},
    sync::{Mutex, Semaphore},
};

/// 加密信息结构体
#[derive(Clone, Serialize, Deserialize)]
pub struct EncryptionInfo {
    key: Vec<u8>,        // AES-128加密密钥（16字节）
    iv: Option<Vec<u8>>, // 初始化向量（16字节），None时使用分片媒体序列号作为IV
}

/// Master Playlist 中的视频变体信息（供前端画质选择）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoVariantInfo {
    pub url: String,
    pub bandwidth: u64,
    pub resolution: Option<String>,
    pub codecs: Option<String>,
    pub frame_rate: Option<String>,
    pub audio_group: Option<String>,
    pub subtitle_group: Option<String>,
}

/// Master Playlist 中的独立音轨信息（`#EXT-X-MEDIA:TYPE=AUDIO`）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrackInfo {
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub is_default: bool,
    pub autoselect: bool,
    pub url: String,
}

/// Master Playlist 中的外挂字幕轨信息（`#EXT-X-MEDIA:TYPE=SUBTITLES`）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleTrackInfo {
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub is_default: bool,
    pub autoselect: bool,
    pub url: String,
}

/// M3U8 探测结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct M3u8ProbeResult {
    pub is_master: bool,
    pub variants: Vec<VideoVariantInfo>,
    pub audio_tracks: Vec<AudioTrackInfo>,
    pub subtitle_tracks: Vec<SubtitleTrackInfo>,
    pub segment_count: Option<usize>,
    pub is_live: bool,
}

/// 预支债务式令牌桶全局限速器（O(1) 锁持有、零饥饿、可中断睡眠）
pub struct BandwidthLimiter {
    secs_per_byte: f64,
    max_burst_dur: Duration,
    next_free: Mutex<Instant>,
}

impl BandwidthLimiter {
    pub fn new(speed_limit_kb: u64) -> Option<Arc<Self>> {
        if speed_limit_kb == 0 {
            return None;
        }
        let rate_bytes_per_sec = (speed_limit_kb as f64) * 1024.0;
        let max_burst_bytes = (rate_bytes_per_sec * 0.5).max(64.0 * 1024.0);
        let max_burst_dur = Duration::from_secs_f64(max_burst_bytes / rate_bytes_per_sec);
        Some(Arc::new(Self {
            secs_per_byte: 1.0 / rate_bytes_per_sec,
            max_burst_dur,
            next_free: Mutex::new(Instant::now()),
        }))
    }

    pub async fn consume(&self, bytes: usize, cancelled: &AtomicBool) {
        if bytes == 0 || cancelled.load(Ordering::Relaxed) {
            return;
        }
        let cost = Duration::from_secs_f64((bytes as f64) * self.secs_per_byte);
        let wake_at = {
            let mut next = self.next_free.lock().await;
            let now = Instant::now();
            let earliest = now.checked_sub(self.max_burst_dur).unwrap_or(now);
            if *next < earliest {
                *next = earliest;
            }
            let target = *next;
            *next = target + cost;
            target
        };
        let now = Instant::now();
        if wake_at > now {
            sleep_cancellable(wake_at - now, cancelled).await;
        }
    }
}

/// 可被取消信号即时打断的睡眠（返回 true 表示被取消）
async fn sleep_cancellable(duration: Duration, cancelled: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while !cancelled.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let step = (deadline - now).min(Duration::from_millis(150));
        tokio::time::sleep(step).await;
    }
    true
}

/// 分片下载错误分类（避免对确定性失败盲目退避 15 次）
#[derive(Debug, Clone)]
enum SegmentFailureKind {
    Deterministic,                  // 401/403/404/410、HTML/JSON 响应、AES 解密错误（仅少量快速重试）
    RateLimited(Option<Duration>),  // 429 限流（优先遵守 Retry-After）
    Transient,                      // 5xx、网络超时、连接中断（完整指数退避）
}

#[derive(Debug)]
struct SegmentError {
    kind: SegmentFailureKind,
    message: String,
}

impl std::fmt::Display for SegmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SegmentError {}

fn deterministic_err(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(SegmentError {
        kind: SegmentFailureKind::Deterministic,
        message: msg.into(),
    })
}

/// 十六进制字符串转字节向量
fn hex_to_bytes(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return Err(anyhow::anyhow!("Hex string has odd length"));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| anyhow::anyhow!("Invalid hex: {}", e))
        })
        .collect()
}

/// 内置轻量级 Base64 解码函数
fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() {
        return Ok(Vec::new());
    }

    let mut output = Vec::with_capacity(clean.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;

    for &b in &clean {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(anyhow!("非法的 Base64 字符: {}", b as char)),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(output)
}

/// 解析 Data URI，提取解码后的二进制内容
fn parse_data_uri(uri: &str) -> Result<Vec<u8>> {
    let without_scheme = uri
        .strip_prefix("data:")
        .ok_or_else(|| anyhow!("不是有效的 Data URI"))?;
    let (meta, data) = without_scheme
        .split_once(',')
        .ok_or_else(|| anyhow!("Data URI 缺少逗号分隔符"))?;

    if meta.to_lowercase().contains(";base64") {
        decode_base64(data)
    } else {
        Ok(data.as_bytes().to_vec())
    }
}

/// 解析用户提供的外部密钥（支持 Hex、Base64、Data URI 或 16 字节原始字符）
fn parse_raw_key(raw: &str) -> Result<Vec<u8>> {
    let raw = raw.trim();
    if raw.starts_with("data:") {
        let bytes = parse_data_uri(raw)?;
        if bytes.len() == 16 {
            return Ok(bytes);
        }
        if let Ok(text) = std::str::from_utf8(&bytes) {
            return parse_raw_key(text);
        }
        return Err(anyhow!("Data URI 密钥长度不正确: {} 字节", bytes.len()));
    }

    let hex_candidate = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    if hex_candidate.len() == 32 && hex_candidate.chars().all(|c| c.is_ascii_hexdigit()) {
        return hex_to_bytes(hex_candidate);
    }

    if let Ok(bytes) = decode_base64(raw) {
        if bytes.len() == 16 {
            return Ok(bytes);
        }
    }

    if raw.as_bytes().len() == 16 {
        return Ok(raw.as_bytes().to_vec());
    }

    Err(anyhow!(
        "无法解析密钥（需为 16 字节的 Base64、32 位 Hex 或 Data URI），当前输入: {}",
        raw
    ))
}

/// 统一解析 HLS 属性列表（安全处理引号内逗号，键名转大写）
fn parse_attribute_list(content: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in content.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ',' if !in_quotes => {
                if !current.trim().is_empty() {
                    parts.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }

    for part in parts {
        if let Some((k, v)) = part.split_once('=') {
            let key = k.trim().to_ascii_uppercase();
            let value = v.trim().trim_matches('"').to_string();
            attrs.insert(key, value);
        }
    }
    attrs
}

/// 解析 `#EXT-X-BYTERANGE:<length>[@<offset>]`，返回闭区间 `(start, end)`
fn parse_byterange(spec: &str, last_end: Option<u64>) -> Result<(u64, u64)> {
    let spec = spec.trim();
    let (len_str, offset_opt) = match spec.split_once('@') {
        Some((l, o)) => (l.trim(), Some(o.trim())),
        None => (spec, None),
    };

    let length: u64 = len_str
        .parse()
        .map_err(|e| anyhow!("无效的 BYTERANGE 长度 '{}': {}", spec, e))?;
    if length == 0 {
        return Err(anyhow!("BYTERANGE 长度不能为 0: {}", spec));
    }

    let start = if let Some(offset_str) = offset_opt {
        offset_str
            .parse::<u64>()
            .map_err(|e| anyhow!("无效的 BYTERANGE 偏移量 '{}': {}", spec, e))?
    } else {
        last_end.map(|end| end + 1).unwrap_or(0)
    };

    let end = start
        .checked_add(length - 1)
        .ok_or_else(|| anyhow!("BYTERANGE 溢出: {}", spec))?;

    Ok((start, end))
}

/// 将相对 URL 解析为绝对 URL（优先使用 `tauri::Url::join` 规范化 `./`、`../` 等路径）
fn resolve_url(base: &str, relative: &str) -> String {
    let relative = relative.trim();
    if relative.starts_with("http://")
        || relative.starts_with("https://")
        || relative.starts_with("data:")
        || relative.starts_with("file://")
    {
        return relative.to_string();
    }

    if !base.is_empty() {
        if let Ok(base_url) = Url::parse(base) {
            if let Ok(joined) = base_url.join(relative) {
                return joined.to_string();
            }
        } else {
            let base_path = Path::new(base);
            if base_path.exists() || base.contains('\\') || base.starts_with('/') {
                if let Some(parent) = base_path.parent() {
                    let joined = parent.join(relative);
                    if let Ok(file_url) = Url::from_file_path(&joined) {
                        return file_url.to_string();
                    }
                    return joined.to_string_lossy().to_string();
                }
            }
        }
    }

    if relative.starts_with("//") {
        let scheme = base.split("://").next().unwrap_or("https");
        format!("{}:{}", scheme, relative)
    } else if relative.starts_with('/') {
        if base.starts_with("http://") || base.starts_with("https://") {
            let origin = base.split('/').take(3).collect::<Vec<&str>>().join("/");
            format!("{}{}", origin, relative)
        } else {
            relative.to_string()
        }
    } else {
        let base_without_query = base.split('?').next().unwrap_or(base);
        let dir = base_without_query
            .rsplit_once('/')
            .map(|(d, _)| d)
            .unwrap_or(base_without_query);
        if dir.is_empty() {
            relative.to_string()
        } else {
            format!("{}/{}", dir, relative)
        }
    }
}

/// 当 M3U8 来源是 Data URI 或离线文本时，尝试从分片绝对地址中提取主域名
fn infer_origin_from_m3u8(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("http://") || line.starts_with("https://") {
            let origin = line.split('/').take(3).collect::<Vec<&str>>().join("/");
            if origin.contains("://") {
                return Some(origin);
            }
        }
    }
    None
}

/// 检测并剥离伪造文件头（如 .pdf / .png 伪装头）
fn find_ts_sync_offset(data: &[u8]) -> Option<usize> {
    if data.is_empty() {
        return None;
    }
    if data.len() < 188 {
        return if data[0] == 0x47 { Some(0) } else { None };
    }

    let max_search = data.len().saturating_sub(188).min(8192);
    for offset in 0..=max_search {
        if data[offset] == 0x47 && data[offset + 188] == 0x47 {
            if offset + 376 < data.len() {
                if data[offset + 376] == 0x47 {
                    return Some(offset);
                }
            } else {
                return Some(offset);
            }
        }
    }
    None
}

/// 检验切片前导字节是否明显为 HTML/JSON 错误页，并返回伪装头剥离偏移量
fn inspect_segment_prefix(
    url: &str,
    data: &[u8],
    is_init: bool,
    is_subtitle: bool,
) -> Result<usize> {
    if is_subtitle {
        if let Ok(text) = std::str::from_utf8(data) {
            let lower = text.trim_start_matches('\u{FEFF}').trim_start().to_ascii_lowercase();
            if lower.starts_with("<!doctype html") || lower.starts_with("<html") {
                return Err(deterministic_err("字幕请求返回了 HTML 错误页"));
            }
        }
        return Ok(0);
    }

    if is_init {
        if data.len() >= 4 && (data[0] == b'<' || data[0] == b'{' || data[0] == b'[') {
            return Err(deterministic_err("初始化头请求返回了 HTML/JSON 错误响应"));
        }
        return Ok(0);
    }

    match find_ts_sync_offset(data) {
        Some(offset) => {
            if offset > 0 {
                log::debug!(
                    "分片 [{}] 检测到 {} 字节头部伪装偏移，已自动剥离",
                    url,
                    offset
                );
            }
            Ok(offset)
        }
        None => {
            if data.len() >= 4 {
                let first_byte = data[0];
                if first_byte == b'<' {
                    return Err(deterministic_err("服务器返回了 HTML 内容而非媒体分片"));
                }
                if first_byte == b'{' || first_byte == b'[' {
                    return Err(deterministic_err("服务器返回了 JSON 内容而非媒体分片"));
                }
            }
            log::debug!(
                "分片 [{}] 未检测到标准 0x47 同步字节（可能是 fMP4 分片或特殊封装），按原样写入",
                url
            );
            Ok(0)
        }
    }
}

/// 对敏感请求头进行脱敏，防止 Cookie / Authorization / Token 明文写入日志文件
fn redact_headers_for_log(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    const SENSITIVE_KEYS: &[&str] = &[
        "cookie",
        "set-cookie",
        "authorization",
        "proxy-authorization",
        "x-token",
        "token",
        "x-api-key",
        "x-auth-token",
        "x-csrf-token",
    ];

    headers
        .iter()
        .map(|(name, value)| {
            let key_str = name.as_str().to_string();
            let key_lower = key_str.to_ascii_lowercase();
            let raw_val = value.to_str().unwrap_or("<binary>");
            let masked = if SENSITIVE_KEYS.iter().any(|&s| key_lower.contains(s)) {
                let chars: Vec<char> = raw_val.chars().collect();
                if chars.len() <= 10 {
                    "***".to_string()
                } else {
                    let prefix: String = chars[..4].iter().collect();
                    let suffix: String = chars[chars.len() - 4..].iter().collect();
                    format!("{}***{}", prefix, suffix)
                }
            } else {
                raw_val.to_string()
            };
            (key_str, masked)
        })
        .collect()
}

/// 自定义下载选项
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub headers: HashMap<String, String>,
    pub custom_key: Option<String>,
    pub base_url: Option<String>,
    pub auto_retry: bool,
    pub proxy: Option<String>,
    pub selected_video_url: Option<String>,
    pub selected_audio_url: Option<String>,
    pub selected_subtitle_url: Option<String>,
    pub speed_limit_kb: u64,
    pub output_format: OutputFormat,
    pub refresh_playlist: bool,
    pub stop_live: Arc<AtomicBool>,
}

impl DownloadOptions {
    pub fn new() -> Self {
        Self {
            headers: HashMap::new(),
            custom_key: None,
            base_url: None,
            auto_retry: false,
            proxy: None,
            selected_video_url: None,
            selected_audio_url: None,
            selected_subtitle_url: None,
            speed_limit_kb: 0,
            output_format: OutputFormat::Mp4,
            refresh_playlist: false,
            stop_live: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub enum DownloadResult {
    Success(String),
    Skipped(String),
    Cancelled(String),
}

/// 计算指数退避时长（最多 10 秒，附加随机抖动）
fn retry_delay(attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(10);
    let base_delay_secs = (1u64 << exponent).min(10);
    let mut rng = SmallRng::from_entropy();
    let random_millis = rng.gen_range(0..1000);
    Duration::from_secs(base_delay_secs) + Duration::from_millis(random_millis)
}

/// 自定义下载请求头（自动过滤内部约定的特殊配置头，如 X-M3U8-Key / X-Base-Url）
fn preprocess_headers(headers: &HashMap<String, String>) -> reqwest::header::HeaderMap {
    let mut valid_headers = reqwest::header::HeaderMap::new();
    for (key, value) in headers {
        let key_lower = key.trim().to_lowercase();
        if key_lower == "x-m3u8-key" || key_lower == "x-custom-key" || key_lower == "x-base-url" {
            continue;
        }
        match (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            (Ok(header_name), Ok(header_value)) => {
                valid_headers.insert(header_name, header_value);
            }
            (Err(_), _) => {
                log::warn!("无效的请求头名称，已跳过: {}", key);
            }
            (_, Err(_)) => {
                log::warn!("无效的请求头值，已跳过: {}", key);
            }
        }
    }
    valid_headers
}

/// 从 options 或特殊请求头中提取自定义密钥与基准 URL
fn extract_special_options(options: &DownloadOptions) -> (Option<String>, Option<String>) {
    let mut custom_key = options.custom_key.clone().filter(|s| !s.trim().is_empty());
    let mut base_url = options.base_url.clone().filter(|s| !s.trim().is_empty());

    for (k, v) in &options.headers {
        let k_lower = k.trim().to_lowercase();
        if custom_key.is_none() && (k_lower == "x-m3u8-key" || k_lower == "x-custom-key") {
            if !v.trim().is_empty() {
                custom_key = Some(v.trim().to_string());
            }
        }
        if base_url.is_none() && k_lower == "x-base-url" {
            if !v.trim().is_empty() {
                base_url = Some(v.trim().to_string());
            }
        }
    }

    (custom_key, base_url)
}

/// 创建支持 Cookie 保持、连接池、读空闲超时及可选代理的 HTTP Client
fn build_http_client(concurrency: usize, proxy: Option<&str>) -> Result<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(concurrency.max(4))
        .cookie_store(true);

    if let Some(proxy_url) = proxy.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let parsed_proxy = Proxy::all(proxy_url)
            .map_err(|e| anyhow!("无效的代理地址 '{}': {}", proxy_url, e))?;
        builder = builder.proxy(parsed_proxy);
        log::info!("已启用代理: {}", proxy_url);
    }

    builder
        .build()
        .map_err(|e| anyhow!("创建 HTTP Client 失败: {}", e))
}

/// 获取并验证 16 字节 AES-128 密钥
async fn fetch_encryption_key(
    client: &Client,
    key_url: &str,
    headers: &reqwest::header::HeaderMap,
    custom_key: Option<&str>,
) -> Result<Vec<u8>> {
    if let Some(raw_key) = custom_key {
        log::info!("使用外部自定义密钥进行解密");
        return parse_raw_key(raw_key);
    }

    if key_url.starts_with("data:") {
        return parse_raw_key(key_url);
    }

    if key_url.starts_with("file://") {
        if let Ok(u) = Url::parse(key_url) {
            if let Ok(path) = u.to_file_path() {
                let key_bytes = fs::read(&path).await?;
                if key_bytes.len() == 16 {
                    return Ok(key_bytes);
                }
                if let Ok(text) = std::str::from_utf8(&key_bytes) {
                    if let Ok(parsed) = parse_raw_key(text) {
                        return Ok(parsed);
                    }
                }
                return Err(anyhow!(
                    "本地密钥文件长度无效 ({} 字节): {}",
                    key_bytes.len(),
                    path.display()
                ));
            }
        }
    }

    if !(key_url.starts_with("http://") || key_url.starts_with("https://")) {
        return Err(anyhow!(
            "密钥地址是相对路径 ({}) 且无法推断主域名，请提供完整 M3U8 URL、base_url 或直接提供 custom_key",
            key_url
        ));
    }

    let resp = client.get(key_url).headers(headers.clone()).send().await?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "获取密钥失败 ({}): HTTP {}",
            key_url,
            resp.status()
        ));
    }
    let key_bytes = resp.bytes().await?.to_vec();

    if key_bytes.len() == 16 {
        return Ok(key_bytes);
    }

    if let Ok(text) = std::str::from_utf8(&key_bytes) {
        if let Ok(parsed) = parse_raw_key(text) {
            return Ok(parsed);
        }
    }

    Err(anyhow!(
        "从 {} 获取的密钥长度无效（期望 16 字节，实际 {} 字节）",
        key_url,
        key_bytes.len()
    ))
}

/// AES-128-CBC 解密
fn decrypt_aes128(
    url: &str,
    mut buf: Vec<u8>,
    seq_num: u64,
    enc: EncryptionInfo,
) -> Result<Vec<u8>> {
    let iv_vec = enc.iv.unwrap_or_else(|| {
        let mut iv = vec![0u8; 16];
        let seq_bytes = seq_num.to_be_bytes();
        iv[8..16].copy_from_slice(&seq_bytes);
        iv
    });

    if enc.key.len() != 16 || iv_vec.len() != 16 {
        return Err(anyhow!(
            "无效的 AES-128 密钥或 IV 长度 (key={}, iv={})",
            enc.key.len(),
            iv_vec.len()
        ));
    }

    let key = GenericArray::from_slice(&enc.key);
    let iv = GenericArray::from_slice(&iv_vec);

    let rem = buf.len() % 16;
    if rem != 0 && buf.len() > 16 {
        log::debug!(
            "分片 [{}] 密文长度 ({}) 非 16 字节对齐，尝试剥离前 {} 字节混淆头",
            url,
            buf.len(),
            rem
        );
        buf.drain(..rem);
    }

    let decryptor = Decryptor::<Aes128>::new(key, iv);
    let decrypted = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|e| deterministic_err(format!("AES-128 解密失败: {:?}", e)))?;

    Ok(decrypted.to_vec())
}

/// 提取 `Retry-After` 响应头等待秒数（夹紧 1..30s）
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let val = headers.get("retry-after")?.to_str().ok()?.trim();
    let secs = val.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.clamp(1, 30)))
}

/// 当服务器忽略 Range 返回 200 OK 时，裁剪出当前 chunk 落在目标窗口内的切片
#[inline]
fn slice_for_window<'a>(
    chunk: &'a [u8],
    stream_pos: &mut u64,
    window: Option<(u64, u64)>,
) -> &'a [u8] {
    if let Some((start, end)) = window {
        let chunk_start = *stream_pos;
        let chunk_end = *stream_pos + chunk.len() as u64;
        *stream_pos = chunk_end;

        let want_end_excl = end + 1;
        if chunk_end <= start || chunk_start >= want_end_excl {
            &[]
        } else {
            let s = (start.max(chunk_start) - chunk_start) as usize;
            let e = (want_end_excl.min(chunk_end) - chunk_start) as usize;
            &chunk[s..e]
        }
    } else {
        chunk
    }
}

/// 下载单个媒体分片、初始化头或字幕片段
async fn download_file(
    seq_num: u64,
    is_init: bool,
    is_subtitle: bool,
    byte_range: Option<(u64, u64)>,
    client: &Client,
    url: &str,
    output_path: &str,
    cancelled: &Arc<AtomicBool>,
    encryption: Option<EncryptionInfo>,
    metrics: Arc<DownloadMetrics>,
    headers: &reqwest::header::HeaderMap,
    limiter: Option<&BandwidthLimiter>,
) -> Result<DownloadResult> {
    if url.starts_with("file://") {
        let parsed = Url::parse(url).map_err(|e| deterministic_err(format!("无效的本地分片 URI: {}", e)))?;
        let file_path = parsed
            .to_file_path()
            .map_err(|_| deterministic_err(format!("无法将 URI 转换为本地路径: {}", url)))?;

        let mut src = fs::File::open(&file_path).await?;
        let buffer = if let Some((start, end)) = byte_range {
            let expected_len = (end - start + 1) as usize;
            src.seek(std::io::SeekFrom::Start(start)).await?;
            let mut buf = vec![0u8; expected_len];
            let mut read_total = 0usize;
            while read_total < expected_len {
                let n = src.read(&mut buf[read_total..]).await?;
                if n == 0 {
                    break;
                }
                read_total += n;
            }
            buf.truncate(read_total);
            buf
        } else {
            let mut buf = Vec::new();
            src.read_to_end(&mut buf).await?;
            buf
        };

        if buffer.is_empty() {
            return Ok(DownloadResult::Skipped(url.to_string()));
        }
        metrics.record_chunk(buffer.len());

        let data = if let Some(enc) = encryption {
            decrypt_aes128(url, buffer, seq_num, enc)?
        } else {
            buffer
        };
        let offset = inspect_segment_prefix(url, &data, is_init, is_subtitle)?;
        let mut out = fs::File::create(output_path).await?;
        out.write_all(&data[offset..]).await?;
        return Ok(DownloadResult::Success(output_path.to_string()));
    }

    let mut request = client.get(url).headers(headers.clone());
    if let Some((start, end)) = byte_range {
        request = request.header(RANGE, format!("bytes={}-{}", start, end));
    }

    let mut response = request.send().await?;
    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        let kind = match code {
            401 | 403 | 404 | 410 => SegmentFailureKind::Deterministic,
            429 => SegmentFailureKind::RateLimited(parse_retry_after(response.headers())),
            _ => SegmentFailureKind::Transient,
        };
        return Err(anyhow::Error::new(SegmentError {
            kind,
            message: format!("分片请求失败 [{}], 状态码: {}", url, code),
        }));
    }

    let content_type = response
        .headers()
        .get("Content-Type")
        .and_then(|ct| ct.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    if content_type.starts_with("text/html") || content_type.contains("xml") {
        return Err(anyhow::Error::new(SegmentError {
            kind: SegmentFailureKind::Transient,
            message: format!(
                "服务器返回了 HTML/XML 内容而非媒体分片，Content-Type: {}",
                content_type
            ),
        }));
    }

    let manual_slice_window = if status == StatusCode::OK {
        byte_range
    } else {
        None
    };

    if encryption.is_none() {
        const PROBE_LIMIT: usize = 8192 + 377;
        let mut probe_buf: Vec<u8> = Vec::with_capacity(PROBE_LIMIT.min(16384));
        let mut out_file: Option<fs::File> = None;
        let mut stream_pos: u64 = 0;
        let mut total_written: usize = 0;

        while let Some(chunk) = response.chunk().await? {
            if cancelled.load(Ordering::Relaxed) {
                drop(out_file);
                fs::remove_file(output_path).await.ok();
                return Ok(DownloadResult::Cancelled(url.to_string()));
            }

            if let Some(lim) = limiter {
                lim.consume(chunk.len(), cancelled).await;
                if cancelled.load(Ordering::Relaxed) {
                    drop(out_file);
                    fs::remove_file(output_path).await.ok();
                    return Ok(DownloadResult::Cancelled(url.to_string()));
                }
            }

            let effective_slice = slice_for_window(&chunk, &mut stream_pos, manual_slice_window);

            if effective_slice.is_empty() {
                if let Some((_, end)) = manual_slice_window {
                    if stream_pos > end {
                        break;
                    }
                }
                continue;
            }

            metrics.record_chunk(effective_slice.len());

            if let Some(ref mut file) = out_file {
                file.write_all(effective_slice).await?;
                total_written += effective_slice.len();
            } else {
                probe_buf.extend_from_slice(effective_slice);
                if probe_buf.len() >= PROBE_LIMIT {
                    let offset =
                        match inspect_segment_prefix(url, &probe_buf, is_init, is_subtitle) {
                            Ok(off) => off,
                            Err(e) => {
                                fs::remove_file(output_path).await.ok();
                                return Err(e);
                            }
                        };
                    let mut file = fs::File::create(output_path).await?;
                    file.write_all(&probe_buf[offset..]).await?;
                    total_written += probe_buf.len() - offset;
                    probe_buf.clear();
                    probe_buf.shrink_to_fit();
                    out_file = Some(file);
                }
            }

            if let Some((_, end)) = manual_slice_window {
                if stream_pos > end {
                    break;
                }
            }
        }

        if let Some(mut file) = out_file {
            file.flush().await?;
            return Ok(DownloadResult::Success(output_path.to_string()));
        }

        if probe_buf.is_empty() {
            log::warn!("[{}] 返回空数据，标记为 Skipped", url);
            return Ok(DownloadResult::Skipped(url.to_string()));
        }

        let offset = inspect_segment_prefix(url, &probe_buf, is_init, is_subtitle)?;
        let mut file = fs::File::create(output_path).await?;
        file.write_all(&probe_buf[offset..]).await?;
        file.flush().await?;
        if total_written == 0 && probe_buf.len() <= offset {
            return Ok(DownloadResult::Skipped(url.to_string()));
        }
        return Ok(DownloadResult::Success(output_path.to_string()));
    }

    let mut buffer = Vec::new();
    let mut stream_pos: u64 = 0;

    while let Some(chunk) = response.chunk().await? {
        if cancelled.load(Ordering::Relaxed) {
            fs::remove_file(output_path).await.ok();
            return Ok(DownloadResult::Cancelled(url.to_string()));
        }

        if let Some(lim) = limiter {
            lim.consume(chunk.len(), cancelled).await;
            if cancelled.load(Ordering::Relaxed) {
                fs::remove_file(output_path).await.ok();
                return Ok(DownloadResult::Cancelled(url.to_string()));
            }
        }

        let effective_slice = slice_for_window(&chunk, &mut stream_pos, manual_slice_window);

        if !effective_slice.is_empty() {
            buffer.extend_from_slice(effective_slice);
            metrics.record_chunk(effective_slice.len());
        }

        if let Some((_, end)) = manual_slice_window {
            if stream_pos > end {
                break;
            }
        }
    }

    if buffer.is_empty() {
        log::warn!("[{}] 返回空数据，标记为 Skipped", url);
        return Ok(DownloadResult::Skipped(url.to_string()));
    }

    let data = decrypt_aes128(url, buffer, seq_num, encryption.unwrap())?;
    let offset = inspect_segment_prefix(url, &data, is_init, is_subtitle)?;

    let mut file = fs::File::create(output_path).await?;
    file.write_all(&data[offset..]).await?;
    file.flush().await?;
    Ok(DownloadResult::Success(output_path.to_string()))
}

/// 分片与初始化头元数据（支持向后兼容的反序列化）
#[derive(Serialize, Deserialize)]
pub struct SegmentMetadata {
    #[serde(default)]
    pub seq_num: Option<u64>,
    #[serde(default)]
    pub is_init: bool,
    #[serde(default)]
    pub init_path: Option<String>,
    pub url: String,
    pub local_path: String,
    pub encryption: Option<EncryptionInfo>,
    #[serde(default)]
    pub track: MergeTrack,
    #[serde(default)]
    pub byte_range: Option<(u64, u64)>,
    #[serde(default)]
    pub discontinuity_group: usize,
}

/// 内部下载任务项
#[derive(Clone)]
struct DownloadItem {
    seq_num: u64,
    is_init: bool,
    init_path: Option<String>,
    url: String,
    local_path: String,
    encryption: Option<EncryptionInfo>,
    track: MergeTrack,
    byte_range: Option<(u64, u64)>,
    discontinuity_group: usize,
}

/// 校验 M3U8 响应头与 `#EXTM3U` 标识（自动剥离 UTF-8 BOM）
async fn validate_m3u8_response(
    status: StatusCode,
    text: &str,
    content_type: Option<&str>,
) -> Result<()> {
    if !status.is_success() {
        return Err(match status.as_u16() {
            403 => anyhow::anyhow!("403 Forbidden：服务器拒绝访问，可能需要添加请求头"),
            404 => anyhow::anyhow!("404 Not Found：地址无效或文件不存在"),
            code => anyhow::anyhow!("请求失败，状态码：{}", code),
        });
    }

    let clean_text = text.trim_start_matches('\u{FEFF}').trim_start();

    if let Some(ct) = content_type {
        let ct_lower = ct.to_lowercase();
        if !(ct_lower.contains("mpegurl")
            || ct_lower.contains("m3u8")
            || ct_lower.contains("plain")
            || ct_lower.contains("text")
            || ct_lower.contains("application/octet-stream")
            || ct_lower.contains("binary"))
        {
            if !clean_text.starts_with("#EXTM3U") {
                return Err(anyhow::anyhow!("Content-Type 不匹配 M3U8 文件：{}", ct));
            }
        }
    }

    if !clean_text.starts_with("#EXTM3U") {
        return Err(anyhow::anyhow!("M3U8 内容无效：缺少 #EXTM3U 标识"));
    }

    Ok(())
}

/// 剥离 UTF-8 BOM
fn strip_utf8_bom(text: &str) -> String {
    text.trim_start_matches('\u{FEFF}').to_string()
}

/// 判断输入来源是否为离线文本或 Data URI（不适合循环轮询直播）
fn is_static_inline_source(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with("data:") || strip_utf8_bom(trimmed).trim_start().starts_with("#EXTM3U")
}

/// 获取 M3U8 文本及解析基准 URL（支持 http/https、data: Base64、#EXTM3U 原始文本、本地 .m3u8 文件或 file://）
async fn fetch_m3u8_content(
    client: &Client,
    url: &str,
    headers: &reqwest::header::HeaderMap,
    fallback_base_url: Option<&str>,
) -> Result<(String, String)> {
    let trimmed = url.trim();

    if trimmed.starts_with("data:") {
        let bytes = parse_data_uri(trimmed)?;
        let raw_text = String::from_utf8(bytes)
            .map_err(|e| anyhow!("Data URI 解码后不是有效的 UTF-8 文本: {}", e))?;
        let text = strip_utf8_bom(&raw_text);
        validate_m3u8_response(StatusCode::OK, &text, Some("application/x-mpegURL")).await?;
        let base = fallback_base_url
            .map(|s| s.to_string())
            .or_else(|| infer_origin_from_m3u8(&text))
            .unwrap_or_default();
        return Ok((text, base));
    }

    if strip_utf8_bom(trimmed).trim_start().starts_with("#EXTM3U") {
        let text = strip_utf8_bom(trimmed);
        validate_m3u8_response(StatusCode::OK, &text, Some("application/x-mpegURL")).await?;
        let base = fallback_base_url
            .map(|s| s.to_string())
            .or_else(|| infer_origin_from_m3u8(&text))
            .unwrap_or_default();
        return Ok((text, base));
    }

    if trimmed.starts_with("file://")
        || (!trimmed.starts_with("http://")
            && !trimmed.starts_with("https://")
            && Path::new(trimmed).exists())
    {
        let local_path = if trimmed.starts_with("file://") {
            Url::parse(trimmed)
                .ok()
                .and_then(|u| u.to_file_path().ok())
                .ok_or_else(|| anyhow!("无法解析本地 M3U8 文件路径: {}", trimmed))?
        } else {
            Path::new(trimmed).to_path_buf()
        };

        let raw_text = fs::read_to_string(&local_path)
            .await
            .map_err(|e| anyhow!("读取本地 M3U8 文件失败 ({}): {}", local_path.display(), e))?;
        let text = strip_utf8_bom(&raw_text);
        validate_m3u8_response(StatusCode::OK, &text, Some("application/x-mpegURL")).await?;

        let canonical = tokio::fs::canonicalize(&local_path)
            .await
            .unwrap_or(local_path);
        let file_base = Url::from_file_path(&canonical)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| canonical.to_string_lossy().to_string());

        let base = fallback_base_url
            .map(|s| s.to_string())
            .or_else(|| infer_origin_from_m3u8(&text))
            .unwrap_or(file_base);

        return Ok((text, base));
    }

    let request = client.get(trimmed).headers(headers.clone());
    let raw_response = request.send().await?;
    let status = raw_response.status();
    let final_url = raw_response.url().to_string();
    let content_type = raw_response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let raw_text = raw_response.text().await?;
    let response_text = strip_utf8_bom(&raw_text);

    validate_m3u8_response(status, &response_text, content_type.as_deref()).await?;
    Ok((response_text, final_url))
}

/// 解析 Master Playlist 中的视频变体、独立音轨与字幕轨
fn parse_master_playlist(
    text: &str,
    base_url: &str,
) -> (
    Vec<VideoVariantInfo>,
    Vec<AudioTrackInfo>,
    Vec<SubtitleTrackInfo>,
) {
    let mut variants = Vec::new();
    let mut audio_tracks = Vec::new();
    let mut subtitle_tracks = Vec::new();

    let mut pending_attrs: Option<HashMap<String, String>> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(content) = line.strip_prefix("#EXT-X-MEDIA:") {
            let attrs = parse_attribute_list(content);
            let media_type = attrs.get("TYPE").map(|s| s.to_ascii_uppercase());
            if let (Some(group_id), Some(uri)) = (attrs.get("GROUP-ID"), attrs.get("URI")) {
                if !uri.is_empty() {
                    let name = attrs
                        .get("NAME")
                        .cloned()
                        .unwrap_or_else(|| group_id.clone());
                    let language = attrs.get("LANGUAGE").cloned();
                    let is_default = attrs
                        .get("DEFAULT")
                        .map(|v| v.eq_ignore_ascii_case("YES"))
                        .unwrap_or(false);
                    let autoselect = attrs
                        .get("AUTOSELECT")
                        .map(|v| v.eq_ignore_ascii_case("YES"))
                        .unwrap_or(false);
                    let resolved = resolve_url(base_url, uri);

                    match media_type.as_deref() {
                        Some("AUDIO") => {
                            audio_tracks.push(AudioTrackInfo {
                                group_id: group_id.clone(),
                                name,
                                language,
                                is_default,
                                autoselect,
                                url: resolved,
                            });
                        }
                        Some("SUBTITLES") => {
                            subtitle_tracks.push(SubtitleTrackInfo {
                                group_id: group_id.clone(),
                                name,
                                language,
                                is_default,
                                autoselect,
                                url: resolved,
                            });
                        }
                        _ => {}
                    }
                }
            }
            continue;
        }

        if let Some(content) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_attrs = Some(parse_attribute_list(content));
            continue;
        }

        if !line.starts_with('#') {
            if let Some(attrs) = pending_attrs.take() {
                let bandwidth = attrs
                    .get("BANDWIDTH")
                    .or_else(|| attrs.get("AVERAGE-BANDWIDTH"))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(1);
                variants.push(VideoVariantInfo {
                    url: resolve_url(base_url, line),
                    bandwidth,
                    resolution: attrs.get("RESOLUTION").cloned(),
                    codecs: attrs.get("CODECS").cloned(),
                    frame_rate: attrs.get("FRAME-RATE").cloned(),
                    audio_group: attrs.get("AUDIO").cloned(),
                    subtitle_group: attrs.get("SUBTITLES").cloned(),
                });
            }
        }
    }

    variants.sort_by(|a, b| b.bandwidth.cmp(&a.bandwidth));
    (variants, audio_tracks, subtitle_tracks)
}

/// 根据选定视频流关联的 `AUDIO` 组选择最匹配的独立音轨
fn match_audio_track<'a>(
    variant: &VideoVariantInfo,
    audio_tracks: &'a [AudioTrackInfo],
) -> Option<&'a AudioTrackInfo> {
    let group = variant.audio_group.as_deref()?;
    let candidates: Vec<&AudioTrackInfo> = audio_tracks
        .iter()
        .filter(|a| a.group_id == group)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates
        .iter()
        .copied()
        .find(|a| a.is_default)
        .or_else(|| candidates.iter().copied().find(|a| a.autoselect))
        .or_else(|| candidates.first().copied())
}

/// 探测 M3U8（供前端在新建下载时查询 Master Playlist 的分辨率、音轨与字幕轨列表）
pub async fn probe_m3u8(
    url: &str,
    headers: HashMap<String, String>,
    base_url: Option<String>,
    proxy: Option<String>,
) -> Result<M3u8ProbeResult> {
    let client = build_http_client(4, proxy.as_deref())?;
    let mut opts = DownloadOptions::new();
    opts.headers = headers;
    opts.base_url = base_url;
    let (_, fallback_base) = extract_special_options(&opts);
    let header_map = preprocess_headers(&opts.headers);

    let (text, resolved_base) =
        fetch_m3u8_content(&client, url, &header_map, fallback_base.as_deref()).await?;

    let is_master = text
        .lines()
        .any(|l| l.trim().starts_with("#EXT-X-STREAM-INF"));

    if is_master {
        let (variants, audio_tracks, subtitle_tracks) =
            parse_master_playlist(&text, &resolved_base);
        return Ok(M3u8ProbeResult {
            is_master: true,
            variants,
            audio_tracks,
            subtitle_tracks,
            segment_count: None,
            is_live: false,
        });
    }

    let seg_count = text
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#')
        })
        .count();

    let is_live = !is_static_inline_source(url)
        && !text.lines().any(|l| l.trim().starts_with("#EXT-X-ENDLIST"));

    Ok(M3u8ProbeResult {
        is_master: false,
        variants: Vec::new(),
        audio_tracks: Vec::new(),
        subtitle_tracks: Vec::new(),
        segment_count: Some(seg_count),
        is_live,
    })
}

/// 提取播放列表的 `#EXT-X-TARGETDURATION`（秒）
fn parse_target_duration(text: &str) -> u64 {
    for raw_line in text.lines() {
        if let Some(val) = raw_line.trim().strip_prefix("#EXT-X-TARGETDURATION:") {
            if let Ok(secs) = val.trim().parse::<u64>() {
                return secs.clamp(2, 12);
            }
        }
    }
    4
}

/// 解析单个 Media Playlist（统一处理视频主轨、独立音频轨与外挂字幕轨）
async fn parse_media_playlist(
    client: &Client,
    playlist_text: &str,
    parse_base_url: &str,
    headers: &reqwest::header::HeaderMap,
    custom_key: Option<&str>,
    temp_dir: &str,
    prefix: &str,
    track: MergeTrack,
    key_cache: &mut HashMap<String, Vec<u8>>,
) -> Result<Vec<DownloadItem>> {
    let mut items = Vec::new();
    let mut current_encryption: Option<EncryptionInfo> = None;
    let mut unsupported_encryption_err: Option<String> = None;
    let mut current_init_path: Option<String> = None;
    let mut init_key_to_local: HashMap<(String, Option<(u64, u64)>), String> = HashMap::new();
    let mut media_sequence: u64 = 0;
    let mut seg_index: usize = 0;
    let mut init_index: usize = 0;
    let mut discontinuity_group: usize = 0;
    let mut expect_segment_url = false;
    let mut pending_byte_range: Option<((u64, u64), bool)> = None;
    let mut last_range_end_by_uri: HashMap<String, u64> = HashMap::new();
    let mut last_global_range_end: Option<u64> = None;

    let ext = if track == MergeTrack::Subtitle {
        "vtt"
    } else {
        "ts"
    };

    for raw_line in playlist_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(seq_str) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(seq) = seq_str.trim().parse::<u64>() {
                media_sequence = seq;
            }
            continue;
        }

        if line.starts_with("#EXT-X-DISCONTINUITY")
            && !line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE")
        {
            discontinuity_group += 1;
            continue;
        }

        if let Some(content) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_attribute_list(content);
            let method = attrs
                .get("METHOD")
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_default();
            let key_uri = attrs.get("URI").cloned().unwrap_or_default();
            let iv_str = attrs.get("IV").cloned();
            let key_format = attrs
                .get("KEYFORMAT")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "identity".to_string());

            if method == "NONE" {
                current_encryption = None;
                unsupported_encryption_err = None;
            } else if method == "AES-128" && key_format == "identity" {
                let key_url = resolve_url(parse_base_url, &key_uri);

                let key = if let Some(cached) = key_cache.get(&key_url) {
                    cached.clone()
                } else {
                    let fetched =
                        fetch_encryption_key(client, &key_url, headers, custom_key).await?;
                    key_cache.insert(key_url.clone(), fetched.clone());
                    fetched
                };

                let iv = iv_str.as_ref().and_then(|iv_raw| {
                    let hex = iv_raw
                        .strip_prefix("0x")
                        .or_else(|| iv_raw.strip_prefix("0X"))
                        .unwrap_or(iv_raw);
                    hex_to_bytes(hex).ok()
                });

                current_encryption = Some(EncryptionInfo { key, iv });
                unsupported_encryption_err = None;
            } else {
                let drm_hint = if key_format != "identity" {
                    format!("（DRM KEYFORMAT={}）", key_format)
                } else {
                    String::new()
                };
                unsupported_encryption_err =
                    Some(format!("暂不支持此加密方式: METHOD={}{}", method, drm_hint));
            }
            continue;
        }

        if let Some(content) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(err_msg) = &unsupported_encryption_err {
                return Err(anyhow!("{}", err_msg));
            }
            let attrs = parse_attribute_list(content);
            let map_uri = attrs
                .get("URI")
                .cloned()
                .ok_or_else(|| anyhow!("无法从 #EXT-X-MAP 中解析 URI: {}", line))?;
            let map_url = resolve_url(parse_base_url, &map_uri);
            let map_range = match attrs.get("BYTERANGE") {
                Some(br) => Some(parse_byterange(br, None)?),
                None => None,
            };

            let cache_key = (map_url.clone(), map_range);
            let init_local = if let Some(existing) = init_key_to_local.get(&cache_key) {
                existing.clone()
            } else {
                let filename = format!("{}/{}init_{}.m4s", temp_dir, prefix, init_index);
                init_index += 1;
                init_key_to_local.insert(cache_key, filename.clone());
                items.push(DownloadItem {
                    seq_num: media_sequence,
                    is_init: true,
                    init_path: None,
                    url: map_url,
                    local_path: filename.clone(),
                    encryption: current_encryption.clone(),
                    track,
                    byte_range: map_range,
                    discontinuity_group,
                });
                filename
            };

            current_init_path = Some(init_local);
            continue;
        }

        if let Some(range_spec) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let has_explicit_offset = range_spec.contains('@');
            let range = parse_byterange(range_spec, last_global_range_end)?;
            pending_byte_range = Some((range, has_explicit_offset));
            last_global_range_end = Some(range.1);
            expect_segment_url = true;
            continue;
        }

        if line.starts_with("#EXTINF:") {
            expect_segment_url = true;
            continue;
        }

        if !line.starts_with('#') {
            let looks_like_segment = expect_segment_url
                || pending_byte_range.is_some()
                || line.contains(".ts")
                || line.contains(".m4s")
                || line.contains(".mp4")
                || line.contains(".m4a")
                || line.contains(".aac")
                || line.contains(".vtt")
                || line.contains(".webvtt");

            if looks_like_segment {
                if let Some(err_msg) = &unsupported_encryption_err {
                    return Err(anyhow!("{}", err_msg));
                }

                let seg_url = resolve_url(parse_base_url, line);

                let final_range =
                    if let Some(((start, end), has_explicit_offset)) = pending_byte_range.take() {
                        let len = end - start + 1;
                        let adjusted = if !has_explicit_offset {
                            if let Some(&prev) = last_range_end_by_uri.get(&seg_url) {
                                (prev + 1, prev + len)
                            } else {
                                (start, end)
                            }
                        } else {
                            (start, end)
                        };
                        last_range_end_by_uri.insert(seg_url.clone(), adjusted.1);
                        last_global_range_end = Some(adjusted.1);
                        Some(adjusted)
                    } else {
                        None
                    };

                let filename = format!("{}/{}part_{}.{}", temp_dir, prefix, seg_index, ext);
                let seq_num = media_sequence + (seg_index as u64);
                items.push(DownloadItem {
                    seq_num,
                    is_init: false,
                    init_path: current_init_path.clone(),
                    url: seg_url,
                    local_path: filename,
                    encryption: current_encryption.clone(),
                    track,
                    byte_range: final_range,
                    discontinuity_group,
                });
                seg_index += 1;
                expect_segment_url = false;
            }
        }
    }

    Ok(items)
}

/// 跟踪 Master Playlist（最多递归 3 层），返回最终视频/音频/字幕播放列表文本与基址
async fn resolve_master_playlists(
    client: &Client,
    initial_text: String,
    initial_base_url: String,
    headers: &reqwest::header::HeaderMap,
    fallback_base_url: Option<&str>,
    selected_video_url: Option<&str>,
    selected_audio_url: Option<&str>,
    selected_subtitle_url: Option<&str>,
) -> Result<(
    String,
    String,
    Option<(String, String)>,
    Option<(String, String)>,
)> {
    if let Some(video_url) = selected_video_url
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let (v_text, v_base) =
            fetch_m3u8_content(client, video_url, headers, fallback_base_url).await?;
        let audio_pair = if let Some(audio_url) = selected_audio_url
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(fetch_m3u8_content(client, audio_url, headers, fallback_base_url).await?)
        } else {
            None
        };
        let sub_pair = if let Some(sub_url) = selected_subtitle_url
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(fetch_m3u8_content(client, sub_url, headers, fallback_base_url).await?)
        } else {
            None
        };
        return Ok((v_text, v_base, audio_pair, sub_pair));
    }

    let mut current_text = initial_text;
    let mut current_base = initial_base_url;
    let mut chosen_audio_url: Option<String> = selected_audio_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut chosen_sub_url: Option<String> = selected_subtitle_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    for depth in 0..3 {
        if !current_text
            .lines()
            .any(|l| l.trim().starts_with("#EXT-X-STREAM-INF"))
        {
            break;
        }

        log::info!(
            "检测到 Master Playlist（层级 {}），正在选择最高码率子流...",
            depth + 1
        );
        let (variants, audio_tracks, subtitle_tracks) =
            parse_master_playlist(&current_text, &current_base);
        let best = variants
            .first()
            .ok_or_else(|| anyhow!("Master Playlist 中未找到有效的子流"))?;

        if chosen_audio_url.is_none() {
            if let Some(audio) = match_audio_track(best, &audio_tracks) {
                log::info!(
                    "检测到关联独立音轨 (group={}, name={}): {}",
                    audio.group_id,
                    audio.name,
                    audio.url
                );
                chosen_audio_url = Some(audio.url.clone());
            }
        }

        if chosen_sub_url.is_none() {
            if let Some(group) = best.subtitle_group.as_deref() {
                if let Some(sub) = subtitle_tracks
                    .iter()
                    .filter(|s| s.group_id == group)
                    .find(|s| s.is_default)
                    .or_else(|| subtitle_tracks.iter().find(|s| s.group_id == group))
                {
                    log::info!("检测到默认外挂字幕轨 ({}): {}", sub.name, sub.url);
                    chosen_sub_url = Some(sub.url.clone());
                }
            }
        }

        log::info!(
            "已选择视频子流 (bandwidth={}, resolution={:?}): {}",
            best.bandwidth,
            best.resolution,
            best.url
        );

        let (next_text, next_base) =
            fetch_m3u8_content(client, &best.url, headers, fallback_base_url).await?;
        current_text = next_text;
        current_base = next_base;
    }

    let audio_pair = if let Some(audio_url) = chosen_audio_url {
        Some(fetch_m3u8_content(client, &audio_url, headers, fallback_base_url).await?)
    } else {
        None
    };

    let sub_pair = if let Some(sub_url) = chosen_sub_url {
        Some(fetch_m3u8_content(client, &sub_url, headers, fallback_base_url).await?)
    } else {
        None
    };

    Ok((current_text, current_base, audio_pair, sub_pair))
}

/// 将元数据列表写入 `segments.json`
async fn save_segments_metadata(path: &str, items: &[DownloadItem]) -> Result<()> {
    let segments_metadata: Vec<SegmentMetadata> = items
        .iter()
        .map(|item| SegmentMetadata {
            seq_num: Some(item.seq_num),
            is_init: item.is_init,
            init_path: item.init_path.clone(),
            url: item.url.clone(),
            local_path: item.local_path.clone(),
            encryption: item.encryption.clone(),
            track: item.track,
            byte_range: item.byte_range,
            discontinuity_group: item.discontinuity_group,
        })
        .collect();

    let metadata_json = serde_json::to_string(&segments_metadata)?;
    tokio::fs::write(path, metadata_json).await?;
    Ok(())
}

/// 读取 `progress.dat` 已完成文件名集合；当存在过多重复行时自动压缩重写
async fn load_manifest_and_compact(manifest_path: &str) -> Result<HashSet<String>> {
    let mut unique = HashSet::new();
    let mut raw_count = 0usize;

    if let Ok(file) = tokio::fs::File::open(manifest_path).await {
        let reader = BufReader::new(file);
        let mut lines = reader.lines();
        while let Some(line) = lines.next_line().await? {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                raw_count += 1;
                unique.insert(trimmed.to_string());
            }
        }
    }

    if raw_count > unique.len() + 20 {
        let mut sorted: Vec<&String> = unique.iter().collect();
        sorted.sort();
        let mut compacted = String::with_capacity(unique.len() * 16);
        for name in sorted {
            compacted.push_str(name);
            compacted.push('\n');
        }
        if let Err(e) = tokio::fs::write(manifest_path, compacted.as_bytes()).await {
            log::warn!("压缩清单文件失败 ({}): {}", manifest_path, e);
        } else {
            log::debug!(
                "已压缩清单文件 {}: {} 行 -> {} 行",
                manifest_path,
                raw_count,
                unique.len()
            );
        }
    }

    Ok(unique)
}

/// 直播轨道增量拉取状态（支持视频主轨与独立音频轨共用）
struct LiveTrackState {
    source_url: String,
    prefix: &'static str,
    track: MergeTrack,
    current_text: String,
    seen_keys: HashSet<String>,
    next_part_idx: usize,
    next_init_idx: usize,
    init_cache: HashMap<(String, Option<(u64, u64)>), String>,
}

impl LiveTrackState {
    fn from_initial(
        source_url: String,
        prefix: &'static str,
        track: MergeTrack,
        initial_text: String,
        initial_items: &[DownloadItem],
    ) -> Self {
        let mut seen_keys = HashSet::new();
        let mut next_part_idx = 0usize;
        let mut next_init_idx = 0usize;
        let mut init_cache = HashMap::new();

        for item in initial_items {
            if item.track != track {
                continue;
            }
            if item.is_init {
                next_init_idx += 1;
                init_cache.insert((item.url.clone(), item.byte_range), item.local_path.clone());
            } else {
                next_part_idx += 1;
            }
            seen_keys.insert(format!("{:?}:{}:{}", item.track, item.seq_num, item.url));
        }

        Self {
            source_url,
            prefix,
            track,
            current_text: initial_text,
            seen_keys,
            next_part_idx,
            next_init_idx,
            init_cache,
        }
    }

    async fn poll_delta(
        &mut self,
        id: &str,
        temp_dir: &str,
        client: &Client,
        headers: &reqwest::header::HeaderMap,
        custom_key: Option<&str>,
        fallback_base_url: Option<&str>,
        key_cache: &mut HashMap<String, Vec<u8>>,
        all_items: &mut Vec<DownloadItem>,
        pending_batch: &mut Vec<DownloadItem>,
    ) -> bool {
        let (new_text, new_base) =
            match fetch_m3u8_content(client, &self.source_url, headers, fallback_base_url).await {
                Ok(res) => res,
                Err(e) => {
                    log::warn!("直播任务 [{}] 刷新播放列表失败，下周期重试: {}", id, e);
                    return false;
                }
            };

        let parsed_window = match parse_media_playlist(
            client,
            &new_text,
            &new_base,
            headers,
            custom_key,
            temp_dir,
            "live_tmp_",
            self.track,
            key_cache,
        )
        .await
        {
            Ok(items) => items,
            Err(e) => {
                log::warn!("直播任务 [{}] 解析增量播放列表失败: {}", id, e);
                return false;
            }
        };

        self.current_text = new_text;
        let has_seq_tag = self.current_text.contains("#EXT-X-MEDIA-SEQUENCE:");
        let mut batch_init_remapping: HashMap<String, String> = HashMap::new();
        let mut added = false;

        for mut item in parsed_window {
            let dedup_key = if has_seq_tag {
                format!("{:?}:{}", item.track, item.seq_num)
            } else {
                item.url.clone()
            };

            if item.is_init {
                let cache_k = (item.url.clone(), item.byte_range);
                if let Some(existing) = self.init_cache.get(&cache_k) {
                    batch_init_remapping.insert(item.local_path.clone(), existing.clone());
                    continue;
                }
                let old_path = item.local_path.clone();
                let new_path = format!("{}/{}init_{}.m4s", temp_dir, self.prefix, self.next_init_idx);
                self.next_init_idx += 1;
                self.init_cache.insert(cache_k, new_path.clone());
                batch_init_remapping.insert(old_path, new_path.clone());
                item.local_path = new_path;
                all_items.push(item.clone());
                pending_batch.push(item);
                added = true;
                continue;
            }

            if self.seen_keys.contains(&dedup_key) {
                continue;
            }
            self.seen_keys.insert(dedup_key);
            if let Some(ref ip) = item.init_path {
                if let Some(mapped) = batch_init_remapping.get(ip) {
                    item.init_path = Some(mapped.clone());
                }
            }
            item.local_path = format!("{}/{}part_{}.ts", temp_dir, self.prefix, self.next_part_idx);
            self.next_part_idx += 1;
            all_items.push(item.clone());
            pending_batch.push(item);
            added = true;
        }

        added
    }

    fn has_endlist(&self) -> bool {
        self.current_text
            .lines()
            .any(|l| l.trim().starts_with("#EXT-X-ENDLIST"))
    }
}

/// 直播流录制主循环（支持单流及音视频双轨直播、180s 空转自动收尾与手动停止合并）
#[allow(clippy::too_many_arguments)]
async fn run_live_recording(
    id: &str,
    temp_dir: &str,
    segments_metadata_path: &str,
    manifest_path: &str,
    client: &Client,
    headers: &reqwest::header::HeaderMap,
    custom_key: Option<&str>,
    fallback_base_url: Option<&str>,
    initial_video_text: String,
    video_source_url: String,
    audio_live_opt: Option<(String, String)>,
    initial_items: Vec<DownloadItem>,
    concurrency: usize,
    cancelled: &Arc<AtomicBool>,
    stop_live: &Arc<AtomicBool>,
    metrics: &Arc<DownloadMetrics>,
    limiter: Option<&Arc<BandwidthLimiter>>,
) -> Result<Vec<DownloadItem>> {
    metrics.is_live.store(true, Ordering::SeqCst);

    let mut all_items = initial_items;
    let video_prefix = if audio_live_opt.is_some() { "v_" } else { "" };
    let mut video_state = LiveTrackState::from_initial(
        video_source_url,
        video_prefix,
        MergeTrack::Video,
        initial_video_text,
        &all_items,
    );
    let mut audio_state = audio_live_opt.map(|(a_text, a_url)| {
        LiveTrackState::from_initial(a_url, "a_", MergeTrack::Audio, a_text, &all_items)
    });

    save_segments_metadata(segments_metadata_path, &all_items).await?;
    metrics.set_total_chunks(all_items.len());

    let manifest_writer = Arc::new(Mutex::new(
        tokio::fs::File::options()
            .append(true)
            .create(true)
            .open(manifest_path)
            .await?,
    ));
    let semaphore = Arc::new(Semaphore::new(concurrency.max(2)));

    let mut key_cache: HashMap<String, Vec<u8>> = HashMap::new();
    let mut first_batch = true;
    let mut pending_batch = all_items.clone();
    let mut last_new_segment_at = Instant::now();
    const LIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

    loop {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }

        if !first_batch {
            let target_secs = parse_target_duration(&video_state.current_text);
            let steps = (target_secs * 5).max(5);
            for _ in 0..steps {
                if cancelled.load(Ordering::Relaxed) || stop_live.load(Ordering::Relaxed) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }

            if cancelled.load(Ordering::Relaxed) || stop_live.load(Ordering::Relaxed) {
                break;
            }

            pending_batch.clear();
            let v_added = video_state
                .poll_delta(
                    id,
                    temp_dir,
                    client,
                    headers,
                    custom_key,
                    fallback_base_url,
                    &mut key_cache,
                    &mut all_items,
                    &mut pending_batch,
                )
                .await;
            let a_added = if let Some(ref mut a_state) = audio_state {
                a_state
                    .poll_delta(
                        id,
                        temp_dir,
                        client,
                        headers,
                        custom_key,
                        fallback_base_url,
                        &mut key_cache,
                        &mut all_items,
                        &mut pending_batch,
                    )
                    .await
            } else {
                false
            };

            if v_added || a_added {
                last_new_segment_at = Instant::now();
                save_segments_metadata(segments_metadata_path, &all_items).await?;
                metrics.set_total_chunks(all_items.len());
            } else if last_new_segment_at.elapsed() >= LIVE_IDLE_TIMEOUT {
                log::warn!(
                    "直播任务 [{}] 连续 {} 秒无新增分片，判定为直播结束并进入合并",
                    id,
                    LIVE_IDLE_TIMEOUT.as_secs()
                );
                stop_live.store(true, Ordering::SeqCst);
                break;
            }
        }
        first_batch = false;

        if !pending_batch.is_empty() {
            let mut handles = Vec::new();
            for item in pending_batch.drain(..) {
                let client = client.clone();
                let semaphore = Arc::clone(&semaphore);
                let cancelled = Arc::clone(cancelled);
                let metrics = Arc::clone(metrics);
                let manifest_writer = Arc::clone(&manifest_writer);
                let headers = headers.clone();
                let limiter = limiter.cloned();

                handles.push(tokio::spawn(async move {
                    let _permit = semaphore.acquire().await?;
                    for attempt in 1..=5u32 {
                        if cancelled.load(Ordering::Relaxed) {
                            return Ok::<(), anyhow::Error>(());
                        }
                        let res = download_file(
                            item.seq_num,
                            item.is_init,
                            item.track == MergeTrack::Subtitle,
                            item.byte_range,
                            &client,
                            &item.url,
                            &item.local_path,
                            &cancelled,
                            item.encryption.clone(),
                            metrics.clone(),
                            &headers,
                            limiter.as_deref(),
                        )
                        .await;
                        match res {
                            Ok(DownloadResult::Success(f)) => {
                                if let Some(rel) = Path::new(&f).file_name().and_then(|s| s.to_str())
                                {
                                    let mut w = manifest_writer.lock().await;
                                    w.write_all(format!("{}\n", rel).as_bytes()).await?;
                                }
                                metrics.completed_chunks.fetch_add(1, Ordering::Relaxed);
                                return Ok(());
                            }
                            Ok(DownloadResult::Cancelled(_)) => return Ok(()),
                            Err(e) => {
                                let is_det = e
                                    .downcast_ref::<SegmentError>()
                                    .map(|se| matches!(se.kind, SegmentFailureKind::Deterministic))
                                    .unwrap_or(false);
                                if is_det || attempt >= 5 {
                                    return Ok(());
                                }
                                if sleep_cancellable(Duration::from_millis(400), &cancelled).await {
                                    return Ok(());
                                }
                            }
                            Ok(DownloadResult::Skipped(_)) => {
                                if attempt >= 5
                                    || sleep_cancellable(Duration::from_millis(400), &cancelled)
                                        .await
                                {
                                    return Ok(());
                                }
                            }
                        }
                    }
                    Ok(())
                }));
            }

            for h in handles {
                let _ = h.await;
            }
            let _ = manifest_writer.lock().await.flush().await;
        }

        if video_state.has_endlist() {
            log::info!("直播流 [{}] 检测到 #EXT-X-ENDLIST，录制结束准备合并", id);
            break;
        }
        if stop_live.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
            break;
        }
    }

    metrics.is_live.store(false, Ordering::SeqCst);
    if stop_live.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed) {
        let done = metrics.completed_chunks.load(Ordering::Relaxed);
        metrics.set_total_chunks(done);
    }

    let mut ready_items = Vec::new();
    for item in all_items {
        if item.is_init {
            ready_items.push(item);
        } else if tokio::fs::metadata(&item.local_path)
            .await
            .map(|m| m.len() > 0)
            .unwrap_or(false)
        {
            ready_items.push(item);
        }
    }

    Ok(ready_items)
}

/// M3U8下载主函数
pub async fn download_m3u8(
    id: String,
    url: &str,
    name: &str,
    temp_dir: &str,
    output_dir: &str,
    concurrency: usize,
    cancelled: Arc<AtomicBool>,
    app_handle: AppHandle,
    options: DownloadOptions,
) -> Result<()> {
    fs::create_dir_all(temp_dir).await?;

    let client = build_http_client(concurrency, options.proxy.as_deref())?;
    let (custom_key, fallback_base_url) = extract_special_options(&options);
    let headers = preprocess_headers(&options.headers);
    let auto_retry = options.auto_retry;
    let limiter = BandwidthLimiter::new(options.speed_limit_kb);
    let output_format = options.output_format;
    let stop_live = Arc::clone(&options.stop_live);

    log::info!(
        "headers(redacted): {:#?}",
        redact_headers_for_log(&headers)
    );

    // --- 步骤 1: 解析 M3U8，收集初始化头与分片信息 ---
    let segments_metadata_path = format!("{}/segments.json", temp_dir);
    let manifest_path = format!("{}/progress.dat", temp_dir);
    let mut all_download_items: Vec<DownloadItem> = Vec::new();
    let mut live_context: Option<(String, String, Option<(String, String)>)> = None;

    let has_saved_segments = tokio::fs::metadata(&segments_metadata_path).await.is_ok();

    if has_saved_segments && !options.refresh_playlist {
        log::info!("从本地加载分片元数据: {}", segments_metadata_path);
        let metadata_content = tokio::fs::read_to_string(&segments_metadata_path).await?;
        let segments_metadata: Vec<SegmentMetadata> = serde_json::from_str(&metadata_content)?;

        for (index, segment) in segments_metadata.into_iter().enumerate() {
            let seq_num = segment.seq_num.unwrap_or(index as u64);
            all_download_items.push(DownloadItem {
                seq_num,
                is_init: segment.is_init,
                init_path: segment.init_path,
                url: segment.url,
                local_path: segment.local_path,
                encryption: segment.encryption,
                track: segment.track,
                byte_range: segment.byte_range,
                discontinuity_group: segment.discontinuity_group,
            });
        }
    } else {
        if options.refresh_playlist && has_saved_segments {
            log::info!(
                "任务 [{}] 启用刷新播放列表续传：重新拉取最新地址并保留已下载分片进度",
                id
            );
        }

        let (video_text, video_base_url, audio_opt, sub_opt) = if options
            .selected_video_url
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            resolve_master_playlists(
                &client,
                String::new(),
                String::new(),
                &headers,
                fallback_base_url.as_deref(),
                options.selected_video_url.as_deref(),
                options.selected_audio_url.as_deref(),
                options.selected_subtitle_url.as_deref(),
            )
            .await?
        } else {
            let (initial_text, initial_base_url) =
                fetch_m3u8_content(&client, url, &headers, fallback_base_url.as_deref()).await?;

            resolve_master_playlists(
                &client,
                initial_text,
                initial_base_url,
                &headers,
                fallback_base_url.as_deref(),
                None,
                options.selected_audio_url.as_deref(),
                options.selected_subtitle_url.as_deref(),
            )
            .await?
        };

        let mut key_cache: HashMap<String, Vec<u8>> = HashMap::new();
        let has_audio = audio_opt.is_some();
        let video_prefix = if has_audio { "v_" } else { "" };

        let video_items = parse_media_playlist(
            &client,
            &video_text,
            &video_base_url,
            &headers,
            custom_key.as_deref(),
            temp_dir,
            video_prefix,
            MergeTrack::Video,
            &mut key_cache,
        )
        .await?;
        all_download_items.extend(video_items);

        if let Some((ref audio_text, ref audio_base_url)) = audio_opt {
            let audio_items = parse_media_playlist(
                &client,
                audio_text,
                audio_base_url,
                &headers,
                custom_key.as_deref(),
                temp_dir,
                "a_",
                MergeTrack::Audio,
                &mut key_cache,
            )
            .await?;
            all_download_items.extend(audio_items);
        }

        if let Some((sub_text, sub_base_url)) = sub_opt {
            let sub_items = parse_media_playlist(
                &client,
                &sub_text,
                &sub_base_url,
                &headers,
                custom_key.as_deref(),
                temp_dir,
                "s_",
                MergeTrack::Subtitle,
                &mut key_cache,
            )
            .await?;
            all_download_items.extend(sub_items);
        }

        // 无 #EXT-X-ENDLIST 且非静态内联输入且非刷新旧任务时，识别为直播录制模式（支持单流及双轨直播）
        let is_live_stream = !is_static_inline_source(url)
            && !options.refresh_playlist
            && !has_saved_segments
            && !video_text
                .lines()
                .any(|l| l.trim().starts_with("#EXT-X-ENDLIST"));

        if is_live_stream && video_base_url.starts_with("http") {
            let audio_live = audio_opt.filter(|(_, a_url)| a_url.starts_with("http"));
            live_context = Some((video_text, video_base_url, audio_live));
        } else {
            save_segments_metadata(&segments_metadata_path, &all_download_items).await?;
            log::info!("已保存分片元数据到: {}", segments_metadata_path);
        }
    }

    if all_download_items
        .iter()
        .all(|item| item.is_init || item.track == MergeTrack::Subtitle)
    {
        log::warn!("M3U8 [{} {}] 中未找到任何有效媒体分片", id, name);
        return Err(anyhow::anyhow!("M3U8中未找到任何有效媒体分片"));
    }

    // --- 步骤 2: 预扫描本地断点状态并初始化指标（避免监控首帧从 0% 突然跳变） ---
    let total_chunks = all_download_items.len();
    let metrics = Arc::new(DownloadMetrics::new(total_chunks));
    let mut initial_completed_names = if live_context.is_none() {
        load_manifest_and_compact(&manifest_path).await?
    } else {
        HashSet::new()
    };

    if live_context.is_none() && !initial_completed_names.is_empty() {
        let mut valid_resumed_names = HashSet::new();
        for item in &all_download_items {
            let relative_name = match Path::new(&item.local_path)
                .file_name()
                .and_then(|s| s.to_str())
            {
                Some(name) => name,
                None => continue,
            };
            if initial_completed_names.contains(relative_name) {
                if let Ok(meta) = tokio::fs::metadata(&item.local_path).await {
                    if meta.len() > 0 {
                        let file_size = meta.len() as usize;
                        metrics.completed_chunks.fetch_add(1, Ordering::Relaxed);
                        metrics
                            .downloaded_bytes
                            .fetch_add(file_size, Ordering::Relaxed);
                        metrics.update_total_bytes(file_size);
                        valid_resumed_names.insert(relative_name.to_string());
                    }
                }
            }
        }
        initial_completed_names = valid_resumed_names;
    }

    // --- 步骤 3: 启动无锁监控任务 ---
    let speed_handle = run_monitor_task(
        id.clone(),
        Arc::clone(&cancelled),
        Arc::clone(&metrics),
        app_handle.clone(),
    )
    .await;

    // 直播流独立录制管线
    if let Some((init_video_text, live_url, audio_live_opt)) = live_context {
        let recorded_items = run_live_recording(
            &id,
            temp_dir,
            &segments_metadata_path,
            &manifest_path,
            &client,
            &headers,
            custom_key.as_deref(),
            fallback_base_url.as_deref(),
            init_video_text,
            live_url,
            audio_live_opt,
            all_download_items,
            concurrency,
            &cancelled,
            &stop_live,
            &metrics,
            limiter.as_ref(),
        )
        .await?;

        speed_handle.await?;

        if cancelled.load(Ordering::Relaxed) {
            log::warn!("直播任务 [{}] 检测已被取消，结束录制", id);
            return Ok(());
        }

        let merge_items: Vec<MergeItem> = recorded_items
            .into_iter()
            .filter(|item| !item.is_init)
            .map(|item| MergeItem {
                init_path: item.init_path,
                segment_path: item.local_path,
                track: item.track,
                discontinuity_group: item.discontinuity_group,
            })
            .collect();

        if merge_items.is_empty() {
            return Err(anyhow!("未录制到任何有效媒体分片"));
        }

        merge_files(
            id.clone(),
            name,
            merge_items,
            temp_dir,
            output_dir,
            app_handle.clone(),
            output_format,
            Some(&cancelled),
        )
        .await?;

        return Ok(());
    }

    // ==========================================
    //  点播流下载循环（支持断点续传与令牌刷新续传）
    // ==========================================
    let merge_items: Vec<MergeItem> = all_download_items
        .iter()
        .filter(|item| !item.is_init)
        .map(|item| MergeItem {
            init_path: item.init_path.clone(),
            segment_path: item.local_path.clone(),
            track: item.track,
            discontinuity_group: item.discontinuity_group,
        })
        .collect();

    let mut round = 0usize;
    let mut is_first_pass = true;
    let mut failure_error: Option<anyhow::Error> = None;

    loop {
        let completed_segment_names = if is_first_pass {
            std::mem::take(&mut initial_completed_names)
        } else {
            load_manifest_and_compact(&manifest_path).await?
        };
        is_first_pass = false;

        log::info!(
            "任务 [{}]: 从清单文件中加载了 {} 条已完成记录 (第 {} 轮)",
            id,
            completed_segment_names.len(),
            round + 1
        );

        let mut pending_downloads = Vec::new();
        for item in &all_download_items {
            let relative_name = match Path::new(&item.local_path)
                .file_name()
                .and_then(|s| s.to_str())
            {
                Some(name) => name,
                None => continue,
            };

            if !completed_segment_names.contains(relative_name) {
                pending_downloads.push(item.clone());
            } else if round > 0 {
                // 后续重试轮次再复核一次磁盘文件完整性
                let exists_ok = tokio::fs::metadata(&item.local_path)
                    .await
                    .map(|m| m.len() > 0)
                    .unwrap_or(false);
                if !exists_ok {
                    pending_downloads.push(item.clone());
                }
            }
        }

        log::info!(
            "任务 [{}]: 总下载项(含初始化头/字幕) {}, 清单已完成 {}, 本轮待下载 {} (第 {} 轮)",
            id,
            total_chunks,
            completed_segment_names.len(),
            pending_downloads.len(),
            round + 1
        );

        if pending_downloads.is_empty() {
            log::info!("任务 [{}] 所有分片均已就绪，准备合并", id);
            break;
        }

        let manifest_writer = Arc::new(Mutex::new(
            tokio::fs::File::options()
                .append(true)
                .create(true)
                .open(&manifest_path)
                .await?,
        ));

        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut handles = Vec::new();

        for item in pending_downloads {
            let client = client.clone();
            let semaphore = Arc::clone(&semaphore);
            let cancelled = Arc::clone(&cancelled);
            let metrics = Arc::clone(&metrics);
            let manifest_writer = Arc::clone(&manifest_writer);
            let headers = headers.clone();
            let limiter = limiter.clone();

            handles.push(tokio::spawn(async move {
                let _permit = semaphore.acquire().await?;

                const MAX_TRANSIENT_RETRIES: u32 = 12;
                const MAX_DETERMINISTIC_RETRIES: u32 = 2;

                for attempt in 1..=MAX_TRANSIENT_RETRIES {
                    if cancelled.load(Ordering::Relaxed) {
                        return Ok::<(), anyhow::Error>(());
                    }
                    let result = download_file(
                        item.seq_num,
                        item.is_init,
                        item.track == MergeTrack::Subtitle,
                        item.byte_range,
                        &client,
                        &item.url,
                        &item.local_path,
                        &cancelled,
                        item.encryption.clone(),
                        metrics.clone(),
                        &headers,
                        limiter.as_deref(),
                    )
                    .await;

                    match result {
                        Ok(DownloadResult::Success(f)) => {
                            log::debug!("下载成功 [{}]（尝试次数 {}）", f, attempt);

                            if let Some(relative_name) =
                                Path::new(&f).file_name().and_then(|s| s.to_str())
                            {
                                let mut writer = manifest_writer.lock().await;
                                writer
                                    .write_all(format!("{}\n", relative_name).as_bytes())
                                    .await?;
                            }

                            metrics.completed_chunks.fetch_add(1, Ordering::Relaxed);
                            return Ok(());
                        }
                        Ok(DownloadResult::Skipped(f)) => {
                            if attempt < MAX_TRANSIENT_RETRIES {
                                let delay = retry_delay(attempt);
                                log::warn!(
                                    "分片 [{}] 返回空数据（第 {}/{} 次尝试），{:?} 后重试",
                                    f,
                                    attempt,
                                    MAX_TRANSIENT_RETRIES,
                                    delay
                                );
                                if sleep_cancellable(delay, &cancelled).await {
                                    return Ok(());
                                }
                            } else {
                                log::error!(
                                    "分片 [{}] 连续 {} 次返回空数据，放弃本轮下载",
                                    f,
                                    MAX_TRANSIENT_RETRIES
                                );
                            }
                        }
                        Ok(DownloadResult::Cancelled(f)) => {
                            log::debug!("分片 [{}] 因取消而中断", f);
                            return Ok(());
                        }
                        Err(e) => {
                            let seg_err = e.downcast_ref::<SegmentError>();
                            let (max_retries, delay) = match seg_err.map(|s| &s.kind) {
                                Some(SegmentFailureKind::Deterministic) => {
                                    (MAX_DETERMINISTIC_RETRIES, Duration::from_millis(500))
                                }
                                Some(SegmentFailureKind::RateLimited(retry_after)) => (
                                    MAX_TRANSIENT_RETRIES,
                                    retry_after.unwrap_or_else(|| retry_delay(attempt + 1)),
                                ),
                                _ => (MAX_TRANSIENT_RETRIES, retry_delay(attempt)),
                            };

                            if attempt < max_retries {
                                log::warn!(
                                    "分片 [{}] 第 {}/{} 次下载失败：{}，{:?} 后重试",
                                    item.local_path,
                                    attempt,
                                    max_retries,
                                    e,
                                    delay
                                );
                                if sleep_cancellable(delay, &cancelled).await {
                                    return Ok(());
                                }
                            } else {
                                log::error!(
                                    "分片 [{}] 连续 {} 次下载失败：{}，放弃本轮下载",
                                    item.local_path,
                                    max_retries,
                                    e
                                );
                                break;
                            }
                        }
                    }
                }
                Ok(())
            }));
        }

        for handle in handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log::warn!("分片下载任务异常退出: {}", e),
                Err(e) => log::error!("分片下载任务崩溃: {}", e),
            }
        }
        let _ = manifest_writer.lock().await.flush().await;

        let completed_count = load_manifest_and_compact(&manifest_path).await?.len();

        if cancelled.load(Ordering::Relaxed) {
            log::info!(
                "任务 [{}] 未完成下载。预期: {}, 已完成: {}. 任务已被取消",
                id,
                total_chunks,
                completed_count
            );
            break;
        }

        if completed_count >= total_chunks {
            log::info!("任务 [{}] 所有分片均已就绪，准备合并", id);
            break;
        }

        if !auto_retry {
            let missing = total_chunks.saturating_sub(completed_count);
            log::error!(
                "任务 [{}] 未能集齐所有分片且未开启自动重试。预期: {}, 实际: {}. 下载失败",
                id,
                total_chunks,
                completed_count
            );
            metrics.failed.store(true, Ordering::SeqCst);
            failure_error = Some(anyhow!("有 {} 个分片下载失败，未开启自动重试", missing));
            break;
        }

        round += 1;
        log::warn!(
            "任务 [{}] 第 {} 轮未能集齐所有分片 (已集齐 {}/{})，3秒后开始第 {} 轮重试...",
            id,
            round,
            completed_count,
            total_chunks,
            round + 1
        );
        if sleep_cancellable(Duration::from_secs(3), &cancelled).await {
            break;
        }
    }

    speed_handle.await?;

    if let Some(err) = failure_error {
        return Err(err);
    }

    if cancelled.load(Ordering::Relaxed) {
        log::warn!("任务 [{}] 检测已被取消，结束下载", id);
        return Ok(());
    }

    // --- 步骤 6: 合并为目标格式 ---
    merge_files(
        id.clone(),
        name,
        merge_items,
        temp_dir,
        output_dir,
        app_handle.clone(),
        output_format,
        Some(&cancelled),
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cipher::{block_padding::Pkcs7 as EncPkcs7, BlockEncryptMut};

    #[test]
    fn test_parse_attribute_list_case_and_quoted_comma() {
        let attrs = parse_attribute_list(
            r#"method=AES-128,uri="https://example.com/key?a=1,2",iv=0x000102030405060708090a0b0c0d0e0f,KeyFormat="identity""#,
        );
        assert_eq!(attrs.get("METHOD").map(String::as_str), Some("AES-128"));
        assert_eq!(
            attrs.get("URI").map(String::as_str),
            Some("https://example.com/key?a=1,2")
        );
        assert_eq!(
            attrs.get("IV").map(String::as_str),
            Some("0x000102030405060708090a0b0c0d0e0f")
        );
        assert_eq!(attrs.get("KEYFORMAT").map(String::as_str), Some("identity"));
    }

    #[test]
    fn test_parse_byterange_explicit_and_implicit() {
        let r1 = parse_byterange("720@0", None).unwrap();
        assert_eq!(r1, (0, 719));
        let r2 = parse_byterange("1000", Some(r1.1)).unwrap();
        assert_eq!(r2, (720, 1719));
        let r3 = parse_byterange("500@2000", Some(r2.1)).unwrap();
        assert_eq!(r3, (2000, 2499));
        assert!(parse_byterange("0@10", None).is_err());
    }

    #[test]
    fn test_resolve_url_normalization() {
        let base = "https://cdn.example.com/hls/v1/sub/index.m3u8?token=abc/def";
        assert_eq!(
            resolve_url(base, "../seg/001.ts"),
            "https://cdn.example.com/hls/v1/seg/001.ts"
        );
        assert_eq!(
            resolve_url(base, "./002.ts"),
            "https://cdn.example.com/hls/v1/sub/002.ts"
        );
        assert_eq!(
            resolve_url(base, "/root/003.ts"),
            "https://cdn.example.com/root/003.ts"
        );
        assert_eq!(
            resolve_url(base, "//other.cdn.com/004.ts"),
            "https://other.cdn.com/004.ts"
        );
        assert_eq!(
            resolve_url(base, "data:text/plain;base64,SGVsbG8="),
            "data:text/plain;base64,SGVsbG8="
        );
    }

    #[tokio::test]
    async fn test_utf8_bom_validation() {
        let with_bom = "\u{FEFF}#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:5.0,\n0.ts\n#EXT-X-ENDLIST";
        assert!(
            validate_m3u8_response(StatusCode::OK, with_bom, Some("text/plain"))
                .await
                .is_ok()
        );
    }

    #[test]
    fn test_master_playlist_variants_and_audio_subtitle_match() {
        let m3u8 = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",LANGUAGE="en",DEFAULT=NO,AUTOSELECT=YES,URI="audio_en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="中文",LANGUAGE="zh",DEFAULT=YES,AUTOSELECT=YES,URI="audio_zh.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="简体中文",LANGUAGE="zh-CN",DEFAULT=YES,AUTOSELECT=YES,URI="sub_zh.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1500000,RESOLUTION=1280x720,AUDIO="aac",SUBTITLES="subs"
720p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4500000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2",AUDIO="aac",SUBTITLES="subs"
1080p/index.m3u8
"#;
        let (variants, audio_tracks, sub_tracks) =
            parse_master_playlist(m3u8, "https://example.com/videos/master.m3u8");
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0].resolution.as_deref(), Some("1920x1080"));
        assert_eq!(
            variants[0].url,
            "https://example.com/videos/1080p/index.m3u8"
        );
        assert_eq!(audio_tracks.len(), 2);
        assert_eq!(sub_tracks.len(), 1);
        assert_eq!(
            sub_tracks[0].url,
            "https://example.com/videos/sub_zh.m3u8"
        );
        let matched = match_audio_track(&variants[0], &audio_tracks).unwrap();
        assert_eq!(matched.name, "中文");
        assert_eq!(matched.url, "https://example.com/videos/audio_zh.m3u8");
    }

    #[test]
    fn test_raw_key_and_aes128_roundtrip() {
        let hex_key = "00112233445566778899aabbccddeeff";
        let key = parse_raw_key(hex_key).unwrap();
        assert_eq!(key.len(), 16);

        let plaintext = b"G\x40\x00\x10TS_MOCK_PAYLOAD_1234567890";
        let mut iv = vec![0u8; 16];
        iv[8..16].copy_from_slice(&5u64.to_be_bytes());

        let mut enc_buf = vec![0u8; plaintext.len() + 16];
        enc_buf[..plaintext.len()].copy_from_slice(plaintext);
        let encrypted = cbc::Encryptor::<Aes128>::new(
            GenericArray::from_slice(&key),
            GenericArray::from_slice(&iv),
        )
        .encrypt_padded_mut::<EncPkcs7>(&mut enc_buf, plaintext.len())
        .unwrap()
        .to_vec();

        let decrypted = decrypt_aes128(
            "https://example.com/5.ts",
            encrypted,
            5,
            EncryptionInfo { key, iv: None },
        )
        .unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn test_redact_headers_for_log() {
        let mut map = reqwest::header::HeaderMap::new();
        map.insert("Cookie", HeaderValue::from_static("session=supersecretvalue1234"));
        map.insert("Authorization", HeaderValue::from_static("Bearer abcdefghijklmnop"));
        map.insert("Referer", HeaderValue::from_static("https://example.com/"));
        let redacted = redact_headers_for_log(&map);
        let cookie_val = &redacted.iter().find(|(k, _)| k == "cookie").unwrap().1;
        assert!(!cookie_val.contains("supersecret"));
        assert!(cookie_val.contains("***"));
        let ref_val = &redacted.iter().find(|(k, _)| k == "referer").unwrap().1;
        assert_eq!(ref_val, "https://example.com/");
    }

    #[tokio::test]
    async fn test_parse_media_playlist_byterange_map_and_discontinuity() {
        let playlist = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-MAP:URI="init.mp4",BYTERANGE="720@0"
#EXTINF:4.0,
#EXT-X-BYTERANGE:1000@720
media.mp4
#EXTINF:4.0,
#EXT-X-BYTERANGE:1500
media.mp4
#EXT-X-DISCONTINUITY
#EXTINF:4.0,
#EXT-X-BYTERANGE:800
media.mp4
#EXT-X-ENDLIST
"#;
        let client = Client::new();
        let headers = reqwest::header::HeaderMap::new();
        let mut key_cache = HashMap::new();
        let items = parse_media_playlist(
            &client,
            playlist,
            "https://example.com/vod/index.m3u8",
            &headers,
            None,
            "/tmp/test_m3u8",
            "",
            MergeTrack::Video,
            &mut key_cache,
        )
        .await
        .unwrap();

        assert_eq!(items.len(), 4);
        assert!(items[0].is_init);
        assert_eq!(items[0].byte_range, Some((0, 719)));
        assert_eq!(items[1].seq_num, 10);
        assert_eq!(items[1].byte_range, Some((720, 1719)));
        assert_eq!(items[1].discontinuity_group, 0);
        assert_eq!(items[2].seq_num, 11);
        assert_eq!(items[2].byte_range, Some((1720, 3219)));
        assert_eq!(items[3].seq_num, 12);
        assert_eq!(items[3].byte_range, Some((3220, 4019)));
        assert_eq!(items[3].discontinuity_group, 1);
    }

    #[tokio::test]
    async fn test_sleep_cancellable_and_bandwidth_limiter() {
        let cancel_flag = AtomicBool::new(true);
        // 已取消时立即中断返回 true
        assert!(sleep_cancellable(Duration::from_secs(5), &cancel_flag).await);

        let active_flag = AtomicBool::new(false);
        let limiter = BandwidthLimiter::new(1024).unwrap(); // 1 MB/s
        // 小块突发消耗应能迅速完成
        limiter.consume(1024, &active_flag).await;
    }
}
