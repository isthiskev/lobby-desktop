//! Who draws the title bar.
//!
//! The window is frameless and the web app draws its own bar (DesktopChrome in
//! apps/web-v2). That leaves nothing to move, minimise or close the window with
//! when the site is not there to draw it: offline, during an outage, or on
//! someone else's page such as the payment checkout. In those cases Windows'
//! own title bar comes back until the web app reports in again.
//!
//! And who tries again. A page that failed to load stays an error page for good:
//! an app started with Windows, before the Wi-Fi was up, sat in the tray without
//! ever loading the site, so no lobby code could reach it. A page of ours that
//! never arrived is loaded again until it does.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use tauri::{AppHandle, Manager, Url};

/// How long a page of ours may take to draw its bar before Windows draws one.
const GRACE: Duration = Duration::from_secs(10);

/// How long a loaded page gets to answer the probe.
const PROBE: Duration = Duration::from_secs(3);
/// The first wait before trying again. Doubles each time, up to RETRY_MAX.
const RETRY_MIN: Duration = Duration::from_secs(15);
const RETRY_MAX: Duration = Duration::from_secs(120);

/// Answered only by a page that really loaded: Chromium's error page is not
/// https, and may not talk to the shell either.
const PROBE_JS: &str = r#"if (location.protocol === "https:") window.__TAURI__?.event?.emit("page-loaded")"#;

/// Failed loads in a row.
static FAILED: AtomicU32 = AtomicU32::new(0);

/// The last turn that a loaded page answered for.
static LOADED: AtomicU64 = AtomicU64::new(0);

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
    let ours = draws_own_bar(url);
    let wait = if ours { GRACE } else { Duration::ZERO };
    let url = url.clone();
    // Off this thread: the webview is waiting for our answer about the
    // navigation, and window calls have to go through its event loop.
    std::thread::spawn(move || {
        let current = || TURN.load(Ordering::SeqCst) == turn;
        std::thread::sleep(wait);
        if !current() {
            return;
        }
        native_bar(&app, true);
        if !ours {
            return;
        }
        // No title bar yet. Slow, or never loaded? Only the second is retried,
        // so a page that is merely slow is never pulled out from under anyone.
        let Some(win) = app.get_webview_window("main") else { return };
        let _ = win.eval(PROBE_JS);
        std::thread::sleep(PROBE);
        if !current() || LOADED.load(Ordering::SeqCst) == turn {
            return;
        }
        std::thread::sleep(retry_wait(FAILED.fetch_add(1, Ordering::SeqCst)));
        if current() && LOADED.load(Ordering::SeqCst) != turn {
            let _ = win.navigate(url);
        }
    });
}

fn retry_wait(failed: u32) -> Duration {
    (RETRY_MIN * 2u32.pow(failed.min(3))).min(RETRY_MAX)
}

/// The page answered the probe: it is there, whatever its title bar does.
pub fn page_loaded() {
    LOADED.store(TURN.load(Ordering::SeqCst), Ordering::SeqCst);
    FAILED.store(0, Ordering::SeqCst);
}

/// The web app is up and has drawn its own bar.
pub fn web_bar_ready(app: &AppHandle) {
    next_turn();
    FAILED.store(0, Ordering::SeqCst);
    native_bar(app, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_longer_each_time_up_to_two_minutes() {
        let secs: Vec<u64> = [0, 1, 2, 3, 4, 40].map(|n| retry_wait(n).as_secs()).to_vec();
        assert_eq!(secs, [15, 30, 60, 120, 120, 120]);
    }

    #[test]
    fn only_our_own_pages_are_retried() {
        let ours = |u: &str| draws_own_bar(&Url::parse(u).unwrap());
        assert!(ours("https://joinlobby.gg/?shell=desktop"));
        assert!(!ours("https://checkout.stripe.com/pay"));
        assert!(!ours("http://joinlobby.gg/"));
    }
}
