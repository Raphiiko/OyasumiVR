use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use serde::Serialize;
use serde_json::Value;

use super::{compress_from_disk, read_text_lossy};

const MAX_AGE: Duration = Duration::from_secs(5 * 24 * 60 * 60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    SteamVr,
    VrChat,
}

impl Source {
    pub fn report_key(self) -> &'static str {
        match self {
            Source::SteamVr => "steamvr",
            Source::VrChat => "vrchat",
        }
    }

    fn zip_dir(self) -> &'static str {
        match self {
            Source::SteamVr => "steamvr-logs",
            Source::VrChat => "vrchat-logs",
        }
    }

    /// The Steam logs folder also holds Steam client logs, which stay out.
    fn is_log(self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        match self {
            Source::SteamVr => {
                name.ends_with(".txt")
                    && (name.starts_with("vr") || name == "basestation_wireless.txt")
            }
            Source::VrChat => name.starts_with("output_log_") && name.ends_with(".txt"),
        }
    }

    /// Lower goes first. SteamVR writes one file per process and session rather than per day, so
    /// the runtime's own logs go before its helpers', and `.previous` files hold the session before.
    fn rank(self, name: &str) -> u8 {
        let name = name.to_ascii_lowercase();
        if self == Source::VrChat {
            return 0;
        }
        let stem = name.trim_end_matches(".txt").trim_end_matches(".previous");
        let is_runtime = ["vrserver", "vrcompositor", "vrmonitor", "vrstartup"].contains(&stem);
        match (name.ends_with(".previous.txt"), is_runtime) {
            (false, true) => 0,
            (false, false) => 1,
            (true, true) => 2,
            (true, false) => 3,
        }
    }

    /// The folders this source can log to, most authoritative first.
    pub fn dirs(self) -> Vec<PathBuf> {
        let dirs = match self {
            Source::SteamVr => steamvr_log_dirs(),
            Source::VrChat => vrchat_log_dirs(),
        };
        let mut seen = HashSet::new();
        dirs.into_iter()
            .filter(|dir| seen.insert(dir.to_string_lossy().to_lowercase()))
            .collect()
    }
}

/// The `log` folders SteamVR registered in `openvrpaths.vrpath`, then the Steam install's.
fn steamvr_log_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let vrpath = dirs::data_local_dir().map(|dir| dir.join("openvr").join("openvrpaths.vrpath"));
    if let Some(json) = vrpath.and_then(|path| read_text_lossy(&path)) {
        let registered = serde_json::from_str::<Value>(&json).ok();
        let logs = registered
            .as_ref()
            .and_then(|value| value["log"].as_array());
        dirs.extend(
            logs.into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(PathBuf::from),
        );
    }
    if let Ok(steam) = steamlocate::SteamDir::locate() {
        dirs.push(steam.path().join("logs"));
    }
    dirs.push(PathBuf::from(r"C:\Program Files (x86)\Steam\logs"));
    dirs
}

fn vrchat_log_dirs() -> Vec<PathBuf> {
    let home_local_low = dirs::home_dir().map(|home| home.join("AppData").join("LocalLow"));
    local_low_dir()
        .into_iter()
        .chain(home_local_low)
        .map(|dir| dir.join("VRChat").join("VRChat"))
        .collect()
}

/// The LocalLow known folder, which follows a folder redirect that the profile path does not.
fn local_low_dir() -> Option<PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_LocalAppDataLow, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    };

    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_LocalAppDataLow, KF_FLAG_DEFAULT, None).ok()?;
        let dir = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.0 as *const _));
        dir
    }
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    NotRequested,
    FolderNotFound,
    FolderUnreadable,
    NoRecentLogs,
    Included,
    PartlyIncluded,
    NoneIncluded,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SearchedDir {
    path: PathBuf,
    exists: bool,
}

/// What happened to one source's logs, for `report.json`.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub status: Status,
    searched: Vec<SearchedDir>,
    /// The folder the logs were read from: the first one in `searched` that exists.
    used_dir: Option<PathBuf>,
    pub included: Vec<String>,
    pub omitted_for_size: Vec<String>,
    pub unreadable: Vec<String>,
}

impl Outcome {
    fn new(searched: Vec<SearchedDir>) -> Self {
        Self {
            status: Status::NotRequested,
            searched,
            used_dir: None,
            included: Vec::new(),
            omitted_for_size: Vec::new(),
            unreadable: Vec::new(),
        }
    }

    /// Every recent log lands in `included`, `omitted_for_size`, or `unreadable`.
    fn settle_status(&mut self) {
        let found_recent = !(self.included.is_empty()
            && self.omitted_for_size.is_empty()
            && self.unreadable.is_empty());
        self.status = if self.used_dir.is_none() {
            Status::FolderNotFound
        } else if !found_recent {
            Status::NoRecentLogs
        } else if self.included.is_empty() {
            Status::NoneIncluded
        } else if self.omitted_for_size.is_empty() && self.unreadable.is_empty() {
            Status::Included
        } else {
            Status::PartlyIncluded
        };
    }

    /// Moves an included file to `omitted_for_size`.
    pub fn omit_for_size(&mut self, name: String) {
        self.included.retain(|included| *included != name);
        self.omitted_for_size.push(name);
        self.settle_status();
    }
}

pub struct Request {
    pub source: Source,
    /// None when the user left this source off.
    pub dirs: Option<Vec<PathBuf>>,
}

/// One compressed log, as a single-file zip.
pub struct Entry {
    pub source_index: usize,
    pub name: String,
    pub zip: Vec<u8>,
}

struct Candidate {
    source_index: usize,
    path: PathBuf,
    name: String,
    size: u64,
}

/// Compresses the logs of the past 5 days that fit in `budget` bytes of zip entries, unscrubbed.
/// The newest file of every source goes first, then the next newest of each, and so on, and a
/// file that does not fit is skipped so a smaller one after it can still go in.
/// Returns the entries in the order they went in, and each source's outcome in request order.
pub fn collect(requests: &[Request], budget: usize, now: SystemTime) -> (Vec<Entry>, Vec<Outcome>) {
    // find each source's folder and its recent logs, newest first
    let mut outcomes = Vec::new();
    let mut queues = Vec::new();
    for (index, request) in requests.iter().enumerate() {
        let Some(dirs) = &request.dirs else {
            outcomes.push(Outcome::new(Vec::new()));
            queues.push(Vec::new());
            continue;
        };
        let searched: Vec<SearchedDir> = dirs
            .iter()
            .map(|dir| SearchedDir {
                exists: dir.is_dir(),
                path: dir.clone(),
            })
            .collect();
        let mut outcome = Outcome::new(searched);
        outcome.used_dir = outcome
            .searched
            .iter()
            .find(|dir| dir.exists)
            .map(|dir| dir.path.clone());
        let candidates = match &outcome.used_dir {
            Some(dir) => match recent_logs(request.source, index, dir, now) {
                Ok((candidates, unreadable)) => {
                    outcome.unreadable = unreadable;
                    candidates
                }
                Err(_) => {
                    outcome.status = Status::FolderUnreadable;
                    Vec::new()
                }
            },
            None => Vec::new(),
        };
        outcomes.push(outcome);
        queues.push(candidates);
    }

    // take files round-robin across sources until the space runs out
    let mut entries = Vec::new();
    let mut remaining = budget;
    let longest = queues.iter().map(Vec::len).max().unwrap_or_default();
    for rank in 0..longest {
        for queue in &queues {
            let Some(candidate) = queue.get(rank) else {
                continue;
            };
            let source = requests[candidate.source_index].source;
            let outcome = &mut outcomes[candidate.source_index];
            let zip_name = format!("{}/{}", source.zip_dir(), candidate.name);
            let entry =
                match compress_from_disk(&zip_name, &candidate.path, candidate.size, remaining) {
                    Ok(Some(entry)) => entry,
                    Ok(None) => {
                        outcome.omitted_for_size.push(candidate.name.clone());
                        continue;
                    }
                    Err(_) => {
                        outcome.unreadable.push(candidate.name.clone());
                        continue;
                    }
                };
            remaining -= entry.len();
            outcome.included.push(candidate.name.clone());
            entries.push(Entry {
                source_index: candidate.source_index,
                name: candidate.name.clone(),
                zip: entry,
            });
        }
    }

    for (outcome, request) in outcomes.iter_mut().zip(requests) {
        if request.dirs.is_some() && outcome.status != Status::FolderUnreadable {
            outcome.settle_status();
        }
    }
    (entries, outcomes)
}

/// The source's log files in `dir` changed in the past 5 days, by rank and then newest first, and
/// the names of log files whose date could not be read.
fn recent_logs(
    source: Source,
    source_index: usize,
    dir: &Path,
    now: SystemTime,
) -> io::Result<(Vec<Candidate>, Vec<String>)> {
    let mut logs = Vec::new();
    let mut unreadable = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !source.is_log(&name) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            unreadable.push(name);
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            unreadable.push(name);
            continue;
        };
        if now.duration_since(modified).unwrap_or_default() > MAX_AGE {
            continue;
        }
        let rank = source.rank(&name);
        let candidate = Candidate {
            source_index,
            path: entry.path(),
            name,
            size: metadata.len(),
        };
        logs.push((rank, modified, candidate));
    }
    logs.sort_by(|(a_rank, a_modified, _), (b_rank, b_modified, _)| {
        a_rank.cmp(b_rank).then(b_modified.cmp(a_modified))
    });
    let candidates = logs
        .into_iter()
        .map(|(_, _, candidate)| candidate)
        .collect();
    Ok((candidates, unreadable))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    fn write_log(dir: &Path, name: &str, contents: &[u8], age: Duration) {
        fs::write(dir.join(name), contents).unwrap();
        let modified = SystemTime::now() - age;
        File::options()
            .write(true)
            .open(dir.join(name))
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    fn hours(hours: u64) -> Duration {
        Duration::from_secs(hours * 60 * 60)
    }

    /// Text that deflate cannot shrink, so a test can predict the compressed size.
    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                b'a' + ((state >> 33) % 26) as u8
            })
            .collect()
    }

    fn request(source: Source, dirs: &[&Path]) -> Request {
        Request {
            source,
            dirs: Some(dirs.iter().map(|dir| dir.to_path_buf()).collect()),
        }
    }

    #[test]
    fn steamvr_takes_only_its_own_files_runtime_ones_first() {
        let dir = tempfile::tempdir().unwrap();
        write_log(dir.path(), "vrserver.previous.txt", b"x", hours(1));
        write_log(dir.path(), "vrwebhelper_main.previous.txt", b"x", hours(1));
        write_log(dir.path(), "vrserver.txt", b"x", hours(3));
        write_log(dir.path(), "vrcompositor.txt", b"x", hours(2));
        write_log(dir.path(), "vrwebhelper_main.txt", b"x", hours(1));
        write_log(dir.path(), "basestation_wireless.txt", b"x", hours(4));
        write_log(dir.path(), "console_log.txt", b"x", hours(1));
        write_log(dir.path(), "vrhw_steamvr.vdf", b"x", hours(1));
        write_log(dir.path(), "vrmonitor.txt", b"x", hours(24 * 6));

        let requests = [request(Source::SteamVr, &[dir.path()])];
        let (entries, outcomes) = collect(&requests, 1 << 20, SystemTime::now());

        assert_eq!(entries.len(), 6);
        assert_eq!(
            outcomes[0].included,
            [
                "vrcompositor.txt",
                "vrserver.txt",
                "vrwebhelper_main.txt",
                "basestation_wireless.txt",
                "vrserver.previous.txt",
                "vrwebhelper_main.previous.txt"
            ]
        );
        assert_eq!(outcomes[0].status, Status::Included);
    }

    #[test]
    fn newest_of_each_source_goes_in_before_older_files() {
        let steamvr = tempfile::tempdir().unwrap();
        let vrchat = tempfile::tempdir().unwrap();
        write_log(steamvr.path(), "vrserver.txt", &noise(30_000, 1), hours(1));
        write_log(
            steamvr.path(),
            "vrcompositor.txt",
            &noise(30_000, 2),
            hours(2),
        );
        write_log(
            vrchat.path(),
            "output_log_new.txt",
            &noise(30_000, 3),
            hours(1),
        );
        write_log(
            vrchat.path(),
            "output_log_old.txt",
            &noise(30_000, 4),
            hours(30),
        );

        let requests = [
            request(Source::SteamVr, &[steamvr.path()]),
            request(Source::VrChat, &[vrchat.path()]),
        ];
        let (entries, outcomes) = collect(&requests, 40_000, SystemTime::now());

        assert_eq!(entries.len(), 2);
        assert!(entries.iter().map(|entry| entry.zip.len()).sum::<usize>() <= 40_000);
        assert_eq!(outcomes[0].included, ["vrserver.txt"]);
        assert_eq!(outcomes[0].omitted_for_size, ["vrcompositor.txt"]);
        assert_eq!(outcomes[0].status, Status::PartlyIncluded);
        assert_eq!(outcomes[1].included, ["output_log_new.txt"]);
        assert_eq!(outcomes[1].omitted_for_size, ["output_log_old.txt"]);
    }

    #[test]
    fn a_file_too_large_to_fit_does_not_block_a_smaller_one_after_it() {
        let dir = tempfile::tempdir().unwrap();
        write_log(
            dir.path(),
            "output_log_big.txt",
            &noise(100_000, 1),
            hours(1),
        );
        write_log(
            dir.path(),
            "output_log_small.txt",
            &noise(10_000, 2),
            hours(2),
        );

        let requests = [request(Source::VrChat, &[dir.path()])];
        let (_, outcomes) = collect(&requests, 50_000, SystemTime::now());

        assert_eq!(outcomes[0].included, ["output_log_small.txt"]);
        assert_eq!(outcomes[0].omitted_for_size, ["output_log_big.txt"]);
    }

    #[test]
    fn logs_go_in_as_they_are_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let contents = b"[Net] C:\\Users\\someone\\x.vrca access_token=abc123 from 8.8.8.8\n";
        write_log(dir.path(), "output_log_a.txt", contents, hours(1));

        let requests = [request(Source::VrChat, &[dir.path()])];
        let (entries, _) = collect(&requests, 1 << 20, SystemTime::now());

        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&entries[0].zip)).unwrap();
        let mut file = archive.by_name("vrchat-logs/output_log_a.txt").unwrap();
        let mut unzipped = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut unzipped).unwrap();
        assert_eq!(unzipped, contents);
    }

    #[test]
    fn reports_why_a_source_has_no_logs() {
        let missing = tempfile::tempdir().unwrap().path().join("missing");
        let empty = tempfile::tempdir().unwrap();
        let full = tempfile::tempdir().unwrap();
        write_log(full.path(), "output_log_a.txt", &noise(20_000, 1), hours(1));

        let requests = [
            request(Source::SteamVr, &[&missing]),
            request(Source::SteamVr, &[&missing, empty.path()]),
            Request {
                source: Source::VrChat,
                dirs: None,
            },
            request(Source::VrChat, &[full.path()]),
        ];
        let (entries, outcomes) = collect(&requests, 1_000, SystemTime::now());

        assert!(entries.is_empty());
        assert_eq!(outcomes[0].status, Status::FolderNotFound);
        assert_eq!(outcomes[1].status, Status::NoRecentLogs);
        assert_eq!(outcomes[1].used_dir.as_deref(), Some(empty.path()));
        assert_eq!(outcomes[2].status, Status::NotRequested);
        assert_eq!(outcomes[3].status, Status::NoneIncluded);
        assert_eq!(outcomes[3].omitted_for_size, ["output_log_a.txt"]);
    }
}
