use super::*;

const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";
const FIXTURE_ENV: &str = "CLIPWIPE_SYSTEM_SCOPE_TEST";

#[test]
fn system_setup_does_not_access_personal_startup_or_offline_profiles() -> Result<()> {
    if env::var_os(FIXTURE_ENV).is_none() {
        let root = temporary_path(&env::temp_dir())?;
        fs::create_dir(&root)?;
        let result = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "install::platform::system_tests::system_setup_does_not_access_personal_startup_or_offline_profiles",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(FIXTURE_ENV, &root)
            .env("CLIPWIPE_HIVE_TEST", &root)
            .output()?;
        fs::remove_dir_all(root)?;
        assert!(
            result.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return Ok(());
    }

    let root = absolute_env(FIXTURE_ENV)?;
    let binary = root.join(r"ClipWipe\clipwipe.exe");
    assert_ne!(super::binary()?, binary);
    let open_hive = |path: &Path| -> Result<OpenKey> {
        let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut key = ptr::null_mut();
        status(unsafe {
            RegLoadAppKeyW(
                name.as_ptr(),
                &mut key,
                KEY_ALL_ACCESS,
                REG_PROCESS_APPKEY,
                0,
            )
        })?;
        Ok(OpenKey(key))
    };
    let machine = open_hive(&root.join("machine.dat"))?;
    let user = open_hive(&root.join("user.dat"))?;
    let users = open_hive(&root.join("users.dat"))?;
    status(unsafe { RegOverridePredefKey(HKEY_LOCAL_MACHINE, machine.0) })?;
    status(unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, user.0) })?;
    status(unsafe { RegOverridePredefKey(HKEY_USERS, users.0) })?;
    struct RestoreHives;
    impl Drop for RestoreHives {
        fn drop(&mut self) {
            unsafe {
                RegOverridePredefKey(HKEY_USERS, ptr::null_mut());
                RegOverridePredefKey(HKEY_CURRENT_USER, ptr::null_mut());
                RegOverridePredefKey(HKEY_LOCAL_MACHINE, ptr::null_mut());
            }
        }
    }
    let _restore = RestoreHives;

    let mut bad_bytes = vec![0; 8192];
    bad_bytes[..4].copy_from_slice(b"BAD!");
    let bad_profile = root.join("bad-profile");
    let valid_profile = root.join("valid-profile");
    fs::create_dir(&bad_profile)?;
    fs::create_dir(&valid_profile)?;
    let bad_hive = bad_profile.join("NTUSER.DAT");
    let valid_hive_path = valid_profile.join("NTUSER.DAT");
    fs::write(&bad_hive, &bad_bytes)?;
    let personal_command = format!(
        "\"{}\" --timeout 77 --mode random",
        helper(&binary).display()
    );
    let other_command = r"C:\OtherApplication\other.exe --keep";
    let valid_hive = open_hive(&valid_hive_path)?;
    change_value(
        valid_hive.0,
        RUN,
        "ClipWipe",
        Some((&personal_command, REG_SZ)),
    )?;
    change_value(
        valid_hive.0,
        RUN,
        "OtherApplication",
        Some((other_command, REG_SZ)),
    )?;
    status(unsafe { RegFlushKey(valid_hive.0) })?;
    drop(valid_hive);
    let valid_bytes = fs::read(&valid_hive_path)?;
    for (sid, profile) in [
        (
            "S-1-5-21-314159265-271828182-161803398-4294960001",
            &bad_profile,
        ),
        (
            "S-1-5-21-314159265-271828182-161803398-4294960002",
            &valid_profile,
        ),
    ] {
        change_value(
            HKEY_LOCAL_MACHINE,
            &format!("{PROFILE_LIST}\\{sid}"),
            "ProfileImagePath",
            Some((profile.to_str().ok_or("test path is not Unicode")?, REG_SZ)),
        )?;
    }
    change_value(
        HKEY_CURRENT_USER,
        RUN,
        "OtherApplication",
        Some((other_command, REG_SZ)),
    )?;

    // A desktop launch failure must preserve the completed system installation
    // and identify the failed phase; retrying the same install remains safe.
    let failure = operate_at(
        &binary,
        Action::Install,
        std::process::id(),
        |_, _, _, _| Err(io::Error::from_raw_os_error(1058).into()),
    )
    .expect_err("the simulated activation must fail");
    let failure = failure.to_string();
    assert!(failure.contains("程序文件和系统登录自启已保存"));
    assert!(failure.contains("当前桌面未完全生效"));
    assert!(failure.contains("1058"));
    assert!(binary.is_file());
    assert!(read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?.is_some());
    assert!(enabled_state(&binary)?.enabled);
    assert_eq!(fs::read(&bad_hive)?, bad_bytes);
    assert_eq!(fs::read(&valid_hive_path)?, valid_bytes);

    for (action, current_user_value, enabled) in [
        (Action::Install, "personal application --keep", true),
        (
            Action::Enable(WatchOptions {
                timeout: Duration::from_secs(45),
                mode: crate::Mode::Random,
            }),
            personal_command.as_str(),
            true,
        ),
        (Action::Disable, "another personal application", false),
        (Action::Uninstall, personal_command.as_str(), false),
    ] {
        change_value(
            HKEY_CURRENT_USER,
            RUN,
            "ClipWipe",
            Some((current_user_value, REG_SZ)),
        )?;
        operate_at(&binary, action, std::process::id(), |_, _, _, _| Ok(()))?;
        assert_eq!(
            read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?.is_some(),
            enabled
        );
        assert_eq!(
            read_value(HKEY_CURRENT_USER, RUN, "ClipWipe")?,
            Some((current_user_value.into(), REG_SZ))
        );
        assert_eq!(
            read_value(HKEY_CURRENT_USER, RUN, "OtherApplication")?,
            Some((other_command.into(), REG_SZ))
        );
        assert_eq!(fs::read(&bad_hive)?, bad_bytes);
        assert_eq!(fs::read(&valid_hive_path)?, valid_bytes);
    }
    assert!(!binary.exists());
    assert!(read_value(HKEY_LOCAL_MACHINE, RUN, "ClipWipe")?.is_none());
    Ok(())
}
