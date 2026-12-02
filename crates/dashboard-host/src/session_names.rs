//! Resolve renamed Zellij sockets by their peer PID, never by pane IDs or titles.
use crate::process::Process;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct SessionResolution {
    pub names: BTreeMap<u32, String>,
    pub displaced: std::collections::BTreeSet<u32>,
}

pub fn current_sessions(processes: &[Process]) -> SessionResolution {
    let index = session_index_path()
        .and_then(|path| index_names(&path).ok())
        .unwrap_or_default();
    current_sessions_with_index(processes, &index)
}

fn session_index_path() -> Option<PathBuf> {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let cache = if cfg!(target_os = "macos") {
        home()?.join("Library/Caches/org.Zellij-Contributors.Zellij")
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| home().map(|path| path.join(".cache")))?
            .join("zellij")
    };
    Some(cache.join("contract_version_1/session_index.sqlite"))
}

fn index_names(path: &Path) -> rusqlite::Result<BTreeMap<String, String>> {
    use rusqlite::{Connection, OpenFlags};
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_millis(100))?;
    let mut statement = db.prepare("SELECT id, name FROM sessions WHERE id IS NOT NULL")?;
    let names = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    names.collect()
}

fn current_sessions_with_index(
    processes: &[Process],
    names_by_id: &BTreeMap<String, String>,
) -> SessionResolution {
    let sockets: BTreeMap<_, _> = processes
        .iter()
        .filter_map(|process| {
            crate::process::server_socket(process).map(|socket| (process.pid, socket))
        })
        .collect();
    let directories: std::collections::BTreeSet<_> = sockets
        .values()
        .filter_map(|socket| socket.parent().map(Path::to_owned))
        .collect();
    let mut resolution = SessionResolution::default();
    for directory in directories {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            use std::os::unix::fs::FileTypeExt;
            if !entry.file_type().is_ok_and(|kind| kind.is_socket()) {
                continue;
            }
            let Some(pid) = peer_pid(&entry.path()) else {
                continue;
            };
            if sockets.contains_key(&pid) {
                if let Some(id) = entry.file_name().to_str() {
                    let name = names_by_id
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.to_owned());
                    resolution.names.insert(pid, name);
                }
            }
        }
    }
    for (pid, socket) in &sockets {
        if resolution.names.contains_key(pid) {
            continue;
        }
        if let Some(peer) = peer_pid(socket) {
            if peer != *pid && resolution.names.contains_key(&peer) {
                resolution.displaced.insert(*pid);
            }
        }
    }
    resolution
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn peer_pid(path: &Path) -> Option<u32> {
    use std::{mem, os::fd::AsRawFd, os::unix::net::UnixStream};
    let stream = UnixStream::connect(path).ok()?;
    #[cfg(target_os = "macos")]
    let (level, option, mut value) = (libc::SOL_LOCAL, libc::LOCAL_PEERPID, 0 as libc::pid_t);
    #[cfg(target_os = "linux")]
    let (level, option, mut value) = (
        libc::SOL_SOCKET,
        libc::SO_PEERCRED,
        libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        },
    );
    let mut length = mem::size_of_val(&value) as libc::socklen_t;
    // SAFETY: value and length are initialized writable buffers of the exact
    // type expected by this platform's getsockopt; stream owns the live fd.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            level,
            option,
            std::ptr::from_mut(&mut value).cast(),
            &mut length,
        )
    };
    if result != 0 || length as usize != mem::size_of_val(&value) {
        return None;
    }
    #[cfg(target_os = "linux")]
    let value = value.pid;
    u32::try_from(value).ok().filter(|pid| *pid > 0)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn peer_pid(_path: &Path) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_server_whose_socket_is_owned_by_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("same session");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let pid = std::process::id();
        let processes: Vec<_> = [u32::MAX, pid]
            .into_iter()
            .map(|pid| Process {
                pid,
                ppid: 1,
                started: "now".into(),
                command: format!("zellij --server {}", socket.display()),
            })
            .collect();
        let resolution = current_sessions(&processes);
        assert_eq!(resolution.names.get(&pid).unwrap(), "same session");
        assert_eq!(resolution.displaced, [u32::MAX].into());
        drop(listener);
    }

    #[test]
    fn resolves_renamed_socket_to_its_server_process() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("old");
        let renamed = directory.path().join("새 세션");
        let listener = std::os::unix::net::UnixListener::bind(&original).unwrap();
        std::fs::rename(&original, &renamed).unwrap();
        let pid = std::process::id();
        let processes = vec![Process {
            pid,
            ppid: 1,
            started: "now".into(),
            command: format!("zellij --server {}", original.display()),
        }];
        assert_eq!(
            current_sessions(&processes).names.get(&pid).unwrap(),
            "새 세션"
        );
        drop(listener);
    }

    #[test]
    fn stable_socket_id_uses_the_current_name_from_the_zellij_index() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("3f9a1c07b2de");
        let path = directory.path().join("session_index.sqlite");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions (id TEXT, name TEXT);
             INSERT INTO sessions VALUES ('3f9a1c07b2de', 'new session');",
        )
        .unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let pid = std::process::id();
        let processes = [Process {
            pid,
            ppid: 1,
            started: "now".into(),
            command: format!("zellij --server {}", socket.display()),
        }];
        let index = index_names(&path).unwrap();
        let result = current_sessions_with_index(&processes, &index);
        assert_eq!(result.names.get(&pid).unwrap(), "new session");
    }
}
