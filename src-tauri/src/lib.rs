mod app_updater;
mod managed_sites;
mod zapret_conflicts;
mod autorun;
mod catalog;
mod component;
mod config;
mod diag;
mod discord;
mod logs;
mod network;
mod network_check;
mod proxy;
mod tester;
mod tgws;
mod updates;
mod win;
mod zapret;

use component::CoreStatus;
use config::Config;
use parking_lot::Mutex;
use serde::Serialize;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WindowEvent,
};

pub const APP_NAME: &str = "VELIORA App";
const TRAY_ID: &str = "veliora-tray";

static ELEVATION_DECLINED: AtomicBool = AtomicBool::new(false);
static ELEVATION_ERROR: AtomicU32 = AtomicU32::new(0);
static LAUNCHED_BY_AUTOSTART: AtomicBool = AtomicBool::new(false);

struct TrayItems {
    show: MenuItem<tauri::Wry>,
    tgws: MenuItem<tauri::Wry>,
    zapret: MenuItem<tauri::Wry>,
    proxy: MenuItem<tauri::Wry>,
}

/// Runtime state shared between the UI, the tray and shutdown.
struct AppState {
    network: network::Network,
    proxy_label: Mutex<Option<String>>,
    config: Mutex<Config>,
    store: OnceLock<config::Store>,
    resources: OnceLock<PathBuf>,
    data_dir: OnceLock<PathBuf>,
    tester: Arc<tester::Tester>,
    tray: Mutex<Option<TrayItems>>,
    shut_down: AtomicBool,
    zapret_recovery_used: AtomicBool,
}

impl AppState {
    fn new() -> Self {
        Self {
            network: network::Network::default(),
            proxy_label: Mutex::new(None),
            config: Mutex::new(Config::default()),
            store: OnceLock::new(),
            resources: OnceLock::new(),
            data_dir: OnceLock::new(),
            tester: Arc::new(tester::Tester::default()),
            tray: Mutex::new(None),
            shut_down: AtomicBool::new(false),
            zapret_recovery_used: AtomicBool::new(false),
        }
    }
    fn resources(&self) -> PathBuf {
        self.resources.get().cloned().unwrap_or_default()
    }
    fn cfg(&self) -> Config {
        self.config.lock().clone()
    }
}

/// Runs blocking work (processes, network, files) off the async runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.await.expect("worker thread stopped")
}

// ── app ───────────────────────────────────────────────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppInfo {
    version: String,
    admin: bool,
    elevation_declined: bool,
    elevation_error: u32,
    autostarted: bool,
    data_dir: String,
    zapret_bundled: String,
    zapret_installed: String,
    zapret_source: String,
    zapret_dir: String,
    tgws_version: String,
    autorun_registered: bool,
}

fn component_version(res: &std::path::Path, key: &str) -> String {
    std::fs::read(res.join("components").join("components.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v[key]["version"].as_str().map(String::from))
        .unwrap_or_else(|| "?".into())
}

#[tauri::command]
async fn app_info(app: AppHandle) -> AppInfo {
    blocking(move || {
        let st = app.state::<AppState>();
        let res = st.resources();
        let state = zapret::bundle_state(&zapret::runtime());
        AppInfo {
            version: app.package_info().version.to_string(),
            admin: win::is_admin(),
            elevation_declined: ELEVATION_DECLINED.load(Ordering::Relaxed),
            elevation_error: ELEVATION_ERROR.load(Ordering::Relaxed),
            autostarted: LAUNCHED_BY_AUTOSTART.load(Ordering::Relaxed),
            data_dir: st.data_dir.get().map(|d| d.display().to_string()).unwrap_or_default(),
            zapret_bundled: zapret::bundled_version(&res),
            zapret_installed: zapret::installed_version(&res),
            zapret_source: state.map(|s| s.source).unwrap_or_else(|| "bundled".into()),
            zapret_dir: zapret::active_dir(&res).display().to_string(),
            tgws_version: component_version(&res, "tgws"),
            autorun_registered: autorun::is_enabled(),
        }
    })
    .await
}

fn relaunch(app: &AppHandle, elevated: bool) -> Result<(), String> {
    if elevated && !win::trusted_install() {
        return Err("Для запуска с повышенными правами установите VELIORA в Program Files.".into());
    }
    // The new instance waits for this one to exit (single-instance lock) and
    // never re-asks for elevation itself.
    let args = vec![format!("--wait-parent={}", std::process::id()), "--no-elevate".to_string()];
    let result = if elevated {
        win::relaunch_elevated(&args).map_err(|code| if code == 1223 { "Запрос прав отклонён.".to_string() } else { format!("Windows отклонила запрос прав (код {code}).") })
    } else {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        std::process::Command::new(exe).args(&args).spawn().map(|_| ()).map_err(|e| e.to_string())
    };
    result?;
    if shutdown(app) {
        app.exit(0);
    }
    Ok(())
}

#[tauri::command]
async fn app_elevate(app: AppHandle) -> Result<(), String> {
    blocking(move || relaunch(&app, true)).await
}

#[tauri::command]
async fn app_restart(app: AppHandle) -> Result<(), String> {
    blocking(move || relaunch(&app, false)).await
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    let ok = url.starts_with("tg://proxy?") || url.starts_with("https://");
    if !ok || url.contains(['"', '\n', '\r']) {
        return Err("Эта ссылка не открывается".into());
    }
    win::shell_execute(None, &url, None, None).map_err(|_| "Не удалось открыть ссылку. Скопируйте её и откройте вручную.".to_string())
}

// ── config ────────────────────────────────────────────────────────────────

#[tauri::command]
fn config_get(state: State<'_, AppState>) -> Config {
    state.cfg()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigResult {
    config: Config,
    /// Components whose running instance uses outdated settings.
    restart: Vec<&'static str>,
}

#[tauri::command]
async fn config_set(app: AppHandle, config: Config) -> Result<ConfigResult, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        let mut config = config;
        let current = st.cfg();
        config.zapret.managed_sites = current.zapret.managed_sites;
        config.zapret.managed_services = current.zapret.managed_services;
        config.zapret.managed_revision = current.zapret.managed_revision;
        apply_config(&app, config)
    }).await
}

fn apply_config(app: &AppHandle, mut next: Config) -> Result<ConfigResult, String> {
    let st = app.state::<AppState>();
    next.tgws.host = next.tgws.host.trim().to_string();
    next.tgws.worker_domain = next.tgws.worker_domain.trim().trim_start_matches("https://").trim_end_matches('/').to_string();
    next.validate()?;
    if !next.app.tray {
        next.app.silent_start = false;
        next.app.hide_taskbar = false;
    }
    let prev = st.cfg();
    if next.zapret.strategy != prev.zapret.strategy || next.zapret.managed_sites != prev.zapret.managed_sites || next.zapret.managed_services != prev.zapret.managed_services {
        if let Some(file) = &next.zapret.strategy {
            zapret::build_args(&zapret::active_dir(&st.resources()), file, &next.zapret)?;
        }
    }
    if next.zapret.discord_udp != config::DiscordUdp::Bundle
        && (next.zapret.discord_udp != prev.zapret.discord_udp || next.zapret.strategy != prev.zapret.strategy) {
        if let Some(file) = &next.zapret.strategy {
            zapret::build_args(&zapret::active_dir(&st.resources()), file, &next.zapret)?;
        }
    }
    if next.app.launch_at_login != prev.app.launch_at_login {
        let r = if next.app.launch_at_login { autorun::enable() } else { autorun::disable() };
        r?;
    }
    if let Some(store) = st.store.get() {
        store.save(&next)?;
    }
    *st.config.lock() = next.clone();

    if next.app.tray != prev.app.tray {
        if let Some(t) = app.tray_by_id(TRAY_ID) {
            let _ = t.set_visible(next.app.tray);
        }
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_skip_taskbar(next.app.tray && next.app.hide_taskbar);
    }
    let mut restart = Vec::new();
    let tg_changed = next.tgws.host != prev.tgws.host || next.tgws.port != prev.tgws.port || next.tgws.secret != prev.tgws.secret || next.tgws.worker_domain != prev.tgws.worker_domain || next.tgws.verbose != prev.tgws.verbose;
    if tg_changed && st.network.tgws.alive() {
        restart.push("tgws");
    }
    let z = (&next.zapret, &prev.zapret);
    let zap_changed = z.0.strategy != z.1.strategy || z.0.game_filter != z.1.game_filter || z.0.game_tcp != z.1.game_tcp || z.0.game_udp != z.1.game_udp || z.0.ipset_mode != z.1.ipset_mode || z.0.fake_discord != z.1.fake_discord || z.0.fake_game != z.1.fake_game || z.0.discord_udp != z.1.discord_udp;
    if zap_changed && st.network.zapret.alive() {
        restart.push("zapret");
    }
    let _ = app.emit("config://changed", &next);
    refresh_tray(app);
    Ok(ConfigResult { config: next, restart })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkResetResult {
    online: bool,
    possible_conflicts: usize,
}

#[tauri::command]
async fn config_factory_reset(
    app: AppHandle, progress: tauri::ipc::Channel<&'static str>,
) -> Result<NetworkResetResult, String> {
    let report_app = app.clone();
    let reset_progress = progress.clone();
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.tester.is_running() || st.network.quitting.load(Ordering::SeqCst) {
            return Err("Дождитесь окончания текущей операции.".into());
        }
        let _ = reset_progress.send("Останавливаем Telegram и Zapret");
        let reset = || -> Result<(), String> {
            st.network.stop_owned()?;

            let _ = reset_progress.send("Восстанавливаем системный прокси");
            let mut snapshot = st.network.proxy.lock();
            if snapshot.is_none() && snapshot_path(&app)?.try_exists().map_err(|error| error.to_string())? {
                return Err("Сохранилась точка восстановления прокси. Перезапустите приложение и проверьте журнал.".into());
            }
            restore_proxy(&app, &mut snapshot)?;
            drop(snapshot);

            let mut config = st.cfg();
            if config.tgws.auto_start || config.zapret.auto_start {
                let _ = reset_progress.send("Отключаем автоподключение VELIORA");
                config.tgws.auto_start = false;
                config.zapret.auto_start = false;
                apply_config(&app, config)?;
            }
            Ok(())
        };
        let result = if let Some(catalog) = app.try_state::<Arc<catalog::Catalog>>() {
            tauri::async_runtime::block_on(catalog.with_relay_stopped(&app, reset)).and_then(|result| result)
        } else {
            reset()
        };
        if result.is_err() {
            logs::warn("app", "Сброс сети VELIORA выполнен не полностью.");
        }
        result
    }).await?;

    let _ = progress.send("Проверяем доступ к интернету");
    let online = match reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3)).timeout(Duration::from_secs(6)).build()
    {
        Ok(client) => client.get("https://www.msftconnecttest.com/connecttest.txt").send().await
            .is_ok_and(|response| response.status().is_success()),
        Err(_) => false,
    };
    let possible_conflicts = blocking(|| crate::zapret_conflicts::scan(None, false).len()).await;
    logs::info("app", format!("Сброс сети VELIORA: контрольный HTTPS {}, возможных конфликтов {}.",
        if online { "успешен" } else { "не подтверждён" }, possible_conflicts));
    refresh_tray(&report_app);
    Ok(NetworkResetResult { online, possible_conflicts })
}

// ── logs ──────────────────────────────────────────────────────────────────

#[tauri::command]
fn logs_history() -> Vec<logs::LogEntry> {
    logs::history()
}
#[tauri::command]
fn logs_clear() {
    logs::clear()
}
#[tauri::command]
fn logs_export(path: String) -> Result<usize, String> {
    logs::export(&path)
}
#[tauri::command]
fn log_ui(level: String, text: String) {
    let lvl = match level.as_str() {
        "error" => "error",
        "warn" => "warn",
        _ => "info",
    };
    logs::log("app", lvl, text);
}

// ── Telegram ──────────────────────────────────────────────────────────────

#[tauri::command]
fn core_status(state: State<'_, AppState>) -> serde_json::Value {
    serde_json::json!({ "tgws": state.network.tgws.status(), "zapret": state.network.zapret.status() })
}

#[tauri::command]
async fn tgws_start(app: AppHandle) -> Result<CoreStatus, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _operation = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.network.quitting.load(Ordering::SeqCst) { return Err("VELIORA завершает работу.".into()); }
        let cfg = st.cfg().tgws;
        tgws::start(&st.network.tgws, &cfg, &tgws::binary(&st.resources()))?;
        Ok(st.network.tgws.status())
    })
    .await
}

#[tauri::command]
async fn tgws_stop(app: AppHandle) -> Result<CoreStatus, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _operation = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.network.quitting.load(Ordering::SeqCst) { return Err("VELIORA завершает работу.".into()); }
        tgws::stop(&st.network.tgws);
        Ok(st.network.tgws.status())
    })
    .await
}

#[tauri::command]
async fn tgws_restart(app: AppHandle) -> Result<CoreStatus, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _operation = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.network.quitting.load(Ordering::SeqCst) { return Err("VELIORA завершает работу.".into()); }
        tgws::stop(&st.network.tgws);
        std::thread::sleep(Duration::from_millis(250));
        let cfg = st.cfg().tgws;
        tgws::start(&st.network.tgws, &cfg, &tgws::binary(&st.resources()))?;
        Ok(st.network.tgws.status())
    })
    .await
}

#[tauri::command]
fn tgws_link(state: State<'_, AppState>) -> String {
    tgws::link(&state.cfg().tgws)
}

#[tauri::command]
async fn tgws_regenerate_secret(app: AppHandle) -> Result<String, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _operation = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.network.quitting.load(Ordering::SeqCst) { return Err("VELIORA завершает работу.".into()); }
        let mut cfg = st.cfg();
        cfg.tgws.secret = win::random_hex(16);
        let r = apply_config(&app, cfg)?;
        if r.restart.contains(&"tgws") {
            tgws::stop(&st.network.tgws);
            tgws::start(&st.network.tgws, &r.config.tgws, &tgws::binary(&st.resources()))?;
        }
        logs::info("tgws", "ключ и ссылка подключения изменены");
        Ok(tgws::link(&r.config.tgws))
    })
    .await
}

// ── Zapret ────────────────────────────────────────────────────────────────

fn start_zapret(app: &AppHandle) -> Result<(), String> {
    let st = app.state::<AppState>();
    let mut cfg = st.cfg();
    let resources = st.resources();
    let zap = &st.network.zapret;
    let pending = zapret::bundle_state(&zapret::runtime()).and_then(|state| state.pending);
    let Some(pending) = pending.filter(|_| cfg.zapret.strategy.is_some() && !zap.alive()) else {
        return zapret::start(zap, &resources, &cfg.zapret);
    };
    zapret::protect_runtime()?;
    zapret::preflight(None)?;
    match zapret::start(zap, &resources, &cfg.zapret) {
        Ok(()) => {
            if let Err(error) = zapret::confirm_update() { logs::warn("zapret", error); }
            Ok(())
        }
        Err(error) => {
            if !zap.drained() { return Err(error); }
            zapret::rollback_install().map_err(|rollback| format!("{error} Откат не удался: {rollback}"))?;
            cfg.zapret.strategy = pending.strategy;
            cfg.zapret.discord_verified = None;
            st.tester.reset();
            let saved = apply_config(app, cfg.clone());
            let _ = app.emit("zapret://version-changed", ());
            saved.map_err(|save| format!("{error} Прежняя сборка восстановлена. Не удалось сохранить настройки: {save}"))?;
            let message = format!("Новая сборка не запустилась. Восстановлена Zapret {}.", zapret::installed_version(&resources));
            logs::warn("zapret", format!("{message} {error}"));
            let _ = app.emit("zapret://maintenance", &message);
            if cfg.zapret.strategy.is_none() {
                return Err(message);
            }
            zapret::start(zap, &resources, &cfg.zapret)
                .map_err(|restart| format!("{message} Не удалось запустить прежнюю сборку: {restart}"))
        }
    }
}

#[tauri::command]
async fn zapret_conflict_scan(app: AppHandle) -> zapret_conflicts::Inspection {
    blocking(move || zapret_conflicts::inspect(app.state::<AppState>().network.zapret.status().pid)).await
}

#[tauri::command]
async fn zapret_conflict_resolve(app: AppHandle, token: String) -> Result<CoreStatus, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Другая операция Zapret уже выполняется.")?;
        if st.tester.is_running() || st.network.zapret.alive() || st.network.quitting.load(Ordering::SeqCst) {
            return Err("Состояние Zapret изменилось. Выполните проверку повторно.".into());
        }
        let cfg = st.cfg().zapret;
        let file = cfg.strategy.as_deref().ok_or("Сначала выберите стратегию Zapret.")?;
        let resources = st.resources();
        zapret::prepare(&resources)?;
        zapret::build_args(&zapret::active_dir(&resources), file, &cfg)?;
        let _ = app.emit("zapret://maintenance", "Обнаружен конфликт Zapret. Подготавливаем подключение…");
        zapret_conflicts::resolve(&token)?;
        st.zapret_recovery_used.store(false, Ordering::SeqCst);
        start_zapret(&app)?;
        let _ = app.emit("zapret://maintenance", "Конфликт устранён. VELIORA готова к работе.");
        Ok(st.network.zapret.status())
    }).await
}

#[tauri::command]
async fn zapret_conflict_forget(app: AppHandle) -> Result<(), String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Другая операция Zapret уже выполняется.")?;
        zapret_conflicts::forget()
    }).await
}

pub(crate) fn recover_zapret(app: &AppHandle, generation: u64) {
    let st = app.state::<AppState>();
    if !st.cfg().zapret.auto_resolve_conflicts || st.network.quitting.load(Ordering::SeqCst) { return; }
    if st.zapret_recovery_used.swap(true, Ordering::SeqCst) {
        let _ = app.emit("zapret://maintenance", "Zapret завершился повторно. Автовосстановление остановлено.");
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        let st = app.state::<AppState>();
        let Some(_guard) = st.network.operation.try_lock() else { return; };
        if st.network.quitting.load(Ordering::SeqCst) || st.tester.is_running() ||
            !st.cfg().zapret.auto_resolve_conflicts || !st.network.zapret.current_crash(generation) { return; }
        let _ = app.emit("zapret://maintenance", "Zapret неожиданно завершился. Восстанавливаем подключение…");
        match start_zapret(&app) {
            Ok(()) => { let _ = app.emit("zapret://maintenance", "Работа Zapret восстановлена."); }
            Err(error) => {
                logs::warn("zapret", format!("Автовосстановление завершилось ошибкой: {error}"));
                let _ = app.emit("zapret://maintenance", "Не удалось восстановить Zapret. Откройте диагностику.");
            }
        }
    });
}

#[tauri::command]
async fn zapret_start(app: AppHandle) -> Result<CoreStatus, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.network.quitting.load(Ordering::SeqCst) { return Err("VELIORA завершает работу.".into()); }
        if st.tester.is_running() {
            return Err("Идёт тестирование стратегий — дождитесь окончания.".into());
        }
        st.zapret_recovery_used.store(false, Ordering::SeqCst);
        start_zapret(&app)?;
        Ok(st.network.zapret.status())
    })
    .await
}

#[tauri::command]
async fn zapret_stop(app: AppHandle) -> Result<CoreStatus, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.tester.is_running() {
            return Err("Идёт тестирование стратегий — дождитесь окончания.".into());
        }
        zapret::stop(&st.network.zapret);
        Ok(st.network.zapret.status())
    })
    .await
}

#[tauri::command]
async fn zapret_restart(app: AppHandle) -> Result<CoreStatus, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.network.quitting.load(Ordering::SeqCst) { return Err("VELIORA завершает работу.".into()); }
        if st.tester.is_running() {
            return Err("Идёт тестирование стратегий — дождитесь окончания.".into());
        }
        zapret::stop(&st.network.zapret);
        std::thread::sleep(Duration::from_millis(400));
        start_zapret(&app)?;
        Ok(st.network.zapret.status())
    })
    .await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ZapretOverview {
    strategies: Vec<zapret::Strategy>,
    fakes: Vec<zapret::FakeFile>,
    ipset_full: usize,
    version: String,
    engine: Option<zapret::Engine>,
    source: String,
    ready: bool,
    admin: bool,
}

#[tauri::command]
async fn zapret_overview(app: AppHandle) -> ZapretOverview {
    blocking(move || {
        let st = app.state::<AppState>();
        let res = st.resources();
        let dir = zapret::active_dir(&res);
        ZapretOverview {
            strategies: zapret::strategies(&dir),
            fakes: zapret::fakes(&dir),
            ipset_full: zapret::ipset_full_count(&dir),
            version: zapret::installed_version(&res),
            engine: zapret::engine(&dir).ok(),
            source: zapret::bundle_state(&dir).map(|s| s.source).unwrap_or_else(|| "bundled".into()),
            ready: dir == zapret::runtime(),
            admin: win::is_admin(),
        }
    })
    .await
}

fn writable_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let st = app.state::<AppState>();
    zapret::prepare(&st.resources()).map_err(|_| "Изменять списки Zapret можно только с правами администратора.".to_string())?;
    Ok(zapret::runtime())
}

#[tauri::command]
async fn lists_info(app: AppHandle) -> Vec<zapret::ListInfo> {
    blocking(move || zapret::lists_info(&zapret::active_dir(&app.state::<AppState>().resources()))).await
}

#[tauri::command]
async fn list_read(app: AppHandle, file: String) -> Result<Vec<String>, String> {
    blocking(move || zapret::list_read(&zapret::active_dir(&app.state::<AppState>().resources()), &file)).await
}

#[tauri::command]
async fn list_write(app: AppHandle, file: String, entries: Vec<String>) -> Result<zapret::WriteResult, String> {
    blocking(move || zapret::list_write(&writable_dir(&app)?, &file, entries)).await
}

#[tauri::command]
async fn list_import(app: AppHandle, file: String, path: String) -> Result<zapret::WriteResult, String> {
    blocking(move || {
        let meta = std::fs::metadata(&path).map_err(|_| "Файл не найден.".to_string())?;
        if meta.len() > 8 * 1024 * 1024 {
            return Err("Файл слишком большой (больше 8 МБ).".into());
        }
        let text = String::from_utf8_lossy(&std::fs::read(&path).map_err(|e| e.to_string())?).into_owned();
        let entries: Vec<String> = text.lines().map(str::to_string).collect();
        zapret::list_write(&writable_dir(&app)?, &file, entries)
    })
    .await
}

#[tauri::command]
async fn list_export(app: AppHandle, file: String, path: String) -> Result<usize, String> {
    blocking(move || {
        let entries = zapret::list_read(&zapret::active_dir(&app.state::<AppState>().resources()), &file)?;
        std::fs::write(&path, format!("{}\r\n", entries.join("\r\n"))).map_err(|e| format!("Не удалось сохранить файл: {e}"))?;
        Ok(entries.len())
    })
    .await
}

#[tauri::command]
async fn list_restore_backup(app: AppHandle, file: String) -> Result<(), String> {
    blocking(move || zapret::list_restore_backup(&writable_dir(&app)?, &file)).await
}

#[tauri::command]
async fn lists_factory_reset(app: AppHandle) -> Result<usize, String> {
    blocking(move || zapret::lists_factory_reset(&writable_dir(&app)?)).await
}

#[tauri::command]
async fn discord_clear_cache() -> zapret::DiscordCacheResult {
    blocking(zapret::clear_discord_cache).await
}

// ── tester ────────────────────────────────────────────────────────────────

#[tauri::command]
async fn tester_run(app: AppHandle) -> Result<(), String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.network.quitting.load(Ordering::SeqCst) { return Err("VELIORA завершает работу.".into()); }
        tester::run(app.clone(), st.tester.clone(), st.network.zapret.clone(), st.resources(), st.cfg().zapret)
    })
    .await
}
#[tauri::command]
fn tester_cancel(state: State<'_, AppState>) {
    state.tester.cancel();
}
#[tauri::command]
fn tester_state(state: State<'_, AppState>) -> serde_json::Value {
    serde_json::json!({ "running": state.tester.is_running(), "report": state.tester.report() })
}
#[tauri::command]
fn tester_reset(state: State<'_, AppState>) -> Result<(), String> {
    if state.tester.is_running() {
        return Err("Тест ещё идёт.".into());
    }
    state.tester.reset();
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ManagedSaveResult {
    revision: u64,
    restarted: bool,
}

#[tauri::command]
async fn managed_sites_save(app: AppHandle, revision: u64, sites: Vec<managed_sites::Site>, services: Vec<String>) -> Result<ManagedSaveResult, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Другая операция Zapret уже выполняется.")?;
        if st.tester.is_running() || st.network.quitting.load(Ordering::SeqCst) {
            return Err("Дождитесь окончания текущей операции Zapret.".into());
        }
        let previous = st.cfg();
        if revision != previous.zapret.managed_revision {
            return Err("Список изменился. Повторите операцию с актуальным списком.".into());
        }
        managed_sites::validate(&sites, &services)?;
        let mut next = previous.clone();
        next.zapret.managed_sites = sites;
        next.zapret.managed_services = services;
        next.zapret.managed_revision += 1;
        persist_managed_change(&app, previous, next)
    }).await
}

fn persist_managed_change(app: &AppHandle, previous: Config, next: Config) -> Result<ManagedSaveResult, String> {
    let st = app.state::<AppState>();
    let running = st.network.zapret.alive();
    let changed = next.zapret.strategy.as_ref().is_some_and(|file| {
        previous.zapret.strategy != next.zapret.strategy ||
        managed_sites::domains(&previous.zapret.managed_sites, &previous.zapret.managed_services, file)
            != managed_sites::domains(&next.zapret.managed_sites, &next.zapret.managed_services, file)
    });
    if running && changed {
        let file = next.zapret.strategy.as_ref().ok_or("Нет выбранной стратегии.")?;
        zapret::build_args(&zapret::active_dir(&st.resources()), file, &next.zapret)?;
        zapret::stop(&st.network.zapret);
        if let Err(error) = zapret::start(&st.network.zapret, &st.resources(), &next.zapret) {
            zapret::start(&st.network.zapret, &st.resources(), &previous.zapret)
                .map_err(|restore| format!("{error}. Восстановить предыдущий запуск не удалось: {restore}"))?;
            return Err(format!("{error}. Предыдущая конфигурация восстановлена."));
        }
    }
    let revision = next.zapret.managed_revision;
    if let Err(error) = apply_config(app, next) {
        if running && changed {
            zapret::stop(&st.network.zapret);
            zapret::start(&st.network.zapret, &st.resources(), &previous.zapret)
                .map_err(|restore| format!("{error}. Восстановить предыдущий запуск не удалось: {restore}"))?;
        }
        return Err(error);
    }
    Ok(ManagedSaveResult { revision, restarted: running && changed })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ManagedSiteResult {
    domain: String,
    profile: Option<&'static str>,
    state: &'static str,
}

#[tauri::command]
fn managed_site_domain(input: String) -> Result<String, String> { managed_sites::single_domain(&input) }

#[tauri::command]
async fn managed_site_add(app: AppHandle, input: String) -> Result<ManagedSiteResult, String> {
    let domain = managed_sites::single_domain(&input)?;
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Zapret занят. Повторите чуть позже.")?;
        if st.tester.is_running() || st.network.quitting.load(Ordering::SeqCst) {
            return Err("Дождитесь окончания текущей операции Zapret.".into());
        }
        let previous = st.cfg();
        let mut next = previous.clone();
        let profile = if let Some(existing) = next.zapret.managed_sites.iter_mut().find(|site| site.domain == domain) {
            // Reuse a legacy rule and keep its advanced options.
            existing.enabled = true;
            None
        } else if let Some(id) = managed_sites::preset(&domain) {
            if !next.zapret.managed_services.iter().any(|item| item == id) {
                next.zapret.managed_services.push(id.into());
            }
            Some(id)
        } else {
            next.zapret.managed_sites.push(managed_sites::Site {
                domain: domain.clone(), name: None, enabled: true, strategy: None,
            });
            None
        };
        managed_sites::validate(&next.zapret.managed_sites, &next.zapret.managed_services)?;
        let resources = st.resources();
        let dir = zapret::active_dir(&resources);
        let configured = next.zapret.strategy.clone();
        if configured.is_none() && !st.network.zapret.alive() {
            if let Some(report) = st.tester.report().filter(|r| !r.cancelled && r.vpn.is_none() &&
                !r.system_proxy && r.bundle_version == zapret::installed_version(&resources)) {
                next.zapret.strategy = report.best.into_iter().find(|file| {
                    report.results.get(file).is_some_and(|r| r.status == "passed") &&
                        zapret::build_args(&dir, file, &next.zapret).is_ok()
                });
            }
            // A compatible stock profile gives a fresh installation a starting point.
            // The connection check still has to succeed before showing availability.
            if next.zapret.strategy.is_none() && zapret::build_args(&dir, "general.bat", &next.zapret).is_ok() {
                next.zapret.strategy = Some("general.bat".into());
            }
        }
        if let Some(file) = &next.zapret.strategy {
            zapret::build_args(&dir, file, &next.zapret)
                .map_err(|_| "Текущие настройки Zapret не подходят для этого сайта. Откройте диагностику Zapret и проверьте доступные варианты.")?;
        }
        let strategy = next.zapret.strategy.clone();
        if next.zapret != previous.zapret {
            next.zapret.managed_revision += 1;
            persist_managed_change(&app, previous, next)?;
        }
        let cfg = st.cfg();
        let applies = strategy.as_ref().is_some_and(|file| {
            managed_sites::domains(&cfg.zapret.managed_sites, &cfg.zapret.managed_services, file).iter()
                .any(|host| managed_sites::matches_domain(&domain, host))
        });
        let state = if !applies { "needs_test" }
            else if st.network.zapret.status().state == "running" { "active" }
            else { "stopped" };
        Ok(ManagedSiteResult { domain, profile, state })
    }).await
}

#[tauri::command]
async fn managed_site_check(app: AppHandle, input: String) -> Result<bool, String> {
    let domain = managed_sites::single_domain(&input)?;
    let st = app.state::<AppState>();
    let current = st.network.zapret.status();
    let cfg = st.cfg().zapret;
    if st.tester.is_running() || current.state != "running" || !cfg.strategy.as_ref().is_some_and(|file| {
        managed_sites::domains(&cfg.managed_sites, &cfg.managed_services, file).iter()
            .any(|host| managed_sites::matches_domain(&domain, host))
    }) {
        return Err("Включите обход для этого сайта, затем повторите проверку.".into());
    }
    let ok = network_check::available(&domain).await;
    let after = st.network.zapret.status();
    let next = st.cfg().zapret;
    if after.state != "running" || current.pid != after.pid || current.started_at != after.started_at ||
        cfg.managed_revision != next.managed_revision || cfg.strategy != next.strategy || st.tester.is_running() {
        return Err("Настройки изменились во время проверки. Повторите её.".into());
    }
    Ok(ok)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetDiagnostics {
    checked_at: u64,
    method: &'static str,
    checks: Vec<network_check::Check>,
}

#[tauri::command]
async fn managed_target_diagnostics(
    app: AppHandle, input: String, service: Option<String>,
) -> Result<TargetDiagnostics, String> {
    let domain = managed_sites::single_domain(&input)?;
    let st = app.state::<AppState>();
    let _check = st.network.checks.try_lock().map_err(|_| "Дождитесь окончания сетевой проверки.")?;
    if st.tester.is_running() || st.network.quitting.load(Ordering::SeqCst) {
        return Err("Дождитесь окончания тестирования стратегий или перезапустите VELIORA.".into());
    }
    let profile = match service {
        Some(id) => Some(managed_sites::profiles().iter().find(|p| p.id == id && p.host == domain)
            .ok_or("Сервис не соответствует проверяемому адресу.")?),
        None => None,
    };
    let before = st.network.zapret.status();
    let cfg = st.cfg().zapret;
    let method = if before.state == "running" {
        "Прямой запрос VELIORA при активном Zapret. Маршрут отдельного пакета не проверяется."
    } else {
        "Прямой запрос VELIORA без системного HTTP-прокси. Системные маршруты и VPN могут влиять на результат."
    };
    let checks = network_check::report(
        &domain, profile.is_some_and(|p| p.id == "discord"), profile.map(|p| p.manual.as_str()),
    ).await;
    let after = st.network.zapret.status();
    let next = st.cfg().zapret;
    if st.network.quitting.load(Ordering::SeqCst) || st.tester.is_running() ||
        before.state != after.state || before.pid != after.pid || before.started_at != after.started_at ||
        cfg.managed_revision != next.managed_revision || cfg.strategy != next.strategy {
        return Err("Состояние Zapret изменилось во время проверки. Повторите её.".into());
    }
    Ok(TargetDiagnostics { checked_at: win::now_ms(), method, checks })
}

// ── updates ───────────────────────────────────────────────────────────────

#[tauri::command]
async fn updates_zapret_releases(app: AppHandle) -> Result<serde_json::Value, String> {
    blocking(move || {
        let (releases, error) = updates::version_catalog(&app.state::<AppState>().resources());
        Ok(serde_json::json!({ "releases": releases, "error": error }))
    }).await
}

#[tauri::command]
async fn updates_zapret_install(app: AppHandle, tag: String) -> Result<updates::InstallResult, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
        if st.network.quitting.load(Ordering::SeqCst) { return Err("VELIORA завершает работу.".into()); }
        if st.tester.is_running() {
            return Err("Идёт тестирование стратегий — дождитесь окончания.".into());
        }
        let cfg = st.cfg();
        let r = updates::install_zapret(&tag, &st.resources(), &st.network.zapret, &cfg.zapret, |zapret| {
            let mut next = cfg.clone();
            next.zapret = zapret;
            apply_config(&app, next).map(|_| ())
        })?;
        st.tester.reset();
        let _ = app.emit("zapret://version-changed", ());
        Ok(r)
    })
    .await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateCheck {
    zapret_installed: String,
    zapret_latest: Option<String>,
    zapret_update: bool,
    tgws_installed: String,
    tgws_latest: Option<String>,
    tgws_update: bool,
    errors: Vec<String>,
}

#[tauri::command]
async fn updates_check(app: AppHandle) -> UpdateCheck {
    blocking(move || {
        let st = app.state::<AppState>();
        let res = st.resources();
        let zi = zapret::installed_version(&res);
        let ti = component_version(&res, "tgws");
        let mut errors = Vec::new();
        let zl = match updates::zapret_releases() {
            Ok(list) => list.first().map(|r| r.tag.clone()),
            Err(e) => {
                errors.push(format!("Zapret: {e}"));
                None
            }
        };
        let tl = match updates::tgws_latest() {
            Ok(v) => Some(v),
            Err(e) => {
                errors.push(format!("TgWsProxy: {e}"));
                None
            }
        };
        UpdateCheck {
            zapret_update: zl.as_ref().is_some_and(|l| updates::newer(l, &zi)),
            tgws_update: tl.as_ref().is_some_and(|l| updates::newer(l, &ti)),
            zapret_installed: zi,
            zapret_latest: zl,
            tgws_installed: ti,
            tgws_latest: tl,
            errors,
        }
    })
    .await
}

// ── diagnostics ───────────────────────────────────────────────────────────

#[tauri::command]
async fn diag_run(app: AppHandle) -> diag::DiagReport {
    let handle = app.clone();
    let mut report = blocking(move || {
        let st = handle.state::<AppState>();
        let res = st.resources();
        let cfg = st.cfg();
        let own_proxy = st.network.proxy.lock().as_ref().is_some_and(|lease| {
            proxy::snapshot().is_ok_and(|settings| lease.owns(&settings))
        });
        let zapret = st.network.zapret.status();
        let mut report = diag::run(&diag::Ctx {
            resources: &res, tgws: &cfg.tgws, tgws_process: &st.network.tgws,
            own_proxy_active: own_proxy, zapret_pid: zapret.pid,
        });
        report.checks.push(match zapret.state {
            "running" => diag::check("Zapret", "Запущен", "Запуск подтверждён. Доступность сервисов проверяется отдельно."),
            "error" => diag::check("Zapret", "Ошибка запуска", "Откройте журнал Zapret для подробностей."),
            _ => diag::check("Zapret", "Нет активного запуска", "Доступность сервисов с Zapret не проверялась."),
        });
        report
    }).await;
    let catalog = app.try_state::<Arc<catalog::Catalog>>();
    let server = async {
        let name = "Telegram · выбранный сервер MTProto";
        let Some(catalog) = catalog else {
            return diag::check(name, "Проверка недоступна", "Каталог не запущен.");
        };
        let sample = match catalog.diagnose_selected().await {
            Ok(Some(sample)) => sample,
            Ok(None) => return diag::check(name, "Сервер не выбран", "Выберите сервер на вкладке Telegram."),
            Err(error) => return diag::Check { name, status: "Проверка не завершена", detail: error },
        };
        let (status, detail) = match sample.result.as_str() {
            "ok" => ("Связь подтверждена", "Выбранный сервер прошёл свежую проверку MTProto. Работа настольного клиента проверяется отдельно."),
            "dns" => ("Ошибка DNS", "Имя выбранного сервера не удалось разрешить."),
            "address" => ("Адрес отклонён", "Источник вернул адрес, который нельзя безопасно проверить."),
            "timeout" if sample.tcp.is_some() => ("Таймаут MTProto", "TCP-соединение установилось, но проверка протокола не завершилась."),
            "timeout" => ("Таймаут TCP", "Выбранный сервер не ответил при подключении к порту."),
            "protocol" => ("Ошибка MTProto", "Сервер ответил по TCP, но проверку MTProto не прошёл."),
            _ => ("Соединение не подтверждено", "Не удалось подключиться к выбранному серверу. Повторите проверку или выберите другой сервер."),
        };
        diag::check(name, status, detail)
    };
    let web = diag::https(diag::client().build(), "https://web.telegram.org/", "Telegram Web · прямой запрос");
    let (server, web, proxy) = tokio::join!(server, web, diag::system_proxy());
    report.checks.extend([
        server, web,
        diag::check("Telegram Desktop", "Ручная проверка", "Откройте Telegram Desktop и проверьте, загружаются ли чаты и медиа."),
        proxy,
    ]);
    for check in &report.checks {
        logs::info("app", format!("Сетевая диагностика · {} · {}", check.name, check.status));
    }
    report
}

#[tauri::command]
async fn diag_close_listener(app: AppHandle, token: String) -> Result<bool, String> {
    blocking(move || {
        let st = app.state::<AppState>();
        let outcome = diag::close_listener(&token, &st.cfg().tgws);
        match &outcome {
            Ok(true) => logs::info("app", "Диагностика Telegram: после закрытия окна порт освобождён."),
            Ok(false) => logs::warn("app", "Диагностика Telegram: запрос на закрытие отправлен, порт занят."),
            Err(_) => logs::warn("app", "Диагностика Telegram: закрытие окна не выполнено."),
        }
        outcome
    }).await
}

#[tauri::command]
fn diag_open(kind: String) -> Result<(), String> {
    diag::open(&kind)
}

// ── system proxy (profiles) ───────────────────────────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectResult {
    server: String,
}

#[tauri::command]
fn proxy_status() -> Result<proxy::ProxyState, String> {
    proxy::read()
}

#[tauri::command]
fn proxy_connect(app: AppHandle, state: State<'_, AppState>, kind: String, host: String, port: u16, bypass: String) -> Result<ConnectResult, String> {
    let _maintenance = state.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
    let server = proxy::server_string(&kind, &host, port)?;
    let mut snap = state.network.proxy.lock();
    if state.network.quitting.load(Ordering::SeqCst) {
        return Err("Приложение завершает работу.".into());
    }
    let current = proxy::snapshot()?;
    let previous = match snap.as_ref() {
        Some(lease) if lease.owns(&current) || current == lease.previous => lease.previous.clone(),
        Some(_) => return Err("Прокси Windows изменён извне. Отключите профиль и повторите подключение.".into()),
        None => {
            if snapshot_path(&app)?.try_exists().map_err(|error| error.to_string())? {
                return Err("Сохранилась точка восстановления прокси. Перезапустите VELIORA и проверьте журнал.".into());
            }
            current.clone()
        }
    };
    let next = proxy::Snapshot::enabled(&server, &bypass);
    let old_lease = snap.clone();
    let transition = proxy::Lease {
        switching_from: old_lease.as_ref().filter(|lease| lease.owns(&current)).map(|_| current.clone()),
        previous, applied: next.clone(),
    };
    persist_snapshot(&app, Some(&transition))?;
    *snap = Some(transition.clone());
    let write = proxy::replace(&current, &next);
    let written = matches!(&write, Ok(true));
    let finish = write.and_then(|applied| {
        if !applied { return Err("Настройки Windows изменились во время подключения.".into()); }
        let lease = proxy::Lease { switching_from: None, ..transition };
        persist_snapshot(&app, Some(&lease))?;
        *snap = Some(lease);
        Ok(())
    });
    if let Err(error) = finish {
        // Keep the durable transition when the rollback state is uncertain.
        let rolled_back = proxy::snapshot().and_then(|observed| {
            if observed == current { return Ok(true); }
            if !written || observed != next { return Ok(false); }
            proxy::replace(&next, &current)
        });
        if matches!(rolled_back, Ok(true)) && persist_snapshot(&app, old_lease.as_ref()).is_ok() {
            *snap = old_lease;
        }
        return Err(error);
    }
    logs::info("proxy", "системный прокси включён");
    Ok(ConnectResult { server })
}

#[tauri::command]
fn proxy_disconnect(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let _operation = state.network.operation.try_lock().ok_or("Выполняется обслуживание сетевых компонентов.")?;
    restore_proxy(&app, &mut state.network.proxy.lock())?;
    Ok(())
}

fn snapshot_path(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_data_dir().map(|d| d.join("proxy-snapshot.json"))
        .map_err(|_| "Не определена папка для сохранения прежних параметров прокси.".into())
}

fn persist_snapshot(app: &AppHandle, snap: Option<&proxy::Lease>) -> Result<(), String> {
    use std::io::Write;
    let path = snapshot_path(app)?;
    let file_error = |error: std::io::Error| format!("Не удалось сохранить точку восстановления прокси: {error}");
    if let Some(snap) = snap {
        std::fs::create_dir_all(path.parent().ok_or("Не найдена папка восстановления.")?).map_err(file_error)?;
        let data = serde_json::to_vec(snap).map_err(|error| error.to_string())?;
        let tmp = path.with_extension("json.tmp");
        let mut file = std::fs::File::create(&tmp).map_err(file_error)?;
        file.write_all(&data).and_then(|_| file.sync_all()).map_err(file_error)?;
        drop(file);
        std::fs::rename(tmp, path).map_err(file_error)
    } else {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(file_error(error)),
        }
    }
}

fn restore_proxy(app: &AppHandle, slot: &mut Option<proxy::Lease>) -> Result<(), String> {
    if let Some(lease) = slot.as_ref() {
        let current = proxy::snapshot()?;
        if lease.owns(&current) {
            if !proxy::replace(&current, &lease.previous)? {
                return Err("Настройки Windows снова изменились во время восстановления.".into());
            }
            logs::info("proxy", "прежние настройки системного прокси восстановлены");
        } else if current != lease.previous {
            logs::warn("proxy", "Настройки прокси Windows изменены извне. VELIORA сохранила текущие значения.");
        }
        persist_snapshot(app, None)?;
        *slot = None;
        *app.state::<AppState>().proxy_label.lock() = None;
    }
    Ok(())
}

fn recover_after_crash(app: &AppHandle) {
    let result = (|| -> Result<(), String> {
        let state = app.state::<AppState>();
        let mut slot = state.network.proxy.lock();
        match std::fs::read(snapshot_path(app)?) {
            Ok(bytes) => {
                if let Ok(lease) = serde_json::from_slice::<proxy::Lease>(&bytes) {
                    *slot = Some(lease);
                } else if serde_json::from_slice::<proxy::Snapshot>(&bytes).is_ok() {
                    let archive = snapshot_path(app)?.with_extension(format!("legacy-{}", win::now_ms()));
                    std::fs::rename(snapshot_path(app)?, archive).map_err(|error| error.to_string())?;
                    logs::warn("proxy", "Старая точка восстановления сохранена отдельно. Она не позволяет подтвердить владельца текущего прокси.");
                } else {
                    return Err("Точка восстановления прокси повреждена.".into());
                }
                restore_proxy(app, &mut slot)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    })();
    if let Err(error) = result {
        logs::warn("proxy", format!("Не удалось восстановить прокси после сбоя: {error}"));
    }
}

/// TCP handshake time to host:port, in milliseconds.
#[tauri::command]
async fn probe_latency(host: String, port: u16) -> Result<u32, String> {
    blocking(move || {
        let addr = (host.trim(), port).to_socket_addrs().map_err(|_| "Не удалось найти адрес".to_string())?.next().ok_or_else(|| "Адрес не найден".to_string())?;
        let started = Instant::now();
        TcpStream::connect_timeout(&addr, Duration::from_millis(3000)).map_err(|_| "Сервер не отвечает".to_string())?;
        Ok(started.elapsed().as_millis().min(u32::MAX as u128) as u32)
    })
    .await
}

/// Keeps the tray in sync with the system-proxy connection shown in the UI.
#[tauri::command]
fn set_tray_state(app: AppHandle, state: State<'_, AppState>, connected: bool, label: Option<String>) {
    *state.proxy_label.lock() = if connected { Some(label.unwrap_or_default()) } else { None };
    refresh_tray(&app);
}

/// Stops everything, restores proxy settings, then exits.
#[tauri::command]
async fn quit_app(app: AppHandle) {
    blocking(move || {
        if shutdown(&app) {
            app.exit(0);
        }
    })
    .await
}

// ── lifecycle ─────────────────────────────────────────────────────────────

fn shutdown(app: &AppHandle) -> bool {
    let st = app.state::<AppState>();
    if st.shut_down.swap(true, Ordering::SeqCst) {
        return false;
    }
    st.network.quitting.store(true, Ordering::SeqCst);
    st.tester.cancel();
    let _operation = st.network.operation.lock();
    if let Some(catalog) = app.try_state::<Arc<catalog::Catalog>>() {
        if let Err(error) = tauri::async_runtime::block_on(catalog.shutdown(app)) {
            logs::warn("tgws", format!("Остановка ретранслятора: {error}"));
        }
    }
    if let Err(error) = st.network.stop_owned() {
        logs::warn("app", error);
    }
    if let Err(error) = restore_proxy(app, &mut st.network.proxy.lock()) {
        logs::error("proxy", format!("Ошибка восстановления при выходе: {error}"));
    }
    logs::info("app", "VELIORA App завершает работу");
    true
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
    refresh_tray(app);
}

fn toggle_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        if w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false) {
            let _ = w.hide();
            refresh_tray(app);
        } else {
            show_main(app);
        }
    }
}

fn state_word(s: &str) -> &'static str {
    match s {
        "running" => "включён",
        "starting" => "запускается",
        "stopping" => "останавливается",
        "error" => "ошибка",
        _ => "выключен",
    }
}

/// Updates tray labels, tooltip and icon from the current state.
pub(crate) fn refresh_tray(app: &AppHandle) {
    let st = app.state::<AppState>();
    let tg = app.try_state::<Arc<catalog::Catalog>>().map(|c| c.status()).unwrap_or_default();
    let zp = st.network.zapret.status();
    let proxy = st.proxy_label.lock().clone();
    if let Some(items) = st.tray.lock().as_ref() {
        let visible = app.get_webview_window("main").and_then(|w| w.is_visible().ok()).unwrap_or(false);
        let _ = items.show.set_text(if visible { "Скрыть окно" } else { "Открыть VELIORA App" });
        let busy = |s: &str| matches!(s, "starting" | "stopping");
        let _ = items.tgws.set_text(format!("Telegram — {}: {}", state_word(tg.state), if tg.state == "running" { "остановить" } else { "запустить" }));
        let _ = items.tgws.set_enabled(!busy(tg.state));
        let _ = items.zapret.set_text(format!("Zapret — {}: {}", state_word(zp.state), if zp.state == "running" { "остановить" } else { "запустить" }));
        let _ = items.zapret.set_enabled(!busy(zp.state) && !st.tester.is_running());
        let _ = items.proxy.set_text(if proxy.is_some() { "Системный прокси: отключить" } else { "Системный прокси: подключить" });
    }
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let mut tip = format!("{APP_NAME}\nTelegram: {}\nZapret: {}", state_word(tg.state), state_word(zp.state));
        if let Some(l) = &proxy {
            tip.push_str(&format!("\nПрокси: {}", if l.is_empty() { "подключён" } else { l }));
        }
        let _ = tray.set_tooltip(Some(tip));
        let on = tg.state == "running" || zp.state == "running" || proxy.is_some();
        let bytes: &[u8] = if on { include_bytes!("../icons/tray-icon@2x.png") } else { include_bytes!("../icons/tray-icon-off@2x.png") };
        if let Ok(img) = Image::from_bytes(bytes) {
            let _ = tray.set_icon(Some(img));
        }
    }
}

/// Drops the verbatim `\\?\` prefix Windows APIs sometimes return: child
/// programs (cygwin's winws) and path comparisons expect a plain path.
fn plain_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

fn spawn_toggle(app: &AppHandle, which: &'static str) {
    let app = app.clone();
    std::thread::spawn(move || {
        let st = app.state::<AppState>();
        let _maintenance = if which == "zapret" {
            let Some(guard) = st.network.operation.try_lock() else {
                logs::warn("zapret", "Дождитесь завершения текущей операции Zapret.");
                return;
            };
            if st.tester.is_running() || st.network.quitting.load(Ordering::SeqCst) { return; }
            Some(guard)
        } else { None };
        let cfg = st.cfg();
        let r = match which {
            "tgws" if st.network.tgws.alive() => {
                tgws::stop(&st.network.tgws);
                Ok(())
            }
            "tgws" => tgws::start(&st.network.tgws, &cfg.tgws, &tgws::binary(&st.resources())),
            _ if st.network.zapret.alive() => {
                zapret::stop(&st.network.zapret);
                Ok(())
            }
            _ if cfg.zapret.strategy.is_none() => {
                show_main(&app);
                let _ = app.emit("nav://go", "zapret");
                Err("Выберите стратегию Zapret".to_string())
            }
            _ => {
                st.zapret_recovery_used.store(false, Ordering::SeqCst);
                let result = start_zapret(&app);
                if result.is_err() {
                    show_main(&app);
                    let _ = app.emit("zapret://conflict-offer", ());
                }
                result
            },
        };
        if let Err(e) = r {
            logs::warn("app", format!("из трея: {e}"));
        }
    });
}

fn build_tray(app: &tauri::App, visible: bool) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Открыть VELIORA App", true, None::<&str>)?;
    let tg = MenuItem::with_id(app, "tgws", "Telegram — выключен: запустить", true, None::<&str>)?;
    let zp = MenuItem::with_id(app, "zapret", "Zapret — выключен: запустить", true, None::<&str>)?;
    let px = MenuItem::with_id(app, "proxy", "Системный прокси: подключить", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Выйти из VELIORA App", true, None::<&str>)?;
    let sep = || PredefinedMenuItem::separator(app);
    let menu = Menu::with_items(app, &[&show, &sep()?, &tg, &zp, &px, &sep()?, &quit])?;
    *app.state::<AppState>().tray.lock() = Some(TrayItems { show, tgws: tg, zapret: zp, proxy: px });

    let tray = TrayIconBuilder::with_id(TRAY_ID)
        .icon(Image::from_bytes(include_bytes!("../icons/tray-icon-off@2x.png"))?)
        .tooltip(APP_NAME)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => toggle_main(app),
            "tgws" => {
                let app=app.clone();
                tauri::async_runtime::spawn(async move {
                    let catalog=app.state::<Arc<catalog::Catalog>>();
                    let on=catalog.status().state!="running";
                    if let Err(e)=catalog.power(&app,on,0).await {
                        logs::warn("app",e);
                        show_main(&app);
                        let _=app.emit("nav://go","telegram");
                    }
                });
            }
            "zapret" => spawn_toggle(app, "zapret"),
            "proxy" => {
                let _ = app.emit("tray://toggle", ());
            }
            "quit" => {
                let app = app.clone();
                std::thread::spawn(move || {
                    if shutdown(&app) {
                        app.exit(0);
                    }
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    tray.set_visible(visible)?;
    Ok(())
}

fn autostart_components(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let st = app.state::<AppState>();
        let _maintenance = st.network.operation.lock();
        if st.network.quitting.load(Ordering::SeqCst) { return; }
        let res = st.resources();
        if win::is_admin() {
            if let Err(e) = zapret::prepare(&res) {
                logs::error("zapret", format!("подготовка файлов: {e}"));
            }
        }
        if !zapret_conflicts::scan(st.network.zapret.status().pid, false).is_empty() {
            logs::info("zapret", "Обнаружен другой сетевой процесс. Состояние будет перепроверено перед запуском Zapret.");
        }
        let cfg = st.cfg();
        if cfg.tgws.auto_start {
            logs::info("app", "автозапуск Telegram-прокси");
            let _ = tgws::start(&st.network.tgws, &cfg.tgws, &tgws::binary(&res));
        }
        if cfg.zapret.auto_start {
            if cfg.zapret.strategy.is_some() {
                logs::info("app", "автозапуск Zapret");
                let _ = start_zapret(&app);
            } else {
                logs::warn("app", "автозапуск Zapret пропущен: стратегия не выбрана");
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(pid) = args.iter().find_map(|a| a.strip_prefix("--wait-parent=")).and_then(|p| p.parse::<u32>().ok()) {
        win::wait_pid(pid, 15_000);
    }
    LAUNCHED_BY_AUTOSTART.store(args.iter().any(|a| a == "--autostart"), Ordering::Relaxed);

    // Zapret needs administrator rights: in release builds VELIORA asks for them
    // once at start. If the user declines, it keeps running without Zapret.
    if !cfg!(debug_assertions) && win::trusted_install() && !win::is_admin() && !args.iter().any(|a| a == "--no-elevate") {
        let mut pass: Vec<String> = args.iter().filter(|a| !a.starts_with("--wait-parent=")).cloned().collect();
        pass.push("--no-elevate".into());
        match win::relaunch_elevated(&pass) {
            Ok(()) => std::process::exit(0),
            Err(code) => {
                ELEVATION_DECLINED.store(true, Ordering::Relaxed);
                ELEVATION_ERROR.store(code, Ordering::Relaxed);
            }
        }
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(app_updater::AppUpdater::default())
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            app_info,
            app_elevate,
            app_restart,
            open_url,
            config_get,
            config_set,
            config_factory_reset,
            logs_history,
            logs_clear,
            logs_export,
            log_ui,
            catalog::telegram_power,
            catalog::telegram_power_status,
            catalog::telegram_show_link,
            catalog::catalog_view,
            catalog::catalog_action,
            catalog::catalog_history,
            core_status,
            tgws_start,
            tgws_stop,
            tgws_restart,
            tgws_link,
            tgws_regenerate_secret,
            zapret_start,
            zapret_conflict_scan,
            zapret_conflict_resolve,
            zapret_conflict_forget,
            zapret_stop,
            zapret_restart,
            zapret_overview,
            discord::discord_diagnostics,
            discord::discord_confirm_media,
            lists_info,
            list_read,
            list_write,
            list_import,
            list_export,
            list_restore_backup,
            lists_factory_reset,
            discord_clear_cache,
            tester_run,
            tester_cancel,
            tester_state,
            tester_reset,
            managed_sites_save,
            managed_site_domain,
            managed_site_add,
            managed_site_check,
            managed_target_diagnostics,
            updates_zapret_releases,
            updates_zapret_install,
            updates_check,
            app_updater::app_update_check,
            app_updater::app_update_install,
            app_updater::app_update_cancel,
            diag_run,
            diag_close_listener,
            diag_open,
            proxy_status,
            proxy_connect,
            proxy_disconnect,
            probe_latency,
            set_tray_state,
            quit_app
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            let st = app.state::<AppState>();
            let data = app.path().app_local_data_dir().unwrap_or_else(|_| std::env::temp_dir().join("VELIORA"));
            let _ = std::fs::create_dir_all(&data);
            logs::init(&handle, data.join("logs"));
            let store = config::Store::new(&data);
            let cfg = store.load();
            *st.config.lock() = cfg.clone();
            let _ = st.store.set(store);
            let _ = st.resources.set(plain_path(app.path().resource_dir().unwrap_or_default()));
            st.tester.init(&data);
            let _ = st.data_dir.set(data);
            st.network.tgws.attach(&handle);
            st.network.zapret.attach(&handle);
            logs::info(
                "app",
                format!("{APP_NAME} {} запущена{}", app.package_info().version, if win::is_admin() { " с правами администратора" } else { " без прав администратора" }),
            );
            if ELEVATION_DECLINED.load(Ordering::Relaxed) {
                logs::warn("app", "запрос прав администратора отклонён — Zapret недоступен, Telegram-прокси работает");
            }
            recover_after_crash(&handle);
            if let Some(data)=st.data_dir.get(){app.manage(catalog::Catalog::start(data, &st.resources()));}
            build_tray(app, cfg.app.tray)?;
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_skip_taskbar(cfg.app.tray && cfg.app.hide_taskbar);
                let hidden = cfg.app.tray && cfg.app.silent_start;
                if !hidden {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            autostart_components(&handle);
            refresh_tray(&handle);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let st = app.state::<AppState>();
                if st.network.quitting.load(Ordering::SeqCst) {
                    return;
                }
                let prefs = st.cfg().app;
                if prefs.tray && prefs.close_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                    refresh_tray(app);
                } else if prefs.tray {
                    api.prevent_close();
                    let _ = window.minimize();
                } else {
                    api.prevent_close();
                    let handle = app.clone();
                    std::thread::spawn(move || {
                        if shutdown(&handle) {
                            handle.exit(0);
                        }
                    });
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("failed to build VELIORA App")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { code: None, api, .. } = event {
                api.prevent_exit();
                let handle = app.clone();
                std::thread::spawn(move || {
                    if shutdown(&handle) {
                        handle.exit(0);
                    }
                });
            }
        });
}
