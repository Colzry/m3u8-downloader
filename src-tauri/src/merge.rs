use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Emitter, Manager};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::process;

/// 轨道类型（视频主轨 / 独立音频轨）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MergeTrack {
    #[default]
    Video,
    Audio,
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

/// 执行 ffmpeg 命令并在失败时提取 stderr 尾部摘要
async fn run_ffmpeg(ffmpeg: &str, args: &[String]) -> std::result::Result<(), String> {
    let mut cmd = create_ffmpeg_command(ffmpeg);
    cmd.args(args);
    let output = cmd
        .output()
        .await
        .map_err(|e| format!("启动 ffmpeg 失败: {}", e))?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: Vec<&str> = stderr
        .lines()
        .rev()
        .take(12)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Err(tail.join("\n"))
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
fn resolve_unique_output_path(output_dir: &str, sanitized_name: &str) -> PathBuf {
    let base_dir = std::path::Path::new(output_dir);
    let candidate = base_dir.join(format!("{}.mp4", sanitized_name));
    if !candidate.exists() {
        return candidate;
    }

    for idx in 1..=9999 {
        let numbered = base_dir.join(format!("{} ({}).mp4", sanitized_name, idx));
        if !numbered.exists() {
            return numbered;
        }
    }

    base_dir.join(format!(
        "{}_{}.mp4",
        sanitized_name,
        chrono::Local::now().format("%Y%m%d_%H%M%S")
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

    // 统计不同 init_path 的出现次数；若只有一个 init 头，直接拼装成单个完整 fMP4 文件最省空间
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

    // 若中途切换了多个 #EXT-X-MAP 初始化头，按连续相同 init_path 分组生成独立片段后用 concat 合并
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

/// 合并单条轨道到指定 MP4（自动处理 `aac_adtstoasc` 兼容与 `#EXT-X-DISCONTINUITY` 分段回退）
async fn merge_single_track(
    ffmpeg: &str,
    temp_dir: &str,
    prefix: &str,
    items: &[&MergeItem],
    output_file: &str,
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
        args.push(output_file.to_string());
        args
    };

    // fMP4 不需要 aac_adtstoasc；TS 优先尝试带 aac_adtstoasc，失败后自动去掉重试（应对 MP3/AC3/Opus/无音轨）
    let primary_res = if kind.is_fmp4() {
        run_ffmpeg(ffmpeg, &build_args(false)).await
    } else {
        match run_ffmpeg(ffmpeg, &build_args(true)).await {
            Ok(()) => Ok(()),
            Err(first_err) => {
                log::warn!(
                    "使用 aac_adtstoasc 合并失败，尝试移除该比特流过滤器重试: {}",
                    first_err
                );
                run_ffmpeg(ffmpeg, &build_args(false)).await
            }
        }
    };

    if primary_res.is_ok() {
        return Ok(());
    }
    let primary_err = primary_res.unwrap_err();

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

        run_ffmpeg(ffmpeg, &args).await?;

        let escaped = part_mp4.replace('\\', r"\\").replace('\'', r"\'");
        disc_concat
            .write_all(format!("file '{}'\n", escaped).as_bytes())
            .await
            .map_err(|e| e.to_string())?;
    }

    disc_concat.flush().await.map_err(|e| e.to_string())?;
    drop(disc_concat);

    let final_args = vec![
        "-y".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        disc_concat_path,
        "-c".into(),
        "copy".into(),
        output_file.to_string(),
    ];
    run_ffmpeg(ffmpeg, &final_args).await
}

/// 合并独立视频轨与独立音频轨（`#EXT-X-MEDIA:TYPE=AUDIO` 音视频分离流）
async fn merge_dual_tracks(
    ffmpeg: &str,
    temp_dir: &str,
    video_items: &[&MergeItem],
    audio_items: &[&MergeItem],
    output_file: &str,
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
        args.push(output_file.to_string());
        args
    };

    let prefer_bsf = !a_kind.is_fmp4();
    match run_ffmpeg(ffmpeg, &build_mux_args(prefer_bsf)).await {
        Ok(()) => Ok(()),
        Err(first_err) => {
            log::warn!(
                "双流直接混流失败（prefer_bsf={}），尝试切换 bsf 后重试: {}",
                prefer_bsf,
                first_err
            );
            if run_ffmpeg(ffmpeg, &build_mux_args(!prefer_bsf)).await.is_ok() {
                return Ok(());
            }

            // 如果双输入直接混流仍因时间戳或 discontinuity 失败，先把两条轨道分别规范化为临时 mp4 再无损混流
            log::warn!("双流直接混流失败，回退为分别整理轨道后再混流");
            let v_mp4 = format!("{}/v_normalized.mp4", temp_dir);
            let a_mp4 = format!("{}/a_normalized.mp4", temp_dir);
            merge_single_track(ffmpeg, temp_dir, "v_norm_", video_items, &v_mp4).await?;
            merge_single_track(ffmpeg, temp_dir, "a_norm_", audio_items, &a_mp4).await?;

            let mux_args = vec![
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
                output_file.to_string(),
            ];
            run_ffmpeg(ffmpeg, &mux_args).await
        }
    }
}

/// 使用 ffmpeg 合并分片为 MP4（支持单流、fMP4、Discontinuity 及音视频分离双流）
pub async fn merge_files(
    id: String,
    name: &str,
    items: Vec<MergeItem>,
    temp_dir: &str,
    output_dir: &str,
    app_handle: AppHandle,
) -> Result<()> {
    let video_items: Vec<&MergeItem> = items
        .iter()
        .filter(|i| i.track == MergeTrack::Video)
        .collect();
    let audio_items: Vec<&MergeItem> = items
        .iter()
        .filter(|i| i.track == MergeTrack::Audio)
        .collect();

    if video_items.is_empty() && audio_items.is_empty() {
        return Err(anyhow::anyhow!("没有可合并的媒体分片"));
    }

    let sanitized_name = sanitize_filename(name);
    let output_path = resolve_unique_output_path(output_dir, &sanitized_name);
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
        merge_dual_tracks(ffmpeg, temp_dir, &video_items, &audio_items, &output_file_str).await
    } else if !video_items.is_empty() {
        merge_single_track(ffmpeg, temp_dir, "", &video_items, &output_file_str).await
    } else {
        merge_single_track(ffmpeg, temp_dir, "a_", &audio_items, &output_file_str).await
    };

    if let Err(detail) = merge_res {
        log::error!("{} FFmpeg 合并失败:\n{}", id, detail);
        fail_merge(&app_handle, &id, &detail).await?;
        return Err(anyhow::anyhow!("FFmpeg 合并失败: {}", detail));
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
