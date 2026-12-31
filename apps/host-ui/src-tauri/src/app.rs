use std::{sync::Mutex, time::Duration};

use paddesk_host::{start_host, DeviceId, HostEventRx};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, RunEvent, State, WebviewWindowBuilder, WindowEvent,
};

use crate::{
    driver::{self, Diagnostics},
    state::{trust_store, AppState, PanelLifecycle, Preset, Settings, Snapshot, TransportSettings},
};

const MAIN: &str = "main";
const EVENT: &str = "host-snapshot";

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
    let (host, events) = start_host(config.into())
        .await
        .map_err(|error| format!("启动服务失败：{error:#}"))?;
    let snapshot = host.snapshot();
    service.diagnostics =
        Diagnostics::from_probe(snapshot.vdd_probe_info.as_ref(), snapshot.vdd_probe_error);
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
async fn stop_service(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let mut service = state.lock().await;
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
async fn install_vdd_driver(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    {
        let mut service = state.lock().await;
        if service.exiting || service.installing || service.running_host().is_some() {
            return Err("请停止服务后再安装虚拟显示驱动".into());
        }
        service.installing = true;
        service.notice = None;
    }
    publish(&app).await;

    let task = tauri::async_runtime::spawn_blocking(|| {
        let result = driver::install();
        (result, Diagnostics::probe())
    })
    .await;
    let mut service = state.lock().await;
    service.installing = false;
    let result = match task {
        Ok((result, diagnostics)) => {
            service.diagnostics = diagnostics;
            result
        }
        Err(error) => Err(error.to_string()),
    };
    service.notice = result.as_ref().err().cloned();
    drop(service);
    publish(&app).await;
    result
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
    service.notice = service.cleanup_displays(false).await.err();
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
    let error = if service.installing {
        Some("驱动安装正在进行，请完成或取消 UAC 后退出".into())
    } else {
        service.cleanup_displays(true).await.err()
    };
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
        .manage(AppState::default())
        .manage(Mutex::new(PanelLifecycle::default()))
        .setup(|app| {
            let handle = app.handle();
            setup_tray(handle)?;
            open_panel(handle)?;
            let handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                if let Ok(diagnostics) =
                    tauri::async_runtime::spawn_blocking(Diagnostics::probe).await
                {
                    let state = handle.state::<AppState>();
                    let mut service = state.lock().await;
                    if service.host.is_none() && !service.installing {
                        service.diagnostics = diagnostics;
                    }
                    drop(service);
                    publish(&handle).await;
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            start_service,
            stop_service,
            connect_device,
            apply_live_settings,
            approve_pairing,
            revoke_trusted,
            disconnect_client,
            install_vdd_driver,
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
