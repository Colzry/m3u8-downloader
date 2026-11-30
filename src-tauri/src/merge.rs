use anyhow::Result;
use std::path::PathBuf;
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Emitter, Manager};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::process;

/// 待合并的媒体分片及其可选初始化头文件路径
#[derive(Clone, Debug)]
pub struct MergeItem {
    pub init_path: Option<String>,
    pub segment_path: String,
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

/// 合并失败统一处理
async fn fail_merge(app_handle: &AppHandle, id: &str) -> Result<()> {
    app_handle.emit(
        "merge_video",
        serde_json::json!({
            "id": id,
            "isMerged": false,
            "status": 400,
            "message": "合并失败"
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

/// 准备 FFmpeg 合并输入：
/// - 若存在初始化头（fMP4），按顺序写入 init 头与分片，并在 init 头发生变化时切分独立流或拼装完整 fMP4
/// - 若无初始化头（MPEG-TS），生成 concat.txt 供 concat demuxer 使用
async fn prepare_merge_input(
    temp_dir: &str,
    items: &[MergeItem],
) -> Result<(String, bool)> {
    let has_init = items.iter().any(|item| item.init_path.is_some());

    if !has_init {
        let concat_file_path = format!("{}/concat.txt", temp_dir);
        let mut concat_file = File::create(&concat_file_path).await?;

        for item in items {
            let escaped = item.segment_path.replace('\\', r"\\").replace('\'', r"\'");
            concat_file
                .write_all(format!("file '{}'\n", escaped).as_bytes())
                .await?;
        }
        concat_file.flush().await?;
        drop(concat_file);

        return Ok((concat_file_path, false));
    }

    // 统计不同 init_path 的出现次数；若只有一个 init 头，直接拼装成单个完整 fMP4 文件最省空间
    let mut distinct_inits: Vec<Option<String>> = Vec::new();
    for item in items {
        if !distinct_inits.contains(&item.init_path) {
            distinct_inits.push(item.init_path.clone());
        }
    }

    if distinct_inits.len() == 1 {
        let combined_path = format!("{}/combined_fmp4.mp4", temp_dir);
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

        return Ok((combined_path, true));
    }

    // 若中途切换了多个 #EXT-X-MAP 初始化头，按连续相同 init_path 分组生成独立片段后用 concat 合并
    let fmp4_parts_dir = format!("{}/fmp4_parts", temp_dir);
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

    let concat_file_path = format!("{}/concat_fmp4.txt", temp_dir);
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

    Ok((concat_file_path, false))
}

/// 使用 ffmpeg 合并分片为 MP4
pub async fn merge_files(
    id: String,
    name: &str,
    items: Vec<MergeItem>,
    temp_dir: &str,
    output_dir: &str,
    app_handle: AppHandle,
) -> Result<()> {
    let (input_path, is_single_fmp4) = prepare_merge_input(temp_dir, &items).await?;

    let sanitized_name = sanitize_filename(name);
    let output_path = std::path::Path::new(output_dir).join(format!("{}.mp4", sanitized_name));
    let output_file_str = output_path.to_string_lossy();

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

    let mut cmd = create_ffmpeg_command(ffmpeg);
    cmd.arg("-y");
    if is_single_fmp4 {
        cmd.args(["-fflags", "+genpts", "-i", &input_path]);
    } else {
        cmd.args(["-f", "concat", "-safe", "0", "-i", &input_path]);
    }
    cmd.args([
        "-c",
        "copy",
        "-map",
        "0",
        "-avoid_negative_ts",
        "make_zero",
        "-bsf:a",
        "aac_adtstoasc",
        &output_file_str,
    ]);

    let status = cmd.status().await?;

    if !status.success() {
        fail_merge(&app_handle, &id).await?;
        return Err(anyhow::anyhow!("FFmpeg 合并失败"));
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