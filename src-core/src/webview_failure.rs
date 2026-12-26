use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use log::{error, info, warn};
use tauri::{AppHandle, Manager};
use webview2_com::{take_pwstr, Microsoft::Web::WebView2::Win32::*, ProcessFailedEventHandler};
use windows::{
    core::HSTRING,
    Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, SM_SHUTTINGDOWN,
    },
};
use windows_core::{Interface, PWSTR};

/// Holds the Unix times of recent restarts. The restarted process inherits it, a manual start does not.
const RESTARTS_VAR: &str = "OYASUMIVR_WEBVIEW_RESTARTS";
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW_SECS: u64 = 10 * 60;

/// Set by the first failure that ends the UI; a dead browser process reports one per window.
static RECOVERING: AtomicBool = AtomicBool::new(false);

/// Logs every WebView2 process failure of a window, and restarts OyasumiVR when one ends the UI.
///
/// Call this on the main thread, so no failure can come before the handler.
pub fn watch(window: &tauri::WebviewWindow) {
    let app = window.app_handle().clone();
    let label = window.label().to_owned();
    let callback_label = label.clone();
    let posted = window.with_webview(move |webview| {
        if let Err(e) = add_handler(app, callback_label.clone(), &webview.controller()) {
            warn!("[Core] Could not watch the webview of window {callback_label}: {e}");
        }
    });
    if let Err(e) = posted {
        warn!("[Core] Could not watch the webview of window {label}: {e}");
    }
}

fn add_handler(
    app: AppHandle,
    label: String,
    controller: &ICoreWebView2Controller,
) -> windows_core::Result<()> {
    let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            on_process_failed(&app, &label, &args)?;
        }
        Ok(())
    }));
    let mut token = 0;
    unsafe {
        controller
            .CoreWebView2()?
            .add_ProcessFailed(&handler, &mut token)
    }
}

fn on_process_failed(
    app: &AppHandle,
    label: &str,
    args: &ICoreWebView2ProcessFailedEventArgs,
) -> windows_core::Result<()> {
    // describe the failure
    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
    unsafe { args.ProcessFailedKind(&mut kind)? };
    let failure = format!("{} ({})", kind_name(kind), failure_details(args));
    let module = failure_module(args).unwrap_or_default();
    warn!("[Core] WebView2 failure in window {label}: {failure} {module}");

    // WebView2 replaces its other processes by itself
    if !ends_ui(kind, label) {
        return Ok(());
    }

    // Windows ends the browser process too when the user signs out
    if unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) } != 0 {
        info!("[Core] Windows is shutting down, so OyasumiVR does not restart");
        return Ok(());
    }

    if RECOVERING.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    sentry::capture_message(
        &format!("WebView2 failure: {failure}"),
        sentry::Level::Error,
    );

    // WebView2 forbids a message loop inside its event handler, and the dialog runs one
    let app = app.clone();
    std::thread::spawn(move || recover(&app));
    Ok(())
}

fn recover(app: &AppHandle) {
    if let Some(client) = sentry::Hub::current().client() {
        client.flush(Some(Duration::from_secs(2)));
    }

    let previous = std::env::var(RESTARTS_VAR).unwrap_or_default();
    let now = (crate::utils::get_time() / 1000) as u64;
    if let Some(restarts) = record_restart(&previous, now) {
        info!("[Core] Restarting OyasumiVR to bring its window back");
        std::env::set_var(RESTARTS_VAR, restarts);
        app.request_restart();
        return;
    }

    error!("[Core] The webview failed {MAX_RESTARTS} times after a restart, giving up");
    crate::i18n::use_saved_language(app);
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(crate::i18n::translate("misc.WEBVIEW2_CRASHING")),
            &HSTRING::from("OyasumiVR"),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        )
    };
    app.exit(1);
}

/// Adds a restart to the recent ones. Returns `None` when too many are recent to restart again.
fn record_restart(previous: &str, now: u64) -> Option<String> {
    let mut recent: Vec<u64> = previous
        .split(',')
        .filter_map(|time| time.parse().ok())
        .filter(|time| now.saturating_sub(*time) < RESTART_WINDOW_SECS)
        .collect();
    if recent.len() >= MAX_RESTARTS {
        return None;
    }
    recent.push(now);
    let recent: Vec<String> = recent.iter().map(u64::to_string).collect();
    Some(recent.join(","))
}

fn ends_ui(kind: COREWEBVIEW2_PROCESS_FAILED_KIND, label: &str) -> bool {
    match kind {
        // every window shares the browser process
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => true,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => label == "main",
        _ => false,
    }
}

fn kind_name(kind: COREWEBVIEW2_PROCESS_FAILED_KIND) -> String {
    match kind {
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => "browser process exited",
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => "render process exited",
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
            "render process unresponsive"
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED => {
            "frame render process exited"
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED => "utility process exited",
        COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED => "GPU process exited",
        kind => return format!("process failure kind {}", kind.0),
    }
    .to_owned()
}

fn failure_details(args: &ICoreWebView2ProcessFailedEventArgs) -> String {
    let mut reason = COREWEBVIEW2_PROCESS_FAILED_REASON::default();
    let mut exit_code = 0;
    let read = args
        .cast::<ICoreWebView2ProcessFailedEventArgs2>()
        .and_then(|args| unsafe {
            args.Reason(&mut reason)?;
            args.ExitCode(&mut exit_code)
        });
    if read.is_err() {
        return "no details".to_owned();
    }
    let reason = match reason {
        COREWEBVIEW2_PROCESS_FAILED_REASON_UNEXPECTED => "unexpected",
        COREWEBVIEW2_PROCESS_FAILED_REASON_UNRESPONSIVE => "unresponsive",
        COREWEBVIEW2_PROCESS_FAILED_REASON_TERMINATED => "terminated",
        COREWEBVIEW2_PROCESS_FAILED_REASON_CRASHED => "crashed",
        COREWEBVIEW2_PROCESS_FAILED_REASON_LAUNCH_FAILED => "launch failed",
        COREWEBVIEW2_PROCESS_FAILED_REASON_OUT_OF_MEMORY => "out of memory",
        COREWEBVIEW2_PROCESS_FAILED_REASON_PROFILE_DELETED => "profile deleted",
        _ => "unknown reason",
    };
    format!("{reason}, exit code {exit_code:#x}")
}

/// The DLL that Windows blamed for the failure, which WebView2 knows only for some failures.
fn failure_module(args: &ICoreWebView2ProcessFailedEventArgs) -> Option<String> {
    let args: ICoreWebView2ProcessFailedEventArgs3 = args.cast().ok()?;
    let mut path = PWSTR::null();
    unsafe { args.FailureSourceModulePath(&mut path).ok()? };
    Some(take_pwstr(path)).filter(|path| !path.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_a_restart_only_while_fewer_than_three_are_recent() {
        assert_eq!(record_restart("", 1000).as_deref(), Some("1000"));
        assert_eq!(
            record_restart("1000,1010", 1020).as_deref(),
            Some("1000,1010,1020")
        );
        assert_eq!(record_restart("1000,1010,1020", 1599), None);
        assert_eq!(
            record_restart("1000,1010,1020", 1600).as_deref(),
            Some("1010,1020,1600")
        );
    }

    #[test]
    fn restarts_only_for_failures_that_end_the_main_window() {
        let browser = COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED;
        let render = COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED;
        assert!(ends_ui(browser, "splashscreen"));
        assert!(ends_ui(render, "main"));
        assert!(!ends_ui(render, "splashscreen"));
        assert!(!ends_ui(
            COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
            "main"
        ));
        assert!(!ends_ui(
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
            "main"
        ));
    }
}
