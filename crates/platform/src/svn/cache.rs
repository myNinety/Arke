//! Read-only client for TortoiseSVN 1.14's TSVNCache/CacheInterface.h.
//! One bounded worker keeps a stalled cache from blocking the UI or spawning more readers.

use super::Status;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::{
    GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics,
};
use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{Owned, w};

type States = HashMap<String, Status>;
struct Request {
    dir: PathBuf,
    items: Vec<(Arc<str>, bool)>,
    reply: flume::Sender<Option<States>>,
}

pub(super) fn query(dir: &Path, items: &[(Arc<str>, bool)]) -> Option<States> {
    static WORKER: OnceLock<flume::Sender<Request>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = flume::bounded::<Request>(8);
        crate::spawn_thread("tsvn-cache", move || {
            let mut last_start = None;
            while let Ok(request) = rx.recv() {
                if !request.reply.is_disconnected() {
                    let result = read_batch(&request, &mut last_start);
                    let _ = request.reply.send(result);
                }
            }
        });
        tx
    });
    let (reply, rx) = flume::bounded(1);
    worker
        .try_send(Request {
            dir: dir.to_owned(),
            items: items.to_vec(),
            reply,
        })
        .ok()?;
    rx.recv_timeout(Duration::from_millis(650)).ok()?
}

fn pipe_name() -> Option<String> {
    let mut token = HANDLE::default();
    // SAFETY: query only the current process's logon ID, as used by GetCacheID.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) }.ok()?;
    // SAFETY: the caller owns the newly opened handle.
    let token = unsafe { Owned::new(token) };
    let mut info = TOKEN_STATISTICS::default();
    let mut len = 0;
    // SAFETY: the output buffer is a full TOKEN_STATISTICS.
    unsafe {
        GetTokenInformation(
            *token,
            TokenStatistics,
            Some((&raw mut info).cast()),
            size_of_val(&info) as u32,
            &raw mut len,
        )
    }
    .ok()?;
    let id = info.AuthenticationId;
    Some(format!(
        r"\\.\pipe\TSVNCache-{:08x}{:08x}",
        id.HighPart, id.LowPart
    ))
}

fn connect(last_start: &mut Option<Instant>) -> Option<File> {
    if crate::windows::elevation::is_elevated() {
        return None;
    }
    let mut mode = 1u32;
    let mut size = 4;
    // SAFETY: fixed registry names and one writable DWORD. Respect explicit opt-outs.
    let configured = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\TortoiseSVN"),
            w!("CacheType"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut mode).cast()),
            Some(&raw mut size),
        )
    };
    if configured.is_ok() && mode != 1 {
        return None;
    }
    let name = pipe_name()?;
    let open = || {
        OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(&name)
    };
    match open() {
        Ok(file) => return Some(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    if last_start.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
        return None;
    }
    let mut path = [0u16; 1024];
    let mut len = size_of_val(&path) as u32;
    // SAFETY: read only the machine installer registration, into the provided UTF-16 buffer.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"Software\TortoiseSVN"),
            w!("CachePath"),
            RRF_RT_REG_SZ,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&raw mut len),
        )
    }
    .ok()
    .ok()?;
    let exe = PathBuf::from(String::from_utf16(&path[..path.iter().position(|v| *v == 0)?]).ok()?);
    if !exe.is_absolute() || !exe.file_name()?.eq_ignore_ascii_case("TSVNCache.exe") {
        return None;
    }
    *last_start = Some(Instant::now());
    Command::new(&exe)
        .current_dir(exe.parent()?)
        .creation_flags(0x0800_0000)
        .spawn()
        .ok()?;
    for _ in 0..15 {
        std::thread::sleep(Duration::from_millis(20));
        if let Ok(file) = open() {
            return Some(file);
        }
    }
    None
}

fn read_batch(request: &Request, last_start: &mut Option<Instant>) -> Option<States> {
    let mut pipe = connect(last_start)?;
    let mut states = States::new();
    for (name, folder) in &request.items {
        if name.eq_ignore_ascii_case(".svn") {
            continue;
        }
        if request.reply.is_disconnected() {
            return None;
        }
        let path = request.dir.join(name.as_ref());
        // DWORD flags (known kind, folder, recursive, no notifications), WCHAR path[260].
        let mut packet = [0u8; 524];
        packet[0] = if *folder { 0x0f } else { 0x0d };
        for (i, unit) in path.as_os_str().encode_wide().enumerate() {
            if i >= 259 {
                return None;
            }
            packet[4 + i * 2..6 + i * 2].copy_from_slice(&unit.to_le_bytes());
        }
        if pipe.write(&packet).ok()? != packet.len() {
            return None;
        }
        let mut reply = [0u8; 64];
        if pipe.read(&mut reply).ok()? != 16 {
            return None;
        }
        if let Some(status) = decode(reply[2], reply[6])? {
            states.insert(name.to_string(), status);
        }
    }
    Some(states)
}

// svn_wc_status_kind. Unknown layouts or a cold miss must not imply clean.
fn decode(tree: u8, state: u8) -> Option<Option<Status>> {
    if tree == 1 {
        return Some(Some(Status::Conflict));
    }
    Some(Some(match state {
        2 => Status::Unversioned,
        3 => Status::Normal,
        4 => Status::Added,
        5 | 6 => Status::Deleted,
        7..=9 => Status::Modified,
        10 | 12 | 14 => Status::Conflict,
        11 | 13 => return Some(None),
        _ => return None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_status_is_not_clean() {
        assert_eq!(decode(0, 0), None);
        assert_eq!(decode(0, 1), None);
        assert_eq!(decode(0, 255), None);
        assert_eq!(decode(0, 11), Some(None));
        assert_eq!(decode(1, 3), Some(Some(Status::Conflict)));
        assert_eq!(decode(0, 8), Some(Some(Status::Modified)));
    }
}
