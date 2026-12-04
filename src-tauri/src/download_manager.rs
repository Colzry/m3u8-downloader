use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, Notify};

/// 动态可调的合并并发门控器
/// 避免多个大视频同时运行 FFmpeg 合并打满磁盘 I/O
pub struct MergeLimiter {
    active: AtomicUsize,
    max_concurrent: AtomicUsize,
    notify: Notify,
}

impl MergeLimiter {
    pub fn new(default_max: usize) -> Self {
        Self {
            active: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(default_max.max(1)),
            notify: Notify::new(),
        }
    }

    /// 动态调整最大同时合并数
    pub fn set_max_concurrent(&self, max: usize) {
        self.max_concurrent.store(max.max(1), Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// 获取合并许可（支持取消中断）
    pub async fn acquire(&self, cancelled: &AtomicBool) -> Option<MergePermit<'_>> {
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return None;
            }
            let max = self.max_concurrent.load(Ordering::Acquire).max(1);
            let cur = self.active.load(Ordering::Acquire);
            if cur < max {
                if self
                    .active
                    .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return Some(MergePermit { limiter: self });
                }
                continue;
            }
            self.notify.notified().await;
        }
    }
}

pub struct MergePermit<'a> {
    limiter: &'a MergeLimiter,
}

impl Drop for MergePermit<'_> {
    fn drop(&mut self) {
        self.limiter.active.fetch_sub(1, Ordering::AcqRel);
        self.limiter.notify.notify_waiters();
    }
}

/// 运行时下载任务的句柄
///
/// 存储在 DownloadManager 中，用于关联一个 ID 和它的实时控制器。
pub struct DownloadTask {
    pub cancelled: Arc<AtomicBool>,
    pub stop_live: Arc<AtomicBool>,
    pub temp_dir: String,
}

impl DownloadTask {
    pub fn new(temp_dir: String) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            stop_live: Arc::new(AtomicBool::new(false)),
            temp_dir,
        }
    }

    /// 取消下载
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// 停止直播录制并进入合并
    pub fn request_stop_live(&self) {
        self.stop_live.store(true, Ordering::SeqCst);
    }

    /// 检查取消状态
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// 获取取消标志的克隆
    pub fn get_cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// 获取直播停止标志的克隆
    pub fn get_stop_live_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop_live)
    }
}

/// 全局下载管理器（运行时）
///
/// 这是一个全局（Tauri State）单例，用于管理所有当前活动的下载任务、
/// 合并并发门控以及运行中的 FFmpeg 子进程 PID。
pub struct DownloadManager {
    pub tasks: Mutex<HashMap<String, DownloadTask>>,
    pub active_ffmpeg_pids: Mutex<HashMap<String, u32>>,
    pub merge_limiter: Arc<MergeLimiter>,
}

impl DownloadManager {
    pub fn new() -> Self {
        Self {
            tasks: Mutex::new(HashMap::new()),
            active_ffmpeg_pids: Mutex::new(HashMap::new()),
            merge_limiter: Arc::new(MergeLimiter::new(2)),
        }
    }

    /// 添加任务
    pub async fn add_task(&self, id: String, task: DownloadTask) -> anyhow::Result<()> {
        let mut tasks = self.tasks.lock().await;

        if tasks.contains_key(&id) {
            log::warn!("任务 [{}] 已存在，拒绝重复添加。", id);
            return Ok(());
        }

        tasks.insert(id.clone(), task);
        log::info!("任务 [{}] 已添加", id);

        Ok(())
    }

    /// 取消任务（保留临时目录以支持断点续传）
    pub async fn cancel_task(&self, id: &str) -> anyhow::Result<()> {
        let mut tasks = self.tasks.lock().await;
        if let Some(task) = tasks.remove(id) {
            task.cancel();
            log::info!("任务 [{}] 已取消", id);
        } else {
            log::warn!("任务 [{}] 不存在，无法取消", id);
        }
        drop(tasks);
        self.kill_ffmpeg_for_task(id).await;
        Ok(())
    }

    /// 请求直播录制任务停止拉取新分片并开始合并
    pub async fn stop_live_task(&self, id: &str) -> bool {
        let tasks = self.tasks.lock().await;
        if let Some(task) = tasks.get(id) {
            task.request_stop_live();
            log::info!("直播任务 [{}] 已请求停止录制并合并", id);
            true
        } else {
            false
        }
    }

    /// 删除任务并清除临时目录
    pub async fn delete_task(&self, id: &str) -> anyhow::Result<()> {
        let mut tasks = self.tasks.lock().await;
        if let Some(task) = tasks.remove(id) {
            task.cancel();
            drop(tasks);
            self.kill_ffmpeg_for_task(id).await;
            if tokio::fs::try_exists(&task.temp_dir).await.unwrap_or(false) {
                tokio::fs::remove_dir_all(&task.temp_dir).await?;
                log::info!("任务 [{}] 临时下载目录: {} 已删除", id, task.temp_dir);
            }
            log::info!("任务 [{}] 已删除", id);
        } else {
            log::warn!("任务 [{}] 不存在", id);
        }
        Ok(())
    }

    /// 检查任务是否存在
    pub async fn task_exists(&self, id: &str) -> bool {
        self.tasks.lock().await.contains_key(id)
    }

    /// 获取任务的取消标志
    pub async fn get_cancel_flag(&self, id: &str) -> Option<Arc<AtomicBool>> {
        self.tasks.lock().await.get(id).map(|t| t.get_cancel_flag())
    }

    /// 注册活跃 FFmpeg 子进程 PID
    pub async fn register_ffmpeg_pid(&self, id: &str, pid: u32) {
        self.active_ffmpeg_pids
            .lock()
            .await
            .insert(id.to_string(), pid);
    }

    /// 注销 FFmpeg 子进程 PID
    pub async fn unregister_ffmpeg_pid(&self, id: &str) {
        self.active_ffmpeg_pids.lock().await.remove(id);
    }

    /// 强杀指定任务正在运行的 FFmpeg 子进程
    pub async fn kill_ffmpeg_for_task(&self, id: &str) {
        let pid_opt = self.active_ffmpeg_pids.lock().await.remove(id);
        if let Some(pid) = pid_opt {
            kill_pid(pid);
        }
    }

    /// 应用退出前清理：取消全部活跃下载并强杀所有 FFmpeg 子进程
    pub async fn cancel_all_and_cleanup(&self) {
        {
            let mut tasks = self.tasks.lock().await;
            for (id, task) in tasks.drain() {
                task.cancel();
                log::info!("应用退出，已标记取消任务 [{}]", id);
            }
        }
        self.merge_limiter.notify.notify_waiters();

        let pids: Vec<(String, u32)> = {
            let mut map = self.active_ffmpeg_pids.lock().await;
            map.drain().collect()
        };
        for (id, pid) in pids {
            log::info!("应用退出，终止残留 FFmpeg 子进程 [{}] (pid={})", id, pid);
            kill_pid(pid);
        }
    }
}

/// 跨平台强杀指定 PID 进程
fn kill_pid(pid: u32) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F", "/T"])
            .creation_flags(0x08000000)
            .output();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .output();
    }
}
