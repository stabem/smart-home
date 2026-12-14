//! Builds the device backend and exposes it to the renderer as the commands behind `window.api`
//! (see `src/renderer/tauri-api.ts`; the names there are the contract).

use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use smart_home_core::home::{AcOutcome, Climate, ClimateFactory, HomeController, Logger};
use smart_home_core::http::{Http, HttpsClient};
use smart_home_core::lg::LgClient;
use smart_home_core::model::{LightGroup, Room, SetupStatus};
use smart_home_core::store::{self, ImportOutcome, SetupStore};
use smart_home_core::tuya::cloud::SmartLifeCloud;
use smart_home_core::tuya::lan::LanClient;
use smart_home_core::tuya::service::{SystemScanner, TuyaService};
use smart_home_core::{applog, autostart, envfile};
use tauri::State;
use tauri_plugin_autostart::ManagerExt;

/// The backend, or why it could not start. The app runs either way; commands report the reason.
pub struct Backend(Result<HomeController, String>);

impl Backend {
    fn home(&self) -> Result<&HomeController, String> {
        self.0.as_ref().map_err(Clone::clone)
    }
}

fn build(dir: PathBuf, log: Logger) -> Result<(HomeController, TuyaService), String> {
    let roaming = store::roaming_dir().ok_or("Pasta de dados do Windows não encontrada")?;
    let setup = SetupStore::new(&dir, store::platform_protector());
    // First run only: take over the setup of the Electron build. Its files are left as they are.
    let outcome = store::import_once(&setup, &store::electron_dirs(&roaming, store::local_dir().as_deref()));
    log(&outcome.describe());
    if outcome == ImportOutcome::AlreadyConfigured {
        log(match setup.load() {
            Ok(Some(_)) => "setup: loaded",
            Ok(None) => "setup: none",
            Err(_) => "setup: unreadable",
        });
    }

    let executable_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(PathBuf::from));
    let folders: Vec<&std::path::Path> = executable_dir
        .iter()
        .map(PathBuf::as_path)
        .chain(std::iter::once(dir.as_path()))
        .collect();
    let environment = envfile::load(&folders);

    let cloud = SmartLifeCloud::new(Box::new(HttpsClient::new()?));
    let scanner = Arc::new(SystemScanner { log: log.clone() });
    let lights = TuyaService::new(
        Arc::new(cloud.clone()),
        Arc::new(LanClient::default()),
        scanner,
        log.clone(),
    );

    let lg_http: Arc<dyn Http> = Arc::new(HttpsClient::new()?);
    let lg_log = log.clone();
    let climate: ClimateFactory = Box::new(move |token, country| {
        let client = LgClient::new(token, country, lg_http.clone(), lg_log.clone()).ok()?;
        Some(Arc::new(client) as Arc<dyn Climate>)
    });

    let inventory_dir = dir.clone();
    let inventory = Box::new(move |text: String| {
        // Support file only: failing to write it is not an error.
        let _ = std::fs::write(inventory_dir.join("inventario.md"), text);
    });
    let home = HomeController::new(
        Arc::new(setup),
        Arc::new(cloud.clone()),
        Arc::new(lights.clone()),
        climate,
        environment,
        log,
        inventory,
    )?;

    let on_addresses = home.clone();
    lights.on_addresses_changed(move |homes| on_addresses.addresses_changed(homes));
    let on_session = home.clone();
    cloud.on_session_changed(move || on_session.session_changed());
    Ok((home, lights))
}

/// Starts the backend. Never fails: a backend that cannot start is kept as its error text.
pub fn start() -> Backend {
    let Some(dir) = store::roaming_dir().map(|roaming| store::data_dir(&roaming)) else {
        return Backend(Err("Pasta de dados do Windows não encontrada".into()));
    };
    let log_dir = dir.clone();
    let log: Logger = Arc::new(move |line| applog::append(&log_dir, line));
    match build(dir, log.clone()) {
        Ok((home, lights)) => {
            let ready = home.clone();
            tauri::async_runtime::spawn(async move {
                // Connect at start-up, so the popup opens with the house already there.
                ready.ready().await;
                lights.start_background();
            });
            Backend(Ok(home))
        }
        Err(error) => {
            log(&format!("backend: not started ({error})"));
            Backend(Err(error))
        }
    }
}

#[derive(Serialize)]
pub struct GroupSetup {
    rooms: Vec<Room>,
    groups: Vec<LightGroup>,
}

#[tauri::command]
pub async fn get_rooms(backend: State<'_, Backend>) -> Result<Vec<Room>, String> {
    backend.home()?.rooms().await
}

#[tauri::command]
pub async fn send_command(backend: State<'_, Backend>, command: Value) -> Result<Option<AcOutcome>, String> {
    backend.home()?.command(&command).await
}

#[tauri::command]
pub async fn get_setup_status(backend: State<'_, Backend>) -> Result<SetupStatus, String> {
    Ok(backend.home()?.status())
}

#[tauri::command]
pub async fn begin_smart_life_login(backend: State<'_, Backend>, user_code: Option<String>) -> Result<String, String> {
    backend.home()?.begin_login(user_code.as_deref()).await
}

#[tauri::command]
pub async fn reconnect_smart_life(backend: State<'_, Backend>) -> Result<(), String> {
    backend.home()?.reconnect_smart_life().await
}

#[tauri::command]
pub async fn discover_devices(backend: State<'_, Backend>) -> Result<Vec<Room>, String> {
    backend.home()?.discover().await
}

#[tauri::command]
pub async fn save_setup(
    backend: State<'_, Backend>,
    ac_room_ids: Option<Value>,
    groups: Option<Value>,
) -> Result<(), String> {
    let assignments = ac_room_ids.unwrap_or_else(|| Value::Object(Default::default()));
    backend.home()?.save(&assignments, groups.as_ref())
}

#[tauri::command]
pub async fn set_sync_guard(backend: State<'_, Backend>, enabled: bool) -> Result<(), String> {
    backend.home()?.set_sync_guard(enabled)
}

#[tauri::command]
pub async fn get_group_setup(backend: State<'_, Backend>) -> Result<GroupSetup, String> {
    let (rooms, groups) = backend.home()?.group_setup()?;
    Ok(GroupSetup { rooms, groups })
}

#[tauri::command]
pub async fn save_light_groups(backend: State<'_, Backend>, groups: Value) -> Result<(), String> {
    backend.home()?.save_light_groups(&groups)
}

#[tauri::command]
pub async fn save_home_edits(
    backend: State<'_, Backend>,
    assignments: Value,
    names: Value,
    groups: Value,
) -> Result<(), String> {
    backend.home()?.save_home_edits(&assignments, &names, &groups)
}

/// "Iniciar com o Windows": whether this app is registered to start at login.
#[tauri::command]
pub async fn get_launch_at_login(app: tauri::AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|error| error.to_string())
}

/// Registers or removes this executable. Only an installed copy registers itself, so Windows
/// never ends up starting a development build or a bare runtime.
#[tauri::command]
pub async fn set_launch_at_login(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let launcher = app.autolaunch();
    if !enabled {
        return launcher.disable().map_err(|error| error.to_string());
    }
    let executable = std::env::current_exe().map_err(|_| autostart::NOT_INSTALLED.to_string())?;
    if !autostart::is_installed_location(&executable) {
        return Err(autostart::NOT_INSTALLED.into());
    }
    launcher.enable().map_err(|error| error.to_string())
}

/// At start-up: when the switch is on, point the registration at this executable again, so it
/// follows a reinstall to another folder. A development build leaves the registration alone.
pub fn refresh_launch_at_login(app: &tauri::AppHandle) {
    let launcher = app.autolaunch();
    let installed = std::env::current_exe().is_ok_and(|executable| autostart::is_installed_location(&executable));
    if installed && launcher.is_enabled().unwrap_or(false) {
        let _ = launcher.enable();
    }
}
