# ClipWipe

ClipWipe 是 Windows 和 Linux 的剪贴板清理工具。每次复制后默认等待 30 秒清空，也可设置等待时间或将内容替换为 32 个随机十六进制字符。监听采用系统事件，无需读取剪贴板原内容。

## 安装与自动替换

Windows 解压后双击 `clipwipe.exe`，按系统提示授权，即可完成安装。再次双击下载的新程序会自动替换已有安装。也可以在解压目录运行：

```powershell
.\clipwipe.exe install
```

Linux 在图形桌面的终端进入解压目录运行，程序会请求 sudo 授权；文件管理器直接执行时使用 polkit 授权，需要系统提供 `pkexec` 和认证代理。

```sh
./clipwipe install
```

无参数运行与 `install` 相同。Linux 也支持 `sudo ./clipwipe install`。

安装会完成以下操作：

1. 安装或替换系统程序，供所有用户在终端使用。
2. 启用所有用户登录桌面后的自动启动。
3. 立即清空当前桌面剪贴板并开始后台监听；之后每次复制 30 秒后清空。

Windows 安装到 `%ProgramFiles%\ClipWipe` 并更新系统 `PATH`。装完后从开始菜单重新打开终端。Linux 安装到 `/usr/local/bin/clipwipe`。

Windows 的即时监听使用当前桌面 shell 的用户身份；桌面本身以管理员身份运行时也可使用。程序不会修改系统服务或 UAC 设置。只有当前桌面监听确认就绪后才报告安装完成。

更新会立即替换当前桌面的监听。其他已登录桌面继续现有监听，下次登录使用新版；被其占用的旧程序由安装记录跟踪，在后续维护时清理。

系统安装、自启设置和当前桌面的激活分别检查。没有图形会话、桌面不支持剪贴板协议或清空失败时会明确报错；系统安装和已保存的登录自启设置仍可能保留。修复桌面环境后重新安装或启用即可。

## 调整或关闭自动启动

以下命令管理所有用户的登录自启，会请求系统授权：

```sh
clipwipe autostart enable --timeout 60 --mode random
```

当前桌面立即采用新参数，其他桌面下次登录采用新参数。启用命令不会额外立即清空一次。

```sh
clipwipe autostart disable
```

关闭所有用户登录自启，并立即停止所有安装实例。

## 卸载

Windows 和 Linux 均可运行，程序会请求系统授权：

```sh
clipwipe uninstall
```

卸载会关闭全用户自启，停止包括更新前旧版本在内的全部安装实例，再清理程序、安装记录和程序添加的系统 PATH 项。无需先到任务管理器结束进程。与本安装无关的同名程序和文件会保留。

## 手动命令

| 命令 | 用途 |
| --- | --- |
| `clipwipe --help` | 显示版本和当前系统的命令示例 |
| `clipwipe --version` | 显示版本 |
| `clipwipe clear` | 立即清空一次当前剪贴板 |
| `clipwipe clear --mode random` | 立即写入随机文本 |
| `clipwipe watch` | 前台监听，默认每次复制 30 秒后清空；按 Ctrl+C 退出 |
| `clipwipe watch --timeout 60 --mode random` | 前台监听，每次复制 60 秒后写入随机文本 |

`--timeout` 使用正整数秒。手动监听启动时如果已有内容，会从启动时开始计时。手动命令参数仅对本次运行生效。安装及无参数重装使用默认 30 秒、清空模式。

## 桌面与自启范围

- Windows 使用各交互式用户会话的剪贴板，系统级登录自启通过 HKLM Run 注册。
- Linux 支持带 XFixes 的 X11，以及提供 `ext-data-control` 或 `wlr-data-control` 的原生 Wayland 桌面。系统级 XDG 自启文件位于 `/etc/xdg/autostart/clipwipe.desktop`；系统需在其 XDG 配置目录中包含 `/etc/xdg`。
- 清理适用于文本、图片和文件列表。范围是当前复制粘贴使用的剪贴板，历史记录、云同步副本和 Linux 鼠标选区仍由各自应用或系统管理。
- Linux 即时随机覆盖会由后台进程提供粘贴内容，下一次复制后退出。
- 安装、启停和卸载只管理本程序的系统自启项，不扫描、加载或迁移其他用户的个人配置。系统自启中的外部同名项目仍会报错，避免误删。

## 发布包与构建

| 系统 | 发布包 |
| --- | --- |
| Windows x64 | `ClipWipe-0.1.5-windows-x64.zip` |
| Linux x64（glibc 2.34 或以上） | `ClipWipe-0.1.5-linux-x64.tar.gz` |

发布包位于 `dist/`，包含程序、说明和更新记录。Windows ZIP 内部目录为 `ClipWipe-0.1.5-win-x64`。Linux 包保留执行权限；单独复制二进制时可运行 `chmod +x clipwipe`。`SHA256SUMS.txt` 提供程序和压缩包的 SHA-256。

```powershell
Get-FileHash -Algorithm SHA256 .\ClipWipe-0.1.5-windows-x64.zip
```

```sh
sha256sum ClipWipe-0.1.5-linux-x64.tar.gz
```

安装 Rust 和目标系统的链接工具链，运行 `cargo build --release --locked`。本机构建位于 `target/release/`，测试使用 `cargo test --locked`。

版本记录见 [UPDATE.md](UPDATE.md)。
