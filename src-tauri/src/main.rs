// Lobby Desktop â€” a thin native shell around the Lobby web app.
//
// The main window is created in `setup` (not declaratively in tauri.conf.json)
// so we can attach an `on_navigation` handler. Third-party sign-in (Google,
// Discord, Twitch, Steam, Epic) cannot run inside an embedded webview â€”
// providers detect it and refuse to render (blank window). So OAuth runs in
// the user's DEFAULT BROWSER: we cancel the in-app navigation, reopen the URL
// externally with `platform=mobile` (the API then finishes on the same
// `lobby://auth/callback` deep link the mobile app uses), and Windows routes
// that link back to us â€” single-instance forwards it from the second process,
// and the handler drops the token into the main webview's callback page.
//
// Two OS-integration preferences live in the web app's Settings screen and
// drive the shell over IPC:
//   â€¢ "Launch at startup"   â†’ tauri-plugin-autostart registers this exe (with a
//     `--minimized` flag) in the Windows startup list.
//   â€¢ "Run in the background" â†’ closing the window hides it to the system tray
//     instead of quitting. The choice is persisted so both the close handler
//     and a startup launch honour it.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};

mod frame;
mod replay;

use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Listener, Manager, PhysicalSize, Url, WebviewUrl, WebviewWindowBuilder, Window,
    WindowEvent,
};
use tauri_plugin_autostart::{ManagerExt, MacosLauncher};
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
use tauri_plugin_store::StoreExt;
use tauri_plugin_updater::UpdaterExt;
use sysinfo::{ProcessesToUpdate, System};

const WEB_URL: &str = "https://joinlobby.gg/?shell=desktop";
const WEB_HOST: &str = "joinlobby.gg";
const MAIN_UA: &str = concat!(
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36 LobbyDesktop/",
    env!("CARGO_PKG_VERSION")
);

// The window is a 16:9 frame. Both numbers exist so "restore" has something
// exact to go back to, and so the aspect lock has one place to be wrong.
const DEFAULT_W: f64 = 1536.0;
const DEFAULT_H: f64 = 864.0;

const STORE_FILE: &str = "settings.json";
const RIB_KEY: &str = "runInBackground";
const AUTOSTART_INIT_KEY: &str = "autostartInitialized";
// Manual download page â€” the fallback when a self-update fails (and what
// pre-0.4 builds open). The updater proper reads the signed latest.json
// attached to the newest release; see plugins.updater in tauri.conf.json.
const RELEASES_LATEST_URL: &str = "https://github.com/isthiskev/lobby-desktop/releases/latest";
// The app lives in the tray for weeks, so a launch-only update check would
// never fire again: re-scan hourly. "Later" holds a version for a day before
// it may be offered again â€” a newer version always asks straight away.
const UPDATE_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);
const UPDATE_SNOOZE_SECS: u64 = 24 * 3600;
// The Lobby API â€” used to pull the weekly-refreshed game-detection database.
const API_URL: &str = "https://admin-production-6de6.up.railway.app";

/// Live shell preferences, shared between the IPC commands and the window
/// close handler.
#[derive(Default)]
struct Settings {
    run_in_background: AtomicBool,
}

fn main() {
    tauri::Builder::default()
        // Single instance MUST be registered first. A lobby:// deep link (the
        // OAuth return) launches a second process on Windows; this forwards
        // its argv to the running app â€” the "deep-link" cargo feature then
        // delivers the URL to on_open_url â€” and we just refocus the window.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_main(app);
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        // On Windows the MacosLauncher is ignored; `--minimized` is appended to
        // the registered startup command so an autostart launch can boot to the
        // tray (see `start_hidden` below).
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .on_window_event(|window, event| {
            // Only the main window closes to the tray.
            if window.label() != "main" {
                return;
            }
            if let WindowEvent::CloseRequested { api, .. } = event {
                if background_enabled(window) {
                    // Keep the process alive in the tray instead of exiting.
                    api.prevent_close();
                    let _ = window.hide();
                }
                // Otherwise let the close proceed â€” with no other window left,
                // the app exits normally.
            }
            // LOCK THE SHAPE, NOT THE SIZE.
            //
            // The user drags a corner freely; we correct the height back to 16:9
            // as it happens, so the window can be any size and only ever one
            // proportion.
            //
            // The tolerance is what keeps this from looping: setting the size
            // emits another Resized, and without a dead band the two would chase
            // each other forever. One pixel of slack costs nothing visually and
            // makes the correction settle in a single step.
            if let WindowEvent::Resized(size) = event {
                if size.width == 0 || size.height == 0 {
                    return; // minimised â€” leave it alone
                }
                let want_h = (size.width as f64 * 9.0 / 16.0).round() as u32;
                if want_h.abs_diff(size.height) > 1 {
                    let _ = window.set_size(PhysicalSize::new(size.width, want_h));
                }
            }
        })
        .setup(|app| {
            // "Run in the background" defaults ON â€” the flag is only false if the
            // user explicitly turned it off (persisted).
            let run_in_background = app
                .store(STORE_FILE)
                .ok()
                .and_then(|s| s.get(RIB_KEY))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            app.manage(Settings {
                run_in_background: AtomicBool::new(run_in_background),
            });

            // "Launch at startup" also defaults ON: enable it once on first run
            // (tracked by a store flag) so we never re-enable it if the user
            // later turns it off. The startup entry passes `--minimized`, so a
            // boot launch with run-in-background on starts straight to the tray
            // with no window (see `start_hidden` below).
            if let Ok(store) = app.store(STORE_FILE) {
                let initialized = store
                    .get(AUTOSTART_INIT_KEY)
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !initialized {
                    let _ = app.autolaunch().enable();
                    store.set(AUTOSTART_INIT_KEY, true);
                    let _ = store.save();
                }
            }

            build_tray(app.handle())?;
            spawn_update_check(app.handle());
            // Fortnite replay auto-upload â€” the standalone "Lobby Replay" app
            // folded in, so a competitor installs one thing and their match
            // scores itself the moment the recording stops growing.
            replay::start(app.handle().clone());

            // The web app runs from a REMOTE origin, which Tauri's ACL only lets
            // call plugin/core commands (window controls, autostart) â€” never our
            // own custom commands â€” AND backendâ†’frontend event delivery to a
            // remote webview isn't reliable. So every webâ†”shell channel is a
            // frontendâ†’backend EVENT (a plain command invocation, which works):
            //   â€¢ "set-run-in-background" (payload = bool) updates the live flag +
            //     persists it for the close handler / next boot.
            //   â€¢ "set-auth-token" (payload = JWT, "" when signed out) lets the
            //     shell report game activity to the API itself (scan thread below)
            //     rather than emitting the game list back to the web page.
            let rib_handle = app.handle().clone();
            app.listen("set-run-in-background", move |event| {
                let enabled = event.payload().trim() == "true";
                if let Some(settings) = rib_handle.try_state::<Settings>() {
                    settings.run_in_background.store(enabled, Ordering::Relaxed);
                }
                if let Ok(store) = rib_handle.store(STORE_FILE) {
                    store.set(RIB_KEY, enabled);
                    let _ = store.save();
                }
            });

            // "fit-to-screen" â€” our stand-in for maximize.
            //
            // A real maximize takes the SHAPE of the display, which is the one
            // thing this window must not do. This grows it to the largest 16:9
            // that fits the monitor's work area (so the taskbar still shows) and
            // recentres; if it is already that size, it goes back to the default.
            // Toggling, like the button it replaces.
            //
            // An event rather than a command because the web app is a REMOTE
            // origin â€” see the note above; custom commands are not callable from
            // it, plugin/core ones are.
            let fit_handle = app.handle().clone();
            app.listen("fit-to-screen", move |_| {
                let Some(win) = fit_handle.get_webview_window("main") else { return };
                let Ok(Some(monitor)) = win.current_monitor() else { return };
                let scale = monitor.scale_factor();
                let area = monitor.size();
                // Leave a margin so the window never sits under the taskbar or
                // hard against the screen edges.
                let max_w = (area.width as f64 * 0.94) as u32;
                let max_h = (area.height as f64 * 0.90) as u32;
                // Largest 16:9 inside that box â€” width-led, height-capped.
                let mut w = max_w;
                let mut h = (w as f64 * 9.0 / 16.0).round() as u32;
                if h > max_h {
                    h = max_h;
                    w = (h as f64 * 16.0 / 9.0).round() as u32;
                }

                let current = win.inner_size().unwrap_or(PhysicalSize::new(0, 0));
                let already_fitted = current.width.abs_diff(w) <= 2;
                let (target_w, target_h) = if already_fitted {
                    (
                        (DEFAULT_W * scale).round() as u32,
                        (DEFAULT_H * scale).round() as u32,
                    )
                } else {
                    (w, h)
                };
                let _ = win.set_size(PhysicalSize::new(target_w, target_h));
                let _ = win.center();
            });

            // "desktop-notify" â€” the web app saw a new notice worth interrupting
            // for (lobby code, organizer message, check-in open, match ready)
            // while the window is hidden or unfocused, and asks for an OS toast.
            // Payload: {"title","body","href"}. Clicking the toast brings the
            // window back on that page. The web app decides WHAT to notify (it
            // owns the copy and the links, and already polls the feed); the
            // shell only owns the toast, because only it can react to a click.
            let notify_handle = app.handle().clone();
            app.listen("desktop-notify", move |event| {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(event.payload()) else {
                    return;
                };
                let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                let title = field("title");
                if title.is_empty() {
                    return;
                }
                let href = safe_href(&field("href"));
                #[cfg(debug_assertions)]
                eprintln!("[notify] {title} -> {href:?}");
                show_toast(&notify_handle, &title, &field("body"), href);
            });

            // Debug builds only: LOBBY_TEST_NOTIFY=1 hides the window to the
            // tray, then has the PAGE emit a desktop-notify â€” the whole path a
            // real notice takes (remote-origin emit â†’ listener â†’ toast â†’ click).
            #[cfg(debug_assertions)]
            if std::env::var("LOBBY_TEST_NOTIFY").is_ok() {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(15));
                    if let Some(w) = h.get_webview_window("main") {
                        let _ = w.hide();
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        let _ = w.eval(r#"window.__TAURI__.event.emit("desktop-notify", {title: "Lobby code", body: "TEST-1234 Â· Game 2 Â· Shell test", href: "/tournaments?status=live#top"})"#);
                    }
                });
            }

            // The answer to frame.rs's probe: the page is there, not an error page.
            app.listen("page-loaded", |_| frame::page_loaded());

            // The web app sends this on every page load, signed in or not, from
            // the same component that draws the title bar. So it doubles as the
            // sign that the window has its controls (see frame.rs).
            let bar_handle = app.handle().clone();
            app.listen("set-auth-token", move |event| {
                frame::web_bar_ready(&bar_handle);
                // Payload is JSON-encoded (a quoted string); "" â‡’ signed out.
                let token = serde_json::from_str::<String>(event.payload())
                    .ok()
                    .filter(|s| !s.is_empty());
                if let Ok(mut w) = auth_token().write() {
                    *w = token;
                }
            });

            // Detect running games and report them straight to the API, using the
            // token the web app relays above. The shell owns the whole loop â€”
            // scan â†’ dedupe per UTC day â†’ POST â€” because we can't reliably hand the
            // game list to the remote web page for it to post instead.
            let scan_handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(15));
                loop {
                    report_active_games(&scan_handle);
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
            });

            // Refresh the game-detection database from the API on launch (after a
            // short settle) and then weekly, so new games are detected without a
            // reinstall. Falls back to the bundled baseline until the first fetch.
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(25));
                loop {
                    refresh_games_db();
                    std::thread::sleep(std::time::Duration::from_secs(7 * 24 * 3600));
                }
            });

            // When Windows starts us via the autostart entry (which passes
            // `--minimized`) and background mode is on, boot straight to the
            // tray with no visible window.
            let start_hidden =
                run_in_background && std::env::args().any(|a| a == "--minimized");

            let nav_handle = app.handle().clone();
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(Url::parse(WEB_URL)?))
                // The title bar carries the VERSION. This window is frameless
                // and draws its own bar, so the title is the only place the
                // build is visible â€” and it is the first thing worth knowing
                // when someone reports a bug or is unsure whether an update
                // landed. CARGO_PKG_VERSION is baked at compile time from
                // Cargo.toml, so it cannot drift from the binary the way a
                // hardcoded string would.
                .title(format!("Lobby {}", env!("CARGO_PKG_VERSION")))
                .inner_size(DEFAULT_W, DEFAULT_H)
                // Resizable, but only in SIZE â€” never in shape. The window is a
                // 16:9 frame and the app is laid out for it, so a user dragging
                // a corner changes how big it is, not what proportion it has.
                // Enforced in the Resized handler below.
                .resizable(true)
                .min_inner_size(1024.0, 576.0)
                // Our own "maximize" is `fit_to_screen` â€” the largest 16:9 that
                // fits the monitor. A real maximize would take the shape of the
                // display, which is the one thing this window must not do.
                .maximizable(false)
                .decorations(false)
                .center()
                .visible(!start_hidden)
                .user_agent(MAIN_UA)
                .on_navigation(move |url| {
                    // OAuth start hops off our origin to the API/provider â€”
                    // providers refuse to render sign-in inside an embedded
                    // webview, so run the flow in the default browser instead.
                    // `platform=mobile` makes the API finish on the lobby://
                    // deep link (the mobile app's return path), which Windows
                    // routes back to this app (see handle_deep_link).
                    if url.path().contains("/auth/oauth/") {
                        let mut browser = url.clone();
                        let query = match browser.query() {
                            Some(q) if !q.is_empty() => format!("{q}&platform=mobile"),
                            _ => "platform=mobile".to_string(),
                        };
                        browser.set_query(Some(&query));
                        let _ = open::that(browser.as_str());
                        return false;
                    }
                    frame::navigating(&nav_handle, url);
                    // Any real navigation IS a fresh load â€” including the user
                    // pressing the title bar's reload â€” so the staleness clock
                    // restarts here rather than only when show_main resets it.
                    if let Ok(mut t) = last_load().write() {
                        *t = std::time::Instant::now();
                    }
                    true
                })
                .build()?;

            // OAuth return path. The lobby:// scheme is registered with Windows
            // by the installer (deep-link plugin config); register again at
            // runtime so portable/dev runs work too. While the app runs, links
            // arrive via on_open_url (forwarded by single-instance); on a cold
            // start the launching URL sits in our own argv (get_current).
            let _ = app.deep_link().register_all();
            let dl_handle = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    handle_deep_link(&dl_handle, &url);
                }
            });
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for url in urls {
                    handle_deep_link(app.handle(), &url);
                }
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Lobby");
}

/// Read the current "run in the background" flag from managed state.
fn background_enabled(window: &Window) -> bool {
    window
        .try_state::<Settings>()
        .map(|s| s.run_in_background.load(Ordering::Relaxed))
        .unwrap_or(false)
}

/// Build the system-tray icon. Left-click restores the window; the menu offers
/// an explicit Show / Quit. Quit is the only way to fully exit while background
/// mode keeps the app alive after the window is closed.
fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Show Lobby", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Lobby", true, None::<&str>)?;
    // Replay auto-upload runs with no UI of its own, so the tray is where it
    // reports: a disabled status line, and a manual send for a match played
    // before the app was open (or a retry after a failure).
    let replay_status = MenuItem::with_id(
        app,
        "replay_status",
        "Replay upload: watching",
        false,
        None::<&str>,
    )?;
    let replay_now = MenuItem::with_id(
        app,
        "replay_now",
        "Upload latest replay",
        true,
        None::<&str>,
    )?;
    let menu = Menu::with_items(
        app,
        &[
            &replay_status,
            &replay_now,
            &PredefinedMenuItem::separator(app)?,
            &show,
            &quit,
        ],
    )?;
    replay::set_status_item(replay_status);

    let mut builder = TrayIconBuilder::new()
        .tooltip("Lobby")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main(app),
            "quit" => app.exit(0),
            "replay_now" => replay::upload_latest(app.clone()),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    Ok(())
}

/// Reveal and focus the main window (from the tray).
/// How long a hidden window may sit before the page it holds is assumed stale.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// When the webview last loaded the site.
fn last_load() -> &'static RwLock<std::time::Instant> {
    static LAST_LOAD: OnceLock<RwLock<std::time::Instant>> = OnceLock::new();
    LAST_LOAD.get_or_init(|| RwLock::new(std::time::Instant::now()))
}

/// Show the window â€” and refresh it if it has been sitting.
///
/// "Run in the background" is ON by default, so closing HIDES to the tray rather
/// than quitting, and reopening shows the same webview with the same page still
/// in it. Nothing ever re-navigates. The practical effect is that every user is
/// pinned to whichever build of the site was live the first time they launched,
/// forever â€” a fix can ship, be verified live, and still be invisible in the app
/// for weeks. That cost real time to diagnose, because the app and a browser
/// disagree while both look correct.
///
/// So a window that has been away longer than STALE_AFTER reloads on its way
/// back. Only on SHOW, which is a moment the user was elsewhere anyway â€” never
/// under someone mid-task â€” and only after long enough that they are not going
/// to lose anything they were in the middle of.
fn show_main(app: &tauri::AppHandle) {
    show_main_at(app, None);
}

/// show_main, then open `href` (a same-origin path) â€” the notification click.
/// A navigation is a fresh load anyway, so it replaces the staleness reload.
fn show_main_at(app: &tauri::AppHandle, href: Option<&str>) {
    if let Some(win) = app.get_webview_window("main") {
        let stale = last_load()
            .read()
            .map(|t| t.elapsed() > STALE_AFTER)
            .unwrap_or(false);
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        if UPDATE_WAITING.load(Ordering::Relaxed) {
            let app = app.clone();
            std::thread::spawn(move || check_and_offer_update(&app));
        }
        if let Some(href) = href {
            #[cfg(debug_assertions)]
            eprintln!("[notify] open {href}");
            // JSON-encoded, so the path lands in the page as a string literal.
            if let Ok(lit) = serde_json::to_string(href) {
                let _ = win.eval(&format!("location.assign({lit})"));
            }
            if let Ok(mut t) = last_load().write() {
                *t = std::time::Instant::now();
            }
        } else if stale {
            // location.reload() rather than a navigation: it keeps whatever page
            // they were on instead of dropping them back at the home screen.
            let _ = win.eval("location.reload()");
            if let Ok(mut t) = last_load().write() {
                *t = std::time::Instant::now();
            }
        }
    }
}

/// Only a same-origin path survives: "/tournaments/x?game=2#br-panel" yes,
/// "//evil.com", "javascript:â€¦" or anything absolute no. The page is ours, but
/// the click lands in a webview with shell powers, so the shell checks too.
fn safe_href(href: &str) -> Option<String> {
    let ok = href.starts_with('/')
        && !href.starts_with("//")
        && !href.contains('\\')
        && !href.chars().any(|c| c.is_control())
        && href.len() <= 512;
    ok.then(|| href.to_string())
}

/// Raise a Windows toast; clicking it brings the window back, on `href`.
///
/// The click is a PROTOCOL activation of lobby://open?path=â€¦ rather than an
/// in-process callback: a banner that has timed out into the notification
/// centre no longer reaches the process that raised it, and a protocol link
/// works from both, and even after the app was restarted â€” it arrives through
/// single-instance + deep-link like the OAuth return (handle_deep_link).
///
/// The installed app shows toasts under its own AppUserModelID (the NSIS
/// installer stamps gg.lobby.desktop on the Start-menu shortcut); a dev or
/// target/ build has no such shortcut, so Windows would drop them silently â€”
/// those borrow PowerShell's ID, the same split tauri-plugin-notification makes.
#[cfg(windows)]
fn show_toast(app: &tauri::AppHandle, title: &str, body: &str, href: Option<String>) {
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

    const POWERSHELL_APP_ID: &str =
        "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe";
    let dev_build = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_string_lossy().to_lowercase()))
        .map(|d| d.ends_with("target\\debug") || d.ends_with("target\\release"))
        .unwrap_or(true);
    let app_id = if dev_build {
        POWERSHELL_APP_ID.to_string()
    } else {
        app.config().identifier.clone()
    };

    let launch = format!(
        "lobby://open?path={}",
        href.as_deref()
            .unwrap_or("/")
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    );
    let xml = format!(
        r#"<toast activationType="protocol" launch="{}"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
        xml_escape(&launch),
        xml_escape(title),
        xml_escape(body),
    );
    let shown = (|| -> windows::core::Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(&app_id))?.Show(&toast)
    })();
    match shown {
        Err(e) => eprintln!("toast failed: {e}"),
        Ok(()) => {
            #[cfg(debug_assertions)]
            eprintln!("[notify] toast shown as {app_id} -> {launch}");
        }
    }
}

#[cfg(windows)]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(not(windows))]
fn show_toast(app: &tauri::AppHandle, title: &str, body: &str, _href: Option<String>) {
    use tauri_plugin_notification::NotificationExt;
    let _ = app.notification().builder().title(title).body(body).show();
}

/// Check for a newer release on launch and then hourly, and offer to install
/// it in place. The updater pulls the signed `latest.json` manifest off the
/// newest GitHub release, downloads the installer, verifies it against the
/// pubkey baked into tauri.conf.json, runs it (passive UI), and the app comes
/// back on the new version â€” no browser trip. Runs off the UI thread.
fn spawn_update_check(app: &tauri::AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        // Let the window finish opening before we might interrupt with a dialog.
        std::thread::sleep(std::time::Duration::from_secs(3));
        loop {
            check_and_offer_update(&app);
            std::thread::sleep(UPDATE_CHECK_EVERY);
        }
    });
}

/// An update found while the window was hidden: offered when it next opens.
static UPDATE_WAITING: AtomicBool = AtomicBool::new(false);

/// One scan â†’ ask â†’ install cycle. Quietly does nothing when offline, up to
/// date, or inside a "Later" snooze. Hidden in the tray it raises a notification
/// instead: an update dialog popping over an empty desktop (boot-to-tray
/// launches) would read as malware.
fn check_and_offer_update(app: &tauri::AppHandle) {
    let Ok(updater) = app.updater() else { return };
    let update = match tauri::async_runtime::block_on(updater.check()) {
        Ok(Some(update)) => update,
        _ => return, // up to date, offline, or a bad manifest â€” try again later
    };
    let version = update.version.clone();
    if !window_visible(app) {
        // The app can sit in the tray for weeks, so say something. Once a day
        // per version; the click opens the window, and the offer follows
        // (show_main_at).
        if !recently_dismissed(app, &version) {
            UPDATE_WAITING.store(true, Ordering::Relaxed);
            set_dismissed_update(app, &version);
            show_toast(
                app,
                &format!("Lobby {version} is available"),
                "Click to open Lobby and install the update.",
                None,
            );
        }
        return;
    }
    // Found while hidden, the snooze is the notification's own, not a "Later".
    if !UPDATE_WAITING.swap(false, Ordering::Relaxed) && recently_dismissed(app, &version) {
        return;
    }

    let current = app.package_info().version.clone();
    let confirmed = app
        .dialog()
        .message(format!(
            "Lobby {version} is available â€” you're on {current}.\n\nInstall it now? Lobby restarts itself when it's done."
        ))
        .title("Update available")
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Update now".to_string(),
            "Later".to_string(),
        ))
        .blocking_show();
    if !confirmed {
        set_dismissed_update(app, &version);
        return;
    }

    match tauri::async_runtime::block_on(update.download_and_install(|_, _| {}, || {})) {
        Ok(()) => {
            // On Windows the installer has already taken the process down by
            // here; restart() covers the platforms where it doesn't.
            app.restart();
        }
        Err(_) => {
            // Download/signature failure â€” fall back to the manual page rather
            // than leaving a broken promise, and snooze so we don't loop.
            set_dismissed_update(app, &version);
            app.dialog()
                .message(
                    "The update could not be installed automatically. Open the download page to grab it manually?",
                )
                .title("Update failed")
                .buttons(MessageDialogButtons::OkCancelCustom(
                    "Open download page".to_string(),
                    "Later".to_string(),
                ))
                .show(|open_page| {
                    if open_page {
                        let _ = open::that(RELEASES_LATEST_URL);
                    }
                });
        }
    }
}

fn window_visible(app: &tauri::AppHandle) -> bool {
    app.get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(true)
}

/// True while `version` sits inside the snooze window its "Later" started.
/// Any other version â€” even an older one after a rollback release â€” asks.
/// (Pre-0.4 installs stored the version with no timestamp; that reads as an
/// expired snooze, which is the right migration: offer again.)
fn recently_dismissed(app: &tauri::AppHandle, version: &str) -> bool {
    let Ok(store) = app.store(STORE_FILE) else {
        return false;
    };
    let dismissed = store
        .get("dismissedUpdate")
        .and_then(|v| v.as_str().map(String::from));
    if dismissed.as_deref() != Some(version) {
        return false;
    }
    let at = store
        .get("dismissedUpdateAt")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    now_secs().saturating_sub(at) < UPDATE_SNOOZE_SECS
}

/// Start (or refresh) the snooze window for `version`.
fn set_dismissed_update(app: &tauri::AppHandle, version: &str) {
    if let Ok(store) = app.store(STORE_FILE) {
        store.set("dismissedUpdate", version);
        store.set("dismissedUpdateAt", now_secs());
        let _ = store.save();
    }
}

/// Game-detection database: executable basename (lowercased) â†’ display name.
/// Bundled from the public Discord "detectable games" dataset (~9,260 games),
/// kept in lockstep with `packages/api/src/lib/games.json`. Parsed once. We only
/// ever emit a NAME from this fixed database â€” never an arbitrary process name.
// Starts from the compiled-in baseline, then gets hot-swapped weekly from the
// API's `/telemetry/games-db` (which the server refreshes from Discord). RwLock
// so the 60s scan can read while a refresh occasionally replaces it.
static GAME_DB: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
fn game_db() -> &'static RwLock<HashMap<String, String>> {
    GAME_DB.get_or_init(|| {
        RwLock::new(serde_json::from_str(include_str!("../games.json")).unwrap_or_default())
    })
}

/// The signed-in user's auth token, relayed from the web app via "set-auth-token"
/// (`None` when signed out). Used ONLY to POST game activity â€” the API resolves
/// country from it, then discards identity.
static AUTH_TOKEN: OnceLock<RwLock<Option<String>>> = OnceLock::new();
fn auth_token() -> &'static RwLock<Option<String>> {
    AUTH_TOKEN.get_or_init(|| RwLock::new(None))
}

/// "game|day-number" keys already reported this run, so a game left open is only
/// counted once per UTC day per device.
static REPORTED: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
fn reported() -> &'static RwLock<HashSet<String>> {
    REPORTED.get_or_init(|| RwLock::new(HashSet::new()))
}

/// Pull the current game-detection database from the API and swap it in, so
/// newly-released games are detected without a reinstall. Keeps the current DB
/// on any network/parse failure or an implausibly small result.
fn refresh_games_db() {
    let url = format!("{API_URL}/telemetry/games-db");
    let Ok(resp) = ureq::get(&url).set("User-Agent", "lobby-desktop").call() else {
        return;
    };
    let Ok(text) = resp.into_string() else { return };
    let next: HashMap<String, String> = match serde_json::from_str(&text) {
        Ok(m) => m,
        Err(_) => return,
    };
    if next.len() > 1000 {
        if let Ok(mut w) = game_db().write() {
            *w = next;
        }
    }
}

/// Scan running processes and return the names of any known games currently
/// running. Called every 60s by `report_active_games`, which POSTs each to the
/// API for anonymous, country-only aggregation. We read ONLY process names and
/// match them against the detection database â€” nothing else.
fn scan_active_games() -> Vec<String> {
    let db = match game_db().read() {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let mut found: Vec<String> = Vec::new();
    for process in sys.processes().values() {
        let name = process.name().to_string_lossy().to_ascii_lowercase();
        if let Some(game) = db.get(name.as_str()) {
            if !found.iter().any(|g| g == game) {
                found.push(game.clone());
            }
        }
    }
    found
}

/// One scan+report cycle: detect running games and POST each (once per UTC day)
/// to the API, which tags it only with the country it derives from the token.
/// While signed out there's no token to attribute to, so it just logs and skips.
fn report_active_games(app: &tauri::AppHandle) {
    let games = scan_active_games();
    let token = auth_token().read().ok().and_then(|g| g.clone());
    log_debug(app, &games, token.is_some());
    let Some(token) = token else { return };
    let day = now_day();
    for game in games {
        let key = format!("{game}|{day}");
        if reported().read().map(|r| r.contains(&key)).unwrap_or(false) {
            continue;
        }
        if post_game_activity(&token, &game) {
            if let Ok(mut w) = reported().write() {
                w.insert(key);
            }
        }
    }
}

/// Whole days since the Unix epoch (UTC) â€” a stable per-day key for dedupe.
fn now_day() -> u64 {
    now_secs() / 86_400
}

/// Whole seconds since the Unix epoch.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// POST one detected game to the telemetry endpoint. Returns whether it was
/// accepted (2xx). The API stores only country+game+day; the token resolves the
/// country and is then discarded.
fn post_game_activity(token: &str, game: &str) -> bool {
    let url = format!("{API_URL}/telemetry/game-activity");
    let body = serde_json::json!({ "game": game }).to_string();
    ureq::post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .send_string(&body)
        .is_ok()
}

/// Append one line per scan to a small log beside our settings, so a "no stats
/// showing up" report can be diagnosed (was a game detected? was a token
/// present?) without a debug build. Best-effort; never fails the scan.
fn log_debug(app: &tauri::AppHandle, games: &[String], has_token: bool) {
    let Ok(dir) = app.path().app_config_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("t={epoch} token={has_token} games={games:?}\n");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("gametrack.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Route a `lobby://` deep link (the OAuth return from the default browser)
/// back into the web app inside the main window. Sign-in returns
/// `lobby://auth/callback#token=â€¦` â€” the fragment carries the session, and the
/// web app's /auth/callback page completes the login exactly as on the web.
/// Provider-LINK flows (from Profile) return `â€¦?linked=â€¦` / `â€¦?error=â€¦`
/// queries instead, which belong on the profile page.
fn handle_deep_link(app: &tauri::AppHandle, url: &Url) {
    #[cfg(debug_assertions)]
    eprintln!("[deep-link] {url}");
    if url.scheme() != "lobby" {
        return;
    }
    // lobby://open?path=/x â€” a clicked notification (show_toast). Only a
    // same-origin path is honoured; anything else just surfaces the window.
    if url.host_str() == Some("open") {
        let path = url
            .query_pairs()
            .find(|(k, _)| k == "path")
            .and_then(|(_, v)| safe_href(&v));
        show_main_at(app, path.as_deref());
        return;
    }
    // lobby://auth/callback â†’ host "auth", path "/callback".
    let is_auth = url.host_str() == Some("auth") && url.path().starts_with("/callback");
    let target = if !is_auth {
        None
    } else if let Some(fragment) = url.fragment() {
        Some(format!("https://{WEB_HOST}/auth/callback#{fragment}"))
    } else if let Some(query) = url.query() {
        Some(format!("https://{WEB_HOST}/profile?{query}"))
    } else {
        None
    };
    if let Some(target) = target {
        if let Some(main) = app.get_webview_window("main") {
            let escaped = target.replace('\\', "\\\\").replace('\'', "\\'");
            let _ = main.eval(&format!("window.location.replace('{escaped}')"));
        }
    }
    // Whatever the link carried, surface the app (it may be hidden in the tray).
    show_main(app);
}
