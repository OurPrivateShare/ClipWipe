use super::*;
use std::process::Child;
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    Security::{
        GetLengthSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
        TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenElevation,
        TokenIntegrityLevel, TokenUser,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        RemoteDesktop::ProcessIdToSessionId,
        Threading::{GetCurrentProcess, GetProcessId, OpenProcessToken, TerminateProcess},
    },
};

const FIXTURE_NAME: &str = "clipwipe-activation-fixture.exe";
const PARENT_TEST: &str = "install::platform::activation_tests::parent_fixture";
const CHILD_TEST: &str = "install::platform::activation_tests::identity_child";
const GRANDCHILD_TEST: &str = "install::platform::activation_tests::identity_grandchild";
const PARENT_PATH_MARKER: &str = "CLIPWIPE_PARENT_PATH_MUST_NOT_LEAK";

#[derive(Debug)]
struct Identity {
    pid: u32,
    parent: u32,
    sid: String,
    session: u32,
    elevated: u32,
    integrity: u32,
}

impl Identity {
    fn current() -> Result<Self> {
        let mut raw = ptr::null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let user_data = token_information(token.as_raw_handle(), TokenUser)?;
        let user = unsafe { ptr::read_unaligned(user_data.as_ptr().cast::<TOKEN_USER>()) };
        if unsafe { IsValidSid(user.User.Sid) } == 0 {
            return Err("fixture token has an invalid user SID".into());
        }
        let sid_length = unsafe { GetLengthSid(user.User.Sid) } as usize;
        let sid = unsafe { std::slice::from_raw_parts(user.User.Sid.cast::<u8>(), sid_length) }
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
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
        let label_data = token_information(token.as_raw_handle(), TokenIntegrityLevel)?;
        let label =
            unsafe { ptr::read_unaligned(label_data.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()) };
        let count = unsafe { GetSidSubAuthorityCount(label.Label.Sid) };
        if count.is_null() || unsafe { *count } == 0 {
            return Err("fixture token has an invalid integrity SID".into());
        }
        let integrity = unsafe { GetSidSubAuthority(label.Label.Sid, u32::from(*count - 1)) };
        if integrity.is_null() {
            return Err("fixture token is missing its integrity level".into());
        }
        let pid = std::process::id();
        let mut session = 0;
        if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self {
            pid,
            parent: parent_process(pid)?,
            sid,
            session,
            elevated: elevation.TokenIsElevated,
            integrity: unsafe { *integrity },
        })
    }

    fn write(&self, path: &Path) -> Result<()> {
        fs::write(
            path,
            format!(
                "{}\n{}\n{}\n{}\n{}\n{}\n",
                self.pid, self.parent, self.sid, self.session, self.elevated, self.integrity
            ),
        )?;
        Ok(())
    }

    fn read(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)?;
        let fields: Vec<_> = text.lines().collect();
        let [pid, parent, sid, session, elevated, integrity] = fields.as_slice() else {
            return Err("incomplete fixture identity".into());
        };
        Ok(Self {
            pid: pid.parse()?,
            parent: parent.parse()?,
            sid: (*sid).to_owned(),
            session: session.parse()?,
            elevated: elevated.parse()?,
            integrity: integrity.parse()?,
        })
    }

    fn assert_same_credentials(&self, other: &Self) {
        assert_eq!(
            self.sid, other.sid,
            "selected parent's user was not inherited"
        );
        assert_eq!(
            self.session, other.session,
            "selected parent's session changed"
        );
        assert_eq!(
            self.elevated, other.elevated,
            "selected parent's elevation changed"
        );
        assert_eq!(
            self.integrity, other.integrity,
            "selected parent's integrity changed"
        );
    }
}

fn token_information(
    token: HANDLE,
    kind: windows_sys::Win32::Security::TOKEN_INFORMATION_CLASS,
) -> Result<Vec<u8>> {
    let mut size = 0;
    unsafe { GetTokenInformation(token, kind, ptr::null_mut(), 0, &mut size) };
    if size == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut data = vec![0; size as usize];
    if unsafe { GetTokenInformation(token, kind, data.as_mut_ptr().cast(), size, &mut size) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(data)
}

fn parent_process(pid: u32) -> Result<u32> {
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
    while found != 0 {
        if entry.th32ProcessID == pid {
            return Ok(entry.th32ParentProcessID);
        }
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    Err("fixture process is missing from the native snapshot".into())
}

fn fixture_root() -> Result<PathBuf> {
    let executable = env::current_exe()?;
    assert_eq!(
        executable.file_name(),
        Some(std::ffi::OsStr::new(FIXTURE_NAME)),
        "fixture must run from its own disposable copy"
    );
    Ok(executable
        .parent()
        .ok_or("fixture has no directory")?
        .to_owned())
}

fn fixture_command(path: &Path, test: &str) -> Command {
    let mut command = Command::new(path);
    command
        .args([
            "--ignored",
            "--exact",
            test,
            "--nocapture",
            "--test-threads=1",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn verify_child_environment(root: &Path) -> Result<()> {
    if fs::canonicalize(env::current_dir()?)? != fs::canonicalize(root)? {
        return Err("activation child did not use the installed executable directory".into());
    }
    for name in ["USERPROFILE", "TEMP"] {
        if !env::var_os(name).is_some_and(|value| !value.is_empty()) {
            return Err(format!("activation child is missing {name}").into());
        }
    }
    let path = env::var("PATH")?;
    if path.is_empty() || path.contains(PARENT_PATH_MARKER) {
        return Err("activation child inherited the selected parent's temporary PATH".into());
    }
    Ok(())
}

fn wait_child(child: &mut Child, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(format!("fixture child exited with {status}").into());
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("fixture child timed out".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "only launched from the disposable parent-attribute fixture"]
fn parent_fixture() -> Result<()> {
    let root = fixture_root()?;
    assert_eq!(env::var("PATH").as_deref(), Ok(PARENT_PATH_MARKER));
    Identity::current()?.write(&root.join("parent.identity"))?;
    fs::write(root.join("parent.ready"), b"ready")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !root.join("stop-parent").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
#[ignore = "only launched by the native parent-attribute fixture"]
fn identity_child() -> Result<()> {
    let root = fixture_root()?;
    assert!(root.join("parent.ready").is_file());
    let result = (|| -> Result<()> {
        verify_child_environment(&root)?;
        Identity::current()?.write(&root.join("child.identity"))?;
        let mut child = fixture_command(&env::current_exe()?, GRANDCHILD_TEST).spawn()?;
        wait_child(&mut child, Duration::from_secs(10))
    })();
    if let Err(error) = &result {
        let _ = fs::write(root.join("child.error"), error.to_string());
    }
    result
}

#[test]
#[ignore = "only launched by the native identity child"]
fn identity_grandchild() -> Result<()> {
    let root = fixture_root()?;
    assert!(root.join("child.identity").is_file());
    let result = (|| -> Result<()> {
        verify_child_environment(&root)?;
        Identity::current()?.write(&root.join("grandchild.identity"))
    })();
    if let Err(error) = &result {
        let _ = fs::write(root.join("grandchild.error"), error.to_string());
    }
    result
}

#[test]
fn native_parent_attribute_preserves_identity_for_child_and_grandchild() -> Result<()> {
    let root = temporary_path(&env::temp_dir())?;
    fs::create_dir(&root)?;
    let executable = root.join(FIXTURE_NAME);
    fs::copy(env::current_exe()?, &executable)?;
    let mut parent = fixture_command(&executable, PARENT_TEST)
        .env("PATH", PARENT_PATH_MARKER)
        .spawn()?;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !root.join("parent.ready").is_file() {
            if let Some(status) = parent.try_wait()? {
                return Err(format!("selected parent exited before readiness: {status}").into());
            }
            if Instant::now() >= deadline {
                return Err("selected parent did not become ready".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let selected = Identity::read(&root.join("parent.identity"))?;
        assert_eq!(selected.pid, parent.id());
        assert_ne!(selected.pid, std::process::id());
        let handle = open_activation_parent(selected.pid)?;
        let desktop = current_desktop_name()?;
        let arguments = [
            "--ignored",
            "--exact",
            CHILD_TEST,
            "--nocapture",
            "--test-threads=1",
        ]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
        let launched = launch_with_parent(&executable, &arguments, &handle, &desktop)?;
        let pid = unsafe { GetProcessId(launched.as_raw_handle()) };
        assert_ne!(pid, 0);
        if unsafe { WaitForSingleObject(launched.as_raw_handle(), 15000) } != WAIT_OBJECT_0 {
            unsafe {
                TerminateProcess(launched.as_raw_handle(), 1);
                WaitForSingleObject(launched.as_raw_handle(), 5000);
            }
            return Err("parent-attributed child timed out".into());
        }
        let mut exit_code = 0;
        if unsafe { GetExitCodeProcess(launched.as_raw_handle(), &mut exit_code) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        if exit_code != 0 {
            return Err(format!(
                "native parent-attributed child failed ({exit_code}): {} {}",
                fs::read_to_string(root.join("child.error")).unwrap_or_default(),
                fs::read_to_string(root.join("grandchild.error")).unwrap_or_default(),
            )
            .into());
        }
        let child = Identity::read(&root.join("child.identity"))?;
        let grandchild = Identity::read(&root.join("grandchild.identity"))?;
        assert_eq!(child.pid, pid);
        assert_eq!(
            child.parent, selected.pid,
            "native parent was the creator instead of the selected process"
        );
        assert_eq!(grandchild.parent, child.pid);
        selected.assert_same_credentials(&child);
        selected.assert_same_credentials(&grandchild);
        Ok(())
    })();
    let _ = fs::write(root.join("stop-parent"), b"stop");
    if parent.try_wait()?.is_none() {
        let _ = parent.kill();
    }
    let _ = parent.wait();
    let resolved = fs::canonicalize(&root)?;
    let temporary = fs::canonicalize(env::temp_dir())?;
    assert_eq!(
        resolved.parent(),
        Some(temporary.as_path()),
        "unexpected fixture cleanup directory"
    );
    assert!(
        resolved
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".clipwipe-"))
    );
    fs::remove_dir_all(&resolved)?;
    result
}
