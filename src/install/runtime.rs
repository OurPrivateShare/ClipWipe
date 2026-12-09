//! Identify installed processes before replacement, retaining identities across updates.
use crate::Result;
#[cfg(any(target_os = "linux", test))]
use std::time::Duration;
use std::{collections::HashSet, io, path::Path};

const HEADER: &str = "ClipWipe runtime v1";
const MAX_INSTANCES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Instance {
    pid: u32,
    started: u64,
    #[cfg(windows)]
    session: u32,
    #[cfg(target_os = "linux")]
    uid: u32,
    #[cfg(target_os = "linux")]
    device: u64,
    #[cfg(target_os = "linux")]
    inode: u64,
    #[cfg(target_os = "linux")]
    display: Vec<u8>,
    #[cfg(target_os = "linux")]
    boot: String,
}

pub(super) fn snapshot(
    binary: &Path,
    previous: &[Instance],
    excluded: &[u32],
) -> Result<Vec<Instance>> {
    let mut instances = platform::snapshot(binary, previous, excluded)?;
    instances.sort_unstable_by_key(|instance| instance.pid);
    instances.dedup_by_key(|instance| instance.pid);
    if instances.len() > MAX_INSTANCES {
        return Err("安装实例数量超过安全限制".into());
    }
    Ok(instances)
}

pub(super) fn stop(instances: &[Instance], caller: Option<u32>) -> Result<()> {
    platform::stop(instances, caller)
}

pub(super) fn encode(instances: &[Instance]) -> String {
    use std::fmt::Write;
    let mut text = format!("{HEADER}\n");
    for instance in instances {
        #[cfg(windows)]
        writeln!(
            text,
            "windows\t{}\t{}\t{}",
            instance.pid, instance.started, instance.session
        )
        .expect("writing to a String cannot fail");
        #[cfg(target_os = "linux")]
        {
            let display = if instance.display.is_empty() {
                "-".to_owned()
            } else {
                instance
                    .display
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect()
            };
            writeln!(
                text,
                "linux\t{}\t{}\t{}\t{}\t{}\t{}\t{display}",
                instance.pid,
                instance.started,
                instance.uid,
                instance.device,
                instance.inode,
                instance.boot
            )
            .expect("writing to a String cannot fail");
        }
    }
    text
}

pub(super) fn decode(text: &str) -> Result<Vec<Instance>> {
    if text.len() > 1024 * 1024 || !text.ends_with('\n') {
        return Err("安装实例记录不完整或超过安全限制".into());
    }
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err("无法识别安装实例记录".into());
    }
    let mut instances = Vec::new();
    let mut seen = HashSet::new();
    for line in lines {
        let fields: Vec<_> = line.split('\t').collect();
        #[cfg(windows)]
        let instance = match fields.as_slice() {
            ["windows", pid, started, session] => Instance {
                pid: number(pid)?,
                started: number(started)?,
                session: number(session)?,
            },
            _ => return Err("安装实例记录格式不正确".into()),
        };
        #[cfg(target_os = "linux")]
        let instance = match fields.as_slice() {
            ["linux", pid, started, uid, device, inode, boot, display] => {
                if !valid_boot(boot) || display.len() > 32768 {
                    return Err("安装实例记录包含无效会话身份".into());
                }
                let display = if *display == "-" {
                    Vec::new()
                } else {
                    if display.is_empty() || display.len() % 2 != 0 {
                        return Err("安装实例记录包含无效显示身份".into());
                    }
                    display
                        .as_bytes()
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| {
                            let value = std::str::from_utf8(pair)?;
                            Ok(u8::from_str_radix(value, 16)?)
                        })
                        .collect::<Result<Vec<_>>>()?
                };
                Instance {
                    pid: number(pid)?,
                    started: number(started)?,
                    uid: number(uid)?,
                    device: number(device)?,
                    inode: number(inode)?,
                    boot: boot.to_string(),
                    display,
                }
            }
            _ => return Err("安装实例记录格式不正确".into()),
        };
        if instance.pid == 0
            || instance.started == 0
            || !seen.insert(instance.pid)
            || instances.len() >= MAX_INSTANCES
        {
            return Err("安装实例记录包含无效或重复进程身份".into());
        }
        #[cfg(target_os = "linux")]
        if instance.inode == 0 {
            return Err("安装实例记录包含无效映像身份".into());
        }
        instances.push(instance);
    }
    Ok(instances)
}

fn number<T: std::str::FromStr>(text: &str) -> Result<T> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("安装实例记录包含无效数值".into());
    }
    text.parse().map_err(|_| "安装实例记录数值越界".into())
}

#[cfg(target_os = "linux")]
fn valid_boot(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::OsString,
        os::windows::{
            ffi::OsStringExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
    };
    use windows_sys::Win32::{
        Foundation::{
            ERROR_INVALID_PARAMETER, FILETIME, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
                QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
            },
        },
    };
    const SYNCHRONIZE: u32 = 0x0010_0000;

    fn open(pid: u32, access: u32) -> io::Result<OwnedHandle> {
        let raw = unsafe { OpenProcess(access, 0, pid) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    fn identity(pid: u32, process: &OwnedHandle) -> io::Result<Instance> {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if unsafe {
            GetProcessTimes(
                process.as_raw_handle(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut session = 0;
        if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Instance {
            pid,
            started: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
            session,
        })
    }

    fn image(process: &OwnedHandle) -> io::Result<std::path::PathBuf> {
        let mut buffer = vec![0u16; 32768];
        let mut length = buffer.len() as u32;
        if unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, buffer.as_mut_ptr(), &mut length)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(OsString::from_wide(&buffer[..length as usize]).into())
    }

    fn normalized(path: &Path) -> String {
        let text = path.to_string_lossy().replace('/', "\\");
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_lowercase()
    }

    pub(super) fn snapshot(
        binary: &Path,
        previous: &[Instance],
        excluded: &[u32],
    ) -> Result<Vec<Instance>> {
        let target = normalized(binary);
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
        let mut instances = Vec::new();
        while found != 0 {
            let pid = entry.th32ProcessID;
            if pid != 0 && !excluded.contains(&pid) {
                match open(pid, PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE) {
                    Ok(process) => {
                        if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) }
                            == WAIT_TIMEOUT
                        {
                            let known = previous.iter().any(|instance| instance.pid == pid);
                            let installed =
                                image(&process).is_ok_and(|path| normalized(&path) == target);
                            if known || installed {
                                match identity(pid, &process) {
                                    Ok(current) if installed || previous.contains(&current) => {
                                        instances.push(current)
                                    }
                                    Ok(_) => {}
                                    Err(error)
                                        if error.raw_os_error()
                                            == Some(ERROR_INVALID_PARAMETER as i32) => {}
                                    Err(error) => return Err(error.into()),
                                }
                            }
                        }
                    }
                    Err(error)
                        if previous.iter().any(|instance| instance.pid == pid)
                            && error.raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32) =>
                    {
                        return Err(error.into());
                    }
                    Err(_) => {}
                }
            }
            found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        Ok(instances)
    }

    pub(super) fn stop(instances: &[Instance], caller: Option<u32>) -> Result<()> {
        let session = caller
            .map(|pid| {
                let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
                identity(pid, &process).map(|instance| instance.session)
            })
            .transpose()?;
        // Pin every handle before terminating anything; PID reuse cannot retarget a handle.
        let mut targets = Vec::new();
        for instance in instances {
            if session.is_some_and(|session| session != instance.session) {
                continue;
            }
            let process = match open(
                instance.pid,
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE,
            ) {
                Ok(process) => process,
                Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
                continue;
            }
            if identity(instance.pid, &process)? == *instance {
                targets.push(process);
            }
        }
        for process in &targets {
            if unsafe { TerminateProcess(process.as_raw_handle(), 0) } == 0
                && unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } != WAIT_OBJECT_0
            {
                return Err(io::Error::last_os_error().into());
            }
        }
        for process in targets {
            if unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) } != WAIT_OBJECT_0 {
                return Err("未能在时限内关闭安装实例".into());
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::{
        collections::HashMap,
        fs,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::{ffi::OsStrExt, fs::MetadataExt},
        },
        path::PathBuf,
        ptr,
        sync::{Mutex, OnceLock},
        time::Instant,
    };

    #[derive(Clone, PartialEq, Eq)]
    struct ObservedImage {
        path: PathBuf,
        device: u64,
        inode: u64,
    }

    // A process may finish exec between the last enumeration and unlink. Retain
    // this operation's verified image identities so that late arrivals remain
    // identifiable even once their /proc executable is marked " (deleted)".
    fn observed_images(binary: &Path) -> io::Result<Vec<ObservedImage>> {
        static OBSERVED: OnceLock<Mutex<HashMap<PathBuf, Vec<ObservedImage>>>> = OnceLock::new();
        let current = match fs::metadata(binary) {
            Ok(metadata) => Some(ObservedImage {
                path: fs::canonicalize(binary)?,
                device: metadata.dev(),
                inode: metadata.ino(),
            }),
            Err(error) if gone(&error) => None,
            Err(error) => return Err(error),
        };
        let mut cache = OBSERVED
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| io::Error::other("映像身份缓存不可用"))?;
        let images = cache.entry(binary.to_owned()).or_default();
        if let Some(current) = current
            && !images.contains(&current)
        {
            if images.len() >= 128 {
                return Err(io::Error::other("本次操作观测的映像数量超过安全限制"));
            }
            images.push(current);
        }
        Ok(images.clone())
    }

    fn matches_observed(image: &ObservedImage, device: u64, inode: u64, path: &Path) -> bool {
        if image.device != device || image.inode != inode {
            return false;
        }
        if path == image.path {
            return true;
        }
        let mut deleted = image.path.as_os_str().as_bytes().to_vec();
        deleted.extend_from_slice(b" (deleted)");
        path.as_os_str().as_bytes() == deleted
    }

    fn boot() -> io::Result<String> {
        let value = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let value = value.trim().to_string();
        if !valid_boot(&value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "无效 Linux 启动身份",
            ));
        }
        Ok(value)
    }

    fn start_time(pid: u32) -> io::Result<u64> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let fields = text
            .rsplit_once(") ")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "无效进程 stat"))?
            .1;
        fields
            .split_whitespace()
            .nth(19)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "缺少进程创建时间"))?
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "无效进程创建时间"))
    }

    fn display(pid: u32) -> io::Result<Vec<u8>> {
        display_for_uid(pid, None)
    }

    fn display_for_uid(pid: u32, fallback_uid: Option<u32>) -> io::Result<Vec<u8>> {
        let environment = fs::read(format!("/proc/{pid}/environ"))?;
        let value = |name: &[u8]| {
            environment
                .split(|byte| *byte == 0)
                .find_map(|entry| entry.strip_prefix(name).filter(|value| !value.is_empty()))
        };
        if let Some(wayland) = value(b"WAYLAND_DISPLAY=") {
            let path = Path::new(std::ffi::OsStr::from_bytes(wayland));
            let path = if path.is_absolute() {
                path.to_owned()
            } else if let Some(runtime) = value(b"XDG_RUNTIME_DIR=") {
                Path::new(std::ffi::OsStr::from_bytes(runtime)).join(path)
            } else if let Some(uid) = fallback_uid {
                PathBuf::from(format!("/run/user/{uid}")).join(path)
            } else {
                path.to_owned()
            };
            let path = fs::canonicalize(&path).unwrap_or(path);
            let mut scope = b"wayland:".to_vec();
            scope.extend_from_slice(path.as_os_str().as_bytes());
            return Ok(scope);
        }
        if let Some(display) = value(b"DISPLAY=") {
            let mut scope = b"x11:".to_vec();
            let display = display.strip_prefix(b"unix/").unwrap_or(display);
            let display = display.strip_prefix(b"tcp/").unwrap_or(display);
            let length =
                display
                    .iter()
                    .rposition(|byte| *byte == b':')
                    .map_or(display.len(), |colon| {
                        display[colon..]
                            .iter()
                            .position(|byte| *byte == b'.')
                            .map_or(display.len(), |dot| colon + dot)
                    });
            scope.extend_from_slice(&display[..length]);
            return Ok(scope);
        }
        Ok(Vec::new())
    }

    fn sudo_uid(pid: u32) -> io::Result<Option<u32>> {
        let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
        let root = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .is_some_and(|line| line.split_whitespace().take(2).eq(["0", "0"]));
        if !root {
            return Ok(None);
        }
        let environment = fs::read(format!("/proc/{pid}/environ"))?;
        let uid = environment
            .split(|byte| *byte == 0)
            .find_map(|entry| entry.strip_prefix(b"SUDO_UID="))
            .and_then(|value| std::str::from_utf8(value).ok())
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|uid| *uid != 0);
        let Some(uid) = uid else {
            return Ok(None);
        };
        // NSS confirms the claimed identity; only an already-root caller may use it.
        let mut length = 16384;
        loop {
            let mut user = unsafe { std::mem::zeroed::<libc::passwd>() };
            let mut buffer = vec![0u8; length];
            let mut result = ptr::null_mut();
            let status = unsafe {
                libc::getpwuid_r(
                    uid,
                    &mut user,
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut result,
                )
            };
            if status == libc::ERANGE && length < 1024 * 1024 {
                length *= 2;
                continue;
            }
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status));
            }
            return Ok((!result.is_null() && user.pw_uid == uid).then_some(uid));
        }
    }

    fn identity(pid: u32, boot: &str) -> io::Result<Instance> {
        let started = start_time(pid)?;
        let process = PathBuf::from(format!("/proc/{pid}"));
        let uid = fs::metadata(&process)?.uid();
        let executable = fs::metadata(process.join("exe"))?;
        let display = display(pid)?;
        if start_time(pid)? != started {
            return Err(io::Error::new(io::ErrorKind::NotFound, "进程身份已改变"));
        }
        Ok(Instance {
            pid,
            started,
            uid,
            device: executable.dev(),
            inode: executable.ino(),
            display,
            boot: boot.to_owned(),
        })
    }

    fn gone(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    }

    pub(super) fn snapshot(
        binary: &Path,
        previous: &[Instance],
        excluded: &[u32],
    ) -> Result<Vec<Instance>> {
        let boot = boot()?;
        let observed = observed_images(binary)?;
        let mut instances = Vec::new();
        for process in fs::read_dir("/proc")? {
            let process = process?;
            let Some(pid) = process
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == 0 || excluded.contains(&pid) {
                continue;
            }
            let old = previous
                .iter()
                .find(|instance| instance.pid == pid && instance.boot == boot);
            let image = match fs::metadata(process.path().join("exe")) {
                Ok(metadata) => metadata,
                Err(error) if old.is_some() && !gone(&error) => return Err(error.into()),
                Err(_) => continue,
            };
            let exact_image = fs::read_link(process.path().join("exe")).is_ok_and(|path| {
                observed
                    .iter()
                    .any(|known| matches_observed(known, image.dev(), image.ino(), &path))
            });
            if !exact_image && old.is_none() {
                continue;
            }
            match identity(pid, &boot) {
                Ok(current)
                    if (exact_image
                        && current.device == image.dev()
                        && current.inode == image.ino())
                        || old == Some(&current) =>
                {
                    instances.push(current)
                }
                Ok(_) => {}
                Err(error) if gone(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(instances)
    }

    fn pidfd(pid: u32) -> io::Result<OwnedFd> {
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(raw as i32) })
    }

    fn signal(process: &OwnedFd, signal: i32) -> io::Result<()> {
        if unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                process.as_raw_fd(),
                signal,
                ptr::null::<libc::siginfo_t>(),
                0,
            )
        } < 0
        {
            let error = io::Error::last_os_error();
            if !gone(&error) {
                return Err(error);
            }
        }
        Ok(())
    }

    fn exited(process: &OwnedFd, timeout: i32) -> io::Result<bool> {
        let mut poll = libc::pollfd {
            fd: process.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let status = unsafe { libc::poll(&mut poll, 1, timeout) };
        if status < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(status > 0 && poll.revents & (libc::POLLIN | libc::POLLHUP) != 0)
    }

    pub(super) fn stop(instances: &[Instance], caller: Option<u32>) -> Result<()> {
        let boot = boot()?;
        let caller = caller
            .map(|pid| -> io::Result<Instance> {
                let mut caller = identity(pid, &boot)?;
                if caller.uid == 0
                    && let Some(uid) = sudo_uid(pid)?
                {
                    caller.uid = uid;
                    caller.display = display_for_uid(pid, Some(uid))?;
                }
                Ok(caller)
            })
            .transpose()?;
        let mut targets = Vec::new();
        for instance in instances {
            if instance.boot != boot
                || caller.as_ref().is_some_and(|caller| {
                    caller.uid != instance.uid || caller.display != instance.display
                })
            {
                continue;
            }
            let process = match pidfd(instance.pid) {
                Ok(process) => process,
                Err(error) if gone(&error) => continue,
                Err(error) if error.raw_os_error() == Some(libc::ENOSYS) => {
                    return Err("当前内核不支持 pidfd，无法安全固定安装进程身份".into());
                }
                Err(error) => return Err(error.into()),
            };
            if exited(&process, 0)? {
                continue;
            }
            match identity(instance.pid, &boot) {
                Ok(current) if current == *instance => targets.push(process),
                Ok(_) => {}
                Err(error) if gone(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        for process in &targets {
            signal(process, libc::SIGTERM)?;
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        for process in &targets {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(i32::MAX as u128) as i32;
            if !exited(process, remaining)? {
                signal(process, libc::SIGKILL)?;
            }
        }
        for process in targets {
            if !exited(&process, 3000)? {
                return Err("未能在时限内关闭安装实例".into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env, fs,
        process::{Command, Stdio},
    };

    #[test]
    fn records_round_trip_and_reject_duplicate_or_corrupt_identities() -> Result<()> {
        let instances = snapshot(&env::current_exe()?, &[], &[])?;
        assert!(
            instances
                .iter()
                .any(|instance| instance.pid == std::process::id())
        );
        let text = encode(&instances);
        assert_eq!(decode(&text)?, instances);
        assert!(decode("not a record\n").is_err());
        assert!(decode(text.trim_end()).is_err());
        let row = text.lines().nth(1).expect("own process recorded");
        assert!(decode(&format!("{HEADER}\n{row}\n{row}\n")).is_err());
        let excluded = snapshot(&env::current_exe()?, &[], &[std::process::id()])?;
        assert!(
            !excluded
                .iter()
                .any(|instance| instance.pid == std::process::id())
        );
        Ok(())
    }

    #[test]
    #[ignore = "only launched by the isolated runtime fixture"]
    fn fixture_child() {
        assert_eq!(env::var("CLIPWIPE_RUNTIME_CHILD").as_deref(), Ok("1"));
        std::thread::sleep(Duration::from_secs(600));
    }

    #[test]
    fn stops_only_the_process_from_the_exact_fixture_image() -> Result<()> {
        let root = env::temp_dir().join(format!(
            "clipwipe-runtime-{}-{}",
            std::process::id(),
            crate::random_text()?
        ));
        fs::create_dir(&root)?;
        let installed = root.join("installed.exe");
        let unrelated = root.join("unrelated.exe");
        fs::copy(env::current_exe()?, &installed)?;
        fs::copy(env::current_exe()?, &unrelated)?;
        let spawn = |path: &Path| {
            Command::new(path)
                .args([
                    "--exact",
                    "install::runtime::tests::fixture_child",
                    "--ignored",
                ])
                .env("CLIPWIPE_RUNTIME_CHILD", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        };
        let mut target = spawn(&installed)?;
        let mut other = spawn(&unrelated)?;
        let result = (|| -> Result<()> {
            let instances = snapshot(&installed, &[], &[])?;
            assert_eq!(instances.len(), 1);
            assert_eq!(instances[0].pid, target.id());
            stop(&instances, Some(std::process::id()))?;
            target.wait()?;
            assert!(
                other.try_wait()?.is_none(),
                "a different image was terminated"
            );
            assert!(snapshot(&installed, &instances, &[])?.is_empty());
            Ok(())
        })();
        let _ = target.kill();
        let _ = target.wait();
        let _ = other.kill();
        let _ = other.wait();
        fs::remove_file(installed)?;
        fs::remove_file(unrelated)?;
        fs::remove_dir(root)?;
        result
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detects_an_observed_image_that_started_after_snapshot_and_was_unlinked() -> Result<()> {
        let root = env::temp_dir().join(format!(
            "clipwipe-runtime-unlinked-{}",
            crate::random_text()?
        ));
        fs::create_dir(&root)?;
        let installed = root.join("installed");
        fs::copy(env::current_exe()?, &installed)?;
        assert!(snapshot(&installed, &[], &[])?.is_empty());
        let mut target = Command::new(&installed)
            .args([
                "--exact",
                "install::runtime::tests::fixture_child",
                "--ignored",
            ])
            .env("CLIPWIPE_RUNTIME_CHILD", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let result = (|| -> Result<()> {
            fs::remove_file(&installed)?;
            let instances = snapshot(&installed, &[], &[])?;
            assert_eq!(instances.len(), 1);
            assert_eq!(instances[0].pid, target.id());
            stop(&instances, Some(std::process::id()))?;
            target.wait()?;
            Ok(())
        })();
        let _ = target.kill();
        let _ = target.wait();
        let _ = fs::remove_file(installed);
        fs::remove_dir(root)?;
        result
    }
}
