// No console window in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Mutex;
use std::time::{Duration, Instant};

use smart_home_core::placement::{popup_position, Rect};
use smart_home_core::store::{self, SetupStore};
use smart_home_core::{applog, store::ImportOutcome};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::window::{Effect, EffectsBuilder};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

const POPUP: &str = "popup";
const POPUP_WIDTH: f64 = 420.0;
const POPUP_HEIGHT: f64 = 640.0;
/// A click on the tray icon first takes focus away from the popup, which hides it. Without this
/// window the same click would then open it again.
const REOPEN_GUARD: Duration = Duration::from_millis(250);

#[derive(Default)]
struct PopupState {
    /// Last known tray icon rectangle, in physical pixels.
    tray: Mutex<Option<Rect>>,
    hidden_by_blur_at: Mutex<Option<Instant>>,
}

/// Screenshot runs keep the popup open when it loses focus.
fn capture_mode() -> bool {
    std::env::var("SMART_HOME_CAPTURE_WINDOW").as_deref() == Ok("1")
}

/// The 16 × 16 amber bulb of the Electron build, drawn at twice the size for sharp scaling.
fn tray_icon() -> Image<'static> {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (cx, cy) = (x / 2, y / 2);
            let lit = ((3..=10).contains(&cy) && (5..=10).contains(&cx))
                || ((11..=13).contains(&cy) && (6..=9).contains(&cx));
            if lit {
                let offset = ((y * SIZE + x) * 4) as usize;
                rgba[offset..offset + 4].copy_from_slice(&[240, 193, 87, 255]);
            }
        }
    }
    Image::new_owned(rgba, SIZE, SIZE)
}

fn place_popup(app: &AppHandle, popup: &WebviewWindow) {
    let Some(tray) = *app.state::<PopupState>().tray.lock().unwrap() else {
        return;
    };
    let Ok(size) = popup.outer_size() else { return };
    let Ok(monitors) = popup.available_monitors() else {
        return;
    };
    let center = (tray.x + tray.width / 2, tray.y + tray.height / 2);
    let area = |monitor: &tauri::Monitor| {
        let work = monitor.work_area();
        Rect {
            x: work.position.x,
            y: work.position.y,
            width: work.size.width as i32,
            height: work.size.height as i32,
        }
    };
    let bounds = |monitor: &tauri::Monitor| Rect {
        x: monitor.position().x,
        y: monitor.position().y,
        width: monitor.size().width as i32,
        height: monitor.size().height as i32,
    };
    let Some(monitor) = monitors
        .iter()
        .find(|monitor| bounds(monitor).contains(center.0, center.1))
        .or(monitors.first())
    else {
        return;
    };
    let (x, y) = popup_position(tray, area(monitor), size.width as i32, size.height as i32);
    let _ = popup.set_position(tauri::PhysicalPosition::new(x, y));
}

fn show_popup(app: &AppHandle) {
    let Some(popup) = app.get_webview_window(POPUP) else {
        return;
    };
    place_popup(app, &popup);
    let _ = popup.show();
    let _ = popup.set_focus();
}

fn toggle_popup(app: &AppHandle) {
    let Some(popup) = app.get_webview_window(POPUP) else {
        return;
    };
    if popup.is_visible().unwrap_or(false) {
        let _ = popup.hide();
        return;
    }
    let state = app.state::<PopupState>();
    let just_hidden = state
        .hidden_by_blur_at
        .lock()
        .unwrap()
        .is_some_and(|at| at.elapsed() < REOPEN_GUARD);
    if !just_hidden {
        show_popup(app);
    }
}

fn build_popup(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    // Fixture data until the device backend lands (issue #69 is the shell only).
    let popup = WebviewWindowBuilder::new(app, POPUP, WebviewUrl::App("index.html?fixture=house".into()))
        .title("Casa")
        .inner_size(POPUP_WIDTH, POPUP_HEIGHT)
        .decorations(false)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .transparent(true)
        .shadow(true)
        .effects(EffectsBuilder::new().effect(Effect::Acrylic).build())
        .visible(false)
        .build()?;

    let handle = app.clone();
    popup.on_window_event(move |event| match event {
        WindowEvent::Focused(false) if !capture_mode() => {
            if let Some(popup) = handle.get_webview_window(POPUP) {
                if popup.is_visible().unwrap_or(false) {
                    let _ = popup.hide();
                    *handle.state::<PopupState>().hidden_by_blur_at.lock().unwrap() = Some(Instant::now());
                }
            }
        }
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            if let Some(popup) = handle.get_webview_window(POPUP) {
                let _ = popup.hide();
            }
        }
        _ => {}
    });
    Ok(popup)
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Abrir Casa", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Sair", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &PredefinedMenuItem::separator(app)?, &quit])?;

    TrayIconBuilder::with_id("casa")
        .icon(tray_icon())
        .tooltip("Casa")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_popup(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            let app = tray.app_handle();
            let rect = match &event {
                TrayIconEvent::Click { rect, .. }
                | TrayIconEvent::Enter { rect, .. }
                | TrayIconEvent::Move { rect, .. } => Some(*rect),
                _ => None,
            };
            if let Some(rect) = rect {
                // The tray reports physical pixels on Windows; a scale of 1 keeps them as they are.
                let position = rect.position.to_physical::<i32>(1.0);
                let size = rect.size.to_physical::<u32>(1.0);
                *app.state::<PopupState>().tray.lock().unwrap() = Some(Rect {
                    x: position.x,
                    y: position.y,
                    width: size.width as i32,
                    height: size.height as i32,
                });
            }
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_popup(app);
            }
        })
        .build(app)?;
    Ok(())
}

/// Opens the store in its one fixed folder and, on the first run, takes over the Electron setup.
/// Whatever happens here, the app starts: the worst case is the first-setup screen.
fn open_store() -> Option<SetupStore> {
    let roaming = store::roaming_dir()?;
    let dir = store::data_dir(&roaming);
    let setup = SetupStore::new(&dir, store::platform_protector());
    let outcome = store::import_once(&setup, &store::electron_dirs(&roaming, store::local_dir().as_deref()));
    applog::append(&dir, &outcome.describe());
    if outcome == ImportOutcome::AlreadyConfigured {
        let line = match setup.load() {
            Ok(Some(_)) => "setup: loaded".to_string(),
            Ok(None) => "setup: none".to_string(),
            Err(error) => format!("setup: unreadable ({error})"),
        };
        applog::append(&dir, &line);
    }
    Some(setup)
}

fn main() {
    // Held for the device backend that the next parts of the migration add.
    let _store = open_store();
    tauri::Builder::default()
        .manage(PopupState::default())
        .setup(|app| {
            let handle = app.handle().clone();
            build_popup(&handle)?;
            build_tray(&handle)?;
            if capture_mode() {
                show_popup(&handle);
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to start Smart Home Tray")
        .run(|_app, event| {
            // The tray keeps the app alive when no window is open.
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        });
}
