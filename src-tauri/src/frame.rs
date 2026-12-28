//! Who draws the title bar.
//!
//! The window is frameless and the web app draws its own bar (DesktopChrome in
//! apps/web-v2). That leaves nothing to move, minimise or close the window with
//! when the site is not there to draw it: offline, during an outage, or on
//! someone else's page such as the payment checkout. In those cases Windows'
//! own title bar comes back until the web app reports in again.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tauri::{AppHandle, Manager, Url};

/// How long a page of ours may take to draw its bar before Windows draws one.
const GRACE: Duration = Duration::from_secs(10);

/// Goes up on every navigation and every sign of life, so a timer can tell
/// that it has been overtaken.
static TURN: AtomicU64 = AtomicU64::new(0);

fn next_turn() -> u64 {
    TURN.fetch_add(1, Ordering::SeqCst) + 1
}

/// Pages that carry the web app's own title bar.
fn draws_own_bar(url: &Url) -> bool {
    url.scheme() == "https"
        && matches!(url.host_str(), Some(crate::WEB_HOST | "lobby-web.vercel.app"))
}

fn native_bar(app: &AppHandle, on: bool) {
    if let Some(win) = app.get_webview_window("main") {
        if win.is_decorated().unwrap_or(!on) != on {
            let _ = win.set_decorations(on);
        }
    }
}

/// The window is about to load `url`.
pub fn navigating(app: &AppHandle, url: &Url) {
    let turn = next_turn();
    let app = app.clone();
    let wait = if draws_own_bar(url) { GRACE } else { Duration::ZERO };
    // Off this thread: the webview is waiting for our answer about the
    // navigation, and window calls have to go through its event loop.
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        if TURN.load(Ordering::SeqCst) == turn {
            native_bar(&app, true);
        }
    });
}

/// The web app is up and has drawn its own bar.
pub fn web_bar_ready(app: &AppHandle) {
    next_turn();
    native_bar(app, false);
}
