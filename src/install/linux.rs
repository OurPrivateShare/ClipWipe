use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, CString, OsStr, OsString},
    io::{IsTerminal, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, PermissionsExt},
            process::CommandExt,
        },
    },
    process::Command,
};

const HEADER: &str = "[Desktop Entry]\n# Managed by ClipWipe\n";
const SYSTEM_BINARY: &str = "/usr/local/bin/clipwipe";

pub(super) fn binary() -> Result<PathBuf> {
    Ok(PathBuf::from(SYSTEM_BINARY))
}

pub(super) fn is_admin() -> Result<bool> {
    // SAFETY: geteuid has no arguments or preconditions.
    Ok(unsafe { libc::geteuid() } == 0)
}

pub(super) fn require_admin() -> Result<()> {
    if !is_admin()? {
        return Err("系统安装、卸载和全用户自启设置需要 root 权限。".into());
    }
    Ok(())
}

pub(super) fn elevate(args: &[OsString]) -> Result<()> {
    let terminal = io::stdin().is_terminal() || io::stderr().is_terminal();
    let name = if terminal { "sudo" } else { "pkexec" };
    let executable = [
        PathBuf::from("/usr/bin").join(name),
        PathBuf::from("/bin").join(name),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .ok_or_else(|| format!("找不到 {name}，请安装该授权工具，或在终端使用 sudo 运行 ClipWipe。"))?;
    let mut command = Command::new(executable);
    if terminal {
        command.arg("--");
    } else {
        // A graphical invocation must not hang waiting on an invisible text prompt.
        command.arg("--disable-internal-agent");
    }
    let status = command.arg(env::current_exe()?).args(args).status()?;
    if status.success() {
        Ok(())
    } else if !terminal && status.code() == Some(126) {
        Err("已取消管理员授权，未完成系统设置。".into())
    } else {
        Err(format!("{name} 授权或系统设置失败（退出状态 {status}）。").into())
    }
}

fn root_directory(directory: &Path, mode: u32) -> Result<()> {
    if !directory.is_absolute() {
        return Err("系统目录必须是绝对路径".into());
    }
    let ancestors: Vec<_> = directory.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        let metadata = match fs::symlink_metadata(ancestor) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(ancestor)?;
                let permissions = if ancestor == directory { mode } else { 0o755 };
                fs::set_permissions(ancestor, fs::Permissions::from_mode(permissions))?;
                fs::symlink_metadata(ancestor)?
            }
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_dir()
            || metadata.uid() != 0
            || metadata.mode() & 0o022 != 0
            || metadata.mode() & 0o001 == 0
        {
            return Err(format!(
                "系统目录需要由 root 管理且允许所有用户访问：{}",
                ancestor.display()
            )
            .into());
        }
    }
    Ok(())
}

pub(super) fn state_path(binary: &Path) -> PathBuf {
    if binary == Path::new(SYSTEM_BINARY) {
        PathBuf::from("/var/lib/clipwipe/lifecycle")
    } else {
        binary.with_file_name(".clipwipe-lifecycle")
    }
}

pub(super) fn setup_directory(binary: &Path) -> Result<&Path> {
    let directory = binary.parent().ok_or("安装路径缺少父目录")?;
    root_directory(directory, 0o755)?;
    if binary == Path::new(SYSTEM_BINARY) {
        root_directory(Path::new("/var/lib/clipwipe"), 0o755)?;
    }
    Ok(directory)
}

fn desktop(binary: &Path) -> PathBuf {
    if binary == Path::new(SYSTEM_BINARY) {
        PathBuf::from("/etc/xdg/autostart/clipwipe.desktop")
    } else {
        binary.with_file_name("autostart").join("clipwipe.desktop")
    }
}

fn quote_exec(path: &Path) -> Result<String> {
    let raw = path.to_str().ok_or("自启要求可执行文件路径使用 UTF-8")?;
    if raw.contains('=') || raw.chars().any(char::is_control) {
        return Err("XDG 自启不支持包含等号或控制字符的可执行文件路径".into());
    }
    let mut result = String::from("\"");
    for ch in raw.chars() {
        match ch {
            '\\' => result.push_str("\\\\\\\\"),
            '"' | '$' | '\u{60}' => {
                result.push_str("\\\\");
                result.push(ch);
            }
            '%' => result.push_str("%%"),
            _ => result.push(ch),
        }
    }
    result.push('"');
    Ok(result)
}

fn owned_content(text: &str, binary: &Path) -> Result<bool> {
    if !text.starts_with(HEADER) {
        return Ok(false);
    }
    let executable = quote_exec(binary)?;
    let mut exec = text.lines().filter_map(|line| line.strip_prefix("Exec="));
    let Some(command) = exec.next() else {
        return Ok(false);
    };
    if exec.next().is_some() {
        return Ok(false);
    }
    let Some(arguments) = command.strip_prefix(&format!("{executable} ")) else {
        return Ok(false);
    };
    let arguments: Vec<_> = arguments.split_whitespace().collect();
    Ok(
        matches!(arguments.as_slice(), ["watch" | "__autostart-watch", "--timeout", seconds, "--mode", "clear" | "random"]
        if seconds.parse::<u64>().is_ok_and(|seconds| seconds > 0)),
    )
}

fn own_desktop(path: &Path, binary: &Path) -> Result<bool> {
    if !regular_file(path)? {
        return Ok(false);
    }
    if binary == Path::new(SYSTEM_BINARY) && fs::symlink_metadata(path)?.uid() != 0 {
        return Err(format!("系统自启文件不是由 root 管理：{}", path.display()).into());
    }
    if !owned_content(&fs::read_to_string(path)?, binary)? {
        return Err(format!("同名自启文件由其他程序管理或已修改：{}", path.display()).into());
    }
    Ok(true)
}

#[derive(Debug)]
struct Account {
    uid: libc::uid_t,
    gid: libc::gid_t,
    name: CString,
    home: PathBuf,
}

fn account(uid: libc::uid_t) -> Result<Account> {
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found = std::ptr::null_mut();
        // SAFETY: passwd and buffer live until every returned string is copied.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && buffer.len() < 1024 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status).into());
        }
        if found.is_null() {
            return Err(format!("找不到发起安装的用户 UID {uid}").into());
        }
        let entry = unsafe { entry.assume_init() };
        let name = unsafe { CStr::from_ptr(entry.pw_name) }.to_owned();
        let home = PathBuf::from(OsString::from_vec(
            unsafe { CStr::from_ptr(entry.pw_dir) }.to_bytes().to_vec(),
        ));
        if !home.is_absolute() {
            return Err("发起安装的用户主目录不是绝对路径".into());
        }
        return Ok(Account {
            uid: entry.pw_uid,
            gid: entry.pw_gid,
            name,
            home,
        });
    }
}

// Open directory components without following user-controlled symlinks. Later
// reads and unlink use this descriptor, so a renamed home cannot redirect them.
fn directory_without_symlinks(path: &Path) -> Result<Option<fs::File>> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err("自启目录必须是绝对路径".into());
    }
    let mut directory = fs::File::open("/")?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            if matches!(component, Component::RootDir) {
                continue;
            }
            return Err(format!("自启目录含有不安全的路径组件：{}", path.display()).into());
        };
        let name = CString::new(name.as_bytes())?;
        let raw = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if raw < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(format!("无法安全访问自启目录 {}：{error}", path.display()).into());
        }
        directory = unsafe { fs::File::from_raw_fd(raw) };
    }
    Ok(Some(directory))
}

struct LegacyEntry {
    path: PathBuf,
    directory: fs::File,
    identity: (u64, u64),
}

fn inspect_legacy(config: &Path, uid: libc::uid_t, binary: &Path) -> Result<Option<LegacyEntry>> {
    let path = config.join("autostart/clipwipe.desktop");
    // Nonexistent profiles need no traversal. In particular, inactive system
    // accounts may have legacy /var/run homes that are symlinks on modern hosts.
    match fs::symlink_metadata(&path) {
        Ok(_) => (),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(format!("无法检查旧自启路径 {}：{error}", path.display()).into()),
    }
    let Some(directory) = directory_without_symlinks(path.parent().expect("autostart parent"))?
    else {
        return Ok(None);
    };
    let raw = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c"clipwipe.desktop".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if raw < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(format!("无法安全检查旧自启文件 {}：{error}", path.display()).into());
    }
    let mut file = unsafe { fs::File::from_raw_fd(raw) };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != uid {
        return Err(format!("旧自启文件不是预期用户的普通文件：{}", path.display()).into());
    }
    let mut text = String::new();
    Read::by_ref(&mut file)
        .take(64 * 1024 + 1)
        .read_to_string(&mut text)?;
    if text.len() > 64 * 1024 || !owned_content(&text, binary)? {
        return Err(format!(
            "旧同名自启文件由其他程序管理或已修改，已保留：{}",
            path.display()
        )
        .into());
    }
    Ok(Some(LegacyEntry {
        path,
        directory,
        identity: (metadata.dev(), metadata.ino()),
    }))
}

fn legacy_candidates(binary: &Path) -> Result<Vec<(PathBuf, libc::uid_t)>> {
    if binary != Path::new(SYSTEM_BINARY) {
        return Ok(Vec::new());
    }
    let mut candidates = BTreeSet::new();
    for line in fs::read("/etc/passwd")?.split(|byte| *byte == b'\n') {
        let fields: Vec<_> = line.split(|byte| *byte == b':').collect();
        if fields.len() < 7 {
            continue;
        }
        let Ok(uid) = std::str::from_utf8(fields[2])
            .unwrap_or("")
            .parse::<libc::uid_t>()
        else {
            continue;
        };
        let home = PathBuf::from(OsString::from_vec(fields[5].to_vec()));
        if home.is_absolute() && home != Path::new("/") {
            candidates.insert((home.join(".config"), uid));
        }
    }
    for process in fs::read_dir("/proc")? {
        let process = process?;
        if process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .is_none()
        {
            continue;
        }
        let metadata = match fs::metadata(process.path()) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let environment = match fs::read(process.path().join("environ")) {
            Ok(value) => value,
            Err(_) => continue,
        };
        for variable in environment.split(|byte| *byte == 0) {
            if let Some(value) = variable.strip_prefix(b"XDG_CONFIG_HOME=") {
                let config = PathBuf::from(OsString::from_vec(value.to_vec()));
                if config.is_absolute() && config != Path::new("/etc/xdg") {
                    let owner = match fs::symlink_metadata(&config) {
                        Ok(owner) if owner.is_dir() => owner.uid(),
                        _ => continue,
                    };
                    // sudo -E can retain the originating user's XDG path in a
                    // root process. Avoid treating that as a root-owned profile.
                    let sudo_uid = environment
                        .split(|byte| *byte == 0)
                        .find_map(|variable| variable.strip_prefix(b"SUDO_UID="))
                        .and_then(|value| std::str::from_utf8(value).ok())
                        .and_then(|value| value.parse::<libc::uid_t>().ok());
                    if owner == metadata.uid() || (metadata.uid() == 0 && sudo_uid == Some(owner)) {
                        candidates.insert((config, owner));
                    }
                }
            }
        }
    }
    Ok(candidates.into_iter().collect())
}

fn legacy_entries(binary: &Path) -> Result<Vec<LegacyEntry>> {
    let mut entries = Vec::new();
    for (config, uid) in legacy_candidates(binary)? {
        if let Some(entry) = inspect_legacy(&config, uid, binary)? {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn remove_legacy(entries: Vec<LegacyEntry>) -> Result<()> {
    for entry in entries {
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        let status = unsafe {
            libc::fstatat(
                entry.directory.as_raw_fd(),
                c"clipwipe.desktop".as_ptr(),
                metadata.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if status != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                continue;
            }
            return Err(error.into());
        }
        let metadata = unsafe { metadata.assume_init() };
        if (metadata.st_dev, metadata.st_ino) != entry.identity {
            return Err(format!(
                "旧自启文件在检查后发生变化，已保留：{}",
                entry.path.display()
            )
            .into());
        }
        if unsafe { libc::unlinkat(entry.directory.as_raw_fd(), c"clipwipe.desktop".as_ptr(), 0) }
            != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        entry.directory.sync_all()?;
    }
    Ok(())
}

fn prepare_autostart(binary: &Path) -> Result<(PathBuf, Vec<LegacyEntry>)> {
    let file = desktop(binary);
    if binary == Path::new(SYSTEM_BINARY) {
        root_directory(file.parent().expect("system autostart directory"), 0o755)?;
    }
    own_desktop(&file, binary)?;
    let legacy = legacy_entries(binary)?;
    Ok((file, legacy))
}

pub(super) fn enable(path: &Path, options: WatchOptions) -> Result<()> {
    let (file, legacy) = prepare_autostart(path)?;
    let exec = quote_exec(path)?;
    let try_exec = path
        .to_str()
        .expect("quote_exec checks UTF-8")
        .replace('\\', "\\\\");
    let content = format!(
        "{HEADER}Type=Application\nName=ClipWipe\nTryExec={try_exec}\nExec={exec} __autostart-watch --timeout {} --mode {}\nTerminal=false\n",
        options.timeout.as_secs(),
        options.mode.as_str()
    );
    publish(&file, content.as_bytes(), 0o644)?;
    remove_legacy(legacy)
}

pub(super) fn disable(path: &Path) -> Result<()> {
    let (file, legacy) = prepare_autostart(path)?;
    remove_if_present(&file)?;
    remove_legacy(legacy)
}

fn supplementary_groups(user: &Account) -> Result<Vec<libc::gid_t>> {
    let mut groups = vec![user.gid; 16];
    loop {
        let mut count = groups.len() as libc::c_int;
        let status = unsafe {
            libc::getgrouplist(
                user.name.as_ptr(),
                user.gid,
                groups.as_mut_ptr(),
                &mut count,
            )
        };
        if status >= 0 {
            groups.truncate(count as usize);
            return Ok(groups);
        }
        if count <= groups.len() as libc::c_int || count > 65536 {
            return Err("无法读取桌面用户的附加用户组".into());
        }
        groups.resize(count as usize, user.gid);
    }
}

fn invoking_account() -> Result<Account> {
    let value = env::var("SUDO_UID")
        .or_else(|_| env::var("PKEXEC_UID"))
        .map_err(|_| "无法确定发起安装的普通桌面用户；请从该用户的桌面运行程序。")?;
    let uid: libc::uid_t = value.parse().map_err(|_| "发起安装的用户 UID 无效")?;
    if uid == 0 {
        return Err("没有可确认的普通桌面用户，不能以 root 启动监听。".into());
    }
    let user = account(uid)?;
    if let Ok(value) = env::var("SUDO_GID") {
        let gid: libc::gid_t = value.parse().map_err(|_| "发起安装的用户 GID 无效")?;
        if gid != user.gid {
            return Err("sudo 用户组与用户数据库不匹配".into());
        }
    }
    Ok(user)
}

const DESKTOP_ENVIRONMENT: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
    "XAUTHORITY",
    "XDG_CONFIG_HOME",
];

fn environment_values(bytes: &[u8]) -> BTreeMap<OsString, OsString> {
    bytes
        .split(|byte| *byte == 0)
        .filter_map(|variable| {
            let separator = variable.iter().position(|byte| *byte == b'=')?;
            let name = &variable[..separator];
            if !DESKTOP_ENVIRONMENT
                .iter()
                .any(|allowed| allowed.as_bytes() == name)
            {
                return None;
            }
            Some((
                OsString::from_vec(name.to_vec()),
                OsString::from_vec(variable[separator + 1..].to_vec()),
            ))
        })
        .collect()
}

fn parent_pid(stat: &str) -> Option<u32> {
    // A process name may itself contain spaces and parentheses.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn desktop_ancestor(
    mut process: u32,
    uid: libc::uid_t,
) -> Option<(u32, BTreeMap<OsString, OsString>)> {
    let mut visited = BTreeSet::new();
    for _ in 0..32 {
        if !visited.insert(process) {
            break;
        }
        let directory = PathBuf::from(format!("/proc/{process}"));
        let Ok(before) = fs::read_to_string(directory.join("stat")) else {
            break;
        };
        if fs::metadata(&directory).is_ok_and(|metadata| metadata.uid() == uid)
            && let Ok(bytes) = fs::read(directory.join("environ"))
            && fs::read_to_string(directory.join("stat")).is_ok_and(|after| {
                // Check PID and starttime before using the environment. Fields
                // after ')' begin at stat field 3; starttime is field 22.
                let identity = |stat: &str| {
                    stat.rsplit_once(')')
                        .map(|(_, tail)| tail.split_whitespace().nth(19).unwrap_or("").to_owned())
                };
                identity(&before) == identity(&after)
            })
        {
            let values = environment_values(&bytes);
            if ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|key| {
                values
                    .get(OsStr::new(key))
                    .is_some_and(|value| !value.is_empty())
            }) {
                return Some((process, values));
            }
        }
        let Some(parent) = parent_pid(&before).filter(|pid| *pid > 0) else {
            break;
        };
        process = parent;
    }
    None
}

pub(super) fn desktop_caller(caller: u32) -> Result<u32> {
    let owner = fs::metadata(format!("/proc/{caller}"))?.uid();
    if owner != 0 {
        return Ok(caller);
    }
    // A plain root/headless install still publishes files and login setup; the
    // activation phase reports that no ordinary desktop user can be recovered.
    let Ok(user) = invoking_account() else {
        return Ok(caller);
    };
    Ok(desktop_ancestor(caller, user.uid).map_or(caller, |(pid, _)| pid))
}

fn desktop_environment(user: &Account) -> BTreeMap<OsString, OsString> {
    if let Some((_, values)) = desktop_ancestor(std::process::id(), user.uid) {
        return values;
    }
    // sudo can legitimately be invoked from an already privileged shell. In
    // that case retain only the caller's desktop-related variables, then check
    // user ownership of runtime/config directories before executing below.
    DESKTOP_ENVIRONMENT
        .iter()
        .filter_map(|name| env::var_os(name).map(|value| (OsString::from(name), value)))
        .collect()
}

pub(super) fn activate_desktop(path: &Path, options: WatchOptions, clear: bool) -> Result<()> {
    let mut command = Command::new(path);
    command.arg("__activate");
    if clear {
        command.arg("--clear-first");
    }
    command.args([
        "--timeout",
        &options.timeout.as_secs().to_string(),
        "--mode",
        options.mode.as_str(),
    ]);
    if is_admin()? {
        let user = invoking_account()?;
        let groups = supplementary_groups(&user)?;
        let desktop = desktop_environment(&user);
        for name in DESKTOP_ENVIRONMENT {
            command.env_remove(name);
            if let Some(value) = desktop.get(OsStr::new(name)) {
                command.env(name, value);
            }
        }
        // An fd number from a sudo caller is not an inherited Wayland socket.
        command.env_remove("WAYLAND_SOCKET");
        if !["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|name| {
            desktop
                .get(OsStr::new(name))
                .is_some_and(|value| !value.is_empty())
        }) {
            return Err(
                "系统设置已保存，但无法恢复发起用户的图形会话；请从该用户桌面运行程序。".into(),
            );
        }
        let runtime = desktop
            .get(OsStr::new("XDG_RUNTIME_DIR"))
            .cloned()
            .map(PathBuf::from)
            .filter(|path| {
                path.is_absolute()
                    && fs::symlink_metadata(path).is_ok_and(|meta| {
                        meta.is_dir() && meta.uid() == user.uid && meta.mode() & 0o077 == 0
                    })
            })
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", user.uid)));
        if fs::symlink_metadata(&runtime)
            .is_ok_and(|meta| meta.is_dir() && meta.uid() == user.uid && meta.mode() & 0o077 == 0)
        {
            command.env("XDG_RUNTIME_DIR", runtime);
        } else {
            command.env_remove("XDG_RUNTIME_DIR");
        }
        command
            .env("HOME", &user.home)
            .env("USER", OsStr::from_bytes(user.name.as_bytes()))
            .env("LOGNAME", OsStr::from_bytes(user.name.as_bytes()))
            .env_remove("SUDO_UID")
            .env_remove("SUDO_GID")
            .env_remove("SUDO_USER")
            .env_remove("PKEXEC_UID");
        if !desktop
            .get(OsStr::new("XDG_CONFIG_HOME"))
            .is_some_and(|value| {
                let config = PathBuf::from(value);
                config.is_absolute()
                    && fs::symlink_metadata(config)
                        .is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == user.uid)
            })
        {
            command.env_remove("XDG_CONFIG_HOME");
        }
        let uid = user.uid;
        let gid = user.gid;
        // SAFETY: only async-signal-safe credential syscalls execute after fork.
        // Resolve NSS group membership above, before entering this callback.
        unsafe {
            command.pre_exec(move || {
                if libc::setgroups(groups.len(), groups.as_ptr()) != 0
                    || libc::setresgid(gid, gid, gid) != 0
                    || libc::setresuid(uid, uid, uid) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("系统设置已保存，但当前桌面激活失败（退出状态 {status}）。").into())
    }
}

pub(super) fn prepare_install(path: &Path, _: &[u8]) -> Result<()> {
    let _ = prepare_autostart(path)?;
    Ok(())
}

pub(super) fn finish_install(path: &Path) -> Result<()> {
    if !env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .any(|entry| Some(entry.as_path()) == path.parent())
    {
        println!("当前终端的 PATH 缺少 /usr/local/bin，可直接运行 /usr/local/bin/clipwipe。");
    }
    Ok(())
}

pub(super) fn prepare_uninstall(path: &Path, _: bool) -> Result<()> {
    let _ = prepare_autostart(path)?;
    Ok(())
}

pub(super) fn remove_install(path: &Path, _: bool) -> Result<()> {
    remove_if_present(path)
}
pub(super) fn finish_uninstall(_: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_account_home_that_is_a_file_has_no_legacy_autostart() -> Result<()> {
        let root = temporary_path(&env::temp_dir())?;
        fs::create_dir(&root)?;
        let home = root.join("service-home");
        fs::write(&home, b"not a directory")?;
        assert!(
            inspect_legacy(
                &home.join(".config"),
                unsafe { libc::geteuid() },
                Path::new(SYSTEM_BINARY)
            )?
            .is_none()
        );
        fs::remove_file(home)?;
        fs::remove_dir(root)?;
        Ok(())
    }

    #[test]
    fn exec_escapes_both_desktop_entry_and_argument_syntax() {
        assert_eq!(
            quote_exec(Path::new("/a b/10%/$x\"\\")).unwrap(),
            "\"/a b/10%%/\\\\$x\\\\\"\\\\\\\\\""
        );
    }

    #[test]
    fn desktop_ownership_requires_managed_marker_and_exact_executable() -> Result<()> {
        let binary = Path::new("/usr/local/bin/clipwipe");
        let old =
            format!("{HEADER}Exec=\"/usr/local/bin/clipwipe\" watch --timeout 30 --mode clear\n");
        assert!(owned_content(&old, binary)?);
        assert!(owned_content(
            &old.replace("watch", "__autostart-watch"),
            binary
        )?);
        for other in [
            old.replace("clipwipe\"", "other\""),
            old.replace("# Managed by ClipWipe\n", ""),
            old.replace("--timeout 30", "--timeout 0"),
            format!("{old}Exec=/bin/false\n"),
        ] {
            assert!(!owned_content(&other, binary)?);
        }
        Ok(())
    }

    #[test]
    fn isolated_system_autostart_is_shared_and_removes_owned_legacy_only() -> Result<()> {
        let root = temporary_path(&env::temp_dir())?;
        fs::create_dir(&root)?;
        let binary = root.join("clipwipe");
        let user_config = root.join("user-config");
        let legacy = user_config.join("autostart/clipwipe.desktop");
        let options = WatchOptions::default();
        enable(&binary, options)?;
        let shared = desktop(&binary);
        assert_eq!(fs::metadata(&shared)?.mode() & 0o777, 0o644);
        assert!(
            fs::read_to_string(&shared)?.contains("__autostart-watch --timeout 30 --mode clear")
        );
        fs::create_dir_all(legacy.parent().unwrap())?;
        fs::write(
            &legacy,
            format!(
                "{HEADER}Exec={} watch --timeout 30 --mode clear\n",
                quote_exec(&binary)?
            ),
        )?;
        let uid = unsafe { libc::geteuid() };
        let entry = inspect_legacy(&user_config, uid, &binary)?.unwrap();
        remove_legacy(vec![entry])?;
        assert!(!legacy.exists());
        fs::write(&legacy, "[Desktop Entry]\nExec=/bin/false\n")?;
        assert!(inspect_legacy(&user_config, uid, &binary).is_err());
        assert!(legacy.exists());
        fs::remove_file(&legacy)?;
        std::os::unix::fs::symlink(&shared, &legacy)?;
        assert!(inspect_legacy(&user_config, uid, &binary).is_err());
        assert!(shared.exists());
        disable(&binary)?;
        assert!(!shared.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
