//! 下载监控模块
//! 负责实时计算下载速度、检查任务状态（取消/失败/直播录制）
//! 并通过 Tauri 事件（`download_progress`）向前端报告状态。

use serde_json::json;
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::Mutex;

/// 下载指标跟踪结构体
/// 负责存储下载过程中的所有实时数据。
#[derive(Clone)]
pub struct DownloadMetrics {
    pub total_chunks: Arc<AtomicUsize>,
    pub total_bytes: Arc<AtomicUsize>,
    pub downloaded_bytes: Arc<AtomicUsize>,
    pub completed_chunks: Arc<AtomicUsize>,
    pub failed: Arc<AtomicBool>,
    pub is_live: Arc<AtomicBool>,
    speed_samples: Arc<Mutex<VecDeque<(Instant, usize)>>>, // 原始采样数据 (Instant, bytes)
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
            speed_samples: Arc::new(Mutex::new(VecDeque::with_capacity(10))),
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

    /// 记录已下载的数据块，用于计算速度。
    pub async fn record_chunk(&self, size: usize) {
        let now = Instant::now();
        let mut samples = self.speed_samples.lock().await;
        samples.push_back((now, size));
        if samples.len() > 3200 {
            samples.pop_front();
        }
        drop(samples);
        self.downloaded_bytes.fetch_add(size, Ordering::Relaxed);
    }

    /// 获取窗口平均速度（过去 1 秒）
    async fn get_windowed_speed(&self) -> (f64, &'static str) {
        let now = Instant::now();
        let samples = self.speed_samples.lock().await;
        let cutoff = now - Duration::from_secs(1);
        let total_bytes: usize = samples
            .iter()
            .filter(|(t, _)| *t >= cutoff)
            .map(|(_, size)| *size)
            .sum();
        if total_bytes == 0 {
            return (0.0, "KB/s");
        }
        let duration = now.duration_since(cutoff).as_secs_f64().max(0.5);
        let bytes_per_second = total_bytes as f64 / duration;
        let speed_kb = bytes_per_second / 1024.0;

        if speed_kb >= 1024.0 {
            (speed_kb / 1024.0, "MB/s")
        } else {
            (speed_kb, "KB/s")
        }
    }

    /// 获取进度百分比
    async fn get_progress(&self) -> f64 {
        let total = self.total_chunks.load(Ordering::Relaxed);
        if total == 0 {
            0.0
        } else {
            let chunks = self.completed_chunks.load(Ordering::Relaxed) as f64;
            (chunks / total as f64 * 100.0).clamp(0.0, 100.0)
        }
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
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        let mut last_emit_time = Instant::now() - Duration::from_secs(1);
        let mut last_data: Option<serde_json::Value> = None;

        loop {
            interval.tick().await;

            let is_cancelled = cancelled.load(Ordering::Relaxed);
            let is_failed = metrics.failed.load(Ordering::Relaxed);
            let is_live = metrics.is_live.load(Ordering::Relaxed);
            let chunks_completed = metrics.completed_chunks.load(Ordering::Relaxed);
            let chunks_total = metrics.total_chunks.load(Ordering::Relaxed);
            // 直播模式下分片会持续增多，只有退出直播态后才允许判定为下载完成
            let is_downloaded = !is_live && chunks_total > 0 && chunks_completed >= chunks_total;
            let final_state = is_cancelled || is_failed || is_downloaded;

            let now = Instant::now();
            let time_since_last_emit = now.duration_since(last_emit_time).as_millis();

            if time_since_last_emit >= 1000 || final_state {
                let progress = metrics.get_progress().await;

                let (speed_val, speed_unit) = if final_state {
                    (0.0, "KB/s")
                } else {
                    metrics.get_windowed_speed().await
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
                    "status": status_info.0,
                    "message": status_info.1,
                    "isMerged": false,
                    "isLive": is_live,
                    "details": {
                        "chunks": chunks_completed,
                        "total_chunks": chunks_total,
                        "downloaded": metrics.downloaded_bytes.load(Ordering::Relaxed),
                        "total_bytes": metrics.total_bytes.load(Ordering::Relaxed),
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
