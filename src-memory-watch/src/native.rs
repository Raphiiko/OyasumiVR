use crate::{Identity, Process, GIB};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr::null_mut,
    time::{Duration, Instant},
};
use windows_sys::Wdk::{
    Foundation::NtQueryObject,
    System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::{
        GetDiskFreeSpaceExW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
    System::{
        Diagnostics::{Debug::*, ToolHelp::*},
        ProcessStatus::*,
        Threading::*,
    },
    UI::WindowsAndMessaging::*,
};

pub struct Handle(pub HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

pub fn open(pid: u32, access: u32) -> io::Result<Handle> {
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(Handle(handle))
    }
}

pub fn identity(pid: u32) -> io::Result<Identity> {
    let handle = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    created(&handle).map(|created| Identity { pid, created })
}

fn created(handle: &Handle) -> io::Result<u64> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    if unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64)
}

pub fn root_handle(id: Identity) -> io::Result<Handle> {
    let handle = open(id.pid, PROCESS_QUERY_LIMITED_INFORMATION | 0x00100000)?;
    if created(&handle)? != id.created {
        return Err(io::Error::other("process identity changed"));
    }
    Ok(handle)
}

pub fn alive(handle: &Handle) -> bool {
    unsafe { WaitForSingleObject(handle.0, 0) == WAIT_TIMEOUT }
}

pub fn snapshot(seeds: &HashSet<Identity>) -> io::Result<Vec<Process>> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Handle(raw);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut processes = Vec::new();
    let mut success = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while success != 0 {
        let len = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        processes.push(Process {
            id: Identity {
                pid: entry.th32ProcessID,
                created: 0,
            },
            parent: entry.th32ParentProcessID,
            name: String::from_utf16_lossy(&entry.szExeFile[..len]),
            private: None,
            resident: None,
            error: None,
        });
        success = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    let mut candidates: HashSet<_> = seeds.iter().map(|id| id.pid).collect();
    loop {
        let before = candidates.len();
        for process in &processes {
            if candidates.contains(&process.parent) {
                candidates.insert(process.id.pid);
            }
        }
        if candidates.len() == before {
            break;
        }
    }
    processes.retain(|process| candidates.contains(&process.id.pid));
    for process in &mut processes {
        match open(process.id.pid, PROCESS_QUERY_LIMITED_INFORMATION)
            .and_then(|handle| created(&handle))
        {
            Ok(created) => process.id.created = created,
            Err(error) => process.error = Some(error.to_string()),
        }
    }
    Ok(processes)
}

pub fn measure(process: &mut Process) {
    let result = (|| {
        let handle = open(process.id.pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
        if created(&handle)? != process.id.created {
            return Err(io::Error::other("process identity changed"));
        }
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        if unsafe {
            K32GetProcessMemoryInfo(
                handle.0,
                &mut counters as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
                counters.cb,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        process.private = Some(counters.PrivateUsage as u64);
        process.resident = Some(counters.WorkingSetSize as u64);
        Ok(())
    })();
    if let Err(error) = result {
        process.error = Some(error.to_string());
    }
}

/// Opens the process that `id` names, never a later one that reuses its PID.
fn open_exact(id: Identity, access: u32) -> io::Result<Handle> {
    let handle = open(id.pid, access)?;
    if created(&handle)? != id.created {
        return Err(io::Error::other("process identity changed"));
    }
    Ok(handle)
}

pub fn handle_count(id: Identity) -> io::Result<u32> {
    let handle = open_exact(id, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut count = 0;
    if unsafe { GetProcessHandleCount(handle.0, &mut count) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(count)
}

/// Runs an NT query with a growing buffer. The buffer is `u64` for the alignment the results need.
fn query(mut call: impl FnMut(*mut std::ffi::c_void, u32) -> NTSTATUS) -> io::Result<Vec<u64>> {
    let mut buffer = vec![0u64; 8 * 1024];
    loop {
        let status = call(buffer.as_mut_ptr().cast(), (buffer.len() * 8) as u32);
        match status {
            STATUS_SUCCESS => return Ok(buffer),
            STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_OVERFLOW | STATUS_BUFFER_TOO_SMALL
                if buffer.len() < 4 * 1024 * 1024 =>
            {
                buffer = vec![0; buffer.len() * 2];
            }
            _ => return Err(io::Error::other(format!("NT status {status:#x}"))),
        }
    }
}

/// Reads a `UNICODE_STRING` whose text lies inside `buffer`, with the address where its text ends.
fn unicode_string(buffer: &[u64], offset: usize) -> Option<(String, usize)> {
    let bytes = buffer.as_ptr_range();
    let header = buffer.get(offset / 8..offset / 8 + 2)?;
    let (length, capacity) = (header[0] as u16 as usize, (header[0] >> 16) as u16 as usize);
    let start = (header[1] as usize).checked_sub(bytes.start as usize)?;
    let end = start + capacity.max(length);
    if start % 2 != 0 || end > buffer.len() * 8 {
        return None;
    }
    let text = unsafe {
        std::slice::from_raw_parts(
            bytes.start.cast::<u8>().add(start).cast::<u16>(),
            length / 2,
        )
    };
    Some((String::from_utf16_lossy(text), end))
}

pub fn command_line(id: Identity) -> io::Result<String> {
    let handle = open_exact(id, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let buffer = query(|data, size| unsafe {
        NtQueryInformationProcess(
            handle.0,
            ProcessCommandLineInformation,
            data,
            size,
            null_mut(),
        )
    })?;
    unicode_string(&buffer, 0)
        .map(|(text, _)| text)
        .ok_or_else(|| io::Error::other("unexpected command line layout"))
}

/// Counts the open handles of a process by object type index.
pub fn handle_types(id: Identity) -> io::Result<BTreeMap<u32, u32>> {
    const PROCESS_HANDLE_INFORMATION: i32 = 51;
    // the handle count and a reserved field come first, then five fields of 8 bytes per handle
    const HEADER: usize = 2;
    const ENTRY: usize = 5;
    let handle = open_exact(id, PROCESS_QUERY_INFORMATION)?;
    let buffer = query(|data, size| unsafe {
        NtQueryInformationProcess(handle.0, PROCESS_HANDLE_INFORMATION, data, size, null_mut())
    })?;
    let mut counts = BTreeMap::new();
    for entry in buffer[HEADER..]
        .chunks_exact(ENTRY)
        .take(buffer[0] as usize)
    {
        // the fourth field holds the granted access and, in its upper half, the type index
        *counts.entry((entry[3] >> 32) as u32).or_default() += 1;
    }
    Ok(counts)
}

/// The names of the kernel object types by type index. The indexes differ between Windows builds.
pub fn object_type_names() -> io::Result<BTreeMap<u32, String>> {
    const OBJECT_TYPES_INFORMATION: i32 = 3;
    const TYPE_INDEX_OFFSET: usize = 0x5A;
    let buffer = query(|data, size| unsafe {
        NtQueryObject(null_mut(), OBJECT_TYPES_INFORMATION, data, size, null_mut())
    })?;
    let mut names = BTreeMap::new();
    let mut offset = 8;
    for _ in 0..buffer[0] as u32 {
        let (name, end) = unicode_string(&buffer, offset)
            .ok_or_else(|| io::Error::other("unexpected object type layout"))?;
        let Some(field) = buffer.get((offset + TYPE_INDEX_OFFSET) / 8) else {
            break;
        };
        let index = field.to_le_bytes()[(offset + TYPE_INDEX_OFFSET) % 8];
        names.insert(index as u32, name);
        offset = end.next_multiple_of(8);
    }
    Ok(names)
}

pub fn free_space(directory: &Path) -> io::Result<u64> {
    let mut available = 0;
    if unsafe {
        GetDiskFreeSpaceExW(
            wide(directory).as_ptr(),
            &mut available,
            null_mut(),
            null_mut(),
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(available)
    }
}

pub fn hold_directory(directory: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(directory)
}

struct Budget<'a> {
    file: &'a File,
    directory: &'a Path,
    started: Instant,
    cancelled: bool,
}

unsafe extern "system" fn dump_callback(
    context: *mut std::ffi::c_void,
    input: *const MINIDUMP_CALLBACK_INPUT,
    output: *mut MINIDUMP_CALLBACK_OUTPUT,
) -> i32 {
    if (*input).CallbackType == CancelCallback as u32 {
        let budget = &mut *(context as *mut Budget);
        budget.cancelled |= budget.started.elapsed() > Duration::from_secs(120)
            || budget
                .file
                .metadata()
                .map_or(true, |metadata| metadata.len() >= 8 * GIB)
            || free_space(budget.directory).map_or(true, |space| space < GIB / 2);
        (*output).Anonymous.Anonymous2 = MINIDUMP_CALLBACK_OUTPUT_0_1 {
            CheckCancel: 1,
            Cancel: budget.cancelled as i32,
        };
    }
    1
}

pub fn dump(id: Identity, destination: &Path) -> io::Result<()> {
    let process = open(id.pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
    if created(&process)? != id.created {
        return Err(io::Error::other("process exited or PID was reused"));
    }
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let mut budget = Budget {
        file: &file,
        directory: destination.parent().unwrap(),
        started: Instant::now(),
        cancelled: false,
    };
    let callbacks = MINIDUMP_CALLBACK_INFORMATION {
        CallbackRoutine: Some(dump_callback),
        CallbackParam: &mut budget as *mut _ as *mut _,
    };
    let result = unsafe {
        MiniDumpWriteDump(
            process.0,
            id.pid,
            file.as_raw_handle(),
            MiniDumpWithFullMemory
                | MiniDumpWithFullMemoryInfo
                | MiniDumpWithThreadInfo
                | MiniDumpWithUnloadedModules,
            std::ptr::null(),
            std::ptr::null(),
            &callbacks,
        )
    };
    if result == 0 {
        if budget.cancelled {
            Err(io::Error::other(
                "capture cancelled: time, disk space or dump size budget exceeded",
            ))
        } else {
            Err(io::Error::last_os_error())
        }
    } else {
        file.sync_all()
    }
}

pub fn message(text: &str) -> bool {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(text).as_ptr(),
            wide(crate::text("title")).as_ptr(),
            MB_SETFOREGROUND | MB_ICONINFORMATION | MB_YESNO,
        ) == IDYES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_directory_handle_prevents_incident_reuse_until_child_exits() {
        use std::{os::windows::process::CommandExt, process::Command};
        let directory = std::env::temp_dir().join(format!(
            "oyasumivr-incident-ownership-{}",
            std::process::id()
        ));
        let moved = directory.with_extension("moved");
        std::fs::create_dir(&directory).unwrap();
        let guard = hold_directory(&directory).unwrap();
        let inherited = guard.try_clone().unwrap();
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Wait-Event"])
            .creation_flags(0x08000000)
            .stdin(inherited)
            .spawn()
            .unwrap();
        drop(guard);
        let blocked = std::fs::rename(&directory, &moved);
        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert_eq!(blocked.unwrap_err().raw_os_error(), Some(32));
        std::fs::rename(&directory, &moved).unwrap();
        std::fs::remove_dir(moved).unwrap();
    }

    #[test]
    fn expired_dump_requests_cooperative_cancellation() {
        let path =
            std::env::temp_dir().join(format!("oyasumivr-dump-budget-{}.tmp", std::process::id()));
        let file = File::create(&path).unwrap();
        let mut budget = Budget {
            file: &file,
            directory: path.parent().unwrap(),
            started: Instant::now() - Duration::from_secs(121),
            cancelled: false,
        };
        let input = MINIDUMP_CALLBACK_INPUT {
            CallbackType: CancelCallback as u32,
            ..Default::default()
        };
        let mut output = MINIDUMP_CALLBACK_OUTPUT::default();
        unsafe {
            assert_eq!(
                dump_callback(&mut budget as *mut _ as *mut _, &input, &mut output),
                1
            );
            let cancellation = output.Anonymous.Anonymous2;
            assert_eq!(cancellation.CheckCancel, 1);
            assert_eq!(cancellation.Cancel, 1);
        }
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
}
