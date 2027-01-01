use std::{sync::Mutex, time::Duration};

use paddesk_host::{
    active_log_path, configure_file_logging, default_log_path, load_app_settings, log_event,
    probe_system_codec_capabilities, save_codec_policy as persist_codec_policy,
    save_display_placement, save_file_logging_enabled, start_host, CodecPolicy, DeviceId,
    DisplayPlacementPreference, HostConfig, HostEventRx, SystemCodecCapabilities,
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, RunEvent, State, WebviewWindowBuilder, WindowEvent,
};

use crate::{
    driver::{self, Diagnostics, InstallMode, InstallResult, InstallStatus, PackageExport},
    state::{
        app_settings_path, codec_policy_path, trust_store, AppState, PanelLifecycle, Preset,
        Service, Settings, Snapshot, TransportSettings,
    },
};

const MAIN: &str = "main";
const EVENT: &str = "host-snapshot";
const INSTALLING_RECLAIM: &str = "驱动操作正在进行，请稍后再回收虚拟屏";

#[tauri::command]
async fn get_snapshot(state: State<'_, AppState>) -> Result<Snapshot, String> {
    Ok(state.lock().await.view())
}

#[tauri::command]
async fn start_service(
    config: TransportSettings,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if !config.enable_lan && !config.enable_usb {
        return Err("请至少启用一种连接方式".into());
    }
    let mut service = state.lock().await;
    if service.exiting || service.installing || service.running_host().is_some() {
        return Err("服务已启动或正在执行其他操作".into());
    }
    let mut host_config = HostConfig::from(config);
    host_config.codec_policy = service.codec_policy;
    service.display_placement = load_app_settings(&app_settings_path()).display_placement;
    host_config.display_placement = service.display_placement;
    let (host, events) = start_host(host_config).await.map_err(|error| {
        log_event(
            "ERROR",
            "host-ui",
            &format!("start_service failed: {error:#}"),
        );
        format!("启动服务失败：{error:#}")
    })?;
    let snapshot = host.snapshot();
    log_event(
        "INFO",
        "host-ui",
        &format!(
            "service started lan={} usb={} backend={:?} port={:?} encoders={:?}",
            config.enable_lan,
            config.enable_usb,
            config.backend,
            snapshot.listen_port,
            snapshot.available_encoders
        ),
    );
    service.vdd_probe_revision += 1;
    service.diagnostics =
        Diagnostics::from_probe(snapshot.vdd_probe_info.as_ref(), snapshot.vdd_probe_error);
    service.codec_capabilities = snapshot.codec_capabilities;
    service.settings = Settings {
        transport: config,
        preset: snapshot.display_preset.into(),
    };
    service.host = Some(host);
    service.notice = None;
    drop(service);
    tauri::async_runtime::spawn(watch_host(app.clone(), events));
    publish(&app).await;
    Ok(())
}

#[tauri::command]
async fn save_codec_policy(
    policy: CodecPolicy,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut service = state.lock().await;
    if service.exiting || service.installing || service.running_host().is_some() {
        return Err("停止服务后可修改编解码策略。".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        persist_codec_policy(&codec_policy_path(), policy)
    })
    .await
    .map_err(|error| format!("编解码策略保存任务失败：{error}"))?
    .map_err(|error| format!("保存编解码策略失败：{error:#}"))?;
    service.codec_policy = policy;
    log_event(
        "INFO",
        "host-ui",
        &format!("codec policy saved: {policy:?}"),
    );
    drop(service);
    publish(&app).await;
    Ok(())
}

#[tauri::command]
async fn set_file_logging(
    enabled: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let mut service = state.lock().await;
    if service.exiting {
        return Err("程序正在退出".into());
    }
    let previously_enabled = service.file_logging_enabled;
    let active_path =
        tauri::async_runtime::spawn_blocking(move || -> Result<Option<String>, String> {
            let previous_path = active_log_path();
            let path = configure_file_logging(enabled, None)
                .map_err(|error| format!("设置日志记录失败：{error:#}"))?;
            if let Err(error) = save_file_logging_enabled(&app_settings_path(), enabled) {
                let message = format!("保存日志设置失败：{error:#}");
                return match configure_file_logging(previously_enabled, previous_path) {
                    Ok(_) => Err(message),
                    Err(rollback) => Err(format!("{message}，恢复日志记录失败：{rollback:#}")),
                };
            }
            Ok(path.map(|p| p.display().to_string()))
        })
        .await
        .map_err(|error| format!("日志设置任务失败：{error}"))??;

    service.file_logging_enabled = enabled;
    service.log_file_path = active_path
        .clone()
        .or_else(|| default_log_path().ok().map(|p| p.display().to_string()));
    if enabled {
        let caps = &service.codec_capabilities;
        log_event(
            "INFO",
            "host-ui",
            &format!(
                "diagnostics snapshot: running={} vdd_ready={} policy={:?} adapters={:?} sw_codecs={:?}",
                service.running_host().is_some(),
                service.diagnostics.is_ready(),
                service.codec_policy,
                caps.adapters,
                caps.software_codecs
            ),
        );
        if let Some(host) = service.running_host() {
            let snap = host.snapshot();
            if let Some(client) = snap.connected_client {
                log_event(
                    "INFO",
                    "host-ui",
                    &format!(
                        "active client: name={} link={:?} {}x{}@{} codec={:?} target={}k abr={}k tx={}k rx={}k encoder={:?}",
                        client.device_name,
                        client.link,
                        client.width,
                        client.height,
                        client.hz,
                        client.codec,
                        client.target_bitrate_kbps,
                        client.abr_bitrate_kbps,
                        client.tx_bitrate_kbps,
                        client.bitrate_kbps,
                        client.encoder
                    ),
                );
            }
        }
    }
    drop(service);
    publish(&app).await;
    Ok(active_path)
}

#[tauri::command]
async fn stop_service(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let mut service = state.lock().await;
    if service.installing {
        return Err("驱动安装正在进行，请稍后再停止服务".into());
    }
    let result = service.cleanup_displays(true).await;
    service.notice = result.as_ref().err().cloned();
    drop(service);
    publish(&app).await;
    result
}

#[tauri::command]
async fn connect_device(
    device_key: String,
    preset: Preset,
    state: State<'_, AppState>,
) -> Result<(), String> {
    // Pairing snapshots must be publishable while the connection waits for tablet approval.
    let controller = state
        .lock()
        .await
        .running_host()
        .cloned()
        .ok_or("服务未运行")?;
    controller
        .connect_device(device_key, preset.into())
        .await
        .map_err(|error| format!("连接失败：{error:#}"))
}

#[tauri::command]
async fn apply_live_settings(preset: Preset, state: State<'_, AppState>) -> Result<(), String> {
    let controller = state
        .lock()
        .await
        .running_host()
        .cloned()
        .ok_or("服务未运行")?;
    controller
        .apply_live_settings(preset.into())
        .await
        .map_err(|error| format!("应用设置失败：{error:#}"))
}

#[tauri::command]
async fn set_display_placement(
    placement: DisplayPlacementPreference,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut service = state.lock().await;
    if service.installing || service.exiting {
        return Err("当前无法调整副屏位置".into());
    }
    if let Some(host) = service.running_host().cloned() {
        // Pairing and snapshot publication can proceed while the engine handles this command.
        drop(service);
        host.set_display_placement(placement)
            .await
            .map_err(|error| format!("应用副屏位置失败：{error:#}"))?;
        state.lock().await.display_placement =
            load_app_settings(&app_settings_path()).display_placement;
    } else {
        tauri::async_runtime::spawn_blocking(move || {
            save_display_placement(&app_settings_path(), placement)
        })
        .await
        .map_err(|error| format!("副屏位置保存任务失败：{error}"))?
        .map_err(|error| format!("保存副屏位置失败：{error:#}"))?;
        service.display_placement = placement;
        drop(service);
    }
    publish(&app).await;
    Ok(())
}

#[tauri::command]
async fn approve_pairing(
    request_id: String,
    accept: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let id = request_id.parse().map_err(|_| "配对请求 ID 无效")?;
    state
        .lock()
        .await
        .running_host()
        .ok_or("服务未运行")?
        .approve_pairing(id, accept)
        .map_err(|error| format!("无法处理配对请求：{error:#}"))
}

#[tauri::command]
async fn revoke_trusted(
    device_id_hex: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut id = DeviceId::default();
    hex::decode_to_slice(device_id_hex, &mut id).map_err(|_| "设备 ID 无效")?;
    let service = state.lock().await;
    match &service.host {
        Some(host) => host
            .revoke_trusted_device(id)
            .map_err(|error| format!("{error:#}"))?,
        None => trust_store()
            .revoke(id)
            .map_err(|error| error.to_string())?,
    };
    drop(service);
    publish(&app).await;
    Ok(())
}

#[tauri::command]
async fn disconnect_client(reclaim_now: bool, state: State<'_, AppState>) -> Result<(), String> {
    state
        .lock()
        .await
        .running_host()
        .ok_or("服务未运行")?
        .disconnect_client(reclaim_now)
        .await
        .map_err(|error| format!("断开失败：{error:#}"))
}

#[tauri::command]
fn open_display_settings() -> Result<(), String> {
    driver::open_display_settings()
}

#[tauri::command]
async fn install_vdd_driver(
    interactive: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mode = if interactive.unwrap_or_default() {
        InstallMode::Interactive
    } else {
        InstallMode::Silent
    };
    start_driver_operation(app, state, mode).await
}

#[tauri::command]
async fn repair_vdd_driver(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    start_driver_operation(app, state, InstallMode::Repair).await
}

async fn start_driver_operation(
    app: AppHandle,
    state: State<'_, AppState>,
    mode: InstallMode,
) -> Result<(), String> {
    {
        let mut service = state.lock().await;
        if service.exiting {
            return Err("程序正在退出".into());
        }
        if service.installing {
            return Err("已有驱动安装或修复正在进行".into());
        }
        if service.running_host().is_some() {
            return Err("请停止服务后再安装或修复虚拟显示驱动".into());
        }
        service.installing = true;
        service.vdd_probe_revision += 1;
        service.vdd_install_result = None;
    }
    publish(&app).await;

    tauri::async_runtime::spawn(monitor_driver_install(app, mode));
    Ok(())
}

async fn monitor_driver_install(app: AppHandle, mode: InstallMode) {
    let state = app.state::<AppState>();
    let (slow, slow_wait) = tokio::sync::oneshot::channel();
    let task = tauri::async_runtime::spawn_blocking(move || {
        driver::install(mode, || {
            let _ = slow.send(());
        })
    });
    let observer = {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if slow_wait.await.is_err() {
                return;
            }
            app.state::<AppState>().lock().await.vdd_install_result =
                Some(InstallResult::in_progress(
                    "驱动操作已等待两分钟。请检查 Windows 提示，PadDesk 将继续跟踪进程。".into(),
                ));
            publish(&app).await;
        })
    };
    let finished = task.await;
    let _ = observer.await;
    let result = match finished {
        Ok(result) => result,
        Err(error) => {
            InstallResult::failed(format!("驱动操作监控异常退出，请重新检测后重试：{error}"))
        }
    };
    let failed = result.status == InstallStatus::Failed;
    let revision = {
        let mut service = state.lock().await;
        if failed {
            service.installing = false;
            service.vdd_install_result = Some(result.clone());
            if service.notice.as_deref() == Some(INSTALLING_RECLAIM) {
                service.notice = None;
            }
        }
        service.vdd_probe_revision
    };
    if failed {
        publish(&app).await;
    }

    let probe = tauri::async_runtime::spawn_blocking(Diagnostics::probe).await;
    let mut service = state.lock().await;
    if service.vdd_probe_revision == revision && !service.exiting {
        let diagnostics = probe.unwrap_or_else(|error| {
            Diagnostics::from_probe(None, Some(format!("无法重新检测驱动：{error}")))
        });
        service.vdd_install_result = Some(result.verify_readiness(&diagnostics));
        service.diagnostics = diagnostics;
        service.installing = false;
        if service.notice.as_deref() == Some(INSTALLING_RECLAIM) {
            service.notice = None;
        }
    }
    drop(service);
    publish(&app).await;
}

async fn probe_diagnostics() -> Result<(Diagnostics, SystemCodecCapabilities), String> {
    let (diagnostics, capabilities) = tokio::join!(
        tauri::async_runtime::spawn_blocking(Diagnostics::probe),
        tauri::async_runtime::spawn_blocking(probe_system_codec_capabilities),
    );
    let diagnostics = diagnostics.map_err(|error| format!("无法检测驱动：{error}"))?;
    let capabilities = capabilities
        .map_err(|error| format!("编解码检测任务失败：{error}"))?
        .unwrap_or_else(|error| {
            eprintln!("probing system codec capabilities: {error}");
            SystemCodecCapabilities::default()
        });
    Ok((diagnostics, capabilities))
}

#[tauri::command]
async fn refresh_vdd_diagnostics(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let revision = {
        let mut service = state.lock().await;
        if service.exiting || service.installing {
            return Err("请在驱动操作完成后重新检测".into());
        }
        service.vdd_probe_revision += 1;
        service.vdd_probe_revision
    };
    let (diagnostics, capabilities) = probe_diagnostics().await?;
    let mut service = state.lock().await;
    if service.vdd_probe_revision == revision && !service.exiting {
        if diagnostics.is_ready()
            && service.vdd_install_result.as_ref().is_some_and(|result| {
                matches!(
                    result.status,
                    InstallStatus::Failed | InstallStatus::PendingPipe | InstallStatus::Cancelled
                )
            })
        {
            service.vdd_install_result = None;
        }
        service.diagnostics = diagnostics;
        service.codec_capabilities = capabilities;
    }
    drop(service);
    publish(&app).await;
    Ok(())
}

#[tauri::command]
async fn export_vdd_package() -> Result<PackageExport, String> {
    tauri::async_runtime::spawn_blocking(driver::export_package)
        .await
        .map_err(|error| format!("无法导出驱动包：{error}"))?
}

async fn publish(app: &AppHandle) {
    if app.get_webview_window(MAIN).is_some() {
        let state = app.state::<AppState>();
        let mut service = state.lock().await;
        if let Some(window) = app.get_webview_window(MAIN) {
            let _ = window.emit_to(MAIN, EVENT, service.view());
        }
    }
}

async fn watch_host(app: AppHandle, mut events: HostEventRx) {
    while events.changed().await.is_ok() {
        tokio::time::sleep(Duration::from_millis(180)).await;
        let running = events.borrow_and_update().running;
        publish(&app).await;
        if !running {
            break;
        }
    }
}

fn open_panel(app: &AppHandle) -> tauri::Result<()> {
    let window = match app.get_webview_window(MAIN) {
        Some(window) => window,
        None => {
            let config = app
                .config()
                .app
                .windows
                .iter()
                .find(|config| config.label == MAIN)
                .ok_or_else(|| std::io::Error::other("PadDesk panel window config is missing"))?;
            WebviewWindowBuilder::from_config(app, config)?.build()?
        }
    };
    window.unminimize()?;
    window.show()?;
    window.set_focus()
}

fn bring_up_panel(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        {
            let state = handle.state::<Mutex<PanelLifecycle>>();
            let mut lifecycle = state.lock().unwrap();
            if lifecycle.window_closing {
                lifecycle.pending_reopen = true;
                return;
            }
        }
        if let Err(error) = open_panel(&handle) {
            eprintln!("PadDesk control panel: {error}");
        }
    });
}

async fn tray_reclaim(app: AppHandle) {
    let state = app.state::<AppState>();
    let mut service = state.lock().await;
    if service.exiting {
        return;
    }
    service.notice = if service.installing {
        Some(INSTALLING_RECLAIM.into())
    } else {
        service.cleanup_displays(false).await.err()
    };
    let show_error = service.notice.is_some();
    drop(service);
    if show_error {
        bring_up_panel(&app);
    }
    publish(&app).await;
}

async fn tray_quit(app: AppHandle) {
    let state = app.state::<AppState>();
    let mut service = state.lock().await;
    if service.exiting {
        return;
    }
    if service.installing {
        drop(service);
        bring_up_panel(&app);
        return;
    }
    let error = service.cleanup_displays(true).await.err();
    if let Some(error) = error {
        service.notice = Some(error);
        drop(service);
        bring_up_panel(&app);
        publish(&app).await;
    } else {
        service.exiting = true;
        drop(service);
        app.exit(0);
    }
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "打开控制面板", true, None::<&str>)?;
    let reclaim = MenuItem::with_id(app, "reclaim", "断开并回收虚拟屏", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出 PadDesk", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &reclaim, &quit])?;
    let icon = app
        .default_window_icon()
        .cloned()
        .ok_or_else(|| std::io::Error::other("PadDesk tray icon is missing"))?;
    TrayIconBuilder::new()
        .icon(icon)
        .tooltip("PadDesk Host")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => bring_up_panel(app),
            "reclaim" => {
                tauri::async_runtime::spawn(tray_reclaim(app.clone()));
            }
            "quit" => {
                tauri::async_runtime::spawn(tray_quit(app.clone()));
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                bring_up_panel(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            bring_up_panel(app)
        }))
        .manage(AppState::new(Service::load()))
        .manage(Mutex::new(PanelLifecycle::default()))
        .setup(|app| {
            let handle = app.handle();
            setup_tray(handle)?;
            open_panel(handle)?;
            let handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                let result = probe_diagnostics().await;
                let state = handle.state::<AppState>();
                let mut service = state.lock().await;
                if service.vdd_probe_revision == 0 && !service.exiting {
                    match result {
                        Ok((diagnostics, capabilities)) => {
                            log_event(
                                "INFO",
                                "host-ui",
                                &format!(
                                    "initial probe: vdd_ready={} adapters={:?} sw_codecs={:?}",
                                    diagnostics.is_ready(),
                                    capabilities.adapters,
                                    capabilities.software_codecs
                                ),
                            );
                            service.diagnostics = diagnostics;
                            service.codec_capabilities = capabilities;
                        }
                        Err(error) => {
                            log_event(
                                "ERROR",
                                "host-ui",
                                &format!("initial probe failed: {error}"),
                            );
                            service.notice = Some(error);
                        }
                    }
                }
                drop(service);
                publish(&handle).await;
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            start_service,
            save_codec_policy,
            set_file_logging,
            set_display_placement,
            stop_service,
            connect_device,
            apply_live_settings,
            approve_pairing,
            revoke_trusted,
            disconnect_client,
            install_vdd_driver,
            repair_vdd_driver,
            refresh_vdd_diagnostics,
            export_vdd_package,
            open_display_settings,
        ])
        .build(tauri::generate_context!())
        .expect("failed to initialize PadDesk Host")
        .run(|app, event| match event {
            RunEvent::ExitRequested {
                api, code: None, ..
            } => api.prevent_exit(),
            RunEvent::WindowEvent { label, event, .. } if label == MAIN => {
                let state = app.state::<Mutex<PanelLifecycle>>();
                let mut lifecycle = state.lock().unwrap();
                match event {
                    WindowEvent::CloseRequested { .. } => lifecycle.window_closing = true,
                    WindowEvent::Destroyed => {
                        lifecycle.window_closing = false;
                        let reopen = std::mem::take(&mut lifecycle.pending_reopen);
                        drop(lifecycle);
                        if reopen {
                            bring_up_panel(app);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        });
}
