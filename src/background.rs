use crate::{Result, WatchOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Clone, Copy)]
pub(crate) enum WatchStart {
    Foreground,
    Background,
    Managed(u128),
}

impl WatchStart {
    pub(crate) fn ready(self) -> Result<()> {
        if let Self::Managed(generation) = self {
            crate::install::check_generation(generation)?;
        }
        if matches!(self, Self::Background | Self::Managed(_)) {
            reply("READY")?;
        }
        Ok(())
    }

    pub(crate) fn already_running(self, message: &str) -> Result<()> {
        match self {
            Self::Foreground => Err(message.into()),
            Self::Background | Self::Managed(_) => Ok(reply("ALREADY")?),
        }
    }
}

fn reply(message: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "{message}")?;
    output.flush()
}

pub(crate) fn watch(options: WatchOptions) -> Result<()> {
    let start = match std::env::var("CLIPWIPE_GENERATION") {
        Ok(value) => {
            let generation = u128::from_str_radix(&value, 16)?;
            crate::install::check_generation(generation)?;
            WatchStart::Managed(generation)
        }
        Err(std::env::VarError::NotPresent) => WatchStart::Background,
        Err(error) => return Err(error.into()),
    };
    run_watch(options, start)
}

pub(crate) fn managed_watch(options: WatchOptions, generation: u128) -> Result<()> {
    crate::install::check_generation(generation)?;
    run_watch(options, WatchStart::Managed(generation))
}

fn run_watch(options: WatchOptions, start: WatchStart) -> Result<()> {
    let result = crate::clipboard::watch(options, start);
    if let Err(error) = &result {
        let _ = reply(&format!("ERROR {error}"));
    }
    result
}

pub(crate) enum StartStatus {
    Started,
    AlreadyRunning,
}

pub(crate) fn start(
    path: &Path,
    options: WatchOptions,
    generation: Option<u128>,
) -> Result<StartStatus> {
    let mut command = Command::new(path);
    command
        .arg("__background-watch")
        .arg("--timeout")
        .arg(options.timeout.as_secs().to_string())
        .args(["--mode", options.mode.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(generation) = generation {
        command.env("CLIPWIPE_GENERATION", format!("{generation:032x}"));
    } else {
        command.env_remove("CLIPWIPE_GENERATION");
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe; this is a freshly forked child.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }

    let mut child = command.spawn()?;
    let pipe = child.stdout.take().expect("stdout configured as piped");
    let (sender, receiver) = mpsc::channel();
    let result = (|| -> Result<StartStatus> {
        std::thread::Builder::new().spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(pipe).read_line(&mut line).map(|_| line);
            let _ = sender.send(read);
        })?;
        let line = receiver
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "未在时限内收到后台监听的启动结果")??;
        match line.trim_end() {
            "READY" => Ok(StartStatus::Started),
            "ALREADY" => {
                child.wait()?;
                Ok(StartStatus::AlreadyRunning)
            }
            response => Err(response
                .strip_prefix("ERROR ")
                .filter(|message| !message.is_empty())
                .unwrap_or("后台进程未确认监听就绪")
                .to_owned()
                .into()),
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}
