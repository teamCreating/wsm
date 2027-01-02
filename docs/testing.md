# WSM 测试指南

在 Windows x64 上按[源码示例](../README.md#从源码运行示例)准备工具链和子模块。以下 PowerShell 命令均从仓库根目录执行。各阶段的范围与验收记录见[开发路线图](07-roadmap.md)。

| 要检查的功能 | 入口 | 额外依赖 |
| --- | --- | --- |
| 解释器、JIT、Dynarmic 和工作区回归 | [常规测试](#常规测试) | 无 |
| Mach-O、dyld 和命令行程序 | [固件命令行测试](#固件命令行测试) | 运行目录 |
| Mach 端口、共享内存与 ABI | [跨任务通信](#跨任务通信) | 无 |
| 核心服务与通知 | [启动与 XPC](#启动与-xpc) | 引导测试需运行目录 |
| 系统作业、目录认证、图形登录和首次设置 | [系统服务与桌面](#系统服务与桌面) | 按用例准备固件、图形后端和交互式桌面 |

## 常规测试

```powershell
cargo run --locked --release
cargo test --locked --workspace --release --all-targets
cargo run --locked --release --example loop
```

[内置示例](../src/main.rs)对同一段 AArch64 机器码分别运行解释器、基线 JIT 和 Dynarmic，比较寄存器、内核和内存状态。[倒计时示例](../examples/loop.rs)对比解释器与 JIT 在不同循环次数和缓存状态下的耗时。工作区测试默认跳过标有 `#[ignore]` 的用例。

运行 macOS 程序时使用 Dynarmic。WSM 提供 16 KiB 客体页、[ARM64 Commpage v3](../src/commpage.rs) 和由 Windows QPC 换算的 24 MHz 时间基准。[装载器](../src/loader.rs)通过 [`GuestVfs`](../src/vfs.rs) 读取 Mach-O 和 dyld 共享缓存。指令、线程和认证回归命令见 [arm64e 装载与认证](03-translator.md#arm64e-装载与认证)。

## 固件命令行测试

先[安装并校验固件](firmware.md)。测试默认读取 `.\runtime-out`。其他位置可在当前 PowerShell 中设置 `$env:WSM_RUNTIME_DIR`。手动运行 `wsm run` 时用 `--runtime` 传入同一个目录。

```powershell
cargo test --locked --release --test phase2_firmware -- --ignored --test-threads=1
```

[Phase 2 固件测试](../tests/phase2_firmware.rs)包含两个用例，每次启动 `wsm run` 的超时为 30 秒。

- `official_arm64e_cli` 分别启动三个进程，检查退出码、`echo hello` 和 `pwd -P` 的精确输出，并将 `ls /bin` 的结果与 `rootfs/bin` 的非隐藏文件名比较。
- `safari_bundle_and_frameworks_resolve_through_cryptex_links` 使用 `ls -1L` 检查 Safari、图标和框架路径，需要固件包含 App Cryptex。只验证三个命令行程序时，可在 `--test phase2_firmware` 后加过滤词 `official_arm64e_cli`。

静态入口由[合成 Mach-O 测试](../tests/loader_semantics.rs)覆盖。

## 跨任务通信

Phase 3 的以下测试无需固件。Cargo 会同时构建 `wsm-sessiond.exe`。

```powershell
cargo test --locked --release --test phase3_ipc --test phase3_abi --test macho_loader_and_mig
```

- [双进程测试](../tests/phase3_ipc.rs)通过客体陷阱传递发送权、一次性回复权、16 MiB 带外快照和同一源区间的共享内存端口。连续三轮强制结束阻塞中的接收方，检查唯一的死亡通知、端口与队列回收、映射释放和守护进程句柄数。
- [ABI 测试](../tests/phase3_abi.rs)按 iDroid 固定版本的 macOS 观测结果，复测端口集 18 项和信号量 45 项，覆盖直接调用、独立会话服务和合成 Mach-O 的客体 SVC 路径。
- [MIG 测试](../tests/macho_loader_and_mig.rs)覆盖内核端口分派、时钟、任务与主机信息、信号量和虚拟内存映射。

普通 `wsm run` 自动托管会话。多进程测试使用 [`Session::start` 和 `Session::configure`](../src/session.rs) 将工作进程接入同一守护进程。同步内核 MIG、匿名 `vm_map`、同任务 `mach_vm_remap` 及跨任务 `mach_make_memory_entry_64` 和 `mach_vm_map` 的语义见[会话与端口生命周期](04-darwin.md#4-phase-3-会话与端口生命周期)。

## 启动与 XPC

先运行无需固件的 Phase 4 测试，覆盖事件、线程、文件、进程派生和会话回收。

```powershell
cargo test --locked --release --test phase4_events --test phase4_threads --test phase4_files --test phase4_spawn --test phase4_session --test phase4_notifications --test phase4_mktimer
```

[引导测试](../tests/phase4_firmware.rs)需要运行目录，默认会写入其中的 `Data/`。可用 `WSM_DATA_DIR` 指定独立的可写目录。请勿让多个会话共用同一可写卷。

```powershell
cargo test --locked --release --test phase4_firmware -- --ignored --nocapture
```

测试让 `/sbin/launchd` 作为客体 PID 1 运行，按 PID 核对 `xpcproxy` 切换到 `notifyd`、`configd` 和 `opendirectoryd`。同一会话中的 `notifyutil` 通过 XPC 查找通知服务，写入并读回 `org.wsm.phase4` 的值 `4198461`，再发布并接收一次通知。测试等待 25 秒，确认 PID 1 与三个原始服务进程仍存活，最后回收整个会话。

### 手动观察引导

在未设置 `WSM_REIMS_DLL` 的 PowerShell 中，每次选择一条命令运行，用 Ctrl+C 结束。以下示例使用默认运行目录和可写卷。每次 `wsm run` 都创建新会话，不能用第二次调用查询第一次启动的服务。

```powershell
# 核心服务
cargo run --locked --release -- run --runtime .\runtime-out --trace-exec /sbin/launchd

# 完整系统服务，需更多内存和分页空间
cargo run --locked --release -- run --runtime .\runtime-out --system-services --trace-exec /sbin/launchd
```

默认[核心配置](04-darwin.md#8-核心服务启动与查询)只向 PID 1 展示上述三个系统作业，并让 `notifyd` 在加载时启动。每个客体进程占用一个 Windows 工作进程。`--system-services` 在无图形模式下保留完整作业清单。两种方式都会沿用已有数据卷中的服务设置。

若未覆盖 `WSM_DATA_DIR`，可在另一个 PowerShell 窗口中读取日志。

```powershell
Get-Content .\runtime-out\Data\private\var\log\com.apple.xpc.launchd\launchd.log -Tail 30
```

## 系统服务与桌面

Phase 5 的图形缓冲区和 IOKit 常规测试无需固件，默认跳过需要图形窗口的用例。

```powershell
cargo test --locked --release --test phase5_surface --test phase5_iokit
```

按目标分别复测，避免在交互式图形测试期间并行启动其他固件测试。

- [系统服务与网络](phase5-services.md#运行服务测试)使用独立的临时数据卷，串行检查 `launchctl print`、服务清单、按需启动、网络配置、已有账户认证和新密码写入。
- [图形登录与注销](reims-vgpu.md#键鼠登录与注销)使用 [WindowServer 测试](../tests/phase5_graphics.rs)和预置账户，检查登录、Aqua 桌面、苹果菜单和访达菜单的展开与关闭，以及注销后返回登录界面。
- [首次设置回归](08-launcher.md#62-首次设置回归)需要空数据卷，分别验证独立桌面和 WinUI 新实例。预置账户的登录测试会跳过设置助理。
- [启动器回归](../launcher/README.md#回归测试)覆盖资源、固件库、实例管理和客户机窗口。[AppKit 按钮延迟测试](appkit-probe.md)使用原生 arm64 程序，测量 100 次按下鼠标到按钮文字切换的延迟，报告 P50、P95 和 P99。

## 持续集成

[Windows regression tests](../.github/workflows/windows-ci.yml) 在向 `main` 推送、向 `main` 提交 PR 或手动触发时运行。工作流递归检出子模块，用 Rust 1.90.0 和 MSVC x64 运行工作区 Release 测试，同时检查 WinUI 资源和固件 runner 安装脚本。

[Local firmware acceptance](../.github/workflows/firmware.yml) 仅允许在主仓库的 `main` 分支手动运行。专用 Windows 执行机提供固件和图形组件，工作流依次检查命令行、`launchd` 与 XPC、Aqua 登录、菜单和注销。请按[交互式 runner 配置指南](firmware-runner.md)限制工作流权限，再用[配置脚本](../scripts/firmware-runner.ps1)检查环境、安装和启动一次性 runner。完整服务清单和首次设置需按上文单独验证。
