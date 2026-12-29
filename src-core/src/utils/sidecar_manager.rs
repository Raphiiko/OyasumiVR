use log::{error, info, warn};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};

// Liveness check for a process we did not spawn ourselves, and therefore have no Child
// handle for. Opening a handle by pid is authoritative, unlike scanning the process table.
fn process_is_running(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
    const SYNCHRONIZE: u32 = 0x0010_0000;
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let running = WaitForSingleObject(handle, 0) != WAIT_OBJECT_0;
        CloseHandle(handle);
        running
    }
}

/// How long a sidecar gets to exit after it acknowledges a stop. The elevated sidecar answers the
/// request before it exits, so the answer arrives while the process is still alive.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Waits for a process to exit, up to `grace`. True when it is gone.
async fn wait_for_exit(pid: u32, grace: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        if !process_is_running(pid) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Resolves a configured sidecar path for the shell, which needs an absolute path and backslashes
/// where `Command` accepts neither.
fn absolute(path: &std::path::Path) -> std::path::PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let base = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf));
    let joined = match base {
        Some(base) => base.join(path),
        None => path.to_path_buf(),
    };
    // the configured directories use forward slashes
    std::path::PathBuf::from(joined.to_string_lossy().replace('/', "\\"))
}

/// How long the task path is given to produce a sidecar that reports in. Staging and verifying the
/// sidecar usually takes seconds, but a freshly staged exe can take over 20 seconds to start.
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(60);

const LAUNCH_RETRY_INTERVALS: [Duration; 9] = [
    Duration::from_millis(100),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

/// What a start attempt did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartOutcome {
    Started,
    /// A sidecar was already starting or running, so this call had nothing to do.
    AlreadyRunning,
    /// The user dismissed the UAC prompt on the direct elevation path.
    Declined,
    Failed,
}

impl StartOutcome {
    /// Whether a sidecar is on its way, which is what a caller asking for one cares about.
    pub fn is_on_its_way(self) -> bool {
        matches!(self, StartOutcome::Started | StartOutcome::AlreadyRunning)
    }
}

/// How a sidecar gets started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidecarLaunch {
    /// Plain child process.
    Spawn,
    /// Through the privileged launcher's scheduled task. Elevated, no prompt.
    ScheduledTask,
    /// Directly, with a UAC prompt on every launch.
    ElevatedSpawn,
}

#[derive(Clone)]
#[readonly::make]
pub struct SidecarManager {
    pub sidecar_id: String,
    pub exe_file: String,
    pub exe_dir: String,
    pub grpc_port: Arc<Mutex<Option<u32>>>,
    pub grpc_web_port: Arc<Mutex<Option<u32>>>,
    pub active: Arc<Mutex<bool>>,
    pub started: Arc<Mutex<bool>>,
    pub sidecar_pid: Arc<Mutex<Option<u32>>>,
    pub sidecar_child: Arc<Mutex<Option<std::process::Child>>>,
    /// The generation of the watcher that owns the slot, if any.
    pub watching: Arc<Mutex<Option<u64>>>,
    /// Receives true when the sidecar failed to start or died, false when it was stopped on purpose.
    pub on_stop_tx: mpsc::Sender<bool>,
    pub expected_stop: Arc<AtomicBool>,
    pub auto_restart: bool,
    pub args: Arc<Mutex<Vec<String>>>,
    pub restart_requested: Arc<tokio::sync::Notify>,
    pub launching: Arc<Mutex<()>>,
    pub launch: SidecarLaunch,
    /// Incremented on every launch. A watcher only touches shared state while its own generation
    /// is current, so a stop and a quick restart cannot have the old watcher clear the new state.
    pub generation: Arc<std::sync::atomic::AtomicU64>,
}

impl SidecarManager {
    pub fn new(
        sidecar_id: String,
        exe_dir: String,
        exe_file: String,
        on_stop_tx: mpsc::Sender<bool>,
        auto_restart: bool,
        args: Vec<String>,
        launch: SidecarLaunch,
    ) -> Self {
        Self {
            sidecar_id,
            exe_file,
            exe_dir,
            grpc_port: Arc::new(Mutex::new(None)),
            grpc_web_port: Arc::new(Mutex::new(None)),
            active: Arc::new(Mutex::new(false)),
            started: Arc::new(Mutex::new(false)),
            sidecar_pid: Arc::new(Mutex::new(None)),
            sidecar_child: Arc::new(Mutex::new(None)),
            watching: Arc::new(Mutex::new(None)),
            on_stop_tx,
            expected_stop: Arc::new(AtomicBool::new(false)),
            auto_restart,
            args: Arc::new(Mutex::new(args)),
            restart_requested: Arc::new(tokio::sync::Notify::new()),
            launching: Arc::new(Mutex::new(())),
            launch,
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    pub async fn set_arg(&mut self, arg: &str, value: bool, unique: bool) {
        let mut args_guard = self.args.lock().await;
        let arg = String::from(arg);
        if value {
            if !unique || !args_guard.contains(&arg) {
                args_guard.push(arg);
            }
        } else if let Some(index) = args_guard.iter().position(|x| *x == arg) {
            args_guard.remove(index);
        }
    }

    #[allow(dead_code)]
    pub async fn set_args(&mut self, args: Vec<String>) {
        *self.args.lock().await = args;
    }

    pub async fn start_or_restart(&mut self) {
        // Wait out a launch that is already in flight, so that its process cannot escape the
        // kill below and keep running with the arguments it was given.
        let watcher_is_current = {
            let _launching = self.launching.lock().await;
            let mut sidecar_child = self.sidecar_child.lock().await;
            if let Some(sidecar_child) = sidecar_child.as_mut() {
                info!(
                    "[Core] Killing running {} sidecar to prepare for restart...",
                    self.sidecar_id
                );
                match sidecar_child.kill() {
                    Ok(()) => self.expected_stop.store(true, Ordering::Relaxed),
                    Err(e) => {
                        error!("[Core] Failed to kill {} sidecar: {}", self.sidecar_id, e)
                    }
                }
            }
            let generation = self.generation.load(Ordering::Relaxed);
            *self.watching.lock().await == Some(generation)
        };
        // A watcher on this generation picks the restart up by itself. Starting one here as well
        // would leave two processes and two watchers running alongside each other. A watcher from
        // an earlier launch does not count: it exits on the generation instead of restarting.
        if watcher_is_current {
            self.restart_requested.notify_one();
        } else {
            self._start_internal(None).await;
        }
    }

    /// On the scheduled task path a `Started` outcome means the task was asked to run. The
    /// sidecar reports in later, and only that says it exists.
    pub async fn start(&mut self) -> StartOutcome {
        self._start_internal(None).await
    }

    /// Whether this sidecar has been launched and not stopped since, which stays true while a
    /// crashed one waits to be relaunched.
    pub async fn is_launched(&self) -> bool {
        *self.watching.lock().await == Some(self.generation.load(Ordering::Relaxed))
    }

    /// A watcher relaunching its sidecar passes its own generation as `relaunch_of`.
    async fn _start_internal(&mut self, relaunch_of: Option<u64>) -> StartOutcome {
        // held until the new process is stored, so start_or_restart cannot miss it
        let _launching = self.launching.lock().await;
        let relaunch = relaunch_of.is_some();
        // the sidecar was stopped or launched anew while its watcher waited to retry
        if relaunch_of.is_some_and(|g| g != self.generation.load(Ordering::Relaxed)) {
            return StartOutcome::Failed;
        }
        let core_grpc_port_guard = crate::grpc::SERVER_PORT.lock().await;
        let core_grpc_port = match core_grpc_port_guard.as_ref() {
            Some(port) => *port,
            None => return StartOutcome::Failed,
        };
        drop(core_grpc_port_guard);
        // Decided under the launch lock, so two callers cannot both read "not active" and have one
        // of them told its launch failed.
        if !relaunch && *self.active.lock().await {
            return StartOutcome::AlreadyRunning;
        }
        *self.active.lock().await = true;
        // Not on a relaunch: the watcher performing it keeps the generation it started with.
        if !relaunch {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        info!(
            "[Core] {} {} sidecar...",
            match relaunch {
                true => "Restarting",
                false => "Starting",
            },
            self.sidecar_id
        );
        let exe_file = self.exe_file.clone();
        let exe_dir = self.exe_dir.clone();
        let exe_path = std::path::Path::new(&exe_dir).join(&exe_file);
        let mut args = vec![
            format!("--core-grpc-port={core_grpc_port}"),
            format!("--core-pid={}", std::process::id()),
        ];
        {
            let extra_args = self.args.lock().await;
            for arg in extra_args.iter() {
                args.push(arg.clone());
            }
        }
        // the task takes no arguments, so the sidecar reads these from the handshake instead
        if self.launch == SidecarLaunch::ScheduledTask {
            return self.start_through_task(core_grpc_port, &args).await;
        }

        let mut declined = false;
        let launch_result = match self.launch {
            SidecarLaunch::ElevatedSpawn => {
                let exe = absolute(&exe_path);
                let arguments = args.join(" ");
                crate::utils::send_event(
                    crate::elevated_sidecar::events::ElevationPromptShownEvent,
                )
                .await;
                let joined = tokio::task::spawn_blocking(move || {
                    crate::elevated_sidecar::elevate::spawn(&exe, &arguments)
                })
                .await;
                match joined {
                    Ok(Ok(pid)) => Ok((pid, None)),
                    // kept apart from a failure: the user said no, so asking again is wrong
                    Ok(Err(crate::elevated_sidecar::elevate::ElevateError::Declined)) => {
                        declined = true;
                        Err("the user dismissed the prompt".to_string())
                    }
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(e) => Err(e.to_string()),
                }
            }
            _ => std::process::Command::new(&exe_path)
                .current_dir(exe_dir)
                .args(args)
                .spawn()
                .map(|child| (child.id(), Some(child)))
                .map_err(|e| e.to_string()),
        };

        let (child_pid, child) = match launch_result {
            Ok(started) => started,
            Err(e) => {
                error!(
                    "[Core] Could not start {} sidecar ({}): {}",
                    self.sidecar_id,
                    exe_path.display(),
                    e
                );
                *self.active.lock().await = false;
                let _ = self.on_stop_tx.send(true).await;
                // a launch that never happened still needs a watcher, or it is never retried
                if !relaunch {
                    self.ensure_watcher().await;
                }
                return match declined {
                    true => StartOutcome::Declined,
                    false => StartOutcome::Failed,
                };
            }
        };
        *self.sidecar_pid.lock().await = Some(child_pid);
        *self.sidecar_child.lock().await = child;
        if !relaunch {
            self.ensure_watcher().await;
        }
        StartOutcome::Started
    }

    /// Starts a watcher unless one already watches this launch. A watcher from an earlier launch
    /// does not count: it may still be polling a process that outlived the launch it belongs to,
    /// and it exits on the generation rather than adopting the new one.
    async fn ensure_watcher(&self) {
        let generation = self.generation.load(Ordering::Relaxed);
        let mut watching = self.watching.lock().await;
        if *watching == Some(generation) {
            return;
        }
        *watching = Some(generation);
        drop(watching);
        self.watch_process(generation);
    }

    /// Writes the handshake, starts the task, and returns without waiting for the sidecar.
    ///
    /// Must not wait: callers hold the module level `SIDECAR_MANAGER` lock, which the gRPC handler
    /// delivering the start signal also needs. `handle_start_signal` records the pid and starts the
    /// watcher.
    async fn start_through_task(&self, core_grpc_port: u32, args: &[String]) -> StartOutcome {
        let Some(sidecar_path) = crate::elevated_sidecar::launcher::bundled_sidecar() else {
            error!("[Core] Cannot find the bundled elevated sidecar");
            *self.active.lock().await = false;
            let _ = self.on_stop_tx.send(false).await;
            return StartOutcome::Failed;
        };
        let handshake = oyasumivr_shared::handshake::Handshake::new(
            core_grpc_port,
            std::process::id(),
            sidecar_path,
            args.iter().any(|arg| arg == "--error-reporting-enabled"),
        );
        if let Err(e) = handshake.write() {
            error!("[Core] Could not write the elevated sidecar handshake: {e}");
            *self.active.lock().await = false;
            let _ = self.on_stop_tx.send(false).await;
            return StartOutcome::Failed;
        }
        if let Err(e) = crate::elevated_sidecar::launcher::trigger() {
            error!("[Core] Could not start the privileged launcher task: {e}");
            *self.active.lock().await = false;
            let _ = self.on_stop_tx.send(false).await;
            return StartOutcome::Failed;
        }
        self.give_up_if_the_sidecar_never_reports_in();
        StartOutcome::Started
    }

    /// Clears `active` when no sidecar ever reports in, which nothing else does on the task path
    /// because there is no child process to watch until then.
    fn give_up_if_the_sidecar_never_reports_in(&self) {
        let manager = self.clone();
        let generation = self.generation.load(Ordering::Relaxed);
        tokio::spawn(async move {
            tokio::time::sleep(GIVE_UP_AFTER).await;
            if manager.generation.load(Ordering::Relaxed) != generation {
                return;
            }
            if *manager.started.lock().await {
                return;
            }
            let mut active = manager.active.lock().await;
            if !*active {
                return;
            }
            *active = false;
            drop(active);
            let launcher_said = crate::elevated_sidecar::launcher::last_launcher_result()
                .map(crate::elevated_sidecar::launcher::describe_launcher_result)
                .unwrap_or("no result from the launcher");
            error!(
                "[Core] The {} sidecar never reported in: {}",
                manager.sidecar_id, launcher_said
            );
            let _ = manager.on_stop_tx.send(true).await;
        });
    }

    /// Stops the sidecar and leaves the manager idle, so the next start is accepted.
    pub async fn stop_and_stay_stopped(&mut self) {
        // held so a launch in flight cannot store its process into a manager that believes it is
        // idle, the way `start_or_restart` relies on
        let _launching = self.launching.lock().await;
        self.expected_stop.store(true, Ordering::Relaxed);
        if let Some(child) = self.sidecar_child.lock().await.as_mut() {
            let _ = child.kill();
        } else if let Some(pid) = *self.sidecar_pid.lock().await {
            // an elevated sidecar cannot be terminated from here, so all this can do is report
            if pid != 0 && !wait_for_exit(pid, STOP_GRACE).await {
                warn!(
                    "[Core] {} sidecar (pid {}) did not exit within {:?} of being asked to stop",
                    self.sidecar_id, pid, STOP_GRACE
                );
            }
        }
        // Cleared so a restart is not rejected for carrying a different pid than this one.
        *self.sidecar_pid.lock().await = None;
        *self.sidecar_child.lock().await = None;
        *self.grpc_port.lock().await = None;
        *self.grpc_web_port.lock().await = None;
        *self.active.lock().await = false;
        *self.started.lock().await = false;
        self.generation.fetch_add(1, Ordering::Relaxed);
        // wakes a watcher that waits to retry, so it sees the new generation and exits
        self.restart_requested.notify_waiters();
        // Consumed here: the watcher this fenced off never reaches the swap below.
        self.expected_stop.store(false, Ordering::Relaxed);
        drop(_launching);
        // Sent here for the same reason. Without it the gRPC client is never dropped and the UI is
        // never told, so both keep treating a stopped sidecar as running.
        let _ = self.on_stop_tx.send(false).await;
    }

    // The sidecar process is running, and the sidecar has signalled it has started
    pub async fn has_started(&self) -> bool {
        *self.started.lock().await
    }

    pub async fn handle_start_signal(
        &self,
        grpc_port: Option<u32>,
        grpc_web_port: Option<u32>,
        pid: u32,
    ) -> bool {
        // pid == 0 means that we are assuming the sidecar is running in development mode.
        if pid != 0 {
            // anyone can trigger the task, so a sidecar we did not ask for is refused
            if !*self.active.lock().await {
                warn!(
                    "[Core] Ignoring start signal for {} sidecar with pid {} because it is not active",
                    self.sidecar_id, pid
                );
                return false;
            }
            // no pid yet on the task path, so None here means this signal is the one we asked for
            let current_pid = *self.sidecar_pid.lock().await;
            if let Some(current_pid) = current_pid {
                if current_pid != pid {
                    warn!("[Core] Ignoring start signal for {} sidecar with pid {} because another {} sidecar is already running with pid {}", self.sidecar_id, pid, self.sidecar_id, current_pid);
                    return false;
                }
            }
        } else {
            // We already expect it to run in development mode
            *self.active.lock().await = true;
        }
        // Store started state
        *self.started.lock().await = true;
        // Update the known pid
        *self.sidecar_pid.lock().await = Some(pid);
        // first sight of the pid on the task path, so it needs a watcher or its death goes unseen
        if pid != 0 {
            self.ensure_watcher().await;
        }
        // Store the GRPC ports
        *self.grpc_port.lock().await = grpc_port;
        *self.grpc_web_port.lock().await = grpc_web_port;
        info!(
            "[Core] Detected start of {} sidecar (pid={}, grpc_port={:?}, grpc_web_port={:?})",
            self.sidecar_id, pid, grpc_port, grpc_web_port
        );
        true
    }

    fn watch_process(&self, generation: u64) {
        let mut manager = self.clone();

        tokio::spawn(async move {
            let last_retry_interval = LAUNCH_RETRY_INTERVALS.len() - 1;
            let mut retries = 0;
            loop {
                // A pid of 0 means the last launch attempt failed, so there is nothing to
                // watch and we go straight to backing off and trying again.
                let pid = (*manager.sidecar_pid.lock().await).unwrap_or(0);
                if pid != 0 {
                    let mut alive_polls: u32 = 0;
                    loop {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let exited = {
                            let mut child_guard = manager.sidecar_child.lock().await;
                            match child_guard.as_mut() {
                                Some(child) => {
                                    child.try_wait().map(|s| s.is_some()).unwrap_or(true)
                                }
                                None => !process_is_running(pid),
                            }
                        };
                        if exited {
                            break;
                        }
                        // Only consider the sidecar stable (and reset the restart backoff)
                        // once it has stayed alive for a while, so that a sidecar that
                        // repeatedly crashes shortly after starting doesn't get restarted
                        // every few seconds indefinitely.
                        alive_polls += 1;
                        if alive_polls >= 20 {
                            retries = 0;
                        }
                    }
                    let unexpected = {
                        // Held across the clearing, so a launch cannot start between the check and
                        // the last write and end up with its state wiped.
                        let _launching = manager.launching.lock().await;
                        if manager.generation.load(Ordering::Relaxed) != generation {
                            // A stop or a newer launch already took over this state.
                            break;
                        }
                        *manager.sidecar_pid.lock().await = None;
                        *manager.sidecar_child.lock().await = None;
                        *manager.grpc_port.lock().await = None;
                        *manager.grpc_web_port.lock().await = None;
                        *manager.active.lock().await = false;
                        *manager.started.lock().await = false;
                        // read under the lock, because a stop resets it
                        !manager.expected_stop.swap(false, Ordering::Relaxed)
                    };
                    info!(
                        "[Core] {} sidecar has stopped (pid={})",
                        manager.sidecar_id, pid
                    );
                    // sent outside the launch lock: a full channel would otherwise hold it
                    let _ = manager.on_stop_tx.send(unexpected).await;
                }
                if !manager.auto_restart {
                    break;
                }
                // an explicit restart request must not wait out the backoff
                tokio::select! {
                    _ = tokio::time::sleep(LAUNCH_RETRY_INTERVALS[retries]) => {
                        retries = (retries + 1).min(last_retry_interval);
                    }
                    _ = manager.restart_requested.notified() => {
                        retries = 0;
                    }
                }
                manager._start_internal(Some(generation)).await;
                if manager.generation.load(Ordering::Relaxed) != generation {
                    break;
                }
            }
            // Only if this watcher still owns the slot. A later launch has its own watcher.
            let mut watching = manager.watching.lock().await;
            if *watching == Some(generation) {
                *watching = None;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::absolute;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn waiting_on_a_process_that_is_gone_returns_at_once() {
        // a pid this high is not a live process, so the wait must not burn its grace period
        let started = std::time::Instant::now();
        assert!(super::wait_for_exit(0xFFFF_FFF0, std::time::Duration::from_secs(5)).await);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_on_a_process_that_stays_gives_up() {
        let started = tokio::time::Instant::now();
        // our own process outlives the grace, which is the sidecar that ignored the stop
        assert!(
            !super::wait_for_exit(std::process::id(), std::time::Duration::from_millis(150)).await
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(150));
    }

    #[test]
    fn sidecar_paths_resolve_relative_paths_and_preserve_absolute_paths() {
        let resolved = absolute(Path::new("resources/elevated-sidecar/sidecar.exe"));
        let expected = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(r"resources\elevated-sidecar\sidecar.exe");
        assert_eq!(resolved, expected);
        let text = resolved.to_string_lossy();
        assert!(!text.contains('/'), "forward slashes left in {text}");
        assert!(
            text.ends_with(r"resources\elevated-sidecar\sidecar.exe"),
            "{text}"
        );
        let given = Path::new(r"C:\Program Files\OyasumiVR\x.exe");
        assert_eq!(absolute(given), given);
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_clears_the_pid_and_moves_the_generation_on() {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut manager = super::SidecarManager::new(
            "TEST".to_string(),
            "resources/".to_string(),
            "x.exe".to_string(),
            tx,
            false,
            vec![],
            super::SidecarLaunch::ScheduledTask,
        );
        *manager.sidecar_pid.lock().await = Some(4321);
        *manager.active.lock().await = true;
        *manager.started.lock().await = true;
        *manager.grpc_port.lock().await = Some(1);
        *manager.grpc_web_port.lock().await = Some(2);
        let before = manager
            .generation
            .load(std::sync::atomic::Ordering::Relaxed);

        manager.stop_and_stay_stopped().await;

        // A stale pid would make handle_start_signal reject the next sidecar.
        assert_eq!(*manager.sidecar_pid.lock().await, None);
        assert!(!*manager.active.lock().await);
        assert!(!*manager.started.lock().await);
        // A UI that reloads asks for these to find out whether a sidecar is running.
        assert_eq!(*manager.grpc_port.lock().await, None);
        assert_eq!(*manager.grpc_web_port.lock().await, None);
        assert_eq!(
            manager
                .generation
                .load(std::sync::atomic::Ordering::Relaxed),
            before + 1
        );
        assert!(manager.sidecar_child.lock().await.is_none());
    }

    fn manager(launch: super::SidecarLaunch, auto_restart: bool) -> super::SidecarManager {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        super::SidecarManager::new(
            "TEST".to_string(),
            "resources/".to_string(),
            "does-not-exist.exe".to_string(),
            tx,
            auto_restart,
            vec![],
            launch,
        )
    }

    #[tokio::test]
    async fn a_sidecar_the_core_did_not_ask_for_is_refused() {
        let manager = manager(super::SidecarLaunch::ScheduledTask, false);
        // Anyone can start the task, so an inactive manager must refuse whatever reports in.
        assert!(!manager.handle_start_signal(Some(1), Some(2), 4321).await);

        // no watcher, so nothing polls the made-up pid while the rest of the test runs
        *manager.watching.lock().await = Some(manager.generation.load(Ordering::Relaxed));
        *manager.active.lock().await = true;
        assert!(
            manager.handle_start_signal(Some(1), Some(2), 4321).await,
            "the sidecar this manager asked for must be accepted"
        );
        assert!(*manager.started.lock().await);
        assert_eq!(*manager.grpc_port.lock().await, Some(1));
        assert_eq!(*manager.grpc_web_port.lock().await, Some(2));

        assert!(
            !manager.handle_start_signal(Some(1), Some(2), 9999).await,
            "a second sidecar must not take over from the one already running"
        );
        assert_eq!(*manager.sidecar_pid.lock().await, Some(4321));
    }

    #[tokio::test]
    async fn a_relaunch_keeps_the_generation_its_own_watcher_started_with() {
        // a launch is only attempted once the core knows its own gRPC port
        *crate::grpc::SERVER_PORT.lock().await = Some(1234);
        let mut manager = manager(super::SidecarLaunch::Spawn, false);
        let before = manager.generation.load(Ordering::Relaxed);

        // what watch_process does after the sidecar died
        manager._start_internal(Some(before)).await;
        assert_eq!(
            manager.generation.load(Ordering::Relaxed),
            before,
            "a relaunch that moves the fence shuts down the watcher performing it"
        );

        // a launch from outside does move it, so a stale watcher stops touching the state
        manager._start_internal(None).await;
        assert_eq!(manager.generation.load(Ordering::Relaxed), before + 1);

        manager._start_internal(Some(before + 1)).await;
        assert_eq!(manager.generation.load(Ordering::Relaxed), before + 1);

        manager._start_internal(None).await;
        assert_eq!(manager.generation.load(Ordering::Relaxed), before + 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deliberate_stop_is_announced() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut manager = super::SidecarManager::new(
            "TEST".to_string(),
            "resources/".to_string(),
            "does-not-exist.exe".to_string(),
            tx,
            false,
            vec![],
            super::SidecarLaunch::ScheduledTask,
        );
        *manager.sidecar_pid.lock().await = Some(4321);
        *manager.active.lock().await = true;
        *manager.started.lock().await = true;
        manager.expected_stop.store(true, Ordering::Relaxed);

        manager.stop_and_stay_stopped().await;

        // The watcher is fenced off by the generation this bumped, so it never sends this itself.
        assert_eq!(
            rx.try_recv(),
            Ok(false),
            "a stop the user asked for must reach the stop channel, and as an expected one"
        );
        assert!(
            !manager.expected_stop.load(Ordering::Relaxed),
            "the flag must not stay latched for the next crash to read"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_a_crashed_sidecar_cancels_its_pending_relaunch() {
        *crate::grpc::SERVER_PORT.lock().await = Some(1234);
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let mut manager = super::SidecarManager::new(
            "TEST".to_string(),
            "resources/".to_string(),
            "does-not-exist.exe".to_string(),
            tx,
            true,
            vec![],
            super::SidecarLaunch::Spawn,
        );

        // the exe does not exist, so the watcher keeps retrying
        manager.start().await;
        assert_eq!(rx.recv().await, Some(true));
        assert_eq!(rx.recv().await, Some(true));
        assert!(manager.is_launched().await);

        manager.stop_and_stay_stopped().await;
        assert!(!manager.is_launched().await);
        assert_eq!(rx.recv().await, Some(false));

        // longer than every retry interval together
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
        assert!(
            rx.try_recv().is_err(),
            "a stopped sidecar must not be launched again"
        );
        assert!(!manager.is_launched().await);
    }

    #[tokio::test]
    async fn a_new_launch_gets_a_watcher_even_while_an_older_one_lingers() {
        let manager = manager(super::SidecarLaunch::ScheduledTask, false);

        // an earlier launch, whose watcher is still polling a process that outlived it
        let stale = manager.generation.load(Ordering::Relaxed);
        *manager.watching.lock().await = Some(stale);
        manager.generation.fetch_add(1, Ordering::Relaxed);
        let current = manager.generation.load(Ordering::Relaxed);

        manager.ensure_watcher().await;

        assert_eq!(
            *manager.watching.lock().await,
            Some(current),
            "the new launch must take the slot from the watcher that no longer owns it"
        );
    }

    #[tokio::test]
    async fn a_watcher_that_already_owns_the_slot_is_not_started_twice() {
        let manager = manager(super::SidecarLaunch::ScheduledTask, false);
        let current = manager.generation.load(Ordering::Relaxed);
        *manager.watching.lock().await = Some(current);

        manager.ensure_watcher().await;

        assert_eq!(*manager.watching.lock().await, Some(current));
        assert_eq!(manager.generation.load(Ordering::Relaxed), current);
    }

    #[tokio::test]
    async fn a_second_start_says_a_sidecar_is_already_running() {
        *crate::grpc::SERVER_PORT.lock().await = Some(1234);
        let mut manager = manager(super::SidecarLaunch::ScheduledTask, false);
        *manager.active.lock().await = true;
        let generation = manager.generation.load(Ordering::Relaxed);

        // Not Failed: the caller wanted a sidecar on its way, and one is.
        assert_eq!(manager.start().await, super::StartOutcome::AlreadyRunning);
        assert_eq!(manager.generation.load(Ordering::Relaxed), generation);
        assert!(super::StartOutcome::AlreadyRunning.is_on_its_way());
        assert!(!super::StartOutcome::Declined.is_on_its_way());
        assert!(!super::StartOutcome::Failed.is_on_its_way());
        assert!(manager.sidecar_child.lock().await.is_none());
    }
}
