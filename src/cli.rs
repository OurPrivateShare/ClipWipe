use crate::{Mode, WatchOptions};
use std::time::Duration;

#[cfg(windows)]
const PLATFORM_TITLE: &str = "Windows 剪贴板清理工具\n\n";
#[cfg(target_os = "linux")]
const PLATFORM_TITLE: &str = "Linux 剪贴板清理工具\n\n";

#[cfg(windows)]
const INSTALL_EXAMPLE: &str = "\
  安装或替换，也可直接双击程序；按系统提示授权
    .\\clipwipe.exe install
";
#[cfg(target_os = "linux")]
const INSTALL_EXAMPLE: &str = "\
  安装或替换，在解压目录运行（需要系统授权）
    sudo ./clipwipe install
";

#[cfg(windows)]
const INSTALL_CHECK_EXAMPLE: &str = "\
  安装后验证，从开始菜单重新打开终端
    clipwipe --version
";
#[cfg(target_os = "linux")]
const INSTALL_CHECK_EXAMPLE: &str = "\
  安装后验证
    clipwipe --version
";

#[cfg(windows)]
const UNINSTALL_EXAMPLE: &str = "\
  卸载并立即停止所有安装实例
    clipwipe uninstall
";
#[cfg(target_os = "linux")]
const UNINSTALL_EXAMPLE: &str = "\
  卸载
    sudo /usr/local/bin/clipwipe uninstall
";

const HELP: &[&str] = &[
    PLATFORM_TITLE,
    "\
用法：clipwipe [命令]
不带命令自动安装或替换，并立即清空一次、开始后台监听。

  clear [--mode clear|random]                  立即处理一次
  watch [--timeout 秒] [--mode clear|random]    持续监听，按 Ctrl+C 退出
  install                                       安装、设置全用户自启并立即监听
  uninstall                                     关闭全用户自启、停止实例并卸载
  autostart enable [--timeout 秒] [--mode clear|random]
                                                设置全用户自启，当前桌面立即采用参数
  autostart disable                             关闭全用户自启并立即停止所有安装实例
  -h, --help                                    显示帮助
  -V, --version                                 显示版本

默认每次复制后等待 30 秒再清空。random 将剪贴板替换为 32 个随机十六进制字符。

常用命令（可直接复制）

",
    INSTALL_EXAMPLE,
    "\n",
    INSTALL_CHECK_EXAMPLE,
    "\n",
    "\
  设置全用户登录自启并立即启动当前桌面监听，使用默认 30 秒
    clipwipe autostart enable
  设置全用户登录自启，当前桌面立即改为 60 秒后随机覆盖
    clipwipe autostart enable --timeout 60 --mode random
  关闭全用户登录自启，并立即停止所有安装实例
    clipwipe autostart disable

  立即清空 / 随机覆盖
    clipwipe clear
    clipwipe clear --mode random
  前台监听，15 秒后清空
    clipwipe watch --timeout 15

",
    UNINSTALL_EXAMPLE,
];

const CLEAR_HELP: &str =
    "用法：clipwipe clear [--mode clear|random]\n立即清空剪贴板，或用随机文本覆盖。\n";
const WATCH_HELP: &str = "用法：clipwipe watch [--timeout 秒] [--mode clear|random]\n每次复制重新计时，默认 30 秒并清空。按 Ctrl+C 退出。\n";
const INSTALL_HELP: &[&str] = &[
    "\
用法：clipwipe install
将程序安装到系统并替换已有版本，设置所有用户登录自启。
立即清空当前桌面剪贴板并开始后台监听，之后每次复制 30 秒后清空。
未提权时自动请求系统授权。其他已登录桌面保留现有监听，下次登录使用新版。

",
    INSTALL_EXAMPLE,
    "\n",
    INSTALL_CHECK_EXAMPLE,
];
const UNINSTALL_HELP: &[&str] = &[
    "\
用法：clipwipe uninstall
关闭所有用户登录自启，立即停止所有安装实例，再卸载系统安装。
未提权时自动请求系统授权。

",
    UNINSTALL_EXAMPLE,
];
const AUTOSTART_HELP: &str = "\
管理所有用户的登录自启，需要系统授权。
enable 会替换当前桌面的安装实例，立即采用指定参数；其他桌面下次登录采用新参数。
disable 关闭所有用户登录自启，并立即停止所有安装实例。

  默认 30 秒后清空
    clipwipe autostart enable
  60 秒后随机覆盖
    clipwipe autostart enable --timeout 60 --mode random
  取消登录自启
    clipwipe autostart disable
";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Help(&'static [&'static str]),
    Version,
    Clear(Mode),
    Watch(WatchOptions),
    BackgroundWatch(WatchOptions),
    AutostartWatch,
    Activate(WatchOptions, bool),
    Install,
    Uninstall,
    Enable(WatchOptions),
    Disable,
    #[cfg(target_os = "linux")]
    HoldRandom,
}

pub(crate) fn parse(arguments: &[String]) -> Result<Command, String> {
    let args: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let command = match args.as_slice() {
        [] => Command::Install,
        ["-h" | "--help" | "help"] => Command::Help(HELP),
        ["-V" | "--version"] => Command::Version,
        ["clear", "-h" | "--help"] => Command::Help(&[CLEAR_HELP]),
        ["watch", "-h" | "--help"] => Command::Help(&[WATCH_HELP]),
        ["install", "-h" | "--help"] => Command::Help(INSTALL_HELP),
        ["uninstall", "-h" | "--help"] => Command::Help(UNINSTALL_HELP),
        ["autostart", "-h" | "--help"] | ["autostart", "enable" | "disable", "-h" | "--help"] => {
            Command::Help(&[AUTOSTART_HELP])
        }
        ["clear", options @ ..] => Command::Clear(parse_options(options, false)?.mode),
        ["watch", options @ ..] => Command::Watch(parse_options(options, true)?),
        ["__background-watch", options @ ..] => {
            Command::BackgroundWatch(parse_options(options, true)?)
        }
        ["__autostart-watch", options @ ..] => {
            parse_options(options, true)?;
            Command::AutostartWatch
        }
        ["__activate", options @ ..] => {
            let clear = options.contains(&"--clear-first");
            let filtered: Vec<_> = options
                .iter()
                .copied()
                .filter(|arg| *arg != "--clear-first")
                .collect();
            if options.len() - filtered.len() > 1 {
                return Err("--clear-first 重复".into());
            }
            Command::Activate(parse_options(&filtered, true)?, clear)
        }
        ["install"] => Command::Install,
        ["uninstall"] => Command::Uninstall,
        ["autostart", "enable", options @ ..] => Command::Enable(parse_options(options, true)?),
        ["autostart", "disable"] => Command::Disable,
        ["autostart"] => return Err("autostart 需要指定 enable 或 disable".into()),
        #[cfg(target_os = "linux")]
        ["__hold-random"] => Command::HoldRandom,
        ["install" | "uninstall" | "autostart", unexpected, ..] => {
            return Err(format!("无法识别参数 {unexpected:?}"));
        }
        [unexpected, ..] => return Err(format!("无法识别命令 {unexpected:?}")),
    };
    Ok(command)
}

fn parse_options(mut args: &[&str], allow_timeout: bool) -> Result<WatchOptions, String> {
    let mut options = WatchOptions::default();
    let mut mode_seen = false;
    let mut timeout_seen = false;
    while let Some((&flag, tail)) = args.split_first() {
        let (name, value, rest) = match flag.split_once('=') {
            Some((name, value)) => (name, value, tail),
            None => {
                let Some((&value, remaining)) = tail.split_first() else {
                    return Err(format!("参数 {flag:?} 缺少值或无法识别"));
                };
                (flag, value, remaining)
            }
        };
        match name {
            "--mode" if !mode_seen => {
                options.mode = match value {
                    "clear" => Mode::Clear,
                    "random" => Mode::Random,
                    _ => return Err("--mode 必须是 clear 或 random".into()),
                };
                mode_seen = true;
            }
            "--timeout" if allow_timeout && !timeout_seen => {
                let seconds = value
                    .parse::<u64>()
                    .ok()
                    .filter(|seconds| *seconds > 0)
                    .ok_or("--timeout 必须是正整数秒")?;
                options.timeout = Duration::from_secs(seconds);
                timeout_seen = true;
            }
            _ => return Err(format!("参数 {name:?} 无法识别或重复")),
        }
        args = rest;
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Command, String> {
        parse(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn no_arguments_install_and_explicit_help_stays_read_only() {
        assert_eq!(parse_args(&[]), Ok(Command::Install));
        let Command::Help(sections) = parse_args(&["--help"]).unwrap() else {
            panic!("expected the main help");
        };
        let help = sections.concat();
        for example in ["clipwipe autostart enable", "clipwipe autostart disable"] {
            assert!(help.lines().any(|line| line.trim() == example));
        }
        assert_eq!(parse_args(&["--version"]), Ok(Command::Version));
        assert_eq!(
            parse_args(&["watch"]),
            Ok(Command::Watch(WatchOptions::default()))
        );
    }

    #[test]
    fn help_shows_only_current_platform_commands() {
        #[cfg(windows)]
        let (install, uninstall, other_platform) = (
            r".\clipwipe.exe install",
            "clipwipe uninstall",
            ["Linux", "sudo "],
        );
        #[cfg(target_os = "linux")]
        let (install, uninstall, other_platform) = (
            "sudo ./clipwipe install",
            "sudo /usr/local/bin/clipwipe uninstall",
            ["Windows", ".exe"],
        );

        for (args, expected) in [
            (&["--help"][..], &[install, uninstall][..]),
            (&["install", "--help"], &[install]),
            (&["uninstall", "--help"], &[uninstall]),
        ] {
            let Command::Help(sections) = parse_args(args).unwrap() else {
                panic!("expected help for {args:?}");
            };
            let help = sections.concat();
            for example in expected {
                assert!(help.lines().any(|line| line.trim() == *example), "{args:?}");
            }
            for marker in other_platform {
                assert!(!help.contains(marker), "{args:?} contains {marker:?}");
            }
        }
    }

    #[test]
    fn parses_clear_and_autostart_options() {
        assert_eq!(
            parse_args(&["clear", "--mode=random"]),
            Ok(Command::Clear(Mode::Random))
        );
        assert_eq!(
            parse_args(&["autostart", "enable", "--timeout", "60", "--mode", "random"]),
            Ok(Command::Enable(WatchOptions {
                timeout: Duration::from_secs(60),
                mode: Mode::Random
            }))
        );
    }

    #[test]
    fn rejects_invalid_and_misplaced_options() {
        for args in [
            &["watch", "--timeout", "0"][..],
            &["watch", "--timeout", "-1"],
            &["watch", "--timeout", "18446744073709551616"],
            &["watch", "--timeout"],
            &["watch", "--mode=random", "--mode=clear"],
            &["clear", "--timeout", "30"],
            &["autostart", "disable", "--mode", "clear"],
        ] {
            assert!(parse_args(args).is_err(), "unexpected success for {args:?}");
        }
    }
}
