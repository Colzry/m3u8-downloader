use crate::commands::{
    cancel_download, check_update, delete_download, delete_file, force_merge, get_cpu_info,
    open_folder, path_exists, probe_m3u8, reveal_file_in_explorer, save_settings, save_store_file,
    send_notification_cmd, start_download, stop_live_download,
};
use crate::download_manager::DownloadManager;
use std::time::Duration;
use tauri::{
    async_runtime,
    tray::{MouseButton, TrayIconEvent},
    AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder,
};
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_store::StoreExt;

pub mod commands;
mod deep_link;
mod download;
mod download_manager;
mod download_monitor;
mod logger;
mod merge;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 1. 创建 Tokio 运行时
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to create Tokio runtime");

    // 设置 Tauri 的异步运行时
    async_runtime::set(runtime.handle().clone());

    // 2. 启动 Tauri 应用程序
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // 第二次启动（含由深链唤起的进程）将主窗口恢复并置顶。
            // 深链 URL 已由 deep-link 插件通过 on_open_url 转发给当前实例。
            if let Some(window) = get_or_create_main_window(app) {
                deep_link::bring_to_front(&window);
            }
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(DownloadManager::new()) // 注册下载全局状态管理
        .manage(deep_link::DeepLinkQueue::default()) // 注册 m3u8dl:// 深链队列
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            if let Err(e) = logger::setup_logging(&app.handle()) {
                log::error!("初始化Tauri日志失败：{}", e);
                eprintln!("初始化Tauri日志失败：{}", e);
            }

            // 初始化托盘（Windows 下偶发 Shell_NotifyIconW 失败时自动延迟重试，不阻塞/崩溃主程序）
            if let Err(e) = create_tray(app.handle()) {
                log::warn!("初始化系统托盘失败，将在后台延迟重试: {}", e);
                let retry_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    for delay_ms in [500u64, 1500, 3000] {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        if retry_handle.tray_by_id("tray").is_some() {
                            break;
                        }
                        let h = retry_handle.clone();
                        let _ = retry_handle.run_on_main_thread(move || {
                            if h.tray_by_id("tray").is_none() {
                                if let Err(err) = create_tray(&h) {
                                    log::warn!("延迟重试创建系统托盘失败: {}", err);
                                } else {
                                    log::info!("延迟重试创建系统托盘成功");
                                }
                            }
                        });
                    }
                });
            }

            // ==========================================
            // m3u8dl:// 深链：冷启动读取 + 运行中监听
            // ==========================================
            setup_deep_link(app);

            // ==========================================
            // 为初始主窗口绑定关闭拦截逻辑
            // ==========================================
            if let Some(main_window) = app.get_webview_window("main") {
                let w = main_window.clone();
                main_window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api: _api, .. } = event {
                        let app_handle = w.app_handle();

                        let should_minimize = app_handle
                            .store("settings.dat")
                            .ok()
                            .and_then(|s| s.get("minimizeOnClose"))
                            .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true")))
                            .unwrap_or(true);

                        if should_minimize {
                            #[cfg(not(target_os = "linux"))]
                            {
                                // Windows / macOS: 阻止销毁；若托盘可用则隐藏到托盘，否则最小化到任务栏避免窗口丢失
                                _api.prevent_close();
                                if app_handle.tray_by_id("tray").is_some() {
                                    let _ = w.hide();
                                } else {
                                    let _ = w.minimize();
                                }
                            }
                            #[cfg(target_os = "linux")]
                            {
                                // Linux: 不阻止，让窗口彻底物理销毁以避免 GTK 控件失效 Bug
                                println!("Linux: 初始窗口已彻底销毁，准备后台运行");
                            }
                        } else {
                            println!("用户请求退出，正在清理任务并关闭程序...");
                            log::info!("Exit the application...");
                            if let Some(mgr) = app_handle.try_state::<DownloadManager>() {
                                tauri::async_runtime::block_on(mgr.cancel_all_and_cleanup());
                            }
                            app_handle.exit(0);
                        }
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            start_download,
            probe_m3u8,
            stop_live_download,
            cancel_download,
            delete_download,
            force_merge,
            get_cpu_info,
            delete_file,
            path_exists,
            open_folder,
            reveal_file_in_explorer,
            save_settings,
            check_update,
            save_store_file,
            send_notification_cmd,
            deep_link::drain_pending_deep_links,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app_handle, event| {
            // ==========================================
            // 拦截应用级退出事件 (Wayland 强制关闭 / 窗口销毁后的兜底)
            // ==========================================
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    let should_minimize = app_handle
                        .store("settings.dat")
                        .ok()
                        .and_then(|s| s.get("minimizeOnClose"))
                        .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true")))
                        .unwrap_or(true);

                    if should_minimize {
                        api.prevent_exit();
                        println!("Wayland/Linux 退出拦截：已阻止进程退出，保持托盘后台运行");
                        return;
                    }
                }
                if let Some(mgr) = app_handle.try_state::<DownloadManager>() {
                    tauri::async_runtime::block_on(mgr.cancel_all_and_cleanup());
                }
            }
        });
}

/// 初始化 m3u8dl:// 深链处理
///
/// 1. 冷启动：读取启动参数中的深链并入队，等待前端挂载后拉取；
/// 2. 运行中：监听单实例插件转发过来的深链，入队并通知前端，同时将窗口置顶。
fn setup_deep_link(app: &mut tauri::App) {
    // 1) 冷启动：先把启动参数中的深链放入队列，避免前端尚未就绪时丢失
    let mut pending = Vec::new();
    if let Ok(Some(urls)) = app.deep_link().get_current() {
        pending.extend(urls.iter().filter_map(|u| deep_link::parse(u.as_str())));
    }
    if !pending.is_empty() {
        if let Some(state) = app.try_state::<deep_link::DeepLinkQueue>() {
            state.push_all(pending);
        }
    }

    // 2) 运行中：接收新的深链事件
    let handle = app.handle().clone();
    app.deep_link().on_open_url(move |event| {
        let items: Vec<deep_link::DeepLinkPayload> = event
            .urls()
            .iter()
            .filter_map(|u| deep_link::parse(u.as_str()))
            .collect();

        if items.is_empty() {
            return;
        }

        if let Some(state) = handle.try_state::<deep_link::DeepLinkQueue>() {
            state.push_all(items);
        }
        let _ = handle.emit("deep_link_download", ());

        if let Some(window) = get_or_create_main_window(&handle) {
            deep_link::bring_to_front(&window);
        }
    });

    // 3) 开发模式（Windows）与 Linux/AppImage：运行时注册协议，便于本地调试
    #[cfg(any(target_os = "linux", all(debug_assertions, windows)))]
    {
        if let Err(e) = app.deep_link().register_all() {
            log::warn!("注册 m3u8dl:// 协议失败: {}", e);
        }
    }
}

/// 恢复窗口显示
fn restore_window(window: &tauri::WebviewWindow) {
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
}

/// 获取现有主窗口，如果不存在（被 Linux 销毁了）则重新创建一个
/// 自动从 settings.dat 读取 lastRoute 恢复上次页面
pub fn get_or_create_main_window(app: &AppHandle) -> Option<tauri::WebviewWindow> {
    if let Some(window) = app.get_webview_window("main") {
        return Some(window);
    }

    // 窗口已被销毁 — 从 store 读取上次路由，重建窗口
    let last_route = app
        .store("settings.dat")
        .ok()
        .and_then(|s| s.get("lastRoute"))
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "dList".to_string());

    let url = format!("index.html#/{}", last_route);
    create_main_window(app, &url)
}

/// 以指定 URL 创建主窗口
pub fn create_main_window(app: &AppHandle, url: &str) -> Option<tauri::WebviewWindow> {
    log::warn!("tray: creating window with url={}", url);

    let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::App(url.into()))
        .title("m3u8下载器")
        .inner_size(1200.0, 750.0)
        .min_inner_size(960.0, 640.0)
        .center();

    #[cfg(target_os = "macos")]
    {
        use tauri::TitleBarStyle;
        builder = builder
            .title_bar_style(TitleBarStyle::Overlay)
            .decorations(true)
            .shadow(true);
    }

    #[cfg(not(target_os = "macos"))]
    {
        // 恢复原生边框和关闭按钮
        builder = builder.decorations(true);
    }

    match builder.build() {
        Ok(w) => {
            log::info!("tray: window-created label=main");

            // ==========================================
            // 为新复活的窗口重新绑定关闭拦截逻辑
            // ==========================================
            let w_clone = w.clone();
            w.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api: _api, .. } = event {
                    let app_handle = w_clone.app_handle();
                    let should_minimize = app_handle
                        .store("settings.dat")
                        .ok()
                        .and_then(|s| s.get("minimizeOnClose"))
                        .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true")))
                        .unwrap_or(true);

                    if should_minimize {
                        #[cfg(not(target_os = "linux"))]
                        {
                            _api.prevent_close();
                            if app_handle.tray_by_id("tray").is_some() {
                                let _ = w_clone.hide();
                            } else {
                                let _ = w_clone.minimize();
                            }
                        }
                        #[cfg(target_os = "linux")]
                        {
                            // Linux 下直接让窗口销毁
                            println!("Linux: 重新创建的窗口已销毁");
                        }
                    } else {
                        println!("用户请求退出，正在清理任务并关闭程序...");
                        log::info!("Exit the application...");
                        if let Some(mgr) = app_handle.try_state::<DownloadManager>() {
                            tauri::async_runtime::block_on(mgr.cancel_all_and_cleanup());
                        }
                        app_handle.exit(0);
                    }
                }
            });

            Some(w)
        }
        Err(e) => {
            log::error!("tray: window-create-failed error={}", e);
            None
        }
    }
}

/// 设置并启用系统托盘
fn create_tray(app: &AppHandle) -> tauri::Result<()> {
    use tauri::{
        menu::{MenuBuilder, MenuItem},
        tray::TrayIconBuilder,
    };

    if app.tray_by_id("tray").is_some() {
        return Ok(());
    }

    // 菜单项
    let show_item = MenuItem::with_id(app, "show", "显示", true, None::<&str>)?;
    let settings_item = MenuItem::with_id(app, "settings", "设置", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;

    // 组装菜单
    let menu = MenuBuilder::new(app)
        .item(&show_item)
        .separator()
        .item(&settings_item)
        .separator()
        .item(&quit_item)
        .build()?;

    let mut builder = TrayIconBuilder::with_id("tray")
        .show_menu_on_left_click(false)
        .tooltip("m3u8视频下载器")
        .menu(&menu);

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    let _tray = builder
        .on_tray_icon_event(|tray, event| match event {
            // 左键单击托盘图标
            TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            } => {
                let app = tray.app_handle();
                // 使用重建逻辑
                if let Some(window) = get_or_create_main_window(app) {
                    restore_window(&window);
                }
            }
            _ => {}
        })
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                #[cfg(target_os = "macos")]
                {
                    use tauri::ActivationPolicy;
                    let _ = app.set_activation_policy(ActivationPolicy::Regular);
                }
                if let Some(window) = get_or_create_main_window(app) {
                    restore_window(&window);
                }
            }
            "settings" => {
                #[cfg(target_os = "macos")]
                {
                    use tauri::ActivationPolicy;
                    let _ = app.set_activation_policy(ActivationPolicy::Regular);
                }

                // 窗口已存在时直接发送事件；不存在时以设置路由重建
                if app.get_webview_window("main").is_some() {
                    if let Some(window) = get_or_create_main_window(app) {
                        let _ = window.emit("open_settings", "");
                        restore_window(&window);
                    }
                } else {
                    let url = "index.html#/setting";
                    if let Some(window) = create_main_window(app, url) {
                        restore_window(&window);
                    }
                }
            }
            "quit" => {
                log::info!("Exit the application...");
                if let Some(mgr) = app.try_state::<DownloadManager>() {
                    tauri::async_runtime::block_on(mgr.cancel_all_and_cleanup());
                }
                app.exit(0);
            }
            _ => {
                println!("menu item {:?} not handled", event.id);
            }
        })
        .build(app)?;

    Ok(())
}
