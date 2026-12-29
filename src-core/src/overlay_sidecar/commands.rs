use crate::{
    globals::{OVERLAY_SIDECAR_GRPC_DEV_PORT, OVERLAY_SIDECAR_GRPC_WEB_DEV_PORT},
    utils::models::OverlaySidecarMode,
    Models::oyasumi_core::OverlaySidecarStartArgs,
};
use log::info;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static DEV_SIDECAR_WATCHER_RUNNING: AtomicBool = AtomicBool::new(false);

/// Lets the sidecar run whenever SteamVR does, and restarts one that is already running.
#[tauri::command]
#[specta::specta]
pub async fn start_overlay_sidecar(gpu_acceleration: bool) {
    crate::openvr::DASHBOARD_GPU_ACCELERATION.store(gpu_acceleration, Ordering::Release);
    match crate::utils::cli_sidecar_overlay_mode().await {
        // in release mode the sidecar follows SteamVR
        OverlaySidecarMode::Release => {
            let mut sidecar_manager_guard = super::SIDECAR_MANAGER.lock().await;
            let sidecar_manager = sidecar_manager_guard.as_mut().unwrap();
            sidecar_manager
                .set_arg("--disable-gpu-acceleration", !gpu_acceleration, true)
                .await;
            if sidecar_manager.is_launched().await {
                sidecar_manager.start_or_restart().await;
            }
            drop(sidecar_manager_guard);
            super::follow_steamvr();
        }
        // in development mode the sidecar is started manually, so wait for it to appear
        OverlaySidecarMode::Dev => {
            if DEV_SIDECAR_WATCHER_RUNNING.swap(true, Ordering::SeqCst) {
                return;
            }
            tokio::spawn(async move {
                info!(
                    "[Core] Waiting for the OVERLAY sidecar to start on port {OVERLAY_SIDECAR_GRPC_DEV_PORT}"
                );
                loop {
                    // only announce the sidecar once its GRPC port accepts connections
                    let reachable = tokio::net::TcpStream::connect((
                        "127.0.0.1",
                        OVERLAY_SIDECAR_GRPC_DEV_PORT,
                    ))
                    .await
                    .is_ok();
                    if reachable
                        && super::handle_overlay_sidecar_start(&OverlaySidecarStartArgs {
                            pid: 0,
                            grpc_port: OVERLAY_SIDECAR_GRPC_DEV_PORT as u32,
                            grpc_web_port: OVERLAY_SIDECAR_GRPC_WEB_DEV_PORT as u32,
                        })
                        .await
                        .is_ok()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                DEV_SIDECAR_WATCHER_RUNNING.store(false, Ordering::SeqCst);
            });
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn overlay_sidecar_get_grpc_web_port() -> Option<u32> {
    let manager_guard = super::SIDECAR_MANAGER.lock().await;
    let manager = manager_guard.as_ref();
    match manager {
        Some(manager) => {
            let grpc_web_port = manager.grpc_web_port.lock().await;
            grpc_web_port.as_ref().map(|grpc_web_port| *grpc_web_port)
        }
        None => None,
    }
}

#[tauri::command]
#[specta::specta]
pub async fn overlay_sidecar_get_grpc_port() -> Option<u32> {
    let manager_guard = super::SIDECAR_MANAGER.lock().await;
    let manager = manager_guard.as_ref();
    match manager {
        Some(manager) => {
            let grpc_port = manager.grpc_port.lock().await;
            grpc_port.as_ref().map(|grpc_port| *grpc_port)
        }
        None => None,
    }
}
