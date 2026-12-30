pub mod commands;
mod external_logs;
mod system;

use std::{
    fs,
    io::{self, Cursor, Seek, SeekFrom, Write},
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, SystemTime},
};

use regex::Regex;
use serde_json::Value;
use tokio::sync::Mutex;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

/// The KV value limit of the upload endpoint.
pub const MAX_REPORT_BYTES: usize = 25 * 1024 * 1024;
pub const UPLOAD_URL: &str = "https://api.raphii.co/oyasumivr/debug-reports";
const LOG_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const REMOVED: &str = "<removed>";
/// Room kept for the `externalLogs` section that `report.json` gains after the logs are picked.
const EXTERNAL_LOGS_SECTION_BYTES: usize = 64 * 1024;

/// The last built report, so a retry or a save sends the same zip.
static PENDING_REPORT: LazyLock<Mutex<Option<Vec<u8>>>> = LazyLock::new(|| Mutex::new(None));

// a value stops before `\"`, so an escaped quote in serialized JSON stays intact
// the name part is ASCII-only: a Unicode `\b\w*` drops the regex crate to its slowest engine
static TOKEN_PARAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?-u:\b)((?-u:\w)*(?:token|password|secret|cookie))=(?:[^&\s#'\x22\\]|\\[^\x22])+",
    )
    .unwrap()
});
static BEARER_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(bearer)\s+(?:[^\s'\x22\\]|\\[^\x22])+").unwrap());
static IPV4_ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{1,3}(?:\.\d{1,3}){3}\b").unwrap());
static IPV6_ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9A-Fa-f]{0,4}(?::(?:\d{5}|[0-9A-Fa-f]{0,4})){2,8}(?:(?:\.\d{1,3}){3})?")
        .unwrap()
});

pub struct ReportFile {
    pub name: String,
    pub contents: Vec<u8>,
}

impl ReportFile {
    fn text(name: impl Into<String>, contents: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            contents: contents.into().into_bytes(),
        }
    }
}

/// Replaces the user's name in profile paths, the values of token-like URL parameters, bearer
/// tokens, and public IP addresses. `profile` comes from `profile_path_pattern`.
pub fn scrub_text(text: &str, profile: Option<&Regex>) -> String {
    let text = TOKEN_PARAM.replace_all(text, format!("$1={REMOVED}"));
    let text = BEARER_TOKEN.replace_all(&text, format!("$1 {REMOVED}"));
    // IPv6 goes first, so an address with an IPv4 tail is judged as a whole
    let text = mask_public_ipv6(&text);
    let text = mask_public_ipv4(&text);
    match profile {
        Some(profile) => profile.replace_all(&text, "${1}<user>${2}").into_owned(),
        None => text,
    }
}

/// Replaces each IPv4 address that can identify the user's connection with `<public-ip>`.
/// Loopback, private, link-local, CGNAT, and multicast addresses stay readable.
fn mask_public_ipv4(text: &str) -> String {
    IPV4_ADDRESS
        .replace_all(text, |caps: &regex::Captures| {
            let found = caps.get(0).unwrap();
            let before = &text.as_bytes()[..found.start()];
            let after = &text.as_bytes()[found.end()..];
            let is_version = matches!(before, [.., b'0'..=b'9', b'.'])
                || matches!(after, [b'.', b'0'..=b'9', ..]);
            let is_public = found
                .as_str()
                .parse::<Ipv4Addr>()
                .is_ok_and(|ip| is_public_ipv4(&ip));
            if is_public && !is_version {
                "<public-ip>".to_owned()
            } else {
                found.as_str().to_owned()
            }
        })
        .into_owned()
}

fn is_public_ipv4(ip: &Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let is_shared = a == 100 && (64..128).contains(&b);
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || is_shared)
}

/// Replaces each global unicast IPv6 address (2000::/3) with `<public-ip>`.
/// Loopback, link-local, unique local, and multicast addresses stay readable.
fn mask_public_ipv6(text: &str) -> String {
    IPV6_ADDRESS
        .replace_all(text, |caps: &regex::Captures| {
            let found = caps.get(0).unwrap();
            let after = &text.as_bytes()[found.end()..];
            let ends_inside_word = matches!(after, [c, ..] if c.is_ascii_alphanumeric())
                || matches!(after, [b'.', b'0'..=b'9', ..]);
            if ends_inside_word {
                return found.as_str().to_owned();
            }

            // a match can include a label before the address and a colon or port after it
            let matched = found.as_str();
            let starts = [0, matched.find(':').unwrap_or_default() + 1];
            let ends = [
                matched.len(),
                matched.len() - usize::from(matched.ends_with(':')),
                matched.rfind(':').unwrap_or_default(),
            ];

            // a local address such as `fd12:2345::1` also parses as global after its first group
            let is_local = ends.iter().any(|&end| {
                matched[..end].parse::<Ipv6Addr>().is_ok_and(|ip| {
                    ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_multicast()
                })
            });
            if is_local {
                return matched.to_owned();
            }

            let address = starts
                .into_iter()
                .flat_map(|start| ends.map(|end| (start, end)))
                .find(|&(start, end)| {
                    let before = &text.as_bytes()[..found.start() + start];
                    let starts_inside_word = matches!(before, [.., c] if c.is_ascii_alphanumeric());
                    let is_public = matched
                        .get(start..end)
                        .and_then(|candidate| candidate.parse::<Ipv6Addr>().ok())
                        .is_some_and(|ip| ip.segments()[0] & 0xe000 == 0x2000);
                    is_public && !starts_inside_word
                });
            match address {
                Some((start, end)) => {
                    format!("{}<public-ip>{}", &matched[..start], &matched[end..])
                }
                None => matched.to_owned(),
            }
        })
        .into_owned()
}

/// Matches a folder from `names` directly under `Users` or a folder from `parents`.
/// Returns None when `names` holds no name.
pub fn profile_path_pattern(names: &[String], parents: &[String]) -> Option<Regex> {
    let alternatives = |items: &[String]| {
        let mut items: Vec<&String> = items.iter().filter(|item| !item.is_empty()).collect();
        items.sort_by_key(|item| std::cmp::Reverse(item.len()));
        items
            .into_iter()
            .map(|item| regex::escape(item))
            .collect::<Vec<_>>()
            .join("|")
    };
    let names = alternatives(names);
    if names.is_empty() {
        return None;
    }
    let parents = alternatives(&[&["users".to_string()], parents].concat());
    let pattern = format!(r"(?i)((?:{parents})(?:\\\\|\\|/))(?:{names})(\W|$)");
    Some(Regex::new(&pattern).expect("escaped names form a valid pattern"))
}

/// The profile path pattern for the current user: the account name, and the profile folder in its
/// long and 8.3 forms, because a renamed account keeps its old folder and some `TEMP` paths are 8.3.
fn current_user_profile_pattern() -> Option<Regex> {
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let short_profile = profile.as_deref().and_then(short_path);
    let profiles: Vec<PathBuf> = profile.into_iter().chain(short_profile).collect();
    user_profile_pattern(std::env::var("USERNAME").ok(), &profiles)
}

/// The profile path pattern for `username` and the folder name of each path in `profiles`.
fn user_profile_pattern(username: Option<String>, profiles: &[PathBuf]) -> Option<Regex> {
    let name = |path: &Path| path.file_name().map(|n| n.to_string_lossy().into_owned());
    // a profile directly under a drive root has the drive, such as `D:`, as its parent
    let parent = |path: &Path| {
        let parent = path.parent()?;
        Some(name(parent).unwrap_or_else(|| {
            let drive = parent.to_string_lossy();
            drive.trim_end_matches(['\\', '/']).to_string()
        }))
    };
    let names: Vec<String> = username
        .into_iter()
        .chain(profiles.iter().filter_map(|path| name(path)))
        .collect();
    let parents: Vec<String> = profiles.iter().filter_map(|path| parent(path)).collect();
    profile_path_pattern(&names, &parents)
}

fn short_path(path: &Path) -> Option<PathBuf> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = [0u16; 1024];
    let len = unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) }
        as usize;
    (len > 0 && len < buffer.len()).then(|| OsString::from_wide(&buffer[..len]).into())
}

fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "password",
        "token",
        "cookie",
        "secret",
        "credentials",
        "privatekey",
        "username",
        "loginidentifier",
    ]
    .iter()
    .any(|word| key.contains(word))
}

fn scrub_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                let is_set = !(value.is_null() || value.as_str() == Some(""));
                if is_secret_key(key) && is_set {
                    *value = Value::String(REMOVED.into());
                } else {
                    scrub_value(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(scrub_value),
        _ => {}
    }
}

/// Replaces every non-empty value under a credential-like key in a settings store.
pub fn scrub_settings(json: &str, profile: Option<&Regex>) -> Result<String, String> {
    let mut value: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    scrub_value(&mut value);
    let text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    Ok(scrub_text(&text, profile))
}

pub fn build_zip(files: &[ReportFile]) -> Result<Vec<u8>, String> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for file in files {
        zip.start_file(file.name.as_str(), options)
            .map_err(|e| e.to_string())?;
        zip.write_all(&file.contents).map_err(|e| e.to_string())?;
    }
    Ok(zip.finish().map_err(|e| e.to_string())?.into_inner())
}

/// Deflates one file into a zip of its own, whose length bounds what it adds to `assemble_zip`.
fn compress(file: &ReportFile) -> Result<Vec<u8>, String> {
    build_zip(std::slice::from_ref(file))
}

/// Like `compress`, but streams the file at `path` from disk as it is, so it never sits in memory.
/// Returns None as soon as the zip would pass `limit` bytes, without reading the rest.
fn compress_from_disk(
    name: &str,
    path: &Path,
    size: u64,
    limit: usize,
) -> Result<Option<Vec<u8>>, String> {
    let deflate = || -> io::Result<Vec<u8>> {
        let mut source = fs::File::open(path)?;
        let target = CappedCursor {
            inner: Cursor::new(Vec::new()),
            limit: limit as u64,
        };
        let mut zip = ZipWriter::new(target);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .large_file(size >= u64::from(u32::MAX));
        zip.start_file(name, options)?;
        io::copy(&mut source, &mut zip)?;
        Ok(zip.finish()?.inner.into_inner())
    };
    match deflate() {
        Ok(zip) => Ok(Some(zip)),
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// A zip target that fails with `FileTooLarge` instead of growing past `limit` bytes.
struct CappedCursor {
    inner: Cursor<Vec<u8>>,
    limit: u64,
}

impl Write for CappedCursor {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.inner.position() + buf.len() as u64 > self.limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for CappedCursor {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Joins zips from `compress` into one without deflating their files again.
fn assemble_zip<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Result<Vec<u8>, String> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for part in parts {
        let mut archive = ZipArchive::new(Cursor::new(part)).map_err(|e| e.to_string())?;
        let file = archive.by_index_raw(0).map_err(|e| e.to_string())?;
        zip.raw_copy_file(file).map_err(|e| e.to_string())?;
    }
    Ok(zip.finish().map_err(|e| e.to_string())?.into_inner())
}

fn read_text_lossy(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// The log files changed in the past 7 days.
fn collect_logs(dirs: &[PathBuf], profile: Option<&Regex>) -> Vec<ReportFile> {
    let now = SystemTime::now();
    dirs.iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
        .filter(|entry| {
            let modified = entry.metadata().and_then(|m| m.modified());
            modified.is_ok_and(|m| now.duration_since(m).unwrap_or_default() <= LOG_MAX_AGE)
        })
        .map(|entry| entry.path())
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            let text = read_text_lossy(&path)?;
            Some(ReportFile::text(
                format!("logs/{name}"),
                scrub_text(&text, profile),
            ))
        })
        .collect()
}

/// The memory-watch handle counts and incident files, without the process dump.
fn collect_memory_watch(dir: &Path, profile: Option<&Regex>) -> Vec<ReportFile> {
    let mut files = Vec::new();
    for name in ["watch-error.txt", "handles.previous.jsonl", "handles.jsonl"] {
        if let Some(text) = read_text_lossy(&dir.join(name)) {
            files.push(ReportFile::text(
                format!("memory-watch/{name}"),
                scrub_text(&text, profile),
            ));
        }
    }
    let Ok(entries) = fs::read_dir(dir.join("incident")) else {
        return files;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("process.dmp") {
            continue;
        }
        if let Some(text) = read_text_lossy(&entry.path()) {
            files.push(ReportFile::text(
                format!("memory-watch/incident/{name}"),
                scrub_text(&text, profile),
            ));
        }
    }
    files
}

/// Names, sizes and dates of the store checkpoints and quarantined stores, without their contents.
fn list_store_protector(base: &Path) -> String {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                walk(&path, base, out);
                continue;
            }
            let modified = metadata
                .modified()
                .map(|m| chrono::DateTime::<chrono::Utc>::from(m).to_rfc3339())
                .unwrap_or_default();
            let relative = path.strip_prefix(base).unwrap_or(&path).display();
            out.push(format!("{relative}\t{}\t{modified}", metadata.len()));
        }
    }
    let mut lines = Vec::new();
    walk(base, base, &mut lines);
    lines.sort();
    lines.join("\n")
}

pub struct ReportSources {
    pub app_data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub ui_state: Value,
    pub include_steamvr_logs: bool,
    pub include_vrchat_logs: bool,
}

/// Collects everything for a debug report and stores the zip as the pending report.
pub async fn create(sources: ReportSources) -> Result<usize, String> {
    // a failed build must not leave an older report for a save or retry to send
    *PENDING_REPORT.lock().await = None;

    let profile = current_user_profile_pattern();
    let profile = profile.as_ref();

    let mut files = Vec::new();

    // the system, SteamVR, Steam Frame and app state for report.json
    let (mut report, steam_frame) = tokio::join!(
        system::collect(),
        crate::steam_frame::diagnostics::collect()
    );
    report["steamFrame"] = steam_frame.summary;
    report["ui"] = sources.ui_state;

    // settings with credentials removed, and the event log
    if let Some(json) = read_text_lossy(&sources.app_data_dir.join("settings.dat")) {
        let scrubbed = scrub_settings(&json, profile)
            .unwrap_or_else(|e| format!("settings.dat could not be read as JSON: {e}"));
        files.push(ReportFile::text("settings.json", scrubbed));
    }
    if let Some(json) = read_text_lossy(&sources.app_data_dir.join("event_log.dat")) {
        files.push(ReportFile::text(
            "event_log.json",
            scrub_text(&json, profile),
        ));
    }
    files.push(ReportFile::text(
        "store-protector.txt",
        list_store_protector(&sources.app_data_dir.join("StoreProtector")),
    ));

    // files from outside the app data directory
    if let Some(text) = std::env::current_exe()
        .ok()
        .and_then(|exe| read_text_lossy(&exe.with_file_name("panic.log")))
    {
        files.push(ReportFile::text("panic.log", scrub_text(&text, profile)));
    }
    if let Some(dir) = dirs::data_local_dir() {
        files.extend(collect_memory_watch(
            &dir.join("OyasumiVR").join("memory-watch"),
            profile,
        ));
    }

    // the Steam Frame helper's state and log, read from each paired headset
    for (pairing_id, text) in steam_frame.helper_output {
        files.push(ReportFile::text(
            format!("steam-frame/{pairing_id}.txt"),
            scrub_text(&text, profile),
        ));
    }

    // logs
    let mut log_dirs = vec![sources.log_dir];
    log_dirs.extend(crate::elevated_sidecar::launcher::privileged_dir());
    files.extend(collect_logs(&log_dirs, profile));

    let log_requests = [
        (external_logs::Source::SteamVr, sources.include_steamvr_logs),
        (external_logs::Source::VrChat, sources.include_vrchat_logs),
    ]
    .map(|(source, included)| external_logs::Request {
        source,
        dirs: included.then(|| source.dirs()),
    });
    let profile = profile.cloned();
    let zip = tokio::task::spawn_blocking(move || {
        let limit = ZipLimit {
            max_bytes: MAX_REPORT_BYTES,
            section_reserve: EXTERNAL_LOGS_SECTION_BYTES,
        };
        build_report_zip(report, &files, &log_requests, profile.as_ref(), limit)
    })
    .await
    .map_err(|e| e.to_string())??;
    let size = zip.len();
    *PENDING_REPORT.lock().await = Some(zip);
    Ok(size)
}

struct ZipLimit {
    max_bytes: usize,
    /// Space kept free for the `externalLogs` section while the logs are picked.
    section_reserve: usize,
}

/// Zips `report` as `report.json`, `files`, and the SteamVR and VRChat logs that fit in the space
/// left under `limit`. `report` gains an `externalLogs` section on what went in.
/// The zip passes `limit` only when `report` and `files` alone do.
fn build_report_zip(
    mut report: Value,
    files: &[ReportFile],
    log_requests: &[external_logs::Request],
    profile: Option<&Regex>,
    limit: ZipLimit,
) -> Result<Vec<u8>, String> {
    let report_part = |report: &Value| -> Result<Vec<u8>, String> {
        let json = serde_json::to_string_pretty(report).map_err(|e| e.to_string())?;
        compress(&ReportFile::text("report.json", scrub_text(&json, profile)))
    };

    // measure everything that always goes in
    let file_parts = files.iter().map(compress).collect::<Result<Vec<_>, _>>()?;
    let used = file_parts.iter().map(Vec::len).sum::<usize>() + report_part(&report)?.len();
    let budget = limit.max_bytes.saturating_sub(used + limit.section_reserve);

    // fill the space left with logs
    let (mut entries, mut outcomes) =
        external_logs::collect(log_requests, budget, SystemTime::now());

    // record the logs, dropping the last while over the limit
    loop {
        let sections = log_requests
            .iter()
            .zip(&outcomes)
            .map(|(request, outcome)| {
                let outcome = serde_json::to_value(outcome).map_err(|e| e.to_string())?;
                Ok((request.source.report_key().to_string(), outcome))
            });
        report["externalLogs"] = Value::Object(sections.collect::<Result<_, String>>()?);
        let report_part = report_part(&report)?;
        let parts = std::iter::once(report_part.as_slice())
            .chain(file_parts.iter().map(Vec::as_slice))
            .chain(entries.iter().map(|entry| entry.zip.as_slice()));
        let zip = assemble_zip(parts)?;
        if zip.len() <= limit.max_bytes {
            return Ok(zip);
        }
        let Some(entry) = entries.pop() else {
            return Ok(zip);
        };
        outcomes[entry.source_index].omit_for_size(entry.name);
    }
}

pub async fn pending_report() -> Option<Vec<u8>> {
    PENDING_REPORT.lock().await.clone()
}

pub async fn discard() {
    if PENDING_REPORT.lock().await.take().is_some() {
        log::info!("[Core] Discarded the pending debug report");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn pattern(names: &[&str], parents: &[&str]) -> Option<Regex> {
        let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        profile_path_pattern(&strings(names), &strings(parents))
    }

    #[test]
    fn scrub_text_replaces_the_username_in_profile_paths() {
        let text = r#"C:\Users\Raphii\AppData and C:\\Users\\raphii\\x and C:/Users/Raphii/y, Raphii says hi"#;
        assert_eq!(
            scrub_text(text, pattern(&["Raphii"], &[]).as_ref()),
            r#"C:\Users\<user>\AppData and C:\\Users\\<user>\\x and C:/Users/<user>/y, Raphii says hi"#
        );
    }

    #[test]
    fn scrub_text_keeps_a_longer_name_that_starts_with_the_username() {
        assert_eq!(
            scrub_text(r"C:\Users\Raphiiko", pattern(&["Raphii"], &[]).as_ref()),
            r"C:\Users\Raphiiko"
        );
    }

    #[test]
    fn scrub_text_replaces_a_username_that_ends_in_punctuation() {
        let text = r#"C:\Users\raph-\AppData "C:\\Users\\raph-" C:\Users\Bob!"#;
        assert_eq!(
            scrub_text(text, pattern(&["raph-", "Bob!"], &[]).as_ref()),
            r#"C:\Users\<user>\AppData "C:\\Users\\<user>" C:\Users\<user>"#
        );
    }

    #[test]
    fn scrub_text_replaces_every_name_of_the_profile_folder() {
        let text = r"C:\Users\RAPHAE~1\AppData\Local\Temp D:\Profiles\Raphael\x C:\Users\NewName\y";
        assert_eq!(
            scrub_text(
                text,
                pattern(&["NewName", "Raphael", "RAPHAE~1"], &["Profiles"]).as_ref()
            ),
            r"C:\Users\<user>\AppData\Local\Temp D:\Profiles\<user>\x C:\Users\<user>\y"
        );
    }

    #[test]
    fn user_profile_pattern_covers_renamed_short_and_drive_root_profiles() {
        let profiles = [
            PathBuf::from(r"C:\Users\Raphael"),
            PathBuf::from(r"C:\Users\RAPHAE~1"),
            PathBuf::from(r"D:\Old"),
        ];
        let profile = user_profile_pattern(Some("NewName".into()), &profiles);
        let text = r#"C:\Users\NewName\a C:\Users\RAPHAE~1\b "D:\\Old\\c" d:/old/d D:\Older\e"#;
        assert_eq!(
            scrub_text(text, profile.as_ref()),
            r#"C:\Users\<user>\a C:\Users\<user>\b "D:\\<user>\\c" d:/<user>/d D:\Older\e"#
        );
    }

    #[test]
    fn profile_path_pattern_needs_a_name() {
        assert!(pattern(&[""], &["Profiles"]).is_none());
    }

    #[test]
    fn scrub_text_removes_token_parameters() {
        let text = "oyasumivr://x#access_token=abc123&state=s1 wss://pipeline?authToken=xyz&x=1 \
                    ?accessToken=a&clientSecret=b&tokens=3";
        assert_eq!(
            scrub_text(text, None),
            "oyasumivr://x#access_token=<removed>&state=s1 wss://pipeline?authToken=<removed>&x=1 \
             ?accessToken=<removed>&clientSecret=<removed>&tokens=3"
        );
    }

    #[test]
    fn scrub_text_removes_bearer_tokens() {
        let text = r#"curl -H "Authorization: Bearer abc.def-1" -H 'authorization: bearer xyz' x"#;
        assert_eq!(
            scrub_text(text, None),
            r#"curl -H "Authorization: Bearer <removed>" -H 'authorization: bearer <removed>' x"#
        );
    }

    #[test]
    fn scrub_text_masks_public_ipv4_addresses_only() {
        let text = "joined [100.124.184.7, 172.23.224.1, 192.168.1.6, 10.0.0.2, 169.254.1.1] \
                    found 127.0.0.1:9000 on 224.0.0.251, peer 8.8.8.8:443 via 172.32.0.1. \
                    gateway 1.1.1.1.";
        assert_eq!(
            scrub_text(text, None),
            "joined [100.124.184.7, 172.23.224.1, 192.168.1.6, 10.0.0.2, 169.254.1.1] \
             found 127.0.0.1:9000 on 224.0.0.251, peer <public-ip>:443 via <public-ip>. \
             gateway <public-ip>."
        );
    }

    #[test]
    fn scrub_text_masks_public_ipv6_addresses_only() {
        let text = "from [2a02:a46:1::5]:443 and 2001:db8:0:0:0:0:0:1, joined ::1 fe80::1c2b:3a4d \
                    fd7a:115c:a1e0::1 at 12:34:56 in crate::mdns::run";
        assert_eq!(
            scrub_text(text, None),
            "from [<public-ip>]:443 and <public-ip>, joined ::1 fe80::1c2b:3a4d \
             fd7a:115c:a1e0::1 at 12:34:56 in crate::mdns::run"
        );
    }

    #[test]
    fn scrub_text_masks_ipv6_addresses_next_to_punctuation() {
        let text = "ip:2001:db8::1 data:2001:db8::2 abc:2001:db8::3, failed to reach 2001:db8::4. \
                    2a02:a46:1::5: timed out, at:2001:db8::6: refused, 2001:db8:: is a prefix";
        assert_eq!(
            scrub_text(text, None),
            "ip:<public-ip> data:<public-ip> abc:<public-ip>, failed to reach <public-ip>. \
             <public-ip>: timed out, at:<public-ip>: refused, <public-ip> is a prefix"
        );
    }

    #[test]
    fn scrub_text_masks_ipv6_addresses_with_an_unbracketed_port() {
        let text = "osc 2a02:a46:1::5:12345 query 2a02:a46:1::6:9000 local fd12:3456::1:54321";
        assert_eq!(
            scrub_text(text, None),
            "osc <public-ip>:12345 query <public-ip> local fd12:3456::1:54321"
        );
    }

    #[test]
    fn scrub_text_masks_ipv6_addresses_with_an_ipv4_tail() {
        let text = "2606:4700::10.0.0.1 [2a02:a46::8.8.8.8]:443 ::ffff:8.8.8.8 ::ffff:10.0.0.1 \
                    fd12:3456::10.0.0.1";
        assert_eq!(
            scrub_text(text, None),
            "<public-ip> [<public-ip>]:443 ::ffff:<public-ip> ::ffff:10.0.0.1 \
             fd12:3456::10.0.0.1"
        );
    }

    #[test]
    fn scrub_text_masks_full_ipv6_addresses_after_a_label() {
        let text = "ip:2a02:a46:1234:5678:9abc:def0:1234:5678 ip:2001:db8:0:0:0:0:0:1, \
                    2a02:a46:1234:5678:9abc:def0:1234:5678:443 \
                    addr:2a02:a46:1234:5678:9abc:def0:1234:5678:443";
        assert_eq!(
            scrub_text(text, None),
            "ip:<public-ip> ip:<public-ip>, <public-ip>:443 addr:<public-ip>:443"
        );
    }

    #[test]
    fn scrub_text_keeps_local_ipv6_addresses_with_a_global_looking_tail() {
        let text = "fd12:2345:6789::1 [fd12:2345:6789::1]:5353 fe80:2001:db8::1%12 \
                    ff02:2001:db8::1, fd12:2345:6789::1: refused";
        assert_eq!(scrub_text(text, None), text);
    }

    #[test]
    fn scrub_text_keeps_version_numbers() {
        let text = "driver 31.0.15.5222, firmware 1.2.3.4.5, build 10.0.26300.1, v1.2.3.4";
        assert_eq!(scrub_text(text, None), text);
    }

    #[test]
    fn scrub_settings_keeps_quoted_commands_valid_json() {
        let json = r#"{"RUN_AUTOMATIONS": {
            "onSleepModeEnableCommands": "curl -H \"Authorization: Bearer abc\" \"https://x/?token=t\"",
            "onSleepModeDisableCommands": "curl -d \"password=\\a\" -d \"password=b\\c\" -d \"password=d\\\\\""
        }}"#;
        let scrubbed: Value = serde_json::from_str(&scrub_settings(json, None).unwrap()).unwrap();
        let commands = &scrubbed["RUN_AUTOMATIONS"];
        assert_eq!(
            commands["onSleepModeEnableCommands"],
            r#"curl -H "Authorization: Bearer <removed>" "https://x/?token=<removed>""#
        );
        assert_eq!(
            commands["onSleepModeDisableCommands"],
            r#"curl -d "password=<removed>" -d "password=<removed>" -d "password=<removed>""#
        );
    }

    #[test]
    fn scrub_settings_removes_credentials_and_keeps_the_rest() {
        let json = r#"{
            "VRCHAT_API": {"profiles": [{"authCookie": "a", "twoFactorCookie": null,
                "rememberedCredentials": {"username": "u", "password": "p"}, "protectedSecret": "s",
                "userId": "usr_1", "username": "login", "displayName": "Raphii",
                "pendingTwoFactorLoginIdentifier": "login"}]},
            "APP_SETTINGS": {"mqttPassword": "", "mqttProtectedPassword": "x", "mqttHost": "10.0.0.2",
                "mqttUsername": "mqtt", "oscServerEnabled": true},
            "PULSOID_API": {"accessToken": "t", "username": "pulsoid", "expiresAt": 5},
            "STEAM_FRAME_PAIRING": {"pairings": [{"privateKey": "k", "token": "t",
                "publicKey": "ssh-rsa AAAA", "certPin": "c"}]}
        }"#;
        let scrubbed: Value = serde_json::from_str(&scrub_settings(json, None).unwrap()).unwrap();
        let profile = &scrubbed["VRCHAT_API"]["profiles"][0];
        assert_eq!(profile["authCookie"], REMOVED);
        assert_eq!(profile["twoFactorCookie"], Value::Null);
        assert_eq!(profile["rememberedCredentials"], REMOVED);
        assert_eq!(profile["protectedSecret"], REMOVED);
        assert_eq!(profile["userId"], "usr_1");
        assert_eq!(profile["username"], REMOVED);
        assert_eq!(profile["displayName"], "Raphii");
        assert_eq!(profile["pendingTwoFactorLoginIdentifier"], REMOVED);
        let app = &scrubbed["APP_SETTINGS"];
        assert_eq!(app["mqttPassword"], "");
        assert_eq!(app["mqttProtectedPassword"], REMOVED);
        assert_eq!(app["mqttHost"], "10.0.0.2");
        assert_eq!(app["mqttUsername"], REMOVED);
        assert_eq!(app["oscServerEnabled"], true);
        assert_eq!(scrubbed["PULSOID_API"]["accessToken"], REMOVED);
        assert_eq!(scrubbed["PULSOID_API"]["username"], REMOVED);
        assert_eq!(scrubbed["PULSOID_API"]["expiresAt"], 5);
        let pairing = &scrubbed["STEAM_FRAME_PAIRING"]["pairings"][0];
        assert_eq!(pairing["privateKey"], REMOVED);
        assert_eq!(pairing["token"], REMOVED);
        assert_eq!(pairing["publicKey"], "ssh-rsa AAAA");
        assert_eq!(pairing["certPin"], "c");
    }

    #[test]
    fn assemble_zip_keeps_every_compressed_file() {
        let files = [
            ReportFile::text("report.json", "{}"),
            ReportFile::text("vrchat-logs/output_log_a.txt", "line ".repeat(1000)),
        ];
        let parts: Vec<Vec<u8>> = files.iter().map(|file| compress(file).unwrap()).collect();
        let zip = assemble_zip(parts.iter().map(Vec::as_slice)).unwrap();
        assert!(zip.len() <= parts.iter().map(Vec::len).sum());

        let mut archive = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
        let mut log = String::new();
        archive
            .by_name("vrchat-logs/output_log_a.txt")
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert_eq!(archive.len(), 2);
        assert_eq!(log, "line ".repeat(1000));
    }

    #[test]
    fn build_report_zip_stays_within_the_limit_and_names_only_the_logs_in_it() {
        // letters from a fixed generator, which deflate cannot shrink much
        let dir = tempfile::tempdir().unwrap();
        let mut state = 1u64;
        for name in ["output_log_a.txt", "output_log_b.txt", "output_log_c.txt"] {
            let noise: Vec<u8> = (0..10_000)
                .map(|_| {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    b'a' + ((state >> 33) % 26) as u8
                })
                .collect();
            fs::write(dir.path().join(name), noise).unwrap();
        }
        let requests = [external_logs::Request {
            source: external_logs::Source::VrChat,
            dirs: Some(vec![dir.path().to_path_buf()]),
        }];

        for max_bytes in (2_000..25_000).step_by(100) {
            let limit = ZipLimit {
                max_bytes,
                section_reserve: 0,
            };
            let zip = build_report_zip(serde_json::json!({}), &[], &requests, None, limit).unwrap();
            assert!(zip.len() <= max_bytes, "{} > {max_bytes}", zip.len());

            let mut archive = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
            let mut report = String::new();
            archive
                .by_name("report.json")
                .unwrap()
                .read_to_string(&mut report)
                .unwrap();
            let report: Value = serde_json::from_str(&report).unwrap();
            let mut named: Vec<String> = report["externalLogs"]["vrchat"]["included"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| format!("vrchat-logs/{}", name.as_str().unwrap()))
                .collect();
            let mut zipped: Vec<String> = (0..archive.len())
                .map(|index| archive.by_index(index).unwrap().name().unwrap().to_string())
                .filter(|name| name != "report.json")
                .collect();
            named.sort();
            zipped.sort();
            assert_eq!(zipped, named, "at {max_bytes} bytes");

            let outcome = &report["externalLogs"]["vrchat"];
            let omitted = outcome["omittedForSize"].as_array().unwrap().len();
            let status = match (named.is_empty(), omitted) {
                (true, _) => "noneIncluded",
                (false, 0) => "included",
                (false, _) => "partlyIncluded",
            };
            assert_eq!(outcome["status"], status, "at {max_bytes} bytes");
        }
    }

    #[test]
    fn build_zip_writes_every_file() {
        let files = vec![
            ReportFile::text("report.json", "{}"),
            ReportFile::text("logs/OyasumiVR.log", "line"),
        ];
        let mut archive = zip::ZipArchive::new(Cursor::new(build_zip(&files).unwrap())).unwrap();
        let mut report = String::new();
        archive
            .by_name("report.json")
            .unwrap()
            .read_to_string(&mut report)
            .unwrap();
        let mut log = String::new();
        archive
            .by_name("logs/OyasumiVR.log")
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert_eq!(archive.len(), 2);
        assert_eq!(report, "{}");
        assert_eq!(log, "line");
    }
}
