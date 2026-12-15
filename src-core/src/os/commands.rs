use crate::globals::TAURI_APP_HANDLE;

use super::{
    audio_devices::device::AudioDeviceDto,
    get_friendly_name_for_windows_power_policy,
    models::{Output, WindowsPowerPolicy},
    VRCHAT_ACTIVE,
};
use log::{debug, error, info, warn};
use oyasumivr_shared::windows::is_elevated;
use std::os::windows::ffi::OsStrExt;
use std::process::Command;
use std::time::Duration;
use std::{
    env,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
};
use tauri_plugin_shell::{process::CommandEvent, Error, ShellExt};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;
use tokio::time::Instant;
use uuid::Uuid;
use windows::core::{w, IUnknown, Interface, BSTR, PCWSTR};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_CONNECT_USE_MAX_WAIT,
    WBEM_FLAG_RETURN_WBEM_COMPLETE,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// How long a run automation waits for WMI before it starts the batch file directly.
const WMI_START_TIMEOUT: Duration = Duration::from_secs(5);

#[tauri::command]
#[specta::specta]
pub async fn play_sound(name: String, volume: f32) -> Result<(), String> {
    if volume == 0.0 {
        return Ok(());
    }
    let tx = match super::PLAY_SOUND_TX.lock().await.clone() {
        Some(tx) => tx,
        None => {
            error!("[Core] Could not play sound, as sound player was not initialized");
            return Err(String::from("sound playback is not initialized"));
        }
    };
    let (respond_tx, respond_rx) = oneshot::channel();
    let worker_gone = || {
        error!("[Core] Could not play sound, as the sound playback worker stopped");
        String::from("the sound playback worker is not running")
    };
    tx.send((name, volume, respond_tx))
        .await
        .map_err(|_| worker_gone())?;
    respond_rx.await.map_err(|_| worker_gone())?
}

#[tauri::command]
#[specta::specta]
pub async fn quit_steamvr(kill: bool) {
    crate::utils::stop_process("vrmonitor.exe", kill).await;
}

#[tauri::command]
#[specta::specta]
pub async fn is_vrchat_active() -> bool {
    let vrc_active_guard = VRCHAT_ACTIVE.lock().await;
    *vrc_active_guard
}

#[tauri::command]
#[specta::specta]
pub async fn run_command(command: String, args: Vec<String>) -> Result<Output, String> {
    let command = {
        let handle = TAURI_APP_HANDLE.lock().await;
        handle.as_ref().unwrap().shell().command(command).args(args)
    };

    let (mut rx, _child) = match command.spawn() {
        Ok(child) => child,
        Err(error) => match error {
            Error::Io(io_err) => match io_err.kind() {
                std::io::ErrorKind::NotFound => {
                    error!("[Core] [run_command] Executable not found: {io_err}");
                    return Err(String::from("NOT_FOUND"));
                }
                std::io::ErrorKind::PermissionDenied => {
                    error!("[Core] [run_command] Permission Denied: {io_err}");
                    return Err(String::from("PERMISSION_DENIED"));
                }
                other => {
                    error!(
                        "[Core] [run_command] Unknown IO error occurred: (kind={other}, error={io_err})"
                    );
                    return Err(String::from("UNKNOWN_ERROR"));
                }
            },
            other => {
                error!("[Core] [run_command] Unknown error occurred: {other}");
                return Err(String::from("UNKNOWN_ERROR"));
            }
        },
    };
    let mut stdout: Vec<String> = Vec::new();
    let mut stderr: Vec<String> = Vec::new();
    let mut status = -1;
    while let Some(event) = rx.recv().await {
        match &event {
            CommandEvent::Stdout(line) => {
                stdout.push(String::from_utf8_lossy(line).to_string());
            }
            CommandEvent::Stderr(line) => {
                stderr.push(String::from_utf8_lossy(line).to_string());
            }
            CommandEvent::Terminated(payload) => {
                status = payload.code.unwrap_or(-1);
            }
            _ => {}
        }
    }
    Ok(Output {
        stdout: stdout.join("\n"),
        stderr: stderr.join("\n"),
        status,
    })
}

#[tauri::command]
#[specta::specta]
pub async fn run_cmd_commands(commands: String) -> Result<(), String> {
    info!("[Core] Running commands:\n{commands}");

    // Get the system temp directory
    let mut batch_path: PathBuf = env::temp_dir();
    // Generate a unique filename
    let batch_id = Uuid::new_v4();
    let filename = format!("oyasumi_{batch_id}.bat");
    batch_path.push(filename);

    info!("[Core] Creating batch file at: {}", batch_path.display());

    // Write the commands to the batch file
    match File::create(&batch_path).await {
        Ok(mut file) => {
            debug!("[Core] Successfully created batch file");
            if let Err(e) = file.write_all(commands.as_bytes()).await {
                error!("[Core] Failed to write to batch file: {e}");
                return Err(e.to_string());
            }
            debug!(
                "[Core] Successfully wrote {} bytes to batch file",
                commands.len()
            );

            // Ensure file is written and closed
            if let Err(e) = file.flush().await {
                error!("[Core] Failed to flush batch file: {e}");
                return Err(e.to_string());
            }
            debug!("[Core] Successfully flushed batch file to disk");
        }
        Err(e) => {
            error!("[Core] Failed to create batch file: {e}");
            return Err(e.to_string());
        }
    }

    // Verify the file exists before trying to execute it
    if !batch_path.exists() {
        error!(
            "[Core] Batch file does not exist after creation: {}",
            batch_path.display()
        );
        return Err(String::from("the batch file does not exist after creation"));
    }
    debug!(
        "[Core] Verified batch file exists: {}",
        batch_path.display()
    );

    // start the batch file through WMI
    let deadline = Instant::now() + WMI_START_TIMEOUT;
    let command_line = wmi_command_line(&batch_path);
    let wmi_start = tokio::task::spawn_blocking(move || create_process_through_wmi(&command_line));
    match tokio::time::timeout_at(deadline, wmi_start).await {
        Ok(Ok(Ok(pid))) => {
            debug!("[Core] Started cmd.exe through WMI with PID: {pid:?}");
            // WMI reports success before cmd.exe claims the batch file, and that claim can fail
            while batch_path.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        Ok(Ok(Err(e))) => warn!("[Core] Could not start cmd.exe through WMI: {e}"),
        Ok(Err(e)) => warn!("[Core] Could not start cmd.exe through WMI: {e}"),
        Err(_) => warn!("[Core] WMI did not start cmd.exe within {WMI_START_TIMEOUT:?}"),
    }

    // start it as a direct child process when WMI did not claim it
    let batch_path = match claim_for_direct_start(&batch_path) {
        Ok(Some(direct_path)) => direct_path,
        Ok(None) => {
            debug!("[Core] WMI runs the batch file");
            return Ok(());
        }
        Err(e) => {
            error!("[Core] Could not claim the batch file for a direct start: {e}");
            return Err(e.to_string());
        }
    };
    warn!("[Core] WMI did not claim the batch file, starting it directly");

    let mut cmd_builder = Command::new("cmd");
    cmd_builder.raw_arg(format!("/C \"\"{0}\" 9<\"{0}\"\"", batch_path.display()));
    // DETACHED_PROCESS would leave cmd without a console, and then it runs nothing at all
    cmd_builder.creation_flags(CREATE_NO_WINDOW);

    debug!(
        "[Core] Attempting to spawn cmd.exe process with batch file: {}",
        batch_path.to_str().unwrap()
    );

    match cmd_builder.spawn() {
        Ok(child) => {
            debug!(
                "[Core] Successfully spawned cmd.exe process with PID: {:?}",
                child.id()
            );
            Ok(())
        }
        Err(e) => {
            error!("[Core] Failed to spawn cmd.exe process: {e}");
            error!("[Core] Error kind: {:?}", e.kind());

            // Additional debug information
            match e.kind() {
                std::io::ErrorKind::NotFound => {
                    error!("[Core] cmd.exe not found - this should not happen on Windows");
                }
                std::io::ErrorKind::PermissionDenied => {
                    error!("[Core] Permission denied when trying to execute cmd.exe");
                    error!("[Core] This might be due to security policies or antivirus software");
                }
                std::io::ErrorKind::InvalidInput => {
                    error!("[Core] Invalid input provided to cmd.exe");
                    error!("[Core] Batch file path: {}", batch_path.display());
                }
                _ => {
                    error!("[Core] Unexpected error kind: {:?}", e.kind());
                }
            }
            Err(e.to_string())
        }
    }
}

/// Builds the command that claims the batch file by renaming it, then runs it.
/// `claim_for_direct_start` renames the same file, so only one of the two starts can run it.
fn wmi_command_line(batch_path: &Path) -> String {
    let wmi_path = claimed_path(batch_path, "wmi");
    // cmd /C strips the first and last quote, so the outer pair keeps the quoted paths intact
    // cmd rereads the batch between lines, so 9< holds it open against startup cleanup
    format!(
        "cmd.exe /C \"ren \"{}\" \"{}\" && \"{2}\" 9<\"{2}\"\"",
        batch_path.display(),
        wmi_path.file_name().unwrap_or_default().to_string_lossy(),
        wmi_path.display()
    )
}

/// Claims the batch file for a direct start. `None` means that the WMI start claimed it first.
fn claim_for_direct_start(batch_path: &Path) -> std::io::Result<Option<PathBuf>> {
    let direct_path = claimed_path(batch_path, "direct");
    match std::fs::rename(batch_path, &direct_path) {
        Ok(()) => Ok(Some(direct_path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn claimed_path(batch_path: &Path, claimant: &str) -> PathBuf {
    let stem = batch_path.file_stem().unwrap_or_default().to_string_lossy();
    batch_path.with_file_name(format!("{stem}_{claimant}.bat"))
}

/// Starts `command_line` in a hidden console through WMI, in OyasumiVR's current directory.
/// Steam counts every descendant of OyasumiVR as OyasumiVR, but not a process that WMI creates.
/// Once this returns Ok the process exists, even when its PID could not be read.
fn create_process_through_wmi(command_line: &str) -> windows::core::Result<Option<u32>> {
    unsafe {
        // connect to the local WMI service
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
        let empty = BSTR::new();
        let services = locator.ConnectServer(
            &BSTR::from("ROOT\\CIMV2"),
            &empty,
            &empty,
            &empty,
            WBEM_FLAG_CONNECT_USE_MAX_WAIT.0,
            &empty,
            None,
        )?;
        // Win32_Process.Create needs the impersonate level, COM defaults to identify
        CoSetProxyBlanket(
            &services,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            None,
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )?;

        // fill in the parameters of Win32_Process.Create
        let startup = wmi_class(&services, "Win32_ProcessStartup")?.SpawnInstance(0)?;
        startup.Put(w!("ShowWindow"), 0, &VARIANT::from(SW_HIDE.0), 0)?;
        let mut in_signature = None;
        wmi_class(&services, "Win32_Process")?.GetMethod(
            w!("Create"),
            0,
            &mut in_signature,
            std::ptr::null_mut(),
        )?;
        let params = in_signature
            .ok_or_else(windows::core::Error::empty)?
            .SpawnInstance(0)?;
        params.Put(w!("CommandLine"), 0, &VARIANT::from(command_line), 0)?;
        if let Ok(cwd) = env::current_dir() {
            params.Put(
                w!("CurrentDirectory"),
                0,
                &VARIANT::from(BSTR::from_wide(
                    &cwd.as_os_str().encode_wide().collect::<Vec<_>>(),
                )),
                0,
            )?;
        }
        params.Put(
            w!("ProcessStartupInformation"),
            0,
            &VARIANT::from(startup.cast::<IUnknown>()?),
            0,
        )?;

        // start the process
        let mut output = None;
        services.ExecMethod(
            &BSTR::from("Win32_Process"),
            &BSTR::from("Create"),
            WBEM_FLAG_RETURN_WBEM_COMPLETE,
            None,
            &params,
            Some(&mut output),
            None,
        )?;
        let output = output.ok_or_else(windows::core::Error::empty)?;
        let return_value = wmi_property_i32(&output, w!("ReturnValue"))?;
        if return_value != 0 {
            return Err(windows::core::Error::new(
                E_FAIL,
                format!("Win32_Process.Create returned {return_value}"),
            ));
        }
        Ok(wmi_property_i32(&output, w!("ProcessId"))
            .ok()
            .map(|pid| pid as u32))
    }
}

unsafe fn wmi_class(
    services: &IWbemServices,
    name: &str,
) -> windows::core::Result<IWbemClassObject> {
    let mut class = None;
    services.GetObject(
        &BSTR::from(name),
        WBEM_FLAG_RETURN_WBEM_COMPLETE,
        None,
        Some(&mut class),
        None,
    )?;
    class.ok_or_else(windows::core::Error::empty)
}

unsafe fn wmi_property_i32(object: &IWbemClassObject, name: PCWSTR) -> windows::core::Result<i32> {
    let mut value = VARIANT::default();
    object.Get(name, 0, &mut value, None, None)?;
    i32::try_from(&value)
}

#[tauri::command]
#[specta::specta]
pub async fn show_in_folder(path: String) {
    let handle = TAURI_APP_HANDLE.lock().await;
    handle
        .as_ref()
        .unwrap()
        .shell()
        .command("explorer")
        .args(["/select,", &path]) // The comma after select is not a typo
        .spawn()
        .unwrap();
}

#[tauri::command]
#[specta::specta]
pub async fn set_windows_power_policy(guid: String) {
    let guid = guid.to_uppercase();
    let parsed_guid = match crate::utils::serialization::string_to_guid(&guid) {
        Ok(g) => g,
        Err(e) => {
            error!("[Core] Could not parse GUID in set_windows_power_policy \"{guid}\": {e}");
            return;
        }
    };
    info!("[Core] Setting Windows power policy to \"{guid}\" plan");
    super::set_windows_power_policy(&parsed_guid);
}

#[tauri::command]
#[specta::specta]
pub async fn active_windows_power_policy() -> Option<WindowsPowerPolicy> {
    let guid = super::active_windows_power_policy();
    guid?;
    let guid = guid.unwrap();
    let name = get_friendly_name_for_windows_power_policy(&guid);
    Some(WindowsPowerPolicy {
        guid: crate::utils::serialization::guid_to_string(&guid),
        name: name.unwrap_or(String::from("Unknown Policy")),
    })
}

#[tauri::command]
#[specta::specta]
pub async fn get_windows_power_policies() -> Vec<WindowsPowerPolicy> {
    let mut policies = Vec::new();
    let schemes = super::get_windows_power_policies();
    for scheme in schemes {
        let name = get_friendly_name_for_windows_power_policy(&scheme);
        policies.push(WindowsPowerPolicy {
            guid: crate::utils::serialization::guid_to_string(&scheme),
            name: name.unwrap_or(String::from("Unknown Policy")),
        });
    }
    policies
}

#[tauri::command]
#[specta::specta]
pub async fn windows_is_elevated() -> bool {
    is_elevated()
}

#[tauri::command]
#[specta::specta]
pub async fn windows_shutdown(
    message: String,
    timeout: u32,
    force_close_apps: bool,
) -> Result<(), String> {
    system_shutdown::shutdown_with_message(&message, timeout, force_close_apps)
        .map_err(|e| power_command_error("shut down", e))
}

#[tauri::command]
#[specta::specta]
pub async fn windows_reboot(
    message: String,
    timeout: u32,
    force_close_apps: bool,
) -> Result<(), String> {
    system_shutdown::reboot_with_message(&message, timeout, force_close_apps)
        .map_err(|e| power_command_error("restart", e))
}

#[tauri::command]
#[specta::specta]
pub async fn windows_sleep() -> Result<(), String> {
    system_shutdown::sleep().map_err(|e| power_command_error("sleep", e))
}

#[tauri::command]
#[specta::specta]
pub async fn windows_hibernate() -> Result<(), String> {
    system_shutdown::hibernate().map_err(|e| power_command_error("hibernate", e))
}

#[tauri::command]
#[specta::specta]
pub async fn windows_logout() -> Result<(), String> {
    system_shutdown::logout().map_err(|e| power_command_error("log out", e))
}

fn power_command_error(action: &str, e: std::io::Error) -> String {
    error!("[Core] Could not {action} Windows: {e}");
    e.to_string()
}

#[tauri::command]
#[specta::specta]
pub async fn get_audio_devices(refresh: bool) -> Vec<AudioDeviceDto> {
    let manager_guard = super::AUDIO_DEVICE_MANAGER.lock().await;
    let manager = match manager_guard.as_ref() {
        Some(m) => m,
        None => {
            error!(
                "[Core] Could not get audio devices, as audio device manager was not initialized"
            );
            return vec![];
        }
    };
    if refresh {
        if let Err(e) = manager.refresh_audio_devices().await {
            error!("[Core] Failed to refresh audio devices: {e}");
        }
    }
    manager.get_devices().await
}

#[tauri::command]
#[specta::specta]
pub async fn set_audio_device_volume(device_id: String, volume: f32) -> Result<(), String> {
    let manager_guard = super::AUDIO_DEVICE_MANAGER.lock().await;
    let Some(manager) = manager_guard.as_ref() else {
        error!(
            "[Core] Could not set audio device volume, as audio device manager was not initialized"
        );
        return Err(String::from("NOT_INITIALIZED"));
    };
    manager.set_volume(device_id, volume).await
}

#[tauri::command]
#[specta::specta]
pub async fn set_audio_device_mute(device_id: String, mute: bool) -> Result<(), String> {
    let manager_guard = super::AUDIO_DEVICE_MANAGER.lock().await;
    let Some(manager) = manager_guard.as_ref() else {
        error!("[Core] Could not set audio device mute state, as audio device manager was not initialized");
        return Err(String::from("NOT_INITIALIZED"));
    };
    manager.set_mute(device_id, mute).await
}

#[tauri::command]
#[specta::specta]
pub async fn set_hardware_mic_activity_enabled(enabled: bool) {
    let manager_guard = super::AUDIO_DEVICE_MANAGER.lock().await;
    let manager = match manager_guard.as_ref() {
        Some(m) => m,
        None => {
            error!(
              "[Core] Could not enable/disable hardware mic activation, as audio device manager was not initialized"
          );
            return;
        }
    };
    manager.set_mic_activity_enabled(enabled).await;
}

#[tauri::command]
#[specta::specta]
pub async fn set_hardware_mic_activivation_threshold(threshold: f32) {
    let manager_guard = super::AUDIO_DEVICE_MANAGER.lock().await;
    let manager = match manager_guard.as_ref() {
        Some(m) => m,
        None => {
            error!(
              "[Core] Could not set the hardware mic activation threshold, as audio device manager was not initialized"
          );
            return;
        }
    };
    manager.set_mic_activation_threshold(threshold).await;
}

#[tauri::command]
#[specta::specta]
pub async fn set_mic_activity_device_id(device_id: Option<String>) {
    let manager_guard = super::AUDIO_DEVICE_MANAGER.lock().await;
    let manager = match manager_guard.as_ref() {
        Some(m) => m,
        None => {
            error!(
              "[Core] Could not set active capture device ID, as audio device manager was not initialized"
          );
            return;
        }
    };
    manager.set_mic_activity_device_id(device_id).await;
}

#[tauri::command]
#[specta::specta]
pub async fn is_elevation_security_disabled() -> bool {
    crate::os::elevation::is_elevation_security_disabled()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a batch file that adds one line to `runs.txt`, in a folder cmd has to quote.
    fn batch_file() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::Builder::new()
            .prefix("batch & (test) ")
            .tempdir()
            .unwrap();
        let batch_path = dir.path().join("oyasumi_test.bat");
        std::fs::write(&batch_path, "@echo run>>\"%~dp0runs.txt\"\r\n").unwrap();
        let runs_path = dir.path().join("runs.txt");
        (dir, batch_path, runs_path)
    }

    /// Runs the WMI command line the way WMI does, and waits for it to exit.
    fn run_wmi_command_line(command_line: &str) {
        let args = command_line.strip_prefix("cmd.exe ").unwrap();
        Command::new("cmd.exe")
            .raw_arg(args)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .unwrap();
    }

    #[test]
    fn a_batch_file_the_wmi_start_claimed_is_not_started_directly() {
        let (_dir, batch_path, runs_path) = batch_file();

        run_wmi_command_line(&wmi_command_line(&batch_path));

        assert_eq!(std::fs::read_to_string(runs_path).unwrap(), "run\r\n");
        assert_eq!(claim_for_direct_start(&batch_path).unwrap(), None);
    }

    #[test]
    fn a_late_wmi_start_does_not_run_a_batch_file_the_direct_start_claimed() {
        let (_dir, batch_path, runs_path) = batch_file();
        let command_line = wmi_command_line(&batch_path);

        let direct_path = claim_for_direct_start(&batch_path).unwrap().unwrap();
        run_wmi_command_line(&command_line);

        assert!(direct_path.exists());
        assert!(!runs_path.exists());
    }

    #[test]
    fn a_batch_file_that_cannot_be_claimed_is_an_error() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_dir, batch_path, runs_path) = batch_file();
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&batch_path)
            .unwrap();

        run_wmi_command_line(&wmi_command_line(&batch_path));

        assert!(!runs_path.exists());
        assert!(claim_for_direct_start(&batch_path).is_err());
    }
}
