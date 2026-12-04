//! 下载监控模块
//! 负责基于无锁原子指标计算滑动平均速度、动态估算总大小与 ETA 剩余时间，
//! 并通过 Tauri 事件（`download_progress`）向前端报告状态。

use serde_json::json;
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

/// 下载指标跟踪结构体（全无锁原子字段）
#[derive(Clone)]
pub struct DownloadMetrics {
    pub total_chunks: Arc<AtomicUsize>,
    pub total_bytes: Arc<AtomicUsize>,
    pub downloaded_bytes: Arc<AtomicUsize>,
    pub completed_chunks: Arc<AtomicUsize>,
    pub failed: Arc<AtomicBool>,
    pub is_live: Arc<AtomicBool>,
}

impl DownloadMetrics {
    pub fn new(total_chunks: usize) -> Self {
        Self {
            total_chunks: Arc::new(AtomicUsize::new(total_chunks)),
            total_bytes: Arc::new(AtomicUsize::new(0)),
            downloaded_bytes: Arc::new(AtomicUsize::new(0)),
            completed_chunks: Arc::new(AtomicUsize::new(0)),
            failed: Arc::new(AtomicBool::new(false)),
            is_live: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 更新总分片数（直播录制过程中分片数会持续增长）
    pub fn set_total_chunks(&self, total: usize) {
        self.total_chunks.store(total, Ordering::Relaxed);
    }

    /// 累加预估的总字节数
    pub fn update_total_bytes(&self, size: usize) {
        self.total_bytes.fetch_add(size, Ordering::Relaxed);
    }

    /// 无锁记录已下载的数据块字节数
    #[inline]
    pub fn record_chunk(&self, size: usize) {
        self.downloaded_bytes.fetch_add(size, Ordering::Relaxed);
    }

    /// 获取进度百分比
    #[inline]
    fn get_progress(&self) -> f64 {
        let total = self.total_chunks.load(Ordering::Relaxed);
        if total == 0 {
            0.0
        } else {
            let chunks = self.completed_chunks.load(Ordering::Relaxed) as f64;
            (chunks / total as f64 * 100.0).clamp(0.0, 100.0)
        }
    }
}

/// 格式化速率显示文本
fn format_speed(bytes_per_sec: f64) -> (f64, &'static str) {
    let speed_kb = bytes_per_sec / 1024.0;
    if speed_kb >= 1024.0 {
        (speed_kb / 1024.0, "MB/s")
    } else {
        (speed_kb, "KB/s")
    }
}

/// 运行下载监控任务
pub async fn run_monitor_task(
    id: String,
    cancelled: Arc<AtomicBool>,
    metrics: Arc<DownloadMetrics>,
    app_handle: AppHandle,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(200));
        let mut last_emit_time = Instant::now() - Duration::from_secs(1);
        let mut last_data: Option<serde_json::Value> = None;

        // 监控协程独享的 2 秒滑窗采样与 EMA 状态（完全无锁）
        let mut window: VecDeque<(Instant, usize)> = VecDeque::with_capacity(16);
        let mut prev_bytes = metrics.downloaded_bytes.load(Ordering::Relaxed);
        let mut ema_bps: f64 = 0.0;
        let mut last_nonzero_at = Instant::now();

        loop {
            interval.tick().await;

            let now = Instant::now();
            let current_bytes = metrics.downloaded_bytes.load(Ordering::Relaxed);
            let delta = current_bytes.saturating_sub(prev_bytes);
            prev_bytes = current_bytes;

            if delta > 0 {
                last_nonzero_at = now;
            }
            window.push_back((now, delta));

            let cutoff = now - Duration::from_secs(2);
            while let Some(&(t, _)) = window.front() {
                if t < cutoff {
                    window.pop_front();
                } else {
                    break;
                }
            }

            let window_bytes: usize = window.iter().map(|(_, b)| *b).sum();
            let window_span = window
                .front()
                .map(|(oldest, _)| now.duration_since(*oldest).as_secs_f64())
                .unwrap_or(0.0)
                .max(0.4);

            let instant_bps = if window_bytes == 0 || now.duration_since(last_nonzero_at) > Duration::from_millis(1500) {
                0.0
            } else {
                window_bytes as f64 / window_span
            };

            if instant_bps <= 0.0 {
                ema_bps = 0.0;
            } else if ema_bps <= 0.0 {
                ema_bps = instant_bps;
            } else {
                ema_bps = 0.35 * instant_bps + 0.65 * ema_bps;
            }

            let is_cancelled = cancelled.load(Ordering::Relaxed);
            let is_failed = metrics.failed.load(Ordering::Relaxed);
            let is_live = metrics.is_live.load(Ordering::Relaxed);
            let chunks_completed = metrics.completed_chunks.load(Ordering::Relaxed);
            let chunks_total = metrics.total_chunks.load(Ordering::Relaxed);
            let is_downloaded = !is_live && chunks_total > 0 && chunks_completed >= chunks_total;
            let final_state = is_cancelled || is_failed || is_downloaded;

            let time_since_last_emit = now.duration_since(last_emit_time).as_millis();

            if time_since_last_emit >= 1000 || final_state {
                let progress = metrics.get_progress();

                let (effective_bps, (speed_val, speed_unit)) = if final_state {
                    (0.0, (0.0, "KB/s"))
                } else {
                    (ema_bps, format_speed(ema_bps))
                };

                // 基于已完成分片动态估算总大小与剩余时间（秒）
                let estimated_total_bytes = if !is_live && chunks_completed > 0 && chunks_total > 0 {
                    ((current_bytes as f64 / chunks_completed as f64) * chunks_total as f64)
                        .round() as usize
                } else {
                    metrics.total_bytes.load(Ordering::Relaxed)
                };

                let eta_seconds: Option<u64> = if !final_state
                    && !is_live
                    && chunks_completed > 0
                    && chunks_completed < chunks_total
                    && effective_bps >= 1024.0
                {
                    let remaining_bytes = estimated_total_bytes.saturating_sub(current_bytes);
                    Some((remaining_bytes as f64 / effective_bps).ceil() as u64)
                } else {
                    None
                };

                let status_info = if is_failed {
                    (401, "下载失败")
                } else {
                    match (is_cancelled, is_downloaded, is_live) {
                        (true, _, _) => (0, "已取消"),
                        (false, true, _) => (3, "下载完成"),
                        (false, false, true) => (2, "直播录制中"),
                        (false, false, false) => (2, "下载中"),
                    }
                };

                let current_data = json!({
                    "id": id,
                    "progress": progress.floor() as u32,
                    "speed": format!("{:.2} {}", speed_val, speed_unit),
                    "speedBytesPerSec": effective_bps.round() as u64,
                    "etaSeconds": eta_seconds,
                    "status": status_info.0,
                    "message": status_info.1,
                    "isMerged": false,
                    "isLive": is_live,
                    "details": {
                        "chunks": chunks_completed,
                        "total_chunks": chunks_total,
                        "downloaded": current_bytes,
                        "total_bytes": estimated_total_bytes,
                    }
                });

                if last_data.as_ref() != Some(&current_data) {
                    app_handle
                        .emit("download_progress", current_data.clone())
                        .ok();
                    last_data = Some(current_data);
                }

                last_emit_time = now;
            }

            if final_state {
                break;
            }
        }
    })
}
