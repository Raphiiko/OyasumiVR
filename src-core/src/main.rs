#![windows_subsystem = "windows"]

mod cn_compliance;
mod commands;
mod debug_report;
mod discord;
mod elevated_sidecar;
mod error_reporting;
mod events;
mod flavour;
mod globals;
mod grpc;
mod hardware;
mod http;
mod i18n;
mod image_cache;
mod lighthouse;
#[path = "../../src-memory-watch/integration.rs"]
mod memory_watch;
mod migrations;
mod native_ui;
mod openvr;
mod os;
mod osc;
mod overlay_sidecar;
mod steam;
mod steam_frame;
mod store_safety;
mod system_tray;
mod telemetry;
mod utils;
mod vrc_log_parser;
mod vrcx;
mod webview_failure;

pub use flavour::BUILD_FLAVOUR;
pub use grpc::models as Models;

use cronjob::CronJob;
use globals::TAURI_APP_HANDLE;
use log::{error, info, warn, LevelFilter};
use oyasumivr_shared::windows::is_elevated;
use tauri::{plugin::TauriPlugin, Manager, Wry};
use tauri_plugin_cli::CliExt;
use tauri_plugin_log::RotationStrategy;
use tauri_plugin_store::StoreExt;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2Controller, ICoreWebView2Settings6,
};
use windows_core::Interface;

fn serialize_store_sorted(
    cache: &std::collections::HashMap<String, serde_json::Value>,
) -> std::result::Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let sorted: std::collections::BTreeMap<&String, &serde_json::Value> = cache.iter().collect();
    Ok(serde_json::to_vec_pretty(&sorted)?)
}

fn configure_tauri_plugin_store() -> TauriPlugin<Wry> {
    tauri_plugin_store::Builder::new()
        .default_serialize_fn(serialize_store_sorted)
        .build()
}

#[cfg(windows)]
fn ensure_webview2_available() {
    use windows::core::HSTRING;
    use windows::Win32::Globalization::GetUserDefaultLocaleName;
    use windows::Win32::System::SystemServices::LOCALE_NAME_MAX_LENGTH;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_ICONERROR, MB_SETFOREGROUND, MB_YESNO, SW_SHOW,
    };
    const WEBVIEW2_DOWNLOAD_URL: &str =
        "https://developer.microsoft.com/en-us/microsoft-edge/webview2";
    const FALLBACK_MESSAGE: &str = "OyasumiVR requires Microsoft Edge WebView2, which is not installed.\n\nInstall it and start OyasumiVR again. Open the download page?";

    if tauri::webview_version().is_ok() {
        return;
    }

    let mut locale_buffer = [0u16; LOCALE_NAME_MAX_LENGTH as usize];
    let locale_length = unsafe { GetUserDefaultLocaleName(&mut locale_buffer) };
    let locale = if locale_length > 0 {
        String::from_utf16_lossy(&locale_buffer[..(locale_length - 1) as usize])
    } else {
        String::new()
    };
    let context = tauri::generate_context!();
    let message =
        webview2_dialog_message(&context, &locale).unwrap_or_else(|| FALLBACK_MESSAGE.to_string());

    let result = unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(message),
            &HSTRING::from("OyasumiVR"),
            MB_YESNO | MB_ICONERROR | MB_SETFOREGROUND,
        )
    };
    if result == IDYES {
        unsafe {
            ShellExecuteW(
                None,
                &HSTRING::from("open"),
                &HSTRING::from(WEBVIEW2_DOWNLOAD_URL),
                None,
                None,
                SW_SHOW,
            );
        }
    }
    std::process::exit(1);
}

#[cfg(windows)]
fn webview2_translation_file(locale: &str) -> String {
    let lowered = locale.to_lowercase();
    let primary = lowered.split(['-', '_']).next().unwrap_or("en");
    let primary = if primary.is_empty() { "en" } else { primary };
    if primary == "zh" {
        if lowered.contains("hant") || lowered.ends_with("tw") || lowered.ends_with("hk") {
            "tw".to_string()
        } else {
            "cn".to_string()
        }
    } else {
        primary.to_string()
    }
}

#[cfg(windows)]
fn webview2_dialog_message(context: &tauri::Context<Wry>, locale: &str) -> Option<String> {
    use tauri::utils::assets::AssetKey;
    let file = webview2_translation_file(locale);
    let bytes = context
        .assets()
        .get(&AssetKey::from(format!("assets/i18n/{file}.json")))
        .or_else(|| context.assets().get(&AssetKey::from("assets/i18n/en.json")))?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("misc")?
        .get("WEBVIEW2_MISSING")?
        .as_str()
        .map(str::to_string)
}

#[cfg(not(windows))]
fn ensure_webview2_available() {}

#[cfg(test)]
mod cli_tests {
    #[test]
    fn recognises_only_a_lone_pulsoid_redirect() {
        let launch = |args: &[&str]| {
            super::is_pulsoid_redirect_launch(
                &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            )
        };
        let redirect = "oyasumivr://integration/pulsoid/v1/redirect#access_token=a&state=s";
        assert!(launch(&["OyasumiVR.exe", redirect]));
        assert!(launch(&[
            "OyasumiVR.exe",
            "oyasumivr://integration/pulsoid/v1/redirect?error=x"
        ]));
        assert!(!launch(&["OyasumiVR.exe"]));
        assert!(!launch(&["OyasumiVR.exe", redirect, "--console"]));
        assert!(!launch(&[
            "OyasumiVR.exe",
            "oyasumivr://integration/pulsoid/v1/redirectx"
        ]));
        assert!(!launch(&["OyasumiVR.exe", "oyasumivr://integration/other"]));
    }
}

#[cfg(all(test, windows))]
mod webview2_dialog_tests {
    use std::borrow::Cow;
    use tauri::utils::assets::{AssetKey, AssetsIter, CspHash};

    struct TranslationAssets;

    impl tauri::Assets<tauri::Wry> for TranslationAssets {
        fn get(&self, key: &AssetKey) -> Option<Cow<'_, [u8]>> {
            match key.as_ref() {
                "/assets/i18n/ja.json" => Some(Cow::Borrowed(
                    br#"{"misc":{"WEBVIEW2_MISSING":"WebView2\nJapanese fixture"}}"#,
                )),
                "/assets/i18n/en.json" => Some(Cow::Borrowed(
                    br#"{"misc":{"WEBVIEW2_MISSING":"Open the download page?"}}"#,
                )),
                _ => None,
            }
        }

        fn iter(&self) -> Box<AssetsIter<'_>> {
            Box::new(std::iter::empty())
        }

        fn csp_hashes(&self, _: &AssetKey) -> Box<dyn Iterator<Item = CspHash<'_>> + '_> {
            Box::new(std::iter::empty())
        }
    }

    #[test]
    fn resolves_dialog_copy_from_embedded_translations() {
        let mut context = tauri::generate_context!();
        context.set_assets(Box::new(TranslationAssets));
        let japanese = super::webview2_dialog_message(&context, "ja-JP").expect("Japanese copy");
        assert!(japanese.contains("WebView2"));
        assert!(japanese.contains('\n'));
        let english = super::webview2_dialog_message(&context, "en-US").expect("English copy");
        assert!(english.contains("Open the download page?"));
        assert_ne!(japanese, english);
    }

    #[test]
    fn resolves_chinese_variant_files() {
        assert_eq!(super::webview2_translation_file("zh-TW"), "tw");
        assert_eq!(super::webview2_translation_file("zh-Hant"), "tw");
        assert_eq!(super::webview2_translation_file("zh-CN"), "cn");
        assert_eq!(super::webview2_translation_file("zh-Hans"), "cn");
    }
}

#[tokio::main]
async fn main() {
    oyasumivr_shared::install_tls_provider();
    ensure_webview2_available();
    install_panic_log_hook();
    let specta = specta_builder();

    // Construct OyasumiVR Tauri application
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(configure_tauri_plugin_single_instance())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(configure_tauri_plugin_log())
        .plugin(tauri_plugin_cli::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(configure_tauri_plugin_store())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            #[cfg(windows)]
            if std::env::args_os().any(|arg| arg == "--console") {
                open_console();
            }
            for window in app.webview_windows().values() {
                os::minimum_window_size::enforce(window);
                webview_failure::watch(window);
            }
            let error_reporting_enabled = error_reporting_setting(app.handle());
            error_reporting::set_enabled(app.handle(), error_reporting_enabled);
            let args: Vec<String> = std::env::args_os()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let matches = if is_pulsoid_redirect_launch(&args) {
                // the UI reads the link from the deep link plugin and reports the failed login
                app.cli().matches_from(args[..1].to_vec())
            } else {
                app.cli().matches()
            };
            let matches = match matches {
                Ok(matches) => matches,
                Err(e) => {
                    let message = error_reporting::report_cli_parse_error(&e.to_string());
                    error!("[Core] {message}");
                    eprintln!("{message}");
                    // AppHandle::exit only queues the exit, so setup would continue without matches
                    std::process::exit(1);
                }
            };
            futures::executor::block_on(async {
                *globals::TAURI_CLI_MATCHES.lock().await = Some(matches);
            });
            match futures::executor::block_on(tauri::async_runtime::spawn(app_setup(
                app.handle().clone(),
                error_reporting_enabled,
            ))) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("Error during Oyasumi's application setup: {e}");
                    app.handle().exit(1);
                }
            }
            Ok(())
        })
        .invoke_handler(specta.invoke_handler())
        .on_window_event(system_tray::handle_window_events)
        .build(tauri::generate_context!())
        .expect("An error occurred while running the application")
        .run(|_, event| {
            if let tauri::RunEvent::Exit = event {
                telemetry::track_quit();
            }
        })
}

#[cfg(windows)]
fn open_console() {
    use windows::Win32::System::Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS};
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_err() {
        let _ = unsafe { AllocConsole() };
    }
}

fn configure_tauri_plugin_single_instance() -> TauriPlugin<Wry> {
    tauri_plugin_single_instance::init(|app, _argv, _cwd| {
        #[cfg(windows)]
        if _argv.iter().any(|arg| arg == "--console") {
            open_console();
        }
        // Focus main window when user attempts to launch a second instance.
        let window = app.get_webview_window("main").unwrap();
        if let Ok(is_visible) = window.is_visible() {
            // Window is minimized to tray, show it
            if !is_visible {
                window.show().unwrap();
            }
            // Focus the window
            window.set_focus().unwrap();
        }
    })
}

fn install_panic_log_hook() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let msg = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| format!("{payload:?}"));
        let location = info
            .location()
            .map(|loc| {
                let file = panic_location_file(loc.file());
                format!("{file}:{}:{}", loc.line(), loc.column())
            })
            .unwrap_or_default();
        let panic_log_path = std::env::current_exe().unwrap().with_file_name("panic.log");
        println!("Writing panic log to {panic_log_path:#?}");
        let _ = std::fs::write(panic_log_path, format!("{msg} ({location})\n"));
        previous_hook(info);
    }));
}

fn panic_location_file(file: &str) -> String {
    let file = file.replace('\\', "/");
    match file.split_once("/Users/") {
        Some((_, path)) => path
            .split_once('/')
            .map_or(path.to_owned(), |(_, path)| path.to_owned()),
        None => file,
    }
}

fn configure_tauri_plugin_log() -> TauriPlugin<Wry> {
    let mut builder = tauri_plugin_log::Builder::new()
        .clear_targets()
        .format(move |out, message, record| {
            let format = time::format_description::parse_borrowed::<1>(
                "[[[year]-[month]-[day]][[[hour]:[minute]:[second]]",
            )
            .unwrap();
            out.finish(format_args!(
                "{} [{}] {}",
                time::OffsetDateTime::now_utc().format(&format).unwrap(),
                record.level(),
                message
            ))
        })
        .max_file_size(1024 * 1024)
        .rotation_strategy(RotationStrategy::KeepSome(13));

    builder = builder
        .level(LevelFilter::Info)
        .target(tauri_plugin_log::Target::new(
            tauri_plugin_log::TargetKind::Stdout,
        ))
        .target(tauri_plugin_log::Target::new(
            tauri_plugin_log::TargetKind::LogDir { file_name: None },
        ));

    #[cfg(debug_assertions)]
    {
        // a dead webview fails every send, and forwarding that error would send again without end
        let not_a_send_error =
            |metadata: &log::Metadata| !metadata.target().starts_with("tauri_runtime_wry");
        builder = builder
            .target(
                tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Webview)
                    .filter(not_a_send_error),
            )
            .level(LevelFilter::Debug);
    }

    builder.build()
}

/// Whether a Pulsoid login redirect started OyasumiVR, which Windows passes as the only argument.
fn is_pulsoid_redirect_launch(args: &[String]) -> bool {
    const PULSOID_REDIRECT_URI: &str = "oyasumivr://integration/pulsoid/v1/redirect";
    let [_, url] = args else {
        return false;
    };
    url.strip_prefix(PULSOID_REDIRECT_URI)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['#', '?']))
}

fn error_reporting_setting(app_handle: &tauri::AppHandle) -> bool {
    match app_handle.store("settings.dat") {
        Ok(store) => store
            .get("TELEMETRY_SETTINGS")
            .and_then(|settings| {
                settings
                    .get("enabled")
                    .and_then(|enabled| enabled.as_bool())
            })
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// Turns off swipe navigation, autofill, and password saving.
/// Autofill and password prompts are native popups, which never appear in the VR dashboard.
fn configure_webview(controller: &ICoreWebView2Controller) -> windows_core::Result<()> {
    unsafe {
        let settings: ICoreWebView2Settings6 = controller.CoreWebView2()?.Settings()?.cast()?;
        settings.SetIsSwipeNavigationEnabled(false)?;
        settings.SetIsGeneralAutofillEnabled(false)?;
        settings.SetIsPasswordAutosaveEnabled(false)
    }
}

async fn app_setup(app_handle: tauri::AppHandle, error_reporting_enabled: bool) {
    // Process elevation security args
    os::elevation::process_elevation_cli_args().await;

    info!(
        "[Core] Starting OyasumiVR in {} mode",
        crate::utils::cli_core_mode().await
    );
    // Ensure the working directory is the installation directory
    let executable_path = {
        let full_path = std::env::current_exe().unwrap();
        full_path.parent().unwrap().to_path_buf()
    };
    info!("[Core] Setting working directory to: {executable_path:?}");
    std::env::set_current_dir(&executable_path).unwrap();
    // Clean up old batch files from previous runs
    os::cleanup_batch_files().await;
    // Run any migrations first
    migrations::run_migrations().await;
    // Set up app reference
    *TAURI_APP_HANDLE.lock().await = Some(app_handle.clone());
    if let Ok(logs) = app_handle.path().app_log_dir() {
        memory_watch::start(env!("CARGO_PKG_VERSION"), &logs);
    }
    // Configure every webview window
    for (label, window) in app_handle.webview_windows() {
        let callback_label = label.clone();
        // this posts to the event loop from a worker thread, and Windows can refuse the post
        if let Err(e) = window.with_webview(move |webview| {
            if let Err(e) = configure_webview(&webview.controller()) {
                warn!("[Core] Could not configure the webview of window {callback_label}: {e}");
                sentry::capture_message(
                    &format!("Could not configure webview: {}", e.code()),
                    sentry::Level::Warning,
                );
            }
        }) {
            // read before logging, which can overwrite the post's Win32 error
            let os_error = std::io::Error::last_os_error();
            warn!("[Core] Could not configure the webview of window {label}: {e} ({os_error})");
            sentry::capture_message(
                &format!(
                    "Could not configure webview: Win32 error {}",
                    os_error.raw_os_error().unwrap_or_default()
                ),
                sentry::Level::Warning,
            );
        }
    }
    // Get dependencies
    let cache_dir = app_handle.path().app_cache_dir().unwrap();
    // Register deep link schemas if needed
    {
        use tauri_plugin_deep_link::DeepLinkExt;
        if let Err(e) = app_handle.deep_link().register_all() {
            error!("[Core] Failed to register deep link schemas: {e}");
        }
    }
    os::register_notification_app_id(&app_handle);
    // Initialize utility module
    utils::init();
    // Initialize Steam module
    steam::init().await;
    // Initialize HTTP server
    http::init().await;
    // Initialize gRPC server
    grpc::init_server().await;
    grpc::init_web_server().await;
    // Initialize OSC
    osc::init().await;
    // Initialize OpenVR Manager
    openvr::init().await;
    // Initialize Image Cache
    image_cache::init(cache_dir).await;
    // Init sound playback
    os::init_sound_playback().await;
    // Initialize audio device manager
    os::init_audio_device_manager().await;
    // Initialize Lighthouse Bluetooth without delaying startup
    drop(tokio::spawn(lighthouse::init()));
    // Initialize Hardware modules
    hardware::init().await;
    // Initialize log commands
    commands::log_utils::init(app_handle.path().app_log_dir().unwrap()).await;
    // Initialize elevated sidecar module
    elevated_sidecar::init().await;
    elevated_sidecar::set_error_reporting_enabled(error_reporting_enabled).await;
    // Initialize overlay sidecar module
    overlay_sidecar::init().await;
    overlay_sidecar::set_error_reporting_enabled(error_reporting_enabled).await;
    // Initialize Discord module
    discord::init().await;
    // Initialize system tray
    system_tray::init().await;
    // Setup start of minute cronjob
    let mut cron = CronJob::new("CRON_MINUTE_START", on_cron_minute_start);
    cron.seconds("0");
    CronJob::start_job_threaded(cron);
    // The elevated sidecar starts when the frontend asks for it, which is where the setting that
    // allows it lives.
    match is_elevated() {
        true => info!("[Core] Main process is running with elevation."),
        false => info!("[Core] Main process is running without elevation."),
    }
}

fn on_cron_minute_start(_: &str) {
    futures::executor::block_on(utils::send_event(events::CronMinuteStartEvent));
}

/// Registers every command and event the UI uses, and describes them for `src-ui/app/bindings.ts`.
fn specta_builder() -> tauri_specta::Builder<Wry> {
    tauri_specta::Builder::<Wry>::new()
        // JSON.parse turns every integer into a number, whatever its Rust width
        .dangerously_cast_bigints_to_number()
        // serde_json sends NaN and infinite floats as null, which the bindings type as number
        .semantic_types(
            specta_typescript::semantic::Configuration::empty().enable_lossless_floats(),
        )
        .commands(tauri_specta::collect_commands![
            openvr::commands::openvr_get_devices,
            openvr::commands::openvr_status,
            openvr::commands::openvr_dashboard_render_mode,
            i18n::set_ui_language,
            openvr::commands::openvr_get_analog_gain,
            openvr::commands::openvr_set_analog_gain,
            openvr::commands::openvr_get_supersample_scale,
            openvr::commands::openvr_set_supersample_scale,
            openvr::commands::openvr_get_fade_distance,
            openvr::commands::openvr_set_fade_distance,
            openvr::commands::openvr_set_image_brightness,
            openvr::commands::openvr_launch_binding_configuration,
            openvr::commands::openvr_get_binding_origins,
            openvr::commands::openvr_is_dashboard_visible,
            openvr::commands::openvr_get_application_auto_launch,
            openvr::commands::openvr_set_application_auto_launch,
            openvr::commands::openvr_reregister_manifest,
            openvr::commands::openvr_set_init_delay_fix,
            openvr::commands::openvr_set_analog_color_temp,
            openvr::commands::openvr_set_app_framelimit,
            openvr::commands::openvr_get_app_framelimit,
            openvr::commands::openvr_power_off_openhouse_device,
            openvr::sleeping_pose::commands::sleeping_pose_get,
            openvr::sleeping_pose::commands::sleeping_pose_force,
            openvr::sleeping_pose::commands::sleeping_pose_set_debug,
            openvr::sleeping_pose::commands::sleeping_pose_debug_preview,
            hardware::beyond::commands::bigscreen_beyond_is_connected,
            hardware::beyond::commands::bigscreen_beyond_set_brightness,
            hardware::beyond::commands::bigscreen_beyond_set_led_color,
            hardware::beyond::commands::bigscreen_beyond_set_fan_speed,
            hardware::beyond::commands::bigscreen_beyond_get_saved_preferences,
            os::commands::run_command,
            os::commands::run_cmd_commands,
            os::commands::play_sound,
            os::commands::show_in_folder,
            os::commands::quit_steamvr,
            os::commands::get_windows_power_policies,
            os::commands::set_windows_power_policy,
            os::commands::active_windows_power_policy,
            os::commands::windows_shutdown,
            os::commands::windows_reboot,
            os::commands::windows_sleep,
            os::commands::windows_logout,
            os::commands::windows_hibernate,
            os::commands::windows_is_elevated,
            os::commands::get_audio_devices,
            os::commands::set_audio_device_volume,
            os::commands::set_audio_device_mute,
            os::commands::set_mic_activity_device_id,
            os::commands::set_hardware_mic_activity_enabled,
            os::commands::set_hardware_mic_activivation_threshold,
            os::commands::is_vrchat_active,
            os::commands::is_elevation_security_disabled,
            osc::commands::osc_send_command,
            osc::commands::osc_valid_addr,
            osc::commands::start_osc_server,
            osc::commands::stop_osc_server,
            osc::commands::get_vrchat_osc_address,
            osc::commands::get_vrchat_oscquery_address,
            osc::commands::add_osc_method,
            osc::commands::set_osc_method_value,
            osc::commands::set_osc_receive_address_whitelist,
            elevated_sidecar::commands::elevated_sidecar_started,
            elevated_sidecar::commands::elevated_features_enable,
            elevated_sidecar::commands::elevated_features_disable,
            elevated_sidecar::commands::elevated_sidecar_get_grpc_web_port,
            elevated_sidecar::commands::elevated_sidecar_get_grpc_port,
            overlay_sidecar::commands::start_overlay_sidecar,
            overlay_sidecar::commands::overlay_sidecar_get_grpc_web_port,
            overlay_sidecar::commands::overlay_sidecar_get_grpc_port,
            system_tray::commands::set_close_to_system_tray,
            vrc_log_parser::commands::init_vrc_log_watcher,
            discord::commands::discord_update_activity,
            discord::commands::discord_clear_activity,
            http::commands::get_http_server_port,
            image_cache::commands::clean_image_cache,
            lighthouse::commands::lighthouse_start_scan,
            lighthouse::commands::lighthouse_get_devices,
            lighthouse::commands::lighthouse_set_device_power_state,
            lighthouse::commands::lighthouse_get_device_power_state,
            lighthouse::commands::lighthouse_get_status,
            lighthouse::commands::lighthouse_get_scanning_status,
            lighthouse::commands::lighthouse_reset,
            lighthouse::commands::lighthouse_restart_bluetooth_radio,
            lighthouse::commands::lighthouse_set_disabled_devices,
            steam::commands::steam_active,
            steam::commands::steam_achievement_get,
            steam::commands::steam_achievement_set,
            commands::log_utils::clear_log_files,
            commands::afterburner::msi_afterburner_set_profile,
            commands::notifications::xsoverlay_send_message,
            commands::splash::close_splashscreen,
            commands::nvml::nvml_status,
            commands::nvml::nvml_get_devices,
            commands::nvml::nvml_set_power_management_limit,
            commands::debug::dev_tools_available,
            commands::debug::open_dev_tools,
            debug_report::commands::debug_report_create,
            debug_report::commands::debug_report_upload,
            debug_report::commands::debug_report_save,
            debug_report::commands::debug_report_discard,
            cn_compliance::cn_compliance_mode,
            commands::time::get_sunrise_sunset_time,
            commands::secrets::protect_secret,
            commands::secrets::unprotect_secret,
            store_safety::commands::store_safety_save_snapshot,
            store_safety::commands::store_safety_read_snapshot,
            store_safety::commands::store_safety_restore_snapshot,
            store_safety::commands::store_safety_create_checkpoint,
            store_safety::commands::store_safety_list_checkpoints,
            store_safety::commands::store_safety_read_checkpoint,
            store_safety::commands::store_safety_prune_checkpoints,
            store_safety::commands::store_safety_quarantine_store,
            store_safety::commands::store_safety_replace_store,
            grpc::commands::get_core_grpc_port,
            grpc::commands::get_core_grpc_web_port,
            telemetry::commands::set_telemetry_enabled,
            telemetry::commands::track_event,
            error_reporting::set_error_reporting_enabled,
            error_reporting::allow_ui_event,
            vrcx::commands::vrcx_log,
            steam_frame::commands::steam_frame_get_supported_models,
            steam_frame::commands::steam_frame_discover_headsets,
            steam_frame::commands::steam_frame_get_ssh_user,
            steam_frame::commands::steam_frame_create_pairing_keys,
            steam_frame::commands::steam_frame_request_approval,
            steam_frame::commands::steam_frame_check_ssh_access,
            steam_frame::commands::steam_frame_set_up_helper,
            steam_frame::commands::steam_frame_remove_access,
            steam_frame::commands::steam_frame_sync_connections,
            steam_frame::commands::steam_frame_get_connection_states,
            steam_frame::commands::steam_frame_update_helper,
            steam_frame::commands::steam_frame_count_other_pcs,
            steam_frame::commands::steam_frame_set_brightness,
            steam_frame::commands::steam_frame_set_cct,
            steam_frame::commands::steam_frame_disconnect_controller,
            steam_frame::commands::steam_frame_fade,
            steam_frame::commands::steam_frame_cancel_fade,
        ])
        .events(tauri_specta::collect_events![
            events::CronMinuteStartEvent,
            elevated_sidecar::events::ElevatedSidecarStartedEvent,
            elevated_sidecar::events::ElevatedSidecarStoppedEvent,
            elevated_sidecar::events::ElevationPromptShownEvent,
            grpc::events::AddNotificationEvent,
            hardware::beyond::events::BigscreenBeyondConnectedEvent,
            lighthouse::events::LighthouseConnectsFailingEvent,
            lighthouse::events::LighthouseConnectsRecoveredEvent,
            lighthouse::events::LighthouseDeviceDiscoveredEvent,
            lighthouse::events::LighthouseDevicePowerStateChangedEvent,
            lighthouse::events::LighthouseScanningStatusChangedEvent,
            lighthouse::events::LighthouseStatusChangedEvent,
            openvr::events::OvrAnalogGainUpdateEvent,
            openvr::events::OvrDeviceUpdateEvent,
            openvr::events::GestureDetectedEvent,
            openvr::events::OpenVRInputEvent,
            openvr::events::OvrStatusUpdateEvent,
            openvr::events::SleepDetectorStateReportEvent,
            openvr::sleeping_pose::events::SleepingPoseDebugEvent,
            openvr::sleeping_pose::events::SleepingPoseUpdateEvent,
            os::events::VrchatProcessActiveEvent,
            os::events::AudioDeviceUpdatedEvent,
            os::events::AudioDevicesUpdatedEvent,
            os::events::MicLevelEvent,
            osc::events::VrcOscAddressChangedEvent,
            osc::events::VrcOscQueryAddressChangedEvent,
            osc::events::OscMessageReceivedEvent,
            overlay_sidecar::events::OverlaySidecarStartedEvent,
            overlay_sidecar::events::OverlaySidecarStoppedEvent,
            steam::events::SteamworksReadyEvent,
            steam_frame::events::SteamFrameFadeEndedEvent,
            steam_frame::events::SteamFrameSetupStageEvent,
            steam_frame::events::SteamFrameConnectionStateEvent,
            vrc_log_parser::events::VRCLogEvent,
            vrc_log_parser::events::VrcLogCurrentFileEvent,
        ])
}

#[cfg(test)]
mod bindings_tests {
    const BINDINGS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../src-ui/app/bindings.ts");

    fn export(path: &std::path::Path) {
        super::specta_builder()
            .export(specta_typescript::Typescript::default(), path)
            .expect("export the TypeScript bindings");
    }

    /// Writes `src-ui/app/bindings.ts`. Run it through `npm run generate:bindings`.
    #[test]
    #[ignore]
    fn export_bindings() {
        export(std::path::Path::new(BINDINGS));
    }

    #[test]
    fn bindings_are_up_to_date() {
        let temporary = tempfile::tempdir().unwrap();
        let expected = temporary.path().join("bindings.ts");
        export(&expected);
        let read = |path: &std::path::Path| {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .replace("\r\n", "\n")
        };
        assert!(
            read(&expected) == read(std::path::Path::new(BINDINGS)),
            "src-ui/app/bindings.ts is out of date. Run npm run generate:bindings."
        );
    }
}
