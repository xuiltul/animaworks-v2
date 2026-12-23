//! `DATA/server.pid` read by the rule v1's CLIs use (`core/platform/pid.py:15-46`,
//! `core/platform/process.py:30-88`, with the image tags of v1 branch `rt-compat`).
//!
//! A pid counts as a running server when the process exists and is not a zombie, and it is not
//! provably unrelated: owned by this user (unless we run as root) and running an executable
//! whose name contains one of [`SERVER_IMAGE_TAGS`]. When the owner or the executable cannot be
//! read, the pid still counts, as in v1, so a start is refused rather than risked.

use std::path::Path;

/// v1 `_SERVER_IMAGE_TAGS` (rt-compat): the Python server and the Rust runtime server.
pub const SERVER_IMAGE_TAGS: &[&str] = &["python", "pypy", "animaworks-v2"];

/// v1 `read_server_pid`: `None` when the file is absent, unreadable or not an integer.
pub fn read_server_pid(data_dir: &Path) -> Option<i32> {
    let text = std::fs::read_to_string(data_dir.join("server.pid")).ok()?;
    text.trim().parse::<i32>().ok()
}

/// v1 `is_server_running`.
pub fn is_server_running(data_dir: &Path) -> bool {
    read_server_pid(data_dir).is_some_and(|pid| is_process_alive(pid) && !is_unrelated_process(pid))
}

/// The running server `server.pid` names, when it is another process than this one: the
/// supervisor must not start beside it (v1 or a second Rust server).
pub fn other_running_server(data_dir: &Path) -> Option<i32> {
    let pid = read_server_pid(data_dir)?;
    let own = i32::try_from(std::process::id()).ok();
    (Some(pid) != own && is_process_alive(pid) && !is_unrelated_process(pid)).then_some(pid)
}

/// v1 `is_process_alive`: exists and is not a zombie. A process whose state cannot be read is
/// not alive (psutil raises, v1 answers false).
pub fn is_process_alive(pid: i32) -> bool {
    pid > 0 && identity(pid).is_some_and(|p| !p.zombie)
}

/// v1 `is_unrelated_process`: true only when the process is known to be something else.
pub fn is_unrelated_process(pid: i32) -> bool {
    let Some(process) = identity(pid) else {
        return false;
    };
    let root = unsafe { libc::geteuid() } == 0;
    if !root && process.uid != unsafe { libc::getuid() } {
        return true;
    }
    match process.image {
        Some(image) if !image.is_empty() => {
            !SERVER_IMAGE_TAGS.iter().any(|tag| image.contains(tag))
        }
        _ => false,
    }
}

struct Identity {
    uid: libc::uid_t,
    zombie: bool,
    /// Lower-cased executable file name (v1 `_process_image_name`: exe, else name).
    image: Option<String>,
}

fn file_name_lower(path: &str) -> Option<String> {
    let name = Path::new(path)
        .file_name()?
        .to_string_lossy()
        .to_lowercase();
    (!name.is_empty()).then_some(name)
}

#[cfg(target_os = "macos")]
fn identity(pid: i32) -> Option<Identity> {
    if pid <= 0 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        )
    };
    if read < size {
        return None;
    }
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len =
        unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    let exe = (len > 0)
        .then(|| String::from_utf8_lossy(&buf[..len as usize]).into_owned())
        .and_then(|path| file_name_lower(&path));
    let c_name = |raw: &[libc::c_char]| {
        let bytes: Vec<u8> = raw
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).to_lowercase()
    };
    let name = Some(c_name(&info.pbi_name))
        .filter(|n| !n.is_empty())
        .or_else(|| Some(c_name(&info.pbi_comm)).filter(|n| !n.is_empty()));
    Some(Identity {
        uid: info.pbi_uid,
        zombie: info.pbi_status == libc::SZOMB,
        image: exe.or(name),
    })
}

#[cfg(target_os = "linux")]
fn identity(pid: i32) -> Option<Identity> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let end = stat.rfind(')')?;
    let zombie = stat[end + 1..].split_whitespace().next()? == "Z";
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|real| real.parse::<libc::uid_t>().ok())?;
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|path| file_name_lower(&path.to_string_lossy()));
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty());
    Some(Identity {
        uid,
        zombie,
        image: exe.or(name),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn identity(_pid: i32) -> Option<Identity> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_with_pid(text: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("server.pid"), text).unwrap();
        tmp
    }

    #[test]
    fn reads_the_pid_like_v1() {
        assert_eq!(read_server_pid(data_with_pid(" 4242\n").path()), Some(4242));
        assert_eq!(read_server_pid(data_with_pid("x").path()), None);
        assert_eq!(read_server_pid(tempfile::tempdir().unwrap().path()), None);
    }

    #[test]
    fn this_test_process_is_alive_and_its_image_decides_relatedness() {
        let own = std::process::id() as i32;
        assert!(is_process_alive(own));
        // The test binary is named after the crate ("animaworks_v2-<hash>"), which carries no
        // server tag: v1 would call it unrelated, exactly like any other non-server program.
        let image = identity(own).and_then(|p| p.image).unwrap();
        assert_eq!(
            is_unrelated_process(own),
            !SERVER_IMAGE_TAGS.iter().any(|tag| image.contains(tag))
        );
    }

    #[test]
    fn a_dead_pid_is_not_a_server() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert!(!is_process_alive(pid));
        let data = data_with_pid(&pid.to_string());
        assert!(!is_server_running(data.path()));
        assert_eq!(other_running_server(data.path()), None);
    }

    #[test]
    fn a_live_python_process_is_a_running_server() {
        let Ok(mut child) = std::process::Command::new("python3")
            .args(["-c", "import time; time.sleep(30)"])
            .spawn()
        else {
            return;
        };
        let pid = child.id() as i32;
        let data = data_with_pid(&pid.to_string());
        let running = is_server_running(data.path());
        let other = other_running_server(data.path());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(running);
        assert_eq!(other, Some(pid));
    }

    #[test]
    fn this_process_is_never_the_other_server() {
        let data = data_with_pid(&std::process::id().to_string());
        assert_eq!(other_running_server(data.path()), None);
    }
}
