use crate::{native, Identity, Process};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The current and the previous file can each grow to this size, about a day of samples.
const FILE_LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Serialize)]
struct Sample<'a> {
    #[serde(flatten)]
    id: Identity,
    parent: u32,
    name: &'a str,
    /// What a Chromium child process does, such as `gpu-process`.
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    private: Option<u64>,
    handles: Option<u32>,
    /// Handle counts by object type. Missing when Windows denies access to the process.
    #[serde(skip_serializing_if = "Option::is_none")]
    types: Option<BTreeMap<String, u32>>,
}

/// Keeps handle counts on disk across launches, so a debug report can show which process leaks.
#[derive(Default)]
pub struct HandleLog {
    last: Option<Instant>,
    type_names: Option<BTreeMap<u32, String>>,
}

impl HandleLog {
    /// Appends one sample of all processes when the last one is long enough ago.
    pub fn record(
        &mut self,
        directory: &Path,
        version: &str,
        processes: &[Process],
        now: Instant,
    ) -> io::Result<()> {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < INTERVAL)
        {
            return Ok(());
        }
        self.last = Some(now);

        if self.type_names.is_none() {
            self.type_names = native::object_type_names().ok();
        }
        let samples: Vec<_> = processes.iter().map(|p| self.sample(p)).collect();
        let line = serde_json::json!({
            "unixSeconds": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            "version": version,
            "processes": samples,
        });
        append(directory, &line.to_string(), FILE_LIMIT)
    }

    fn sample<'a>(&self, process: &'a Process) -> Sample<'a> {
        let types = native::handle_types(process.id).ok().map(|counts| {
            let mut types = BTreeMap::new();
            for (index, count) in counts {
                let name = self.type_names.as_ref().and_then(|names| names.get(&index));
                let name = name.cloned().unwrap_or_else(|| format!("type {index}"));
                *types.entry(name).or_default() += count;
            }
            types
        });
        Sample {
            id: process.id,
            parent: process.parent,
            name: &process.name,
            kind: native::command_line(process.id)
                .ok()
                .and_then(|command_line| chromium_kind(&command_line)),
            private: process.private,
            handles: native::handle_count(process.id).ok(),
            types,
        }
    }
}

fn chromium_kind(command_line: &str) -> Option<String> {
    let value = |flag: &str| {
        command_line
            .split_whitespace()
            .find_map(|argument| argument.strip_prefix(flag))
    };
    let kind = value("--type=")?;
    Some(match value("--utility-sub-type=") {
        Some(service) => format!("{kind} {service}"),
        None => kind.to_owned(),
    })
}

/// Appends a line to `handles.jsonl`, which first replaces `handles.previous.jsonl` once it has
/// no room left under `limit`.
fn append(directory: &Path, line: &str, limit: u64) -> io::Result<()> {
    let path = directory.join("handles.jsonl");
    let size = fs::metadata(&path).map_or(0, |metadata| metadata.len());
    if size > 0 && size + line.len() as u64 + 1 > limit {
        fs::rename(&path, directory.join("handles.previous.jsonl"))?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(format!("{line}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Threading::CreateEventW;

    #[test]
    fn counts_opened_handles_under_their_windows_type_name() {
        let id = native::identity(std::process::id()).unwrap();
        let process = Process {
            id,
            parent: 0,
            name: "fixture.exe".into(),
            private: None,
            resident: None,
            error: None,
        };
        let log = HandleLog {
            last: None,
            type_names: Some(native::object_type_names().unwrap()),
        };
        let events = |sample: &Sample| sample.types.as_ref().unwrap()["Event"];
        let before = events(&log.sample(&process));

        let opened: Vec<_> = (0..500)
            .map(|_| {
                let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
                assert!(!event.is_null());
                native::Handle(event)
            })
            .collect();
        let sample = log.sample(&process);
        drop(opened);

        // other tests in this process open and close a few handles meanwhile
        assert!(events(&sample).abs_diff(before + 500) < 50);
        assert!(sample.handles.unwrap() >= events(&sample));
    }

    #[test]
    fn names_the_job_of_a_chromium_process_and_nothing_else_from_its_command_line() {
        let cases = [
            (r#""C:\app\oyasumivr.exe" --secret=x"#, None),
            (
                r#""C:\x\cef.exe" --type=gpu-process --user-data-dir="C:\Users\x""#,
                Some("gpu-process"),
            ),
            (
                r#""C:\x\wv.exe" --type=utility --utility-sub-type=network.mojom.NetworkService --lang=en"#,
                Some("utility network.mojom.NetworkService"),
            ),
        ];
        for (command_line, kind) in cases {
            assert_eq!(chromium_kind(command_line).as_deref(), kind);
        }
    }

    #[test]
    fn a_full_file_replaces_the_previous_one_and_no_line_is_split() {
        let directory =
            std::env::temp_dir().join(format!("oyasumivr-handle-log-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        for index in 0..5 {
            append(&directory, &format!("line {index}"), 14).unwrap();
        }
        let read = |name: &str| fs::read_to_string(directory.join(name)).unwrap();
        assert_eq!(read("handles.previous.jsonl"), "line 2\nline 3\n");
        assert_eq!(read("handles.jsonl"), "line 4\n");
        fs::remove_dir_all(directory).unwrap();
    }
}
