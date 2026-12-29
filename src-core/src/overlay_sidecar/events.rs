use serde::Serialize;
use specta::Type;
use tauri_specta::Event;

/// Carries the sidecar's gRPC-web port.
#[derive(Serialize, Clone, Type, Event)]
pub struct OverlaySidecarStartedEvent(pub u32);

/// Whether the sidecar failed to start or died, rather than being stopped on purpose.
#[derive(Serialize, Clone, Type, Event)]
pub struct OverlaySidecarStoppedEvent(pub bool);
