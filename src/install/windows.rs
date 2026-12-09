use super::*;
use std::{
    ffi::{CStr, OsString, c_void},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Command, Stdio},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, FreeLibrary,
        HANDLE, HMODULE, WAIT_OBJECT_0,
    },
    Security::{
        EqualSid, GetTokenInformation, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION,
        TOKEN_LINKED_TOKEN, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenLinkedToken, TokenUser,
    },
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        Registry::*,
        RemoteDesktop::ProcessIdToSessionId,
        SystemInformation::GetSystemDirectoryW,
        Threading::{
            CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessWithTokenW,
            GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, INFINITE,
            LOGON_WITH_PROFILE, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
            PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW, WaitForSingleObject,
        },
    },
    UI::{
        Shell::{
            FOLDERID_ProgramFiles, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
        },
        WindowsAndMessaging::{
            GetShellWindow, GetWindowThreadProcessId, HWND_BROADCAST, SMTO_ABORTIFHUNG, SW_HIDE,
            SendMessageTimeoutW, WM_SETTINGCHANGE,
        },
    },
};
use windows_sys::core::{GUID, HRESULT, PWSTR};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const ENVIRONMENT: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
const LAUNCHER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/clipwipe-startup.exe"));
const PATH_CREATED: &str = "ClipWipe created system PATH v1";
const PATH_EXTENDED: &str = "ClipWipe extended system PATH v1";
type Value = (String, REG_VALUE_TYPE);

pub(super) fn is_admin() -> Result<bool> {
    let mut handle = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut written = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut written,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(elevation.TokenIsElevated != 0)
}

pub(super) fn require_admin() -> Result<()> {
    if !is_admin()? {
        return Err("系统安装和卸载需要管理员权限，请以管理员身份打开终端。".into());
    }
    Ok(())
}

pub(super) fn state_path(binary: &Path) -> PathBuf {
    binary.with_file_name(".clipwipe-lifecycle")
}

// Quote every argument, including empty arguments, using CommandLineToArgvW rules.
fn quote_argument(argument: &std::ffi::OsStr) -> Vec<u16> {
    let mut quoted = vec![b'"' as u16];
    let mut slashes = 0;
    for unit in argument.encode_wide() {
        if unit == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        quoted.extend(std::iter::repeat_n(
            b'\\' as u16,
            slashes * if unit == b'"' as u16 { 2 } else { 1 },
        ));
        slashes = 0;
        if unit == b'"' as u16 {
            quoted.push(b'\\' as u16);
        }
        quoted.push(unit);
    }
    quoted.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    quoted.push(b'"' as u16);
    quoted
}

fn command_line(arguments: &[OsString]) -> Vec<u16> {
    let mut result = Vec::new();
    for argument in arguments {
        if !result.is_empty() {
            result.push(b' ' as u16);
        }
        result.extend(quote_argument(argument));
    }
    result.push(0);
    result
}

fn wait_process(process: HANDLE) -> Result<()> {
    if unsafe { WaitForSingleObject(process, INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut code = 0;
    if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    if code != 0 {
        return Err(format!("子进程执行失败（退出码 {code}）").into());
    }
    Ok(())
}

pub(super) fn elevate(arguments: &[OsString]) -> Result<()> {
    let initialized = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    if initialized < 0 {
        return Err(format!("无法初始化提权所需的 COM：0x{initialized:08X}").into());
    }
    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _com = ComGuard;
    let executable: Vec<_> = env::current_exe()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let parameters = command_line(arguments);
    let verb = wide("runas");
    let mut execution = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: verb.as_ptr(),
        lpFile: executable.as_ptr(),
        lpParameters: parameters.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    if unsafe { ShellExecuteExW(&mut execution) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            return Err("已取消管理员授权，未执行系统操作。".into());
        }
        return Err(error.into());
    }
    if execution.hProcess.is_null() {
        return Err("系统没有返回提权进程句柄".into());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(execution.hProcess) };
    wait_process(process.as_raw_handle())
}

fn process_token(process: HANDLE, access: u32) -> Result<OwnedHandle> {
    let mut token = ptr::null_mut();
    if unsafe { OpenProcessToken(process, access, &mut token) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn token_user(token: HANDLE) -> Result<Vec<u8>> {
    let mut size = 0;
    unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut size) };
    if size == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut data = vec![0; size as usize];
    if unsafe { GetTokenInformation(token, TokenUser, data.as_mut_ptr().cast(), size, &mut size) }
        == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(data)
}

fn interactive_token() -> Result<OwnedHandle> {
    let shell = unsafe { GetShellWindow() };
    if shell.is_null() {
        return Err("当前会话没有可确认的普通用户桌面。".into());
    }
    let mut shell_pid = 0;
    unsafe { GetWindowThreadProcessId(shell, &mut shell_pid) };
    let mut shell_session = 0;
    let mut current_session = 0;
    if shell_pid == 0
        || unsafe { ProcessIdToSessionId(shell_pid, &mut shell_session) } == 0
        || unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut current_session) } == 0
        || shell_session != current_session
    {
        return Err("无法确认当前桌面的用户会话。".into());
    }
    let shell_process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, shell_pid) };
    if shell_process.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let shell_process = unsafe { OwnedHandle::from_raw_handle(shell_process) };
    let shell_token = process_token(
        shell_process.as_raw_handle(),
        TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY,
    )?;
    let own_token = process_token(unsafe { GetCurrentProcess() }, TOKEN_QUERY)?;
    let shell_user = token_user(shell_token.as_raw_handle())?;
    let own_user = token_user(own_token.as_raw_handle())?;
    let shell_identity = unsafe { ptr::read_unaligned(shell_user.as_ptr().cast::<TOKEN_USER>()) };
    let own_identity = unsafe { ptr::read_unaligned(own_user.as_ptr().cast::<TOKEN_USER>()) };
    let same_user = unsafe { EqualSid(shell_identity.User.Sid, own_identity.User.Sid) } != 0;
    if same_user {
        let mut linked = TOKEN_LINKED_TOKEN::default();
        let mut written = 0;
        if unsafe {
            GetTokenInformation(
                own_token.as_raw_handle(),
                TokenLinkedToken,
                (&mut linked as *mut TOKEN_LINKED_TOKEN).cast(),
                size_of::<TOKEN_LINKED_TOKEN>() as u32,
                &mut written,
            )
        } != 0
            && !linked.LinkedToken.is_null()
        {
            let linked = unsafe { OwnedHandle::from_raw_handle(linked.LinkedToken) };
            let mut elevation = TOKEN_ELEVATION::default();
            if unsafe {
                GetTokenInformation(
                    linked.as_raw_handle(),
                    TokenElevation,
                    (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                    size_of::<TOKEN_ELEVATION>() as u32,
                    &mut written,
                )
            } != 0
                && elevation.TokenIsElevated == 0
            {
                return Ok(linked);
            }
        }
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut written = 0;
    if unsafe {
        GetTokenInformation(
            shell_token.as_raw_handle(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut written,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    if elevation.TokenIsElevated != 0 {
        return Err("桌面 shell 仍使用提升权限，无法安全启动普通用户监听。".into());
    }
    Ok(shell_token)
}

pub(super) fn activate_desktop(path: &Path, options: WatchOptions, clear: bool) -> Result<()> {
    let token = interactive_token()?;
    let application: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut arguments = vec![path.as_os_str().to_owned(), "__activate".into()];
    if clear {
        arguments.push("--clear-first".into());
    }
    arguments.extend([
        "--timeout".into(),
        options.timeout.as_secs().to_string().into(),
        "--mode".into(),
        options.mode.as_str().into(),
    ]);
    let mut command = command_line(&arguments);
    let mut environment = ptr::null_mut();
    if unsafe { CreateEnvironmentBlock(&mut environment, token.as_raw_handle(), 0) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut desktop = wide("winsta0\\default");
    startup.lpDesktop = desktop.as_mut_ptr();
    let mut process = PROCESS_INFORMATION::default();
    let created = unsafe {
        CreateProcessWithTokenW(
            token.as_raw_handle(),
            LOGON_WITH_PROFILE,
            application.as_ptr(),
            command.as_mut_ptr(),
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            environment,
            ptr::null(),
            &startup,
            &mut process,
        )
    };
    let error = io::Error::last_os_error();
    unsafe { DestroyEnvironmentBlock(environment) };
    if created == 0 {
        return Err(format!("无法在当前用户桌面启动监听：{error}").into());
    }
    let process_handle = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
    drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
    wait_process(process_handle.as_raw_handle())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
fn status(code: u32) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32).into())
    }
}

fn read_value(root: HKEY, subkey: &str, name: &str) -> Result<Option<Value>> {
    let (key, name) = (wide(subkey), wide(name));
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut data = vec![0u16; 256];
    loop {
        let mut size = (data.len() * 2) as u32;
        let mut kind = 0;
        let result = unsafe {
            RegGetValueW(
                root,
                key.as_ptr(),
                name.as_ptr(),
                flags,
                &mut kind,
                data.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if result == ERROR_MORE_DATA {
            data.resize((size as usize).div_ceil(2).max(data.len() + 1), 0);
            continue;
        }
        status(result)?;
        let units = &data[..size as usize / 2];
        let units = units.strip_suffix(&[0]).unwrap_or(units);
        if units.contains(&0) {
            return Err("注册表字符串包含内嵌空字符".into());
        }
        return Ok(Some((String::from_utf16(units)?, kind)));
    }
}

struct OpenKey(HKEY);
impl Drop for OpenKey {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}
fn change_value(
    root: HKEY,
    subkey: &str,
    name: &str,
    value: Option<(&str, REG_VALUE_TYPE)>,
) -> Result<()> {
    let mut key = ptr::null_mut();
    let subkey = wide(subkey);
    if value.is_some() {
        status(unsafe {
            RegCreateKeyExW(
                root,
                subkey.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut key,
                ptr::null_mut(),
            )
        })?;
    } else {
        let result = unsafe { RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut key) };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        status(result)?;
    }
    let key = OpenKey(key);
    let name = wide(name);
    if let Some((text, kind)) = value {
        let data = wide(text);
        status(unsafe {
            RegSetValueExW(
                key.0,
                name.as_ptr(),
                0,
                kind,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        })
    } else {
        let result = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        status(result)
    }
}

type LibraryProc = unsafe extern "system" fn() -> isize;

struct SystemLibrary(HMODULE);

impl SystemLibrary {
    fn load(name: &str) -> Result<Self> {
        let filename = wide(name);
        let module = unsafe {
            LoadLibraryExW(
                filename.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(format!("无法加载系统库 {name}：{}", io::Error::last_os_error()).into());
        }
        Ok(Self(module))
    }

    fn symbol(&self, name: &CStr) -> Result<LibraryProc> {
        unsafe { GetProcAddress(self.0, name.as_ptr().cast()) }.ok_or_else(|| {
            format!(
                "无法加载系统函数 {}：{}",
                name.to_string_lossy(),
                io::Error::last_os_error()
            )
            .into()
        })
    }
}

impl Drop for SystemLibrary {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}

pub(super) fn binary() -> Result<PathBuf> {
    type GetKnownFolderPath =
        unsafe extern "system" fn(*const GUID, u32, HANDLE, *mut PWSTR) -> HRESULT;
    type InitializeCom = unsafe extern "system" fn(*const c_void, u32) -> HRESULT;
    type UninitializeCom = unsafe extern "system" fn();
    type FreeComMemory = unsafe extern "system" fn(*const c_void);

    // Keep shell and COM loading on the setup path. Clipboard commands use neither.
    let shell = SystemLibrary::load("shell32.dll")?;
    let ole = SystemLibrary::load("ole32.dll")?;
    // SAFETY: Each export is bound to its Win32 ABI, and both modules remain loaded.
    let (get_folder, initialize, uninitialize, free) = unsafe {
        (
            std::mem::transmute::<LibraryProc, GetKnownFolderPath>(
                shell.symbol(c"SHGetKnownFolderPath")?,
            ),
            std::mem::transmute::<LibraryProc, InitializeCom>(ole.symbol(c"CoInitializeEx")?),
            std::mem::transmute::<LibraryProc, UninitializeCom>(ole.symbol(c"CoUninitialize")?),
            std::mem::transmute::<LibraryProc, FreeComMemory>(ole.symbol(c"CoTaskMemFree")?),
        )
    };
    let init = unsafe { initialize(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    if init < 0 {
        return Err(format!("无法初始化 Windows COM：0x{init:08X}").into());
    }
    let mut raw = ptr::null_mut();
    let status = unsafe { get_folder(&FOLDERID_ProgramFiles, 0, ptr::null_mut(), &mut raw) };
    let result = if status < 0 || raw.is_null() {
        Err(format!("无法定位 Program Files：0x{status:08X}").into())
    } else {
        // SHGetKnownFolderPath returns a NUL-terminated UTF-16 string.
        let length = (0..)
            .take_while(|&offset| unsafe { *raw.add(offset) != 0 })
            .count();
        let path = PathBuf::from(OsString::from_wide(unsafe {
            std::slice::from_raw_parts(raw, length)
        }));
        if path.is_absolute() {
            Ok(path.join(r"ClipWipe\clipwipe.exe"))
        } else {
            Err("Program Files 的路径不是绝对路径。".into())
        }
    };
    unsafe {
        free(raw.cast());
        uninitialize();
    }
    result
}

fn inspect_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => {
            Ok(true)
        }
        Ok(_) => Err(format!("系统安装需要普通目录：{}", path.display()).into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn setup_directory(binary: &Path) -> Result<&Path> {
    let install_dir = binary.parent().ok_or("安装路径缺少父目录")?;
    let program_files = install_dir.parent().ok_or("找不到 Program Files 目录")?;
    if !inspect_directory(program_files)? {
        return Err("找不到 Program Files 目录。".into());
    }
    inspect_directory(install_dir)?;
    Ok(program_files)
}
fn helper(binary: &Path) -> PathBuf {
    binary.with_file_name("clipwipe-startup.exe")
}
fn path_record(binary: &Path) -> PathBuf {
    binary.with_file_name(".clipwipe-system-path")
}
fn directory(binary: &Path) -> Result<&str> {
    let dir = binary
        .parent()
        .and_then(Path::to_str)
        .ok_or("安装路径需要有效 Unicode 文本")?;
    if dir.contains([';', '%']) {
        return Err("安装路径包含 PATH 不支持的分隔符或变量标记".into());
    }
    Ok(dir)
}

fn owned_run_at(root: HKEY, binary: &Path) -> Result<bool> {
    let Some((existing, kind)) = read_value(root, RUN, "ClipWipe")? else {
        return Ok(false);
    };
    let prefix = format!("\"{}\" --timeout ", helper(binary).display());
    let valid = existing
        .strip_prefix(&prefix)
        .and_then(|rest| rest.split_once(" --mode "))
        .is_some_and(|(seconds, mode)| {
            seconds.parse::<u64>().is_ok_and(|n| n > 0) && matches!(mode, "clear" | "random")
        });
    if !valid || kind != REG_SZ {
        return Err("注册表中同名的 ClipWipe 启动项由其他程序管理".into());
    }
    Ok(true)
}

fn owned_run(binary: &Path) -> Result<bool> {
    owned_run_at(HKEY_LOCAL_MACHINE, binary)
}

fn subkeys(root: HKEY, subkey: &str) -> Result<Vec<String>> {
    let mut key = ptr::null_mut();
    let subkey = wide(subkey);
    let opened =
        unsafe { RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_ENUMERATE_SUB_KEYS, &mut key) };
    if opened == ERROR_FILE_NOT_FOUND {
        return Ok(Vec::new());
    }
    status(opened)?;
    let key = OpenKey(key);
    let mut names = Vec::new();
    loop {
        let mut name = vec![0; 256];
        let mut size = name.len() as u32;
        let result = unsafe {
            RegEnumKeyExW(
                key.0,
                names.len() as u32,
                name.as_mut_ptr(),
                &mut size,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if result == ERROR_NO_MORE_ITEMS {
            break;
        }
        status(result)?;
        names.push(String::from_utf16(&name[..size as usize])?);
    }
    Ok(names)
}

fn expanded_profile(value: &str) -> Result<PathBuf> {
    let mut result = String::new();
    let mut remaining = value;
    while let Some(start) = remaining.find('%') {
        result.push_str(&remaining[..start]);
        let rest = &remaining[start + 1..];
        let end = rest.find('%').ok_or("用户配置目录包含不完整环境变量")?;
        let variable = &rest[..end];
        result.push_str(
            &env::var(variable).map_err(|_| format!("无法展开用户配置目录中的 %{variable}%"))?,
        );
        remaining = &rest[end + 1..];
    }
    result.push_str(remaining);
    let path = PathBuf::from(result);
    if !path.is_absolute() {
        return Err("用户配置目录不是绝对路径".into());
    }
    Ok(path)
}

fn legacy_at(root: HKEY, binary: &Path, remove: bool) -> Result<()> {
    if owned_run_at(root, binary)? && remove {
        change_value(root, RUN, "ClipWipe", None)?;
    }
    Ok(())
}

fn legacy_autostart(binary: &Path, remove: bool) -> Result<()> {
    // ProfileList lives under HKLM, so tests can redirect all inventory into a
    // private hive instead of enumerating or modifying real user profiles.
    const PROFILES: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";
    legacy_at(HKEY_CURRENT_USER, binary, remove)?;
    for sid in subkeys(HKEY_LOCAL_MACHINE, PROFILES)? {
        if !sid.starts_with("S-1-5-21-") && !sid.starts_with("S-1-12-1-") {
            continue;
        }
        let mut loaded = ptr::null_mut();
        let sid_wide = wide(&sid);
        let result = unsafe {
            RegOpenKeyExW(
                HKEY_USERS,
                sid_wide.as_ptr(),
                0,
                KEY_READ | if remove { KEY_WRITE } else { 0 },
                &mut loaded,
            )
        };
        if result == 0 {
            let loaded = OpenKey(loaded);
            legacy_at(loaded.0, binary, remove)
                .map_err(|error| format!("无法清理用户 {sid} 的旧自启：{error}"))?;
            continue;
        }
        if result != ERROR_FILE_NOT_FOUND {
            status(result)?;
        }
        let Some((profile, _)) = read_value(
            HKEY_LOCAL_MACHINE,
            &format!("{PROFILES}\\{sid}"),
            "ProfileImagePath",
        )?
        else {
            continue;
        };
        let profile = expanded_profile(&profile)?;
        if !inspect_directory(&profile)? {
            continue;
        }
        let hive = profile.join("NTUSER.DAT");
        if !regular_file(&hive)? {
            continue;
        }
        let hive_path: Vec<_> = hive.as_os_str().encode_wide().chain([0]).collect();
        let mut key = ptr::null_mut();
        let result = unsafe {
            RegLoadAppKeyW(
                hive_path.as_ptr(),
                &mut key,
                KEY_READ | if remove { KEY_WRITE } else { 0 },
                REG_PROCESS_APPKEY,
                0,
            )
        };
        if result != 0 {
            return Err(format!(
                "无法检查离线用户 {sid} 的旧自启：{}",
                io::Error::from_raw_os_error(result as i32)
            )
            .into());
        }
        let key = OpenKey(key);
        legacy_at(key.0, binary, remove)
            .map_err(|error| format!("无法清理离线用户 {sid} 的旧自启：{error}"))?;
        if remove {
            status(unsafe { RegFlushKey(key.0) })?;
        }
    }
    Ok(())
}

pub(super) fn enable(binary: &Path, options: WatchOptions) -> Result<()> {
    check_installed(&helper(binary))?;
    owned_run(binary)?;
    let command = format!(
        "\"{}\" --timeout {} --mode {}",
        helper(binary).display(),
        options.timeout.as_secs(),
        options.mode.as_str()
    );
    if command.encode_utf16().count() > 259 {
        return Err("启动命令超出 Windows Run 项的 260 字符限制".into());
    }
    legacy_autostart(binary, true)?;
    change_value(
        HKEY_LOCAL_MACHINE,
        RUN,
        "ClipWipe",
        Some((&command, REG_SZ)),
    )
}
pub(super) fn disable(binary: &Path) -> Result<()> {
    if owned_run(binary)? {
        change_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe", None)?;
    }
    legacy_autostart(binary, true)
}

fn matching_path(entry: &str, directory: &str) -> bool {
    let trimmed = entry.trim_matches('"').trim_end_matches(['\\', '/']);
    trimmed.replace('/', "\\").eq_ignore_ascii_case(directory)
}

fn created_path_value(binary: &Path) -> Result<Option<bool>> {
    let record = path_record(binary);
    if !regular_file(&record)? {
        return Ok(None);
    }
    match fs::read_to_string(&record)?.as_str() {
        PATH_CREATED => Ok(Some(true)),
        PATH_EXTENDED => Ok(Some(false)),
        _ => Err(format!("无法识别 PATH 安装记录：{}", record.display()).into()),
    }
}

fn notify_path() {
    #[cfg(test)]
    if env::var_os("CLIPWIPE_HIVE_TEST").is_some() {
        return;
    }
    let environment = wide("Environment");
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            environment.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            250,
            ptr::null_mut(),
        );
    }
}
fn without_path_entry(current: &str, directory: &str) -> Option<String> {
    let mut entries: Vec<_> = current.split(';').collect();
    let index = entries
        .iter()
        .rposition(|entry| matching_path(entry, directory))?;
    entries.remove(index);
    Some(entries.join(";"))
}

fn with_path_entry(current: &str, directory: &str) -> Result<Option<String>> {
    if current
        .split(';')
        .any(|entry| matching_path(entry, directory))
    {
        return Ok(None);
    }
    let updated = if current.is_empty() {
        directory.to_owned()
    } else {
        format!("{current};{directory}")
    };
    if updated.encode_utf16().count() >= 32767 {
        return Err("系统 PATH 已达到 Windows 长度限制".into());
    }
    Ok(Some(updated))
}

fn update_path(binary: &Path, install: bool) -> Result<()> {
    let dir = directory(binary)?;
    let created = created_path_value(binary)?;
    if !install && created.is_none() {
        return Ok(());
    }
    let current = read_value(HKEY_LOCAL_MACHINE, ENVIRONMENT, "Path")?;
    let missing = current.is_none();
    let (current, kind) = current.unwrap_or_else(|| (String::new(), REG_EXPAND_SZ));
    if install {
        let Some(new) = with_path_entry(&current, dir)? else {
            return Ok(());
        };
        if created.is_none() {
            let marker = if missing { PATH_CREATED } else { PATH_EXTENDED };
            publish(&path_record(binary), marker.as_bytes(), SHARED_RECORD)?;
        }
        change_value(HKEY_LOCAL_MACHINE, ENVIRONMENT, "Path", Some((&new, kind)))?;
    } else {
        if let Some(new) = without_path_entry(&current, dir) {
            change_value(
                HKEY_LOCAL_MACHINE,
                ENVIRONMENT,
                "Path",
                if new.is_empty() && created == Some(true) {
                    None
                } else {
                    Some((&new, kind))
                },
            )?;
        }
        remove_if_present(&path_record(binary))?;
    }
    notify_path();
    Ok(())
}

pub(super) fn prepare_install(path: &Path, bytes: &[u8]) -> Result<()> {
    let new = digest(bytes);
    inspect(path, Some(&new))?;
    inspect(&helper(path), Some(&digest(LAUNCHER)))?;
    created_path_value(path)?;
    let directory = directory(path)?;
    let current = read_value(HKEY_LOCAL_MACHINE, ENVIRONMENT, "Path")?;
    let _ = with_path_entry(current.as_ref().map_or("", |(value, _)| value), directory)?;
    owned_run(path)?;
    legacy_autostart(path, false)?;
    Ok(())
}
pub(super) fn finish_install(path: &Path) -> Result<()> {
    install_file(&helper(path), LAUNCHER)?;
    update_path(path, true)?;
    println!("请从开始菜单重新打开终端，然后运行 clipwipe --version。");
    Ok(())
}
pub(super) fn prepare_uninstall(path: &Path, _: bool) -> Result<()> {
    inspect(&helper(path), None)?;
    if created_path_value(path)?.is_some() {
        read_value(HKEY_LOCAL_MACHINE, ENVIRONMENT, "Path")?;
    }
    owned_run(path)?;
    legacy_autostart(path, false)?;
    Ok(())
}

fn retire_current(path: &Path) -> Result<()> {
    let parent = path.parent().ok_or("安装目录无效")?;
    let retired = temporary_path(parent.parent().ok_or("安装目录缺少上级目录")?)?;
    let mut directory = vec![0; 260];
    let length = unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) };
    if length == 0 || length as usize >= directory.len() {
        return Err("无法定位 Windows 系统目录。".into());
    }
    let powershell = PathBuf::from(OsString::from_wide(&directory[..length as usize]))
        .join(r"WindowsPowerShell\v1.0\powershell.exe");
    let script = r#"
        try {
            $owner = [Diagnostics.Process]::GetProcessById([int]$env:CLIPWIPE_PARENT)
            $null = $owner.WaitForExit(60000)
            $owner.Dispose()
        } catch { }
        for ($attempt = 0; $attempt -lt 100; $attempt++) {
            try { [IO.File]::Delete($env:CLIPWIPE_RETIRED); break }
            catch { [Threading.Thread]::Sleep(100) }
        }
    "#;
    // Start cleanup before moving the mapped image, so an interruption cannot skip cleanup.
    // Only the retired name is removed, even if the user reinstalls immediately.
    Command::new(powershell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .env("CLIPWIPE_RETIRED", &retired)
        .env("CLIPWIPE_PARENT", std::process::id().to_string())
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    fs::rename(path, &retired)?;
    Ok(())
}
pub(super) fn remove_install(path: &Path, installed: bool) -> Result<()> {
    if installed && let Err(err) = fs::remove_file(path) {
        if fs::canonicalize(env::current_exe()?)? == fs::canonicalize(path)? {
            retire_current(path)?;
        } else {
            return Err(format!("无法删除安装文件，请结束使用该文件的进程再重试：{err}").into());
        }
    }
    remove_if_present(&helper(path))?;
    remove_if_present(&record(&helper(path)))?;
    update_path(path, false)
}
pub(super) fn finish_uninstall(path: &Path) -> Result<()> {
    match fs::remove_dir(path.parent().expect("fixed install location")) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    #[test]
    fn elevation_quotes_arguments_without_shell_interpretation() {
        for (argument, expected) in [
            ("", "\"\""),
            ("a b", "\"a b\""),
            ("a\"b", "\"a\\\"b\""),
            ("C:\\tmp\\", "\"C:\\tmp\\\\\""),
            ("$(`danger`); 中文", "\"$(`danger`); 中文\""),
        ] {
            assert_eq!(
                String::from_utf16(&quote_argument(std::ffi::OsStr::new(argument))).unwrap(),
                expected
            );
        }
        let line = command_line(&["__setup".into(), "a b".into(), "".into()]);
        assert_eq!(
            String::from_utf16(&line[..line.len() - 1]).unwrap(),
            "\"__setup\" \"a b\" \"\""
        );
        assert_eq!(line.last(), Some(&0));
    }

    // The external fixture owns the window station, test directory and watcher cleanup.
    #[test]
    #[ignore = "requires a disposable window station and staged release executable"]
    fn enable_immediately_in_private_station() -> Result<()> {
        use windows_sys::Win32::System::StationsAndDesktops::{
            GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
        };
        let mut flags = USEROBJECTFLAGS::default();
        let ok = unsafe {
            GetUserObjectInformationW(
                GetProcessWindowStation(),
                UOI_FLAGS,
                (&mut flags as *mut USEROBJECTFLAGS).cast(),
                size_of::<USEROBJECTFLAGS>() as u32,
                ptr::null_mut(),
            )
        };
        assert!(
            ok != 0 && flags.dwFlags & 1 == 0,
            "a noninteractive window station is required"
        );
        let root = absolute_env("CLIPWIPE_ACTIVATION_FIXTURE")?;
        let binary = root.join("clipwipe.exe");
        install_file(&binary, &fs::read(&binary)?)?;
        install_file(&helper(&binary), LAUNCHER)?;
        let hive: Vec<_> = root
            .join("autostart-test.dat")
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let mut key = ptr::null_mut();
        status(unsafe {
            RegLoadAppKeyW(
                hive.as_ptr(),
                &mut key,
                KEY_ALL_ACCESS,
                REG_PROCESS_APPKEY,
                0,
            )
        })?;
        let key = OpenKey(key);
        status(unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, key.0) })?;
        status(unsafe { RegOverridePredefKey(HKEY_LOCAL_MACHINE, key.0) })?;
        let opts = WatchOptions {
            timeout: std::time::Duration::from_secs(1),
            mode: crate::Mode::Random,
        };
        enable_at(&binary, opts)?;
        enable_at(&binary, opts)?;
        assert!(owned_run(&binary)?);
        status(unsafe { RegOverridePredefKey(HKEY_LOCAL_MACHINE, ptr::null_mut()) })?;
        status(unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, ptr::null_mut()) })?;
        Ok(())
    }

    // Driven one phase at a time by tests/windows-lifecycle.ps1. The station
    // guard runs before any clipboard or registry operation.
    #[test]
    #[ignore = "requires the isolated Windows lifecycle harness and a release executable"]
    fn install_lifecycle_in_private_station() -> Result<()> {
        use windows_sys::Win32::System::StationsAndDesktops::{
            GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
        };
        let mut flags = USEROBJECTFLAGS::default();
        let ok = unsafe {
            GetUserObjectInformationW(
                GetProcessWindowStation(),
                UOI_FLAGS,
                (&mut flags as *mut USEROBJECTFLAGS).cast(),
                size_of::<USEROBJECTFLAGS>() as u32,
                ptr::null_mut(),
            )
        };
        assert!(
            ok != 0 && flags.dwFlags & 1 == 0,
            "a noninteractive window station is required"
        );
        let root = absolute_env("CLIPWIPE_LIFECYCLE_FIXTURE")?;
        let binary = root.join("clipwipe.exe");
        let source = root.join("release-source.exe");
        let action = env::var("CLIPWIPE_LIFECYCLE_ACTION")?;
        let open_hive = |name| -> Result<OpenKey> {
            let path: Vec<_> = root
                .join(name)
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect();
            let mut key = ptr::null_mut();
            status(unsafe {
                RegLoadAppKeyW(
                    path.as_ptr(),
                    &mut key,
                    KEY_ALL_ACCESS,
                    REG_PROCESS_APPKEY,
                    0,
                )
            })?;
            Ok(OpenKey(key))
        };
        let machine = open_hive("machine.dat")?;
        let user = open_hive("user.dat")?;
        status(unsafe { RegOverridePredefKey(HKEY_LOCAL_MACHINE, machine.0) })?;
        status(unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, user.0) })?;
        struct RestoreHives;
        impl Drop for RestoreHives {
            fn drop(&mut self) {
                unsafe {
                    RegOverridePredefKey(HKEY_CURRENT_USER, ptr::null_mut());
                    RegOverridePredefKey(HKEY_LOCAL_MACHINE, ptr::null_mut());
                }
            }
        }
        let _restore = RestoreHives;
        let caller = std::process::id();
        match action.as_str() {
            "install" | "repeat" => {
                let release = fs::read(&source)?;
                operate_at(
                    &binary,
                    Action::Install,
                    caller,
                    |path, options, clear, generation| {
                        // operate_at's normal source is current_exe, which is this
                        // test harness. Restore the production image before launch.
                        install_file(path, &release)?;
                        activate_at(path, options, clear, generation)
                    },
                )?;
                assert!(owned_run(&binary)?);
                let state = enabled_state(&binary)?;
                assert_eq!(state.options, WatchOptions::default());
                assert!(state.enabled);
            }
            "enable" => {
                let options = WatchOptions {
                    timeout: Duration::from_secs(1),
                    mode: crate::Mode::Clear,
                };
                operate_at(&binary, Action::Enable(options), caller, activate_at)?;
                assert_eq!(enabled_state(&binary)?.options, options);
                let (command, _) = read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?
                    .ok_or("missing global Run entry")?;
                assert!(command.ends_with("--timeout 1 --mode clear"));
            }
            "disable" => {
                operate_at(&binary, Action::Disable, caller, |_, _, _, _| {
                    Err("disable must not activate a watcher".into())
                })?;
                assert!(read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?.is_none());
                assert!(
                    !load_state(&binary)?
                        .ok_or("missing disabled lifecycle state")?
                        .enabled
                );
                assert!(runtime::snapshot(&binary, &[], &[caller])?.is_empty());
            }
            "uninstall" => {
                operate_at(&binary, Action::Uninstall, caller, |_, _, _, _| {
                    Err("uninstall must not activate a watcher".into())
                })?;
                assert!(read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?.is_none());
                assert!(!binary.exists());
                assert!(!helper(&binary).exists());
                assert!(!state_path(&binary).exists());
                assert!(runtime::snapshot(&binary, &[], &[caller])?.is_empty());
            }
            _ => return Err("unrecognized isolated lifecycle phase".into()),
        }
        println!("isolated lifecycle phase {action} passed");
        Ok(())
    }

    #[test]
    fn retired_running_image_preserves_an_immediate_reinstall() -> Result<()> {
        let executable = env::current_exe()?;
        if let Some(root) = env::var_os("CLIPWIPE_SELF_REMOVE_TEST") {
            let target = PathBuf::from(root).join("app").join("clipwipe.exe");
            assert_eq!(target.canonicalize()?, executable.canonicalize()?);
            retire_current(&executable)?;
            fs::write(target, b"reinstalled")?;
            return Ok(());
        }
        let root = temporary_path(&env::temp_dir())?;
        let app = root.join("app");
        fs::create_dir(&root)?;
        fs::create_dir(&app)?;
        let binary = app.join("clipwipe.exe");
        fs::copy(executable, &binary)?;
        let result = Command::new(&binary)
            .args([
                "--exact",
                "install::platform::tests::retired_running_image_preserves_an_immediate_reinstall",
                "--nocapture",
            ])
            .env("CLIPWIPE_SELF_REMOVE_TEST", &root)
            .output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while fs::read_dir(&root)?.count() > 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(fs::read_dir(&root)?.count(), 1, "retired image remains");
        assert_eq!(fs::read(&binary)?, b"reinstalled");
        fs::remove_file(binary)?;
        fs::remove_dir(app)?;
        fs::remove_dir(root)?;
        Ok(())
    }

    #[test]
    fn installs_and_configures_login_in_private_registry_hive() -> Result<()> {
        // Run the registry redirection in an isolated process. RegOverridePredefKey
        // affects that process only, and RegLoadAppKey creates a private disk hive.
        if env::var_os("CLIPWIPE_HIVE_TEST").is_none() {
            let temp = temporary_path(&env::temp_dir())?;
            fs::create_dir(&temp)?;
            let result = Command::new(env::current_exe()?)
                .args(["--exact", "install::platform::tests::installs_and_configures_login_in_private_registry_hive", "--nocapture"])
                .env("CLIPWIPE_HIVE_TEST", &temp)
                .output()?;
            fs::remove_dir_all(temp)?;
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
            return Ok(());
        }
        let temp = absolute_env("CLIPWIPE_HIVE_TEST")?;
        let binary = temp.join(r"ClipWipe\clipwipe.exe");
        assert_ne!(super::binary()?, binary);
        let open_hive = |name| -> Result<OpenKey> {
            let hive: Vec<u16> = temp
                .join(name)
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect();
            let mut key = ptr::null_mut();
            status(unsafe {
                RegLoadAppKeyW(
                    hive.as_ptr(),
                    &mut key,
                    KEY_ALL_ACCESS,
                    REG_PROCESS_APPKEY,
                    0,
                )
            })?;
            Ok(OpenKey(key))
        };
        let machine = open_hive("machine.dat")?;
        let user = open_hive("user.dat")?;
        status(unsafe { RegOverridePredefKey(HKEY_LOCAL_MACHINE, machine.0) })?;
        status(unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, user.0) })?;
        let original = r"%SystemRoot%\System32;;C:\tools";
        let user_path = r"%USERPROFILE%\bin";
        let full_path = "x".repeat(32760);
        change_value(
            HKEY_LOCAL_MACHINE,
            ENVIRONMENT,
            "Path",
            Some((&full_path, REG_EXPAND_SZ)),
        )?;
        assert!(install_at(&binary).is_err());
        assert!(!binary.exists());
        assert!(!helper(&binary).exists());
        assert!(!record(&binary).exists());
        change_value(
            HKEY_LOCAL_MACHINE,
            ENVIRONMENT,
            "Path",
            Some((original, REG_EXPAND_SZ)),
        )?;
        change_value(
            HKEY_CURRENT_USER,
            "Environment",
            "Path",
            Some((user_path, REG_EXPAND_SZ)),
        )?;
        let legacy_profile = temp.join("legacy-profile");
        fs::create_dir(&legacy_profile)?;
        let legacy = open_hive(r"legacy-profile\NTUSER.DAT")?;
        let legacy_command = format!(
            "\"{}\" --timeout 12 --mode clear",
            helper(&binary).display()
        );
        change_value(legacy.0, RUN, "ClipWipe", Some((&legacy_command, REG_SZ)))?;
        drop(legacy);
        change_value(
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\S-1-5-21-314159265-271828182-161803398-4294960000",
            "ProfileImagePath",
            Some((
                legacy_profile.to_str().ok_or("test path is not Unicode")?,
                REG_SZ,
            )),
        )?;
        install_at(&binary)?;
        install_at(&binary)?;
        let legacy = open_hive(r"legacy-profile\NTUSER.DAT")?;
        assert!(read_value(legacy.0, RUN, "ClipWipe")?.is_none());
        drop(legacy);
        let expected = format!("{original};{}", directory(&binary)?);
        assert_eq!(
            read_value(HKEY_LOCAL_MACHINE, ENVIRONMENT, "Path")?,
            Some((expected, REG_EXPAND_SZ))
        );
        assert!(read_value(HKEY_CURRENT_USER, RUN, "ClipWipe")?.is_none());
        assert_eq!(
            read_value(HKEY_CURRENT_USER, "Environment", "Path")?,
            Some((user_path.to_owned(), REG_EXPAND_SZ))
        );
        save_autostart(
            &binary,
            WatchOptions {
                timeout: std::time::Duration::from_secs(77),
                mode: crate::Mode::Random,
            },
        )?;
        let (command, kind) = read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?.unwrap();
        assert_eq!(
            command,
            format!(
                "\"{}\" --timeout 77 --mode random",
                helper(&binary).display()
            )
        );
        assert_eq!(kind, REG_SZ);
        assert!(read_value(HKEY_CURRENT_USER, RUN, "ClipWipe")?.is_none());
        disable(&binary)?;
        assert!(read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?.is_none());
        assert!(read_value(HKEY_CURRENT_USER, RUN, "ClipWipe")?.is_none());
        change_value(HKEY_CURRENT_USER, RUN, "ClipWipe", Some((&command, REG_SZ)))?;
        save_autostart(&binary, WatchOptions::default())?;
        assert!(read_value(HKEY_CURRENT_USER, RUN, "ClipWipe")?.is_none());
        change_value(
            HKEY_CURRENT_USER,
            RUN,
            "ClipWipe",
            Some(("another application", REG_SZ)),
        )?;
        assert!(disable(&binary).is_err());
        assert_eq!(
            read_value(HKEY_CURRENT_USER, RUN, "ClipWipe")?,
            Some(("another application".into(), REG_SZ))
        );
        change_value(HKEY_CURRENT_USER, RUN, "ClipWipe", None)?;
        save_autostart(&binary, WatchOptions::default())?;
        uninstall_at(&binary)?;
        assert!(read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?.is_none());
        disable(&binary)?;
        assert!(read_value(HKEY_CURRENT_USER, RUN, "ClipWipe")?.is_none());
        assert_eq!(
            read_value(HKEY_LOCAL_MACHINE, ENVIRONMENT, "Path")?,
            Some((original.to_owned(), REG_EXPAND_SZ))
        );
        assert!(!binary.exists());
        for previous in [
            None,
            Some(("", REG_SZ)),
            Some((directory(&binary)?, REG_SZ)),
        ] {
            change_value(HKEY_LOCAL_MACHINE, ENVIRONMENT, "Path", previous)?;
            update_path(&binary, true)?;
            update_path(&binary, false)?;
            assert_eq!(
                read_value(HKEY_LOCAL_MACHINE, ENVIRONMENT, "Path")?,
                previous.map(|(s, kind)| (s.to_owned(), kind))
            );
        }
        assert!(!path_record(&binary).exists());
        status(unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, ptr::null_mut()) })?;
        status(unsafe { RegOverridePredefKey(HKEY_LOCAL_MACHINE, ptr::null_mut()) })?;
        Ok(())
    }
    #[test]
    fn removing_a_path_entry_preserves_other_entries_and_empty_segments() {
        let dir = r"C:\User\ClipWipe";
        assert_eq!(
            without_path_entry(r"test;;C:\USER\CLIPWIPE\;%OLD%", dir).as_deref(),
            Some("test;;%OLD%")
        );
        assert!(without_path_entry(r"C:\User\ClipWipe-extra", dir).is_none());
    }
}
