<p align="center">
  <img src="launcher/Assets/WsmLogo.svg" width="160" height="160" alt="">
</p>

<h1 align="center">WSM</h1>

<p align="center"><strong>适用于 macOS 的 Windows 子系统</strong></p>

[![Windows x64 回归测试](https://github.com/teamCreating/wsm/actions/workflows/windows-ci.yml/badge.svg?branch=main)](https://github.com/teamCreating/wsm/actions/workflows/windows-ci.yml)

WSM（Windows Subsystem for macOS）是一个实验性的用户态兼容层，让 Apple Silicon 版 macOS 程序在 Windows x64 上运行，无需虚拟机或 WSL。WSM 用 Rust 实现 Darwin 内核接口，通过 [Dynarmic](vendor/dynarmic) 将 AArch64 指令翻译为 x86-64 指令，图形桌面使用 [reims-vgpu](docs/reims-vgpu.md)。

[使用启动器](#使用-winui-启动器) · [运行命令行程序](#运行命令行程序) · [启动独立桌面](#启动独立桌面) · [已知限制](#已知限制) · [故障排查](docs/troubleshooting.md)

![WSM 在 Windows x64 上运行的 macOS 桌面，访达窗口与展开的苹果菜单](docs/images/finder-apple-menu.webp)

## 功能与兼容性

以下功能已在 macOS 27.3（26C62，`j313ap`）上验证。

- **命令行**　通过 macOS 自带的 `dyld` 和 `libSystem` 运行 `echo`、`pwd` 和 `ls`。
- **系统服务**　通过 `launchd` 启动服务，验证了跨进程通信、网络配置查询和本地账户认证。
- **图形桌面**　在[独立图形会话](docs/08-launcher.md#6-首次设置决定能否日用)中用原版设置助理创建账户，进入桌面，操作访达和菜单，注销后重新登录。

> [!IMPORTANT]
> WSM 仍处于实验阶段，尚未验证日常使用的稳定性和各类应用的兼容性。请勿将重要文件只保存在客户机中。

## 系统要求

| 项目 | 要求与实测环境 |
| --- | --- |
| Windows | 核心运行时面向 Windows x64。WinUI 3 启动器面向 Windows 11 x64。 |
| 图形 | 图形桌面需要支持 Vulkan 和 D3D12 的显卡与驱动。命令行可独立运行。 |
| 内存 | [桌面登录实测](docs/phase5-login-services.md#宿主机内存为什么紧张)使用 16 GiB 内存，完整服务集下曾出现内存紧张。尚未确定最低配置。 |
| 固件 | 运行 macOS 程序需要官方 Apple Silicon macOS IPSW 或已准备的运行目录。仓库不包含也不分发 Apple 专有文件。 |
| 存储 | 实例数据放在可写的本地 NTFS 卷上。26C62 的 IPSW 和运行目录[合计约 60 GiB](docs/08-launcher.md#21-本次核对了什么)，还需为临时文件和用户数据预留空间。 |

## 快速开始

### 使用 WinUI 启动器

![WSM 启动器首页，可创建实例、导入实例和管理 macOS 固件](docs/images/wsm-launcher.png)

1. 打开 `target\launcher\Wsm.Launcher.exe`，保留同目录下的依赖文件。首次从源码构建请按[启动器构建指南](launcher/README.md#使用-visual-studio-构建)操作。
2. 在“固件库”中选择“添加固件”，在线下载系统、导入本地 IPSW 或关联已有的 `runtime-out`。
3. 等待固件就绪，右键单击该固件，选择“从该固件新建实例”。确认名称和目录，创建后点击“启动”。
4. 按 macOS 设置助理的提示创建本地账户。提交后可能需要等待数分钟，请勿重复提交。

**关联运行目录只复用系统文件。** 要保留已有 WinUI 实例的账户和文件，请[导入原实例目录](launcher/README.md#导入已有实例)。新建实例会使用独立的空数据卷。

### 从源码运行示例

准备 Git、Rustup、Visual Studio C++ 桌面开发工具、Windows SDK 和 CMake 3.18 或更高版本。核心工作区在 CI 中使用 Rust 1.90.0（MSVC x64）。在仓库根目录打开 x64 Developer PowerShell，运行无需固件的示例。

```powershell
git submodule update --init --recursive
cargo run --locked --release
```

首条命令会检出仓库固定的 Dynarmic 子模块及其依赖。看到 `Hello from WSM arm64!` 表示解释器、基线 JIT 和 Dynarmic 对示例的执行结果一致。

## 运行命令行程序

按[固件准备指南](docs/firmware.md)生成并校验 `runtime-out`，然后在仓库根目录运行以下命令。

```powershell
cargo run --locked --release -- run --runtime .\runtime-out /bin/echo "Hello from macOS"
cargo run --locked --release -- run --runtime .\runtime-out --cwd /System/Library /bin/pwd -P
cargo run --locked --release -- run --runtime .\runtime-out /bin/ls /bin
```

三条命令应依次输出 `Hello from macOS`、`/System/Library` 和客户机 `/bin` 下的文件列表。

## 启动独立桌面

已有 `runtime-out` 时，按[图形后端指南](docs/reims-vgpu.md#构建与复测)构建图形组件，再运行 [`.\target\start.bat`](target/start.bat)。脚本直接启动 `--desktop`，日志写入 `target\wsm.log`。详见[独立桌面设置](docs/reims-vgpu.md#启动独立桌面)。

## 数据存放位置

| 入口 | 默认可写数据目录 |
| --- | --- |
| WinUI 新实例 | `%LOCALAPPDATA%\WSM\Instances\<id>\Data` |
| `start.bat` 或 `--desktop` | `%LOCALAPPDATA%\WSM\DesktopData` |
| 普通 `wsm run` | `<运行目录>\Data` |

## 已知限制

- [待验证的场景](docs/08-launcher.md#7-日常使用的交付标准)包括 WinUI 新实例的完整首次设置、冷启动后登录和文件读回，以及多实例同时运行时的资源占用和隔离。
- 将鼠标移入客户机画面即可操作 macOS，移出画面或按 Ctrl+Alt 可将输入交还 Windows。“实例详情”中的“输入”默认启用“独占键盘”，Windows 键对应 Command 键。
- 按 F11 切换全屏。客户机的“显示”菜单可切换“适应窗口”和“原始像素”。启动分辨率和 HiDPI 由“实例详情”中的“显示”设置。
- 正常关机请使用 macOS 苹果菜单中的“关机”。客户机窗口的“实例”菜单提供“结束”和“重置”（硬重启），**两者都会丢失未保存的更改**。
- 已有运行目录仍需同时保留 `rootfs` 和 `cache` 中的两份共享缓存。旧账户、缓存或 Safari 问题见[升级与故障排查](docs/troubleshooting.md)。

## 开发与测试

在仓库根目录运行 `cargo test --locked --workspace --release --all-targets` 执行常规回归测试。依赖本地固件或交互式桌面的测试需[单独启用](docs/testing.md)。

- [启动器操作与构建](launcher/README.md) · [固件准备与校验](docs/firmware.md) · [测试与持续集成](docs/testing.md#持续集成)
- [开发路线图](docs/07-roadmap.md) · [总体设计](docs/02-design.md) · [架构取舍](docs/05-tradeoffs.md) · [源码调研](docs/01-research.md)
- [AArch64 转译器](docs/03-translator.md) · [Darwin 兼容层](docs/04-darwin.md) · [系统服务](docs/phase5-services.md) · [图形后端](docs/reims-vgpu.md)

## 致谢与许可证

感谢 [iDroid](https://github.com/tiann/iDroid) 提供用户态内核的架构思路与 macOS ABI 实测记录。WSM 独立实现兼容层和测试，详见[参考范围](docs/06-idroid.md)。

WSM 主体采用 [MIT License](LICENSE)。Dynarmic 采用 [0BSD](https://github.com/yushu789/dynarmic/blob/f73198472ce627e58ede463caaacba3558f4741c/LICENSE.txt)。可选图形组件 reims-vgpu 和 metal2vulkan 选用 LGPL-3.0-or-later，分发 DLL 和客户机插件前请阅读[图形后端许可说明](docs/reims-vgpu.md#许可与再分发)。
