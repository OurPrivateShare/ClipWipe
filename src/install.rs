use crate::{Result, WatchOptions};
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod runtime;

#[cfg(all(test, windows))]
fn absolute_env(name: &str) -> Result<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| format!("环境变量 {name} 缺少绝对路径").into())
}

fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(format!("路径不是普通文件：{}", path.display()).into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn temporary_path(parent: &Path) -> Result<PathBuf> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(parent.join(format!(".clipwipe-{:032x}.tmp", u128::from_le_bytes(bytes))))
}

const EXECUTABLE: u32 = 0o755;
const SHARED_RECORD: u32 = 0o644;

#[cfg(unix)]
fn sync_parent(path: &Path) -> Result<()> {
    let parent = path.parent().ok_or("文件路径缺少父目录")?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn publish(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().ok_or("文件路径缺少父目录")?;
    fs::create_dir_all(parent)?;
    let temporary = temporary_path(parent)?;
    let mut file = fs::File::create_new(&temporary)?;
    let result = (|| -> Result<()> {
        file.write_all(data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        #[cfg(windows)]
        let _ = mode;
        file.sync_all()?;
        drop(file);
        replace_file(&temporary, path)?;
        // Persist the rename before the next step publishes a new recovery record.
        #[cfg(unix)]
        sync_parent(path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn replace_file(temporary: &Path, path: &Path) -> Result<()> {
    match fs::rename(temporary, path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error) if path.extension().is_some_and(|ext| ext == "exe") && regular_file(path)? => {
            // A mapped Windows image cannot be overwritten. Retire only a verified
            // installed image, and never schedule deletion of its public filename.
            let hash = inspect(path, None)?.ok_or("待替换的安装文件已消失")?;
            let retired = path.with_file_name(format!(
                ".clipwipe-retired-{}.exe",
                generation_text(new_generation()?)
            ));
            publish(
                &record(&retired),
                format!("{RECORD_HEADER}\n{hash}\n").as_bytes(),
                SHARED_RECORD,
            )?;
            fs::rename(path, &retired)
                .map_err(|cause| format!("无法替换已安装程序：{cause}（原覆盖错误：{error}）"))?;
            if let Err(cause) = fs::rename(temporary, path) {
                let _ = fs::rename(&retired, path);
                return Err(cause.into());
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

const RECORD_HEADER: &str = "ClipWipe installed file v1";
fn record(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .expect("fixed installation filename")
        .to_string_lossy();
    path.with_file_name(format!(".{name}.sha256"))
}

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn fingerprints(path: &Path) -> Result<Vec<String>> {
    let receipt = record(path);
    if !regular_file(&receipt)? {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&receipt)?;
    let mut lines = text.lines();
    let valid_header = lines.next() == Some(RECORD_HEADER);
    let hashes: Vec<_> = lines.map(str::to_owned).collect();
    if !valid_header
        || hashes.is_empty()
        || hashes.len() > 2
        || !hashes
            .iter()
            .all(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(format!("无法识别安装记录：{}", receipt.display()).into());
    }
    Ok(hashes)
}

fn inspect(path: &Path, adopting: Option<&str>) -> Result<Option<String>> {
    let hashes = fingerprints(path)?;
    if !regular_file(path)? {
        return Ok(None);
    }
    let hash = digest(&fs::read(path)?);
    if hashes.contains(&hash) || adopting == Some(&hash) {
        Ok(Some(hash))
    } else {
        Err(format!("文件未经本程序安装或已被修改，请检查：{}", path.display()).into())
    }
}

fn install_file(path: &Path, data: &[u8]) -> Result<()> {
    let new_hash = digest(data);
    let old = inspect(path, Some(&new_hash))?;
    let receipt = record(path);
    let final_record = format!("{RECORD_HEADER}\n{new_hash}\n");
    let replace = old.as_ref() != Some(&new_hash);
    if replace {
        // Record both versions before publishing so a retry can recover on either side of rename.
        let pending = match old {
            Some(hash) => format!("{RECORD_HEADER}\n{hash}\n{new_hash}\n"),
            None => final_record.clone(),
        };
        publish(&receipt, pending.as_bytes(), SHARED_RECORD)?;
        publish(path, data, EXECUTABLE)?;
    }
    #[cfg(unix)]
    if !replace {
        use std::os::unix::fs::PermissionsExt;
        let file = fs::File::open(path)?;
        let mut permissions = file.metadata()?.permissions();
        if permissions.mode() & 0o7777 != EXECUTABLE {
            permissions.set_mode(EXECUTABLE);
            file.set_permissions(permissions)?;
        }
    }
    publish(&receipt, final_record.as_bytes(), SHARED_RECORD)
}

fn remove_if_present(path: &Path) -> Result<()> {
    if regular_file(path)? {
        fs::remove_file(path)?;
        #[cfg(unix)]
        sync_parent(path)?;
    }
    Ok(())
}

fn check_installed(path: &Path) -> Result<()> {
    if inspect(path, None)?.is_none() {
        return Err("请先运行 clipwipe install".into());
    }
    Ok(())
}

const STATE_HEADER: &str = "ClipWipe lifecycle v1";

struct State {
    generation: u128,
    enabled: bool,
    options: WatchOptions,
    instances: Vec<runtime::Instance>,
}

fn new_generation() -> Result<u128> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(u128::from_le_bytes(bytes))
}

fn generation_text(generation: u128) -> String {
    format!("{generation:032x}")
}

impl State {
    fn decode(text: &str) -> Result<Self> {
        let mut lines = text.splitn(6, '\n');
        if lines.next() != Some(STATE_HEADER) {
            return Err("无法识别生命周期记录".into());
        }
        let generation = lines
            .next()
            .filter(|value| value.len() == 32)
            .ok_or("生命周期记录缺少操作代次")?;
        let generation = u128::from_str_radix(generation, 16)?;
        let enabled = match lines.next() {
            Some("enabled") => true,
            Some("disabled") => false,
            _ => return Err("生命周期记录状态无效".into()),
        };
        let timeout = lines
            .next()
            .ok_or("生命周期记录缺少等待时间")?
            .parse::<u64>()?;
        if timeout == 0 {
            return Err("生命周期记录的等待时间无效".into());
        }
        let mode = match lines.next() {
            Some("clear") => crate::Mode::Clear,
            Some("random") => crate::Mode::Random,
            _ => return Err("生命周期记录的清理方式无效".into()),
        };
        Ok(Self {
            generation,
            enabled,
            options: WatchOptions {
                timeout: Duration::from_secs(timeout),
                mode,
            },
            instances: runtime::decode(lines.next().ok_or("生命周期记录缺少实例清单")?)?,
        })
    }

    fn encode(&self) -> String {
        format!(
            "{STATE_HEADER}\n{}\n{}\n{}\n{}\n{}",
            generation_text(self.generation),
            if self.enabled { "enabled" } else { "disabled" },
            self.options.timeout.as_secs(),
            self.options.mode.as_str(),
            runtime::encode(&self.instances)
        )
    }
}

fn load_state(path: &Path) -> Result<Option<State>> {
    let state = platform::state_path(path);
    if !regular_file(&state)? {
        return Ok(None);
    }
    Ok(Some(State::decode(&fs::read_to_string(state)?)?))
}

fn save_state(path: &Path, state: &State) -> Result<()> {
    publish(
        &platform::state_path(path),
        state.encode().as_bytes(),
        SHARED_RECORD,
    )
}

fn enabled_state(path: &Path) -> Result<State> {
    let state = load_state(path)?.ok_or("系统安装不存在或已卸载")?;
    if !state.enabled {
        return Err("系统自启已关闭或正在维护，取消本次后台启动".into());
    }
    check_installed(path)?;
    Ok(state)
}

pub(crate) fn check_generation(generation: u128) -> Result<()> {
    check_generation_at(&env::current_exe()?, generation)
}

fn check_generation_at(path: &Path, generation: u128) -> Result<()> {
    if enabled_state(path)?.generation != generation {
        return Err("安装状态已改变，取消过期的后台启动".into());
    }
    Ok(())
}

pub(crate) fn autostart_watch() -> Result<()> {
    let state = enabled_state(&env::current_exe()?)?;
    crate::background::managed_watch(state.options, state.generation)
}

pub(crate) fn activate(options: WatchOptions, clear: bool) -> Result<()> {
    let path = env::current_exe()?;
    let state = enabled_state(&path)?;
    activate_at(&path, options, clear, state.generation)
}

fn activate_at(path: &Path, options: WatchOptions, clear: bool, generation: u128) -> Result<()> {
    check_generation_at(path, generation)?;
    // Keep the watcher useful even if another application temporarily owns the
    // clipboard. A failed initial clear must still be reported to the caller.
    let cleared = if clear {
        crate::clipboard::apply(crate::Mode::Clear)
    } else {
        Ok(())
    };
    let started = crate::background::start(path, options, Some(generation));
    match started {
        Ok(crate::background::StartStatus::Started) => {}
        Ok(crate::background::StartStatus::AlreadyRunning) => {
            return Err("当前桌面仍有其他监听实例，未能切换到本次安装的程序和参数".into());
        }
        Err(error) => return Err(format!("系统自启已保存，但当前桌面启动监听失败：{error}").into()),
    }
    cleared.map_err(|error| format!("当前桌面已开始监听，但安装时清空剪贴板失败：{error}").into())
}

#[derive(Clone, Copy)]
enum Action {
    Install,
    Uninstall,
    Enable(WatchOptions),
    Disable,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Uninstall => "uninstall",
            Self::Enable(_) => "enable",
            Self::Disable => "disable",
        }
    }
    fn options(self) -> WatchOptions {
        match self {
            Self::Enable(options) => options,
            _ => WatchOptions::default(),
        }
    }
}

pub(crate) fn install() -> Result<()> {
    execute(Action::Install)
}
pub(crate) fn uninstall() -> Result<()> {
    execute(Action::Uninstall)
}
pub(crate) fn enable(options: WatchOptions) -> Result<()> {
    execute(Action::Enable(options))
}
pub(crate) fn disable() -> Result<()> {
    execute(Action::Disable)
}

fn execute(action: Action) -> Result<()> {
    if platform::is_admin()? {
        let path = platform::binary()?;
        operate_at(&path, action, std::process::id(), |_, options, clear, _| {
            platform::activate_desktop(&path, options, clear)
        })?;
    } else {
        elevated_operation(action)?;
    }
    println!(
        "{}",
        match action {
            Action::Install => "已安装并启用所有用户登录自启，当前桌面已清空剪贴板并开始后台监听。",
            Action::Uninstall => "已关闭系统登录自启、停止安装实例并卸载 ClipWipe。",
            Action::Enable(_) => "所有用户登录自启已启用，当前桌面已采用指定参数开始后台监听。",
            Action::Disable => "已关闭系统登录自启，并停止所有安装实例。",
        }
    );
    #[cfg(windows)]
    if matches!(action, Action::Install) {
        println!("安装已生效。如需在新终端中直接运行 clipwipe，请从开始菜单重新打开终端。");
    }
    Ok(())
}

fn operate_at(
    path: &Path,
    action: Action,
    caller: u32,
    mut activation: impl FnMut(&Path, WatchOptions, bool, u128) -> Result<()>,
) -> Result<()> {
    let _lock = setup_lock(path)?;
    let previous = load_state(path)?;
    let options = action.options();
    let data = if matches!(action, Action::Install) {
        let data = fs::read(env::current_exe()?)?;
        platform::prepare_install(path, &data)?;
        inspect(path, Some(&digest(&data)))?;
        Some(data)
    } else {
        if matches!(action, Action::Enable(_)) {
            check_installed(path)?;
        }
        platform::prepare_uninstall(path, inspect(path, None)?.is_some())?;
        None
    };
    let excluded = [std::process::id(), caller];
    let mut state = State {
        generation: new_generation()?,
        enabled: false,
        options,
        instances: runtime::snapshot(
            path,
            previous
                .as_ref()
                .map_or(&[], |state| state.instances.as_slice()),
            &excluded,
        )?,
    };
    // Invalidate delayed login launches before enumerating or stopping processes.
    save_state(path, &state)?;
    platform::disable(path)?;
    #[cfg(target_os = "linux")]
    let desktop_caller = platform::desktop_caller(caller)?;
    #[cfg(windows)]
    let desktop_caller = caller;
    let scope = if matches!(action, Action::Install | Action::Enable(_)) {
        Some(desktop_caller)
    } else {
        None
    };
    runtime::stop(&state.instances, scope)?;
    state.instances = runtime::snapshot(path, &state.instances, &excluded)?;
    // A launch may have acquired its session lock between the inventory and
    // publishing the disabled generation. Stop that newly observed set too,
    // before a replacement attempts to acquire the same session lock.
    runtime::stop(&state.instances, scope)?;
    state.instances = runtime::snapshot(path, &state.instances, &excluded)?;
    save_state(path, &state)?;
    match action {
        Action::Install | Action::Enable(_) => {
            if let Some(data) = data {
                install_file(path, &data)?;
                platform::finish_install(path)?;
            }
            save_autostart(path, options)?;
            state.enabled = true;
            save_state(path, &state)?;
            let result = activation(
                path,
                options,
                matches!(action, Action::Install),
                state.generation,
            )
            .map_err(|error| {
                let saved = if matches!(action, Action::Install) {
                    "程序文件和系统登录自启已保存"
                } else {
                    "系统登录自启已保存"
                };
                format!("{saved}，但当前桌面未完全生效：{error}")
            });
            state.instances = runtime::snapshot(path, &state.instances, &excluded)?;
            save_state(path, &state)?;
            cleanup_retired(path)?;
            result?;
        }
        Action::Disable => {
            // Catch processes created while the first snapshot was being taken.
            runtime::stop(&state.instances, None)?;
            state.instances = runtime::snapshot(path, &state.instances, &excluded)?;
            if !state.instances.is_empty() {
                return Err("仍有安装实例未能退出".into());
            }
            save_state(path, &state)?;
            cleanup_retired(path)?;
        }
        Action::Uninstall => {
            let installed = inspect(path, None)?.is_some();
            platform::remove_install(path, installed)?;
            remove_if_present(&record(path))?;
            let remaining = runtime::snapshot(path, &state.instances, &excluded)?;
            runtime::stop(&remaining, None)?;
            if !runtime::snapshot(path, &remaining, &excluded)?.is_empty() {
                return Err("程序文件已撤销，但仍有安装实例未能退出，请重试卸载".into());
            }
            cleanup_retired(path)?;
            remove_if_present(&platform::state_path(path))?;
            platform::finish_uninstall(path)?;
        }
    }
    Ok(())
}

fn save_autostart(path: &Path, options: WatchOptions) -> Result<()> {
    check_installed(path)?;
    platform::enable(path, options)
}

// File-only entry points keep the private-hive tests independent of a desktop.
#[cfg(all(test, windows))]
fn install_at(path: &Path) -> Result<()> {
    operate_at(path, Action::Install, std::process::id(), |_, _, _, _| {
        Ok(())
    })
}
#[cfg(all(test, windows))]
fn uninstall_at(path: &Path) -> Result<()> {
    operate_at(path, Action::Uninstall, std::process::id(), |_, _, _, _| {
        Ok(())
    })
}
#[cfg(all(test, windows))]
fn enable_at(path: &Path, options: WatchOptions) -> Result<()> {
    operate_at(
        path,
        Action::Enable(options),
        std::process::id(),
        activate_at,
    )
}

fn cleanup_retired(binary: &Path) -> Result<()> {
    let Some(parent) = binary.parent() else {
        return Ok(());
    };
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(token) = name
            .strip_prefix(".clipwipe-retired-")
            .and_then(|name| name.strip_suffix(".exe"))
        else {
            continue;
        };
        if token.len() != 32 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        if inspect(&path, None)?.is_none() {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => remove_if_present(&record(&path))?,
            // A different logged-in desktop may still be using the old image.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn read_message(reader: &mut BufReader<TcpStream>) -> Result<String> {
    let mut line = String::new();
    let bytes = reader.by_ref().take(16_385).read_line(&mut line)?;
    if bytes == 0 || bytes > 16_384 || !line.ends_with('\n') {
        return Err("安装进程通信中断或消息无效".into());
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn write_message(stream: &mut TcpStream, text: &str) -> Result<()> {
    if text.contains(['\r', '\n']) {
        return Err("安装回执包含无效换行".into());
    }
    writeln!(stream, "{text}")?;
    stream.flush()?;
    Ok(())
}

fn authenticated_channel(stream: TcpStream, token: &str) -> Result<Option<BufReader<TcpStream>>> {
    // Winsock accept inherits the listener's nonblocking mode. Read timeouts do
    // not change that mode: delayed helper replies would fail with error 10035.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut reader = BufReader::new(stream);
    // Port probes, EOF and malformed pre-authentication messages are unrelated
    // to this operation; they must not abort an authorized installation.
    if !read_message(&mut reader).is_ok_and(|message| message == format!("AUTH {token}")) {
        return Ok(None);
    }
    write_message(reader.get_mut(), "ACCEPT")?;
    Ok(Some(reader))
}

fn elevated_operation(action: Action) -> Result<()> {
    use std::ffi::OsString;
    use std::sync::mpsc;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let token = generation_text(new_generation()?);
    let args: Vec<OsString> = [
        "__setup".to_owned(),
        action.name().to_owned(),
        std::process::id().to_string(),
        listener.local_addr()?.port().to_string(),
        token.clone(),
        action.options().timeout.as_secs().to_string(),
        action.options().mode.as_str().to_owned(),
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let result = platform::elevate(&args).map_err(|error| error.to_string());
        let _ = sender.send(result);
    });
    // Authentication can require human input. The helper's process result ends
    // this wait immediately when authorization is cancelled or unavailable.
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut channel = loop {
        match listener.accept() {
            Ok((stream, _)) => {
                if let Some(reader) = authenticated_channel(stream, &token)? {
                    break reader;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        if let Ok(result) = receiver.try_recv() {
            result.map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
            return Err("提权进程没有返回安装结果".into());
        }
        if Instant::now() >= deadline {
            return Err("等待系统授权超时".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    channel
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(120)))?;
    let result: Result<()> = loop {
        let message = read_message(&mut channel)?;
        if let Some(value) = message.strip_prefix("ACTIVATE ") {
            let generation = u128::from_str_radix(value, 16)?;
            let path = platform::binary()?;
            let activated = activate_at(
                &path,
                action.options(),
                matches!(action, Action::Install),
                generation,
            );
            let reply = match activated {
                Ok(()) => "OK".to_owned(),
                Err(error) => format!("ERROR {}", single_line(&error.to_string())),
            };
            write_message(channel.get_mut(), &reply)?;
        } else if message == "DONE" {
            break Ok(());
        } else if let Some(error) = message.strip_prefix("ERROR ") {
            break Err(error.to_string().into());
        } else {
            return Err("收到无效的安装回执".into());
        }
    };
    let helper = receiver
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "提权进程未按时退出")?;
    result?;
    helper.map_err(|error| error.into())
}

fn single_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

pub(crate) fn setup(arguments: &[String]) -> Result<()> {
    platform::require_admin()?;
    let [name, caller, port, token, timeout, mode] = arguments else {
        return Err("内部安装参数无效".into());
    };
    if token.len() != 32 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("内部安装认证无效".into());
    }
    let options = WatchOptions {
        timeout: Duration::from_secs(
            timeout
                .parse::<u64>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or("等待时间无效")?,
        ),
        mode: match mode.as_str() {
            "clear" => crate::Mode::Clear,
            "random" => crate::Mode::Random,
            _ => return Err("清理方式无效".into()),
        },
    };
    let action = match name.as_str() {
        "install" => Action::Install,
        "uninstall" => Action::Uninstall,
        "enable" => Action::Enable(options),
        "disable" => Action::Disable,
        _ => return Err("内部安装操作无效".into()),
    };
    let stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port.parse::<u16>()?))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut channel = BufReader::new(stream);
    write_message(channel.get_mut(), &format!("AUTH {token}"))?;
    if read_message(&mut channel)? != "ACCEPT" {
        return Err("安装父进程未确认通信，未执行系统操作".into());
    }
    let path = platform::binary()?;
    let result = operate_at(
        &path,
        action,
        caller.parse::<u32>()?,
        |_, _, _, generation| {
            write_message(
                channel.get_mut(),
                &format!("ACTIVATE {}", generation_text(generation)),
            )?;
            match read_message(&mut channel)?.as_str() {
                "OK" => Ok(()),
                error => Err(error
                    .strip_prefix("ERROR ")
                    .unwrap_or("桌面进程未确认启动成功")
                    .to_owned()
                    .into()),
            }
        },
    );
    let message = match &result {
        Ok(()) => "DONE".to_owned(),
        Err(error) => format!("ERROR {}", single_line(&error.to_string())),
    };
    write_message(channel.get_mut(), &message)?;
    result
}

fn setup_lock(binary: &Path) -> Result<fs::File> {
    // Use a system directory so all administrators see the same lock.
    let path = platform::setup_directory(binary)?.join(".clipwipe-setup.lock");
    regular_file(&path)?;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    file.try_lock()
        .map_err(|e| format!("无法取得安装锁（请确认没有其他安装命令正在运行）：{e}"))?;
    Ok(file)
}

#[cfg(target_os = "linux")]
#[path = "install/linux.rs"]
mod platform;

#[cfg(windows)]
#[path = "install/windows.rs"]
mod platform;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_setup_channel_waits_for_delayed_authentication_and_result() -> Result<()> {
        for delay_authentication in [false, true] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
            listener.set_nonblocking(true)?;
            let address = listener.local_addr()?;
            let (connected, ready) = std::sync::mpsc::channel();
            let client = std::thread::spawn(move || -> std::result::Result<(), String> {
                let run = || -> Result<()> {
                    let mut stream = TcpStream::connect(address)?;
                    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
                    if delay_authentication {
                        connected.send(()).map_err(|_| "test server exited")?;
                        std::thread::sleep(Duration::from_millis(100));
                        stream.write_all(b"AUTH delayed")?;
                        std::thread::sleep(Duration::from_millis(100));
                        write_message(&mut stream, "-helper")?;
                    } else {
                        write_message(&mut stream, "AUTH delayed-helper")?;
                    }
                    if !delay_authentication {
                        connected.send(()).map_err(|_| "test server exited")?;
                    }
                    let mut reader = BufReader::new(stream);
                    assert_eq!(
                        read_message(&mut reader)
                            .map_err(|error| format!("helper waiting for ACCEPT: {error}"))?,
                        "ACCEPT"
                    );
                    // The real helper performs installation work after ACCEPT.
                    // Its result is not available in the socket immediately.
                    std::thread::sleep(Duration::from_millis(300));
                    write_message(
                        reader.get_mut(),
                        "ACTIVATE 00000000000000000000000000000001",
                    )?;
                    assert_eq!(
                        read_message(&mut reader).map_err(|error| format!(
                            "helper waiting for activation acknowledgement: {error}"
                        ))?,
                        "OK"
                    );
                    std::thread::sleep(Duration::from_millis(200));
                    write_message(reader.get_mut(), "DONE")?;
                    Ok(())
                };
                run().map_err(|error| error.to_string())
            });
            ready.recv_timeout(Duration::from_secs(5))?;
            let server_result = (|| -> Result<()> {
                // A completed client connect can precede Winsock making the
                // connection visible to a nonblocking accept. Match the real
                // setup loop instead of treating that readiness race as failure.
                let deadline = Instant::now() + Duration::from_secs(10);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => {
                            return Err(format!("parent accepting helper: {error}").into());
                        }
                    }
                };
                let mut channel = authenticated_channel(stream, "delayed-helper")
                    .map_err(|error| format!("parent authenticating helper: {error}"))?
                    .ok_or("valid delayed helper was rejected")?;
                channel
                    .get_mut()
                    .set_read_timeout(Some(Duration::from_secs(10)))?;
                assert_eq!(
                    read_message(&mut channel)
                        .map_err(|error| format!("parent waiting for delayed ACTIVATE: {error}"))?,
                    "ACTIVATE 00000000000000000000000000000001"
                );
                write_message(channel.get_mut(), "OK")?;
                assert_eq!(
                    read_message(&mut channel)
                        .map_err(|error| format!("parent waiting for delayed DONE: {error}"))?,
                    "DONE"
                );
                Ok(())
            })();
            let client_result = client.join().map_err(|_| "helper fixture panicked")?;
            server_result?;
            client_result.map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
        }
        Ok(())
    }

    #[test]
    fn unauthenticated_probes_do_not_enter_the_setup_protocol() -> Result<()> {
        for request in ["", "AUTH wrong\n", "unfinished", "AUTH valid\n"] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
            listener.set_nonblocking(true)?;
            let address = listener.local_addr()?;
            let client = std::thread::spawn(move || {
                let mut stream = TcpStream::connect(address).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream.write_all(request.as_bytes()).unwrap();
                stream.shutdown(std::net::Shutdown::Write).unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                response
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            let channel = authenticated_channel(stream, "valid")?;
            let accepted = channel.is_some();
            drop(channel);
            let response = client.join().unwrap();
            assert_eq!(accepted, request == "AUTH valid\n");
            assert_eq!(response, if accepted { "ACCEPT\n" } else { "" });
        }
        Ok(())
    }

    #[test]
    fn stale_disabled_and_uninstalled_generations_cannot_start() -> Result<()> {
        let root = temporary_path(&env::temp_dir())?;
        fs::create_dir(&root)?;
        let binary = root.join("clipwipe");
        install_file(&binary, b"fixture executable")?;
        let mut state = State {
            generation: 1,
            enabled: true,
            options: WatchOptions::default(),
            instances: Vec::new(),
        };
        save_state(&binary, &state)?;
        assert!(check_generation_at(&binary, 1).is_ok());
        state.generation = 2;
        save_state(&binary, &state)?;
        assert!(check_generation_at(&binary, 1).is_err());
        assert!(check_generation_at(&binary, 2).is_ok());
        state.enabled = false;
        save_state(&binary, &state)?;
        assert!(check_generation_at(&binary, 2).is_err());
        remove_if_present(&platform::state_path(&binary))?;
        assert!(check_generation_at(&binary, 2).is_err());
        remove_if_present(&record(&binary))?;
        remove_if_present(&binary)?;
        fs::remove_dir(root)?;
        Ok(())
    }

    #[test]
    fn incomplete_state_is_not_adopted_as_a_valid_installation() {
        let state = State {
            generation: 1,
            enabled: true,
            options: WatchOptions::default(),
            instances: Vec::new(),
        };
        let encoded = state.encode();
        assert!(State::decode(&encoded).is_ok());
        assert!(State::decode(encoded.trim_end()).is_err());
        assert!(State::decode(&encoded.replace("\n30\n", "\n0\n")).is_err());
        assert!(State::decode(&encoded.replace("\nenabled\n", "\nunknown\n")).is_err());
        assert!(State::decode(&encoded.replace("\nclear\n", "\nunknown\n")).is_err());
    }

    #[test]
    fn installation_checks_ownership_and_recovers_from_interrupted_publish() -> Result<()> {
        let folder = temporary_path(&env::temp_dir())?;
        fs::create_dir(&folder)?;
        let path = folder.join("clipwipe");
        publish(&path, b"unrelated", 0o600)?;
        assert!(install_file(&path, b"ours").is_err());
        assert!(inspect(&path, None).is_err());
        fs::remove_file(&path)?;
        install_file(&path, b"ours")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        install_file(&path, b"ours")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path)?.permissions().mode() & 0o777,
                EXECUTABLE
            );
            assert_eq!(
                fs::metadata(record(&path))?.permissions().mode() & 0o777,
                SHARED_RECORD
            );
        }
        let old = digest(b"ours");
        let new = digest(b"updated");
        publish(
            &record(&path),
            format!("{RECORD_HEADER}\n{old}\n{new}\n").as_bytes(),
            SHARED_RECORD,
        )?;
        install_file(&path, b"updated")?;
        assert_eq!(inspect(&path, None)?, Some(new));
        publish(&path, b"changed externally", 0o600)?;
        assert!(inspect(&path, None).is_err());
        fs::remove_file(&path)?;
        fs::remove_file(record(&path))?;
        fs::remove_dir(folder)?;
        Ok(())
    }
}
