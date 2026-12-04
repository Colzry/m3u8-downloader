use crate::download_manager::DownloadManager;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Emitter, Manager};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process;

/// 轨道类型（视频主轨 / 独立音频轨 / 外挂字幕轨）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MergeTrack {
    #[default]
    Video,
    Audio,
    Subtitle,
}

/// 输出封装格式
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Mp4,
    Mkv,
    Ts,
}

impl OutputFormat {
    pub fn from_str_lossy(value: Option<&str>) -> Self {
        match value.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("mkv") => Self::Mkv,
            Some("ts") => Self::Ts,
            _ => Self::Mp4,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::Ts => "ts",
        }
    }
}

/// 待合并的媒体分片及其可选初始化头文件路径
#[derive(Clone, Debug)]
pub struct MergeItem {
    pub init_path: Option<String>,
    pub segment_path: String,
    pub track: MergeTrack,
    pub discontinuity_group: usize,
}

/// 根据当前平台和架构，从 Tauri 资源中解析 ffmpeg 可执行文件的绝对路径。
/// 如果是 Linux/macOS，则将其复制到 AppData 目录并设置执行权限。
pub async fn resolve_ffmpeg_path_and_prepare(handle: &AppHandle) -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    let resource_name = "bin/ffmpeg.exe";
    #[cfg(not(target_os = "windows"))]
    let resource_name = "bin/ffmpeg";

    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    return Err(anyhow::anyhow!("不支持的操作系统或架构"));

    let resource_path = handle
        .path()
        .resolve(resource_name, BaseDirectory::Resource)
        .map_err(|e| anyhow::anyhow!("无法解析 ffmpeg 资源路径 ({}): {}", resource_name, e))?;

    #[cfg(target_os = "windows")]
    {
        return Ok(resource_path);
    }

    #[cfg(not(target_os = "windows"))]
    {
        let app_data_dir = handle
            .path()
            .app_data_dir()
            .map_err(|e| anyhow::anyhow!("无法获取 AppData 目录: {}", e))?;

        tokio::fs::create_dir_all(&app_data_dir).await?;

        let target_name = resource_path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("无效的 ffmpeg 文件名"))?;
        let target_path = app_data_dir.join(target_name);

        if !target_path.exists() {
            tokio::fs::copy(&resource_path, &target_path).await?;
            log::info!("已将 ffmpeg 资源文件复制到: {}", target_path.display());

            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&target_path, perms).map_err(|e| {
                anyhow::anyhow!(
                    "无法为 ffmpeg 设置执行权限 ({}): {}",
                    target_path.display(),
                    e
                )
            })?;
            log::info!("已设置 ffmpeg 执行权限: {}", target_path.display());
        }

        Ok(target_path)
    }
}

/// 创建带平台特性的 Command
#[cfg(target_os = "windows")]
fn create_ffmpeg_command(ffmpeg: &str) -> process::Command {
    let mut cmd = process::Command::new(ffmpeg);
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    cmd
}

#[cfg(not(target_os = "windows"))]
fn create_ffmpeg_command(ffmpeg: &str) -> process::Command {
    process::Command::new(ffmpeg)
}

/// 执行 ffmpeg 命令（支持进程 PID 注册、取消强杀与 stderr 提取）
async fn run_ffmpeg(
    app_handle: &AppHandle,
    task_id: &str,
    ffmpeg: &str,
    args: &[String],
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<(), String> {
    if cancelled.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
        return Err("任务已取消".to_string());
    }

    let mut cmd = create_ffmpeg_command(ffmpeg);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 ffmpeg 失败: {}", e))?;

    let manager = app_handle.try_state::<DownloadManager>();
    if let (Some(mgr), Some(pid)) = (manager.as_ref(), child.id()) {
        mgr.register_ffmpeg_pid(task_id, pid).await;
    }

    let mut stderr_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).to_string()
    });

    let wait_res = loop {
        if cancelled.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
            let _ = child.kill().await;
            break Err("合并已被取消".to_string());
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    break Ok(());
                } else {
                    break Err(format!("exit code: {:?}", status.code()));
                }
            }
            Ok(None) => {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            }
            Err(e) => {
                break Err(format!("等待 ffmpeg 失败: {}", e));
            }
        }
    };

    if let Some(mgr) = manager.as_ref() {
        mgr.unregister_ffmpeg_pid(task_id).await;
    }

    let stderr_text = stderr_task.await.unwrap_or_default();
    match wait_res {
        Ok(()) => Ok(()),
        Err(reason) => {
            if reason.contains("取消") {
                return Err(reason);
            }
            let tail: Vec<&str> = stderr_text
                .lines()
                .rev()
                .take(12)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let detail = tail.join("\n");
            if detail.is_empty() {
                Err(reason)
            } else {
                Err(detail)
            }
        }
    }
}

/// 合并失败统一处理
async fn fail_merge(app_handle: &AppHandle, id: &str, detail: &str) -> Result<()> {
    let msg = if detail.is_empty() {
        "合并失败".to_string()
    } else {
        format!("合并失败: {}", detail)
    };
    app_handle.emit(
        "merge_video",
        serde_json::json!({
            "id": id,
            "isMerged": false,
            "status": 400,
            "message": msg
        }),
    )?;
    Ok(())
}

/// 移除文件名中的非法字符，以确保文件名在操作系统层面合法。
fn sanitize_filename(name: &str) -> String {
    let illegal_chars = r#"\/*:?"<>|"#;

    let sanitized: String = name
        .chars()
        .filter(|c| !illegal_chars.contains(*c))
        .collect();

    #[allow(unused_mut)]
    let mut sanitized = sanitized.trim_matches(|c| c == ' ' || c == '.').to_string();

    #[cfg(target_os = "windows")]
    {
        let reserved_names = [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];

        let name_path = std::path::Path::new(&sanitized);
        if let Some(file_name) = name_path.file_name().and_then(|n| n.to_str()) {
            let name_upper = file_name.to_uppercase();
            if let Some(name_no_ext) = name_upper.split('.').next() {
                if reserved_names
                    .iter()
                    .any(|&reserved| reserved == name_no_ext)
                {
                    if let Some(ext) = name_path.extension().and_then(|e| e.to_str()) {
                        sanitized = format!("{}_{}.{}", name_no_ext, "_", ext);
                    } else {
                        sanitized = format!("{}_", name_no_ext);
                    }
                }
            }
        }
    }

    if sanitized.is_empty() {
        "output".to_string()
    } else {
        sanitized
    }
}

/// 生成不与已有文件冲突的输出路径（若同名文件已存在，则自动添加 ` (1)`, ` (2)` ... 后缀）
fn resolve_unique_output_path(output_dir: &str, sanitized_name: &str, ext: &str) -> PathBuf {
    let base_dir = std::path::Path::new(output_dir);
    let candidate = base_dir.join(format!("{}.{}", sanitized_name, ext));
    if !candidate.exists() {
        return candidate;
    }

    for idx in 1..=9999 {
        let numbered = base_dir.join(format!("{} ({}).{}", sanitized_name, idx, ext));
        if !numbered.exists() {
            return numbered;
        }
    }

    base_dir.join(format!(
        "{}_{}.{}",
        sanitized_name,
        chrono::Local::now().format("%Y%m%d_%H%M%S"),
        ext
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackInputKind {
    TsConcat,
    SingleFmp4,
    Fmp4Concat,
}

impl TrackInputKind {
    fn is_fmp4(self) -> bool {
        matches!(self, Self::SingleFmp4 | Self::Fmp4Concat)
    }

    fn push_input_args(&self, args: &mut Vec<String>, input_path: &str) {
        match self {
            Self::SingleFmp4 => {
                args.push("-fflags".into());
                args.push("+genpts".into());
                args.push("-i".into());
                args.push(input_path.to_string());
            }
            Self::TsConcat | Self::Fmp4Concat => {
                args.push("-f".into());
                args.push("concat".into());
                args.push("-safe".into());
                args.push("0".into());
                args.push("-i".into());
                args.push(input_path.to_string());
            }
        }
    }
}

/// 为单条轨道准备 FFmpeg 输入：
/// - 若存在初始化头（fMP4），按顺序写入 init 头与分片，并在 init 头发生变化时切分独立流
/// - 若无初始化头（MPEG-TS），生成 concat.txt 供 concat demuxer 使用
async fn prepare_track_input(
    temp_dir: &str,
    prefix: &str,
    items: &[&MergeItem],
) -> Result<(String, TrackInputKind)> {
    let has_init = items.iter().any(|item| item.init_path.is_some());

    if !has_init {
        let concat_file_path = format!("{}/{}concat.txt", temp_dir, prefix);
        let mut concat_file = File::create(&concat_file_path).await?;

        for item in items {
            let escaped = item.segment_path.replace('\\', r"\\").replace('\'', r"\'");
            concat_file
                .write_all(format!("file '{}'\n", escaped).as_bytes())
                .await?;
        }
        concat_file.flush().await?;
        drop(concat_file);

        return Ok((concat_file_path, TrackInputKind::TsConcat));
    }

    let mut distinct_inits: Vec<Option<String>> = Vec::new();
    for item in items {
        if !distinct_inits.contains(&item.init_path) {
            distinct_inits.push(item.init_path.clone());
        }
    }

    if distinct_inits.len() == 1 {
        let combined_path = format!("{}/{}combined_fmp4.mp4", temp_dir, prefix);
        let mut out = File::create(&combined_path).await?;

        if let Some(Some(init_file)) = distinct_inits.first() {
            let mut init_src = File::open(init_file).await?;
            tokio::io::copy(&mut init_src, &mut out).await?;
        }

        for item in items {
            let mut seg_src = File::open(&item.segment_path).await?;
            tokio::io::copy(&mut seg_src, &mut out).await?;
        }

        out.flush().await?;
        drop(out);

        return Ok((combined_path, TrackInputKind::SingleFmp4));
    }

    let fmp4_parts_dir = format!("{}/{}fmp4_parts", temp_dir, prefix);
    tokio::fs::create_dir_all(&fmp4_parts_dir).await?;

    let mut groups: Vec<(Option<String>, Vec<String>)> = Vec::new();
    for item in items {
        match groups.last_mut() {
            Some((prev_init, segs)) if *prev_init == item.init_path => {
                segs.push(item.segment_path.clone());
            }
            _ => {
                groups.push((item.init_path.clone(), vec![item.segment_path.clone()]));
            }
        }
    }

    let concat_file_path = format!("{}/{}concat_fmp4.txt", temp_dir, prefix);
    let mut concat_file = File::create(&concat_file_path).await?;

    for (idx, (init_opt, segs)) in groups.into_iter().enumerate() {
        let part_path = format!("{}/part_group_{}.mp4", fmp4_parts_dir, idx);
        let mut out = File::create(&part_path).await?;

        if let Some(init_file) = init_opt {
            let mut init_src = File::open(init_file).await?;
            tokio::io::copy(&mut init_src, &mut out).await?;
        }

        for seg in segs {
            let mut seg_src = File::open(seg).await?;
            tokio::io::copy(&mut seg_src, &mut out).await?;
        }

        out.flush().await?;
        drop(out);

        let escaped = part_path.replace('\\', r"\\").replace('\'', r"\'");
        concat_file
            .write_all(format!("file '{}'\n", escaped).as_bytes())
            .await?;
    }

    concat_file.flush().await?;
    drop(concat_file);

    Ok((concat_file_path, TrackInputKind::Fmp4Concat))
}

/// 合并所有 WebVTT 字幕分段为单一 `.vtt` 文件
async fn prepare_subtitle_vtt(
    temp_dir: &str,
    subtitle_items: &[&MergeItem],
) -> Result<Option<String>> {
    if subtitle_items.is_empty() {
        return Ok(None);
    }

    let mut merged = String::from("WEBVTT\n\n");
    let mut has_any_cue = false;

    for item in subtitle_items {
        let raw = match tokio::fs::read_to_string(&item.segment_path).await {
            Ok(s) => s,
            Err(_) => continue,
        };
        let clean = raw.trim_start_matches('\u{FEFF}');
        let mut in_header = true;
        for line in clean.lines() {
            let trimmed = line.trim();
            if in_header {
                if trimmed.is_empty() {
                    in_header = false;
                    continue;
                }
                if trimmed.starts_with("WEBVTT")
                    || trimmed.starts_with("X-TIMESTAMP-MAP")
                    || trimmed.starts_with("Kind:")
                    || trimmed.starts_with("Language:")
                {
                    continue;
                }
                in_header = false;
            }
            merged.push_str(line);
            merged.push('\n');
            if trimmed.contains("-->") {
                has_any_cue = true;
            }
        }
        if !merged.ends_with("\n\n") {
            merged.push('\n');
        }
    }

    if !has_any_cue {
        return Ok(None);
    }

    let vtt_path = format!("{}/merged_subtitles.vtt", temp_dir);
    tokio::fs::write(&vtt_path, merged.as_bytes()).await?;
    Ok(Some(vtt_path))
}

/// 根据目标格式追加容器参数
fn push_format_output_args(args: &mut Vec<String>, format: OutputFormat, include_faststart: bool) {
    match format {
        OutputFormat::Mp4 => {
            if include_faststart {
                args.extend(["-movflags".into(), "+faststart".into()]);
            }
        }
        OutputFormat::Mkv => {}
        OutputFormat::Ts => {
            args.extend(["-f".into(), "mpegts".into()]);
        }
    }
}

/// 合并单条轨道到指定输出文件
async fn merge_single_track(
    app_handle: &AppHandle,
    task_id: &str,
    ffmpeg: &str,
    temp_dir: &str,
    prefix: &str,
    items: &[&MergeItem],
    output_file: &str,
    format: OutputFormat,
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<(), String> {
    let (input_path, kind) = prepare_track_input(temp_dir, prefix, items)
        .await
        .map_err(|e| e.to_string())?;

    let build_args = |use_bsf: bool| -> Vec<String> {
        let mut args = vec!["-y".to_string()];
        kind.push_input_args(&mut args, &input_path);
        args.extend([
            "-c".into(),
            "copy".into(),
            "-map".into(),
            "0".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
        ]);
        if use_bsf {
            args.extend(["-bsf:a".into(), "aac_adtstoasc".into()]);
        }
        push_format_output_args(&mut args, format, true);
        args.push(output_file.to_string());
        args
    };

    let prefer_bsf = !kind.is_fmp4() && format != OutputFormat::Ts;
    let primary_res = if !prefer_bsf {
        run_ffmpeg(app_handle, task_id, ffmpeg, &build_args(false), cancelled).await
    } else {
        match run_ffmpeg(app_handle, task_id, ffmpeg, &build_args(true), cancelled).await {
            Ok(()) => Ok(()),
            Err(first_err) => {
                if first_err.contains("取消") {
                    return Err(first_err);
                }
                log::warn!(
                    "使用 aac_adtstoasc 合并失败，尝试移除该比特流过滤器重试: {}",
                    first_err
                );
                run_ffmpeg(app_handle, task_id, ffmpeg, &build_args(false), cancelled).await
            }
        }
    };

    if primary_res.is_ok() {
        return Ok(());
    }
    let primary_err = primary_res.unwrap_err();
    if primary_err.contains("取消") {
        return Err(primary_err);
    }

    // 若包含 #EXT-X-DISCONTINUITY 多分组且直接 copy 失败，按分组逐段规范化后再拼接
    let mut disc_groups: Vec<(usize, Vec<&MergeItem>)> = Vec::new();
    for &item in items {
        match disc_groups.last_mut() {
            Some((grp, vec)) if *grp == item.discontinuity_group => vec.push(item),
            _ => disc_groups.push((item.discontinuity_group, vec![item])),
        }
    }

    if disc_groups.len() <= 1 {
        return Err(primary_err);
    }

    log::warn!(
        "直接合并含 #EXT-X-DISCONTINUITY 的流失败（共 {} 段），尝试按分段规范化转码后合并...",
        disc_groups.len()
    );

    let disc_dir = format!("{}/{}disc_parts", temp_dir, prefix);
    tokio::fs::create_dir_all(&disc_dir)
        .await
        .map_err(|e| e.to_string())?;
    let disc_concat_path = format!("{}/{}disc_concat.txt", temp_dir, prefix);
    let mut disc_concat = File::create(&disc_concat_path)
        .await
        .map_err(|e| e.to_string())?;

    for (idx, (_, grp_items)) in disc_groups.into_iter().enumerate() {
        let sub_prefix = format!("{}d{}_", prefix, idx);
        let (sub_input, sub_kind) = prepare_track_input(temp_dir, &sub_prefix, &grp_items)
            .await
            .map_err(|e| e.to_string())?;
        let part_mp4 = format!("{}/disc_{}.mp4", disc_dir, idx);

        let mut args = vec!["-y".to_string()];
        sub_kind.push_input_args(&mut args, &sub_input);
        args.extend([
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "veryfast".into(),
            "-crf".into(),
            "20".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-c:a".into(),
            "aac".into(),
            "-ar".into(),
            "48000".into(),
            "-ac".into(),
            "2".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
            part_mp4.clone(),
        ]);

        run_ffmpeg(app_handle, task_id, ffmpeg, &args, cancelled).await?;

        let escaped = part_mp4.replace('\\', r"\\").replace('\'', r"\'");
        disc_concat
            .write_all(format!("file '{}'\n", escaped).as_bytes())
            .await
            .map_err(|e| e.to_string())?;
    }

    disc_concat.flush().await.map_err(|e| e.to_string())?;
    drop(disc_concat);

    let mut final_args = vec![
        "-y".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        disc_concat_path,
        "-c".into(),
        "copy".into(),
    ];
    push_format_output_args(&mut final_args, format, true);
    final_args.push(output_file.to_string());
    run_ffmpeg(app_handle, task_id, ffmpeg, &final_args, cancelled).await
}

/// 合并独立视频轨与独立音频轨（`#EXT-X-MEDIA:TYPE=AUDIO` 音视频分离流）
async fn merge_dual_tracks(
    app_handle: &AppHandle,
    task_id: &str,
    ffmpeg: &str,
    temp_dir: &str,
    video_items: &[&MergeItem],
    audio_items: &[&MergeItem],
    output_file: &str,
    format: OutputFormat,
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<(), String> {
    let (v_input, v_kind) = prepare_track_input(temp_dir, "v_", video_items)
        .await
        .map_err(|e| e.to_string())?;
    let (a_input, a_kind) = prepare_track_input(temp_dir, "a_", audio_items)
        .await
        .map_err(|e| e.to_string())?;

    let build_mux_args = |use_audio_bsf: bool| -> Vec<String> {
        let mut args = vec!["-y".to_string()];
        v_kind.push_input_args(&mut args, &v_input);
        a_kind.push_input_args(&mut args, &a_input);
        args.extend([
            "-c".into(),
            "copy".into(),
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "1:a:0".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
            "-shortest".into(),
        ]);
        if use_audio_bsf {
            args.extend(["-bsf:a".into(), "aac_adtstoasc".into()]);
        }
        push_format_output_args(&mut args, format, true);
        args.push(output_file.to_string());
        args
    };

    let prefer_bsf = !a_kind.is_fmp4() && format != OutputFormat::Ts;
    match run_ffmpeg(app_handle, task_id, ffmpeg, &build_mux_args(prefer_bsf), cancelled).await {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if first_err.contains("取消") {
                return Err(first_err);
            }
            log::warn!(
                "双流直接混流失败（prefer_bsf={}），尝试切换 bsf 后重试: {}",
                prefer_bsf,
                first_err
            );
            if let Ok(()) =
                run_ffmpeg(app_handle, task_id, ffmpeg, &build_mux_args(!prefer_bsf), cancelled)
                    .await
            {
                return Ok(());
            }

            log::warn!("双流直接混流失败，回退为分别整理轨道后再混流");
            let v_mp4 = format!("{}/v_normalized.mp4", temp_dir);
            let a_mp4 = format!("{}/a_normalized.mp4", temp_dir);
            merge_single_track(
                app_handle,
                task_id,
                ffmpeg,
                temp_dir,
                "v_norm_",
                video_items,
                &v_mp4,
                OutputFormat::Mp4,
                cancelled,
            )
            .await?;
            merge_single_track(
                app_handle,
                task_id,
                ffmpeg,
                temp_dir,
                "a_norm_",
                audio_items,
                &a_mp4,
                OutputFormat::Mp4,
                cancelled,
            )
            .await?;

            let mut mux_args = vec![
                "-y".into(),
                "-i".into(),
                v_mp4,
                "-i".into(),
                a_mp4,
                "-c".into(),
                "copy".into(),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "1:a:0".into(),
                "-shortest".into(),
            ];
            push_format_output_args(&mut mux_args, format, true);
            mux_args.push(output_file.to_string());
            run_ffmpeg(app_handle, task_id, ffmpeg, &mux_args, cancelled).await
        }
    }
}

/// 尝试将 WebVTT 字幕内封到已合并的视频文件中；同时导出同名外挂 `.vtt` 文件确保字幕可用
async fn attach_subtitle_if_possible(
    app_handle: &AppHandle,
    task_id: &str,
    ffmpeg: &str,
    temp_dir: &str,
    vtt_path: &str,
    video_output_path: &PathBuf,
    format: OutputFormat,
    cancelled: Option<&AtomicBool>,
) {
    // 1. 先保存一份外挂 .vtt 同名文件在输出目录旁
    let sidecar_vtt = video_output_path.with_extension("vtt");
    if let Err(e) = tokio::fs::copy(vtt_path, &sidecar_vtt).await {
        log::warn!("导出旁路字幕文件失败: {}", e);
    } else {
        log::info!("已导出外挂字幕: {}", sidecar_vtt.display());
    }

    // TS 容器通常不直接封装 mov_text/webvtt，保留旁路 .vtt 即可
    if format == OutputFormat::Ts {
        return;
    }

    let sub_codec = match format {
        OutputFormat::Mp4 => "mov_text",
        OutputFormat::Mkv => "webvtt",
        OutputFormat::Ts => return,
    };

    let muxed_tmp = format!("{}/with_sub_output.{}", temp_dir, format.extension());
    let video_str = video_output_path.to_string_lossy().to_string();
    let args = vec![
        "-y".into(),
        "-i".into(),
        video_str.clone(),
        "-i".into(),
        vtt_path.to_string(),
        "-map".into(),
        "0".into(),
        "-map".into(),
        "1:0".into(),
        "-c".into(),
        "copy".into(),
        "-c:s".into(),
        sub_codec.into(),
        muxed_tmp.clone(),
    ];

    match run_ffmpeg(app_handle, task_id, ffmpeg, &args, cancelled).await {
        Ok(()) => {
            if let Err(e) = tokio::fs::rename(&muxed_tmp, video_output_path).await {
                let _ = tokio::fs::copy(&muxed_tmp, video_output_path).await;
                let _ = tokio::fs::remove_file(&muxed_tmp).await;
                log::debug!("替换内封字幕成品（copy fallback）: {:?}", e);
            }
            log::info!("已将字幕内封至 {}", video_output_path.display());
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&muxed_tmp).await;
            log::warn!(
                "内封字幕到视频容器失败（已保留旁路 .vtt 字幕，不影响视频成品）: {}",
                e
            );
        }
    }
}

/// 使用 ffmpeg 合并分片为目标格式（支持 MP4/MKV/TS、并发门控、单流、fMP4、Discontinuity、双流及外挂字幕）
pub async fn merge_files(
    id: String,
    name: &str,
    items: Vec<MergeItem>,
    temp_dir: &str,
    output_dir: &str,
    app_handle: AppHandle,
    output_format: OutputFormat,
    cancelled: Option<&AtomicBool>,
) -> Result<()> {
    let video_items: Vec<&MergeItem> = items
        .iter()
        .filter(|i| i.track == MergeTrack::Video)
        .collect();
    let audio_items: Vec<&MergeItem> = items
        .iter()
        .filter(|i| i.track == MergeTrack::Audio)
        .collect();
    let subtitle_items: Vec<&MergeItem> = items
        .iter()
        .filter(|i| i.track == MergeTrack::Subtitle)
        .collect();

    if video_items.is_empty() && audio_items.is_empty() {
        return Err(anyhow::anyhow!("没有可合并的媒体分片"));
    }

    // 合并并发控制（防止多个任务同时执行 FFmpeg 打满磁盘 I/O）
    let local_cancel = AtomicBool::new(false);
    let cancel_ref = cancelled.unwrap_or(&local_cancel);
    let manager = app_handle.try_state::<DownloadManager>();
    let _merge_permit = if let Some(ref mgr) = manager {
        match mgr.merge_limiter.acquire(cancel_ref).await {
            Some(permit) => Some(permit),
            None => return Err(anyhow::anyhow!("合并等待期间任务已取消")),
        }
    } else {
        None
    };

    let sanitized_name = sanitize_filename(name);
    let output_path =
        resolve_unique_output_path(output_dir, &sanitized_name, output_format.extension());
    let output_file_str = output_path.to_string_lossy().to_string();

    let ffmpeg_path = resolve_ffmpeg_path_and_prepare(&app_handle).await?;
    let ffmpeg = ffmpeg_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("ffmpeg 路径无效"))?;

    app_handle.emit(
        "start_merge_video",
        serde_json::json!({
            "id": &id,
            "isMerged": false,
            "status": 4,
            "message": "开始合并"
        }),
    )?;

    let merge_res = if !video_items.is_empty() && !audio_items.is_empty() {
        merge_dual_tracks(
            &app_handle,
            &id,
            ffmpeg,
            temp_dir,
            &video_items,
            &audio_items,
            &output_file_str,
            output_format,
            Some(cancel_ref),
        )
        .await
    } else if !video_items.is_empty() {
        merge_single_track(
            &app_handle,
            &id,
            ffmpeg,
            temp_dir,
            "",
            &video_items,
            &output_file_str,
            output_format,
            Some(cancel_ref),
        )
        .await
    } else {
        merge_single_track(
            &app_handle,
            &id,
            ffmpeg,
            temp_dir,
            "a_",
            &audio_items,
            &output_file_str,
            output_format,
            Some(cancel_ref),
        )
        .await
    };

    if let Err(detail) = merge_res {
        log::error!("{} FFmpeg 合并失败:\n{}", id, detail);
        fail_merge(&app_handle, &id, &detail).await?;
        return Err(anyhow::anyhow!("FFmpeg 合并失败: {}", detail));
    }

    if let Ok(Some(vtt_path)) = prepare_subtitle_vtt(temp_dir, &subtitle_items).await {
        attach_subtitle_if_possible(
            &app_handle,
            &id,
            ffmpeg,
            temp_dir,
            &vtt_path,
            &output_path,
            output_format,
            Some(cancel_ref),
        )
        .await;
    }

    app_handle.emit(
        "merge_video",
        serde_json::json!({
            "id": id,
            "isMerged": true,
            "status": 5,
            "message": "合并成功",
            "file": output_file_str,
        }),
    )?;

    log::info!("{} 合并完成 → {}", id, output_file_str);
    Ok(())
}
