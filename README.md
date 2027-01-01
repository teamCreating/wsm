# WSM · 适用于 Windows 的 macOS 子系统

WSM 研究如何在 Windows x64 上执行 Apple Silicon 版 macOS 用户程序。项目借鉴 iDroid 的用户态架构，独立实现 AArch64 执行器和 Darwin 内核接口。运行无需虚拟机或 WSL。无图形模式独立运行，Phase 5 的窗口呈现使用 [reims-vgpu](docs/reims-vgpu.md)。**当前自带测试指令片段无需固件，但 WSM 正式运行 macOS 用户空间必须由用户在本地提供官方 Apple Silicon macOS IPSW 固件**（用于提取 `/usr/lib/dyld`、`dyld_shared_cache`、`launchd`、`WindowServer` 与系统框架），仓库本身不分发任何 Apple 专有文件。

![WSM 运行在一台 x64 的 Windows PC 上。](docs/images/lock-screen.png)

**Phase 0 至 Phase 5 已通过阶段验收。** WSM 内置解释器、基线 JIT 和 **`x86sim/dynarmic`**（`0BSD`），支持 16 KiB 客体虚拟内存、ARM64 Commpage v3、24 MHz QPC 时钟、`GuestVfs` 与 Mach-O / `dyld_shared_cache` 装载。每个 Darwin 工作进程可通过会话服务传递 Mach 端口权和共享内存。真实 `/usr/lib/dyld` 与 `libSystem.B.dylib` 已能运行官方 macOS arm64e 的 `/bin/echo`、`/bin/pwd` 和 `/bin/ls`，并通过 `launchd`、`WindowServer` 与 `reims-vgpu` 完成图形登录、Aqua 桌面菜单交互及注销返回。

## 在 Windows x64 运行

使用图形界面时，打开 [WinUI 3 启动器](launcher/README.md)。首次运行可下载系统、导入本地 IPSW，或关联已准备好的 `runtime-out`。创建完成后可以先编辑名称和显示设置，再单击“启动”。每个实例在独立窗口运行，使用自己的可写数据卷。

本机使用 Rust 1.90.0 和 MSVC x64 工具链验证。在仓库根目录执行以下命令。

```powershell
git submodule update --init --recursive
cargo run --release
cargo test --workspace --release --all-targets
cargo run --release --example loop
```

Git 从 [WSM 维护的 Dynarmic 分支](https://github.com/yushu789/dynarmic/tree/wsm/compat) 拉取子模块指定的提交及其构建依赖。随后三条 Cargo 命令依次运行[三后端对照示例](src/main.rs)、工作区常规测试和倒计时循环。依赖本地 Apple 固件的测试需单独启用。

**已有 `runtime-out` 的用户请同时保留 `rootfs/` 中的原始 dyld 共享缓存和 `cache/` 中的预处理副本。** Windows x64 装载器从原始 V3/V5 链读取认证信息，核对预处理副本后按进程生成签名。原始缓存缺失或版本不符时，需要从同一份 IPSW 恢复。详见 [arm64e 装载与认证](docs/03-translator.md#arm64e-装载与认证)。

### GitHub Actions 验证

[Windows regression tests](.github/workflows/windows-ci.yml) 在推送到 `main` 或提交面向 `main` 的 PR 时递归拉取子模块，并用 Rust 1.90.0 和 MSVC x64 运行全工作区的 release 测试。

[Local firmware acceptance](.github/workflows/firmware.yml) 可从 `main` 手动运行，依次检查真实固件 CLI、`launchd` 与 XPC、Aqua 菜单和注销。请按[交互式 Windows runner 配置指南](docs/firmware-runner.md)限制组织组的工作流权限，再用 [PowerShell 脚本](scripts/firmware-runner.ps1)检查环境、安装和启动一次性 runner。固件和图形 DLL 由专用执行机提供。

## Phase 5 系统服务与图形登录验收

### 首次启动与设置向导

准备好 `runtime-out/` 和图形后端后，双击 [target/start.bat](target/start.bat) 会编译工作区的 Release 版本，再直接启动 `--desktop`。脚本不运行图形测试。默认可写目录为 `%LOCALAPPDATA%\WSM\DesktopData`，启动日志写入 `target\wsm.log`。

虚拟显示器默认使用 1920×1080、1 倍缩放（关闭 HiDPI）。在 26C62 的独立数据目录中实测，苹果原版语言选择页可以完整显示前进箭头和底部文字。此设置只作用于客户机，不改变 Windows 的显示缩放。

**首次设置已完成登录会话交接。** 从欢迎页选择简体中文后，`SetupAssistantSpringboard` 以状态 0 退出，`launchd` 在 `gui/248` 会话中启动原版 `Setup Assistant`。此过程不再弹出 Setup User 密码页或触发自动关机。

**当前阻塞在磁盘安全策略检查。** 设置助理提示“检测到手动重新格式化的磁盘”，要求进入 macOS 恢复环境重新设置安全策略。验证停在此处，未执行抹盘或恢复，尚未进入个人账户创建页。下文的图形登录验收使用已有账户。

WSM 只为本次桌面会话提供一块 512 MiB 的稀疏内存盘和一个虚拟 APFS 卷。卷的目录和文件由宿主临时目录承载，挂载点由客户机请求决定。当前实现不支持将该卷作为完整的 APFS 磁盘镜像导出或跨会话保存。

[AppKit 按钮延迟测试](docs/appkit-probe.md)使用 GitHub Actions 构建的原生 arm64 程序，在 WSM 桌面上测量 100 次鼠标按下到按钮文字切换的时间，报告 P50、P95 和 P99。

**系统服务、网络配置、目录认证、`launchctl print` 与图形登录已全部通过固件验收。** 在 macOS 27.3（26C62，j313ap）上，`launchd` 注册了 383 个系统作业和 686 个 Mach 端点。`cfprefsd` 按需启动后，第二个 `defaults` 客户端成功读回随机值，测试也核对了磁盘上的 plist。详见[服务与网络实测](docs/phase5-services.md)。

先按下方 Phase 1 步骤准备固件。已有运行目录可[单独补齐静态信任缓存](docs/phase5-services.md#固件与静态信任缓存)。下面第二条命令串行运行 5 个固件测试，每次引导使用独立的临时可写卷，默认从 `runtime-out/` 读取系统文件。

```powershell
cargo test --locked --release --test phase5_surface --test phase5_iokit
cargo test --locked --release --no-fail-fast --test phase5_launchctl --test phase5_services -- --ignored --nocapture --test-threads=1
```

未设置 `WSM_REIMS_DLL` 时，可用 `cargo run --locked --release -- run --runtime .\runtime-out --phase5 --trace-exec /sbin/launchd` 启动完整服务集。该命令使用现有 `Data/` 及其中的服务设置。省略 `--phase5` 时沿用 Phase 4 核心服务配置。完成[图形后端构建步骤](docs/reims-vgpu.md)并设置 `WSM_REIMS_DLL` 后，Phase 5 默认使用[三级服务管理](docs/phase5-login-services.md)。可用 `WSM_GRAPHICS_SERVICES=minimal` 对照旧精简集，或用 `full` 检查完整清单。

[WindowServer 图形测试](tests/phase5_graphics.rs)已在 26C62 隔离会话中确认真实 `WindowServer` 通过 `reims-vgpu` 和 DXGI 呈现 1920×1080 登录画面与 Aqua 桌面：Windows 前台的 `WSM — macOS` 窗口可见壁纸、时钟、测试账户和密码框，使用键鼠完成登录后可正常进入 `gui/501` 桌面并显示 `` 苹果菜单、Finder 菜单栏（`Finder File Edit View Go Window Help`）与 Dock，点击苹果菜单和 Finder 菜单均可展开下拉菜单并按 `Esc` 关闭，触发注销后 `gui/501` 会话正常退出并返回登录界面。参见[图形实测](docs/reims-vgpu.md#真实固件验证)。

## Phase 4 核心服务启动与 XPC 验收

在 Windows x64 上可先运行无需固件的测试，检查事件、线程、文件、进程派生和会话回收。

```powershell
cargo test --locked --release --test phase4_events --test phase4_threads --test phase4_files --test phase4_spawn --test phase4_session --test phase4_notifications --test phase4_mktimer
```

按下方 Phase 1 步骤准备 `runtime-out/`，再运行[固件集成测试](tests/phase4_firmware.rs)。如果预处理结果位于其他目录，先将 `WSM_RUNTIME_DIR` 设为该目录。启动会写入 `Data/`，请避免多个会话同时使用同一目录。

```powershell
cargo test --locked --release --test phase4_firmware -- --ignored --nocapture
```

测试让真实的 `/sbin/launchd` 以客体 PID 1 运行，并按 PID 核对 `xpcproxy` 到 `notifyd`、`configd` 和 `opendirectoryd` 的映像切换。随后独立的 `/usr/bin/notifyutil` 通过 XPC 引导端口查找通知服务，向 `notifyd` 写入并读回 `org.wsm.phase4` 的状态值 `4198461`，发布并接收一次通知。测试在往返后再等待 25 秒，检查 PID 1 与三个原始服务进程仍存活，最后回收整个会话。

要单独观察启动过程，可运行以下命令，用 Ctrl+C 结束。另开一次 `wsm run` 会创建新会话，无法查询已有会话的服务。

```powershell
cargo run --locked --release -- run --runtime .\runtime-out --trace-exec /sbin/launchd
Get-Content .\runtime-out\Data\private\var\log\com.apple.xpc.launchd\launchd.log -Tail 30
```

每个客体进程占用一个 Windows 工作进程。为限制内存占用，Phase 4 默认配置只向 PID 1 展示上述三个系统作业，并让通常按需启动的 `notifyd` 在加载时运行。预处理目录中的原始 plist 保持不变。Phase 4 验收覆盖[核心服务启动与查询](docs/04-darwin.md#8-核心服务启动与查询)。完整系统服务集、网络配置、目录认证、`launchctl print` 和图形登录已列入 [Phase 5 集成测试范围](docs/07-roadmap.md#phase-5-集成测试范围)。

## Phase 3 跨任务 Mach IPC 验收

在 Windows x64 上运行以下测试，无需固件。Cargo 会同时构建 `wsm-sessiond.exe`。

```powershell
cargo test --locked --release --test phase3_ipc --test phase3_abi --test macho_loader_and_mig
```

- [双进程测试](tests/phase3_ipc.rs) 让两个工作进程通过 ARM64 客体陷阱传递发送权、一次性回复权、16 MiB OOL 快照和同一源区间的共享内存端口。连续三轮强杀阻塞中的接收方，逐轮检查唯一的死亡通知、端口与队列回收、映射释放和守护进程句柄数。
- [ABI 测试](tests/phase3_abi.rs) 按 iDroid 固定版本记录的 macOS 结果独立复现端口集 18 条、信号量 45 条观测，覆盖直接调用、独立会话服务和合成 Mach-O 的客体 SVC 路径。
- [MIG 测试](tests/macho_loader_and_mig.rs) 覆盖内核端口分派、时钟、任务与主机信息、信号量和虚拟内存映射。

`wsm run` 自动托管会话并启动独立工作进程。多任务调用方可用 [Session::start 和 Session::configure](src/session.rs) 将多个工作进程接到同一守护进程。当前支持同步内核 MIG、匿名 `vm_map` 和同任务 `mach_vm_remap`，跨任务共享可通过 `mach_make_memory_entry_64` 和 `mach_vm_map` 完成。详见[会话与端口生命周期](docs/04-darwin.md#4-phase-3-会话与端口生命周期)。

## Phase 2：运行真实 macOS arm64e 命令行程序

使用 `wsm-fwprep` 从本地官方 IPSW 预处理得到 `runtime-out/` 后，可通过 `wsm run` 启动真实 `/usr/lib/dyld` 与 `libSystem.B.dylib`：

```powershell
cargo run --release -- run --runtime .\runtime-out /bin/echo "hello from real macOS arm64e on x86sim/dynarmic!"
cargo run --release -- run --runtime .\runtime-out --cwd /System/Library /bin/pwd -P
cargo run --release -- run --runtime .\runtime-out /bin/ls /bin
```

### Phase 2 发布验收

在 Windows x64 上运行常规测试，再用本机 [固件集成测试](tests/phase2_firmware.rs) 检查提交版的真实装载链路。该测试默认跳过。若预处理结果位于其他目录，先设置环境变量 `WSM_RUNTIME_DIR`。

```powershell
cargo test --locked --workspace --release --all-targets
cargo test --locked --release --test phase2_firmware -- --ignored
```

第二条命令会启动三个独立的 `wsm run` 进程，逐个检查退出码、`echo hello` 和 `pwd -P` 的精确输出，以及 `ls /bin` 与 `rootfs/bin` 的非隐藏文件名。每个进程最多运行 30 秒。已验证 macOS 27.3（26C62，j313ap）。静态入口使用[合成 Mach-O](tests/loader_semantics.rs) 验证。

## Phase 1：官方固件拉取与离线预处理（`wsm-fwprep`）

仓库内置纯 Rust 离线固件预处理工具链 `crates/wsm-fwprep` 与官方 Apple CDN 拉取脚本 `scripts/fetch-ipsw.ps1`（全程无需外部二进制依赖、无需 Windows 管理员或开发者模式）：

```powershell
# 1. 拉取官方 Apple Silicon macOS IPSW 固件并自动核验 SHA-256 / SHA-1
powershell -ExecutionPolicy Bypass -File .\scripts\fetch-ipsw.ps1 -Device MacBookAir10,1 -OutDir .\firmware

# 2. 用实际下载的文件名替换示例，提取系统文件、共享缓存、设备注册表和静态信任缓存，初始化 Data/
$ipsw = '.\firmware\UniversalMac_27.3_26C62_Restore.ipsw'
cargo run --locked -p wsm-fwprep --release -- install --ipsw $ipsw --board j313ap --out .\runtime-out

# 3. 按 manifest.json 核对缓存、文件索引、设备注册表和 Data/ 初始化状态
cargo run --locked -p wsm-fwprep --release -- verify --dir .\runtime-out
```

旧版运行目录可直接运行 `cargo run --locked -p wsm-fwprep --release -- trust-cache --ipsw $ipsw --dir .\runtime-out`，然后重复第 3 步。命令从同版本、同构建号、同板型的 IPSW 提取 `StaticTrustCache.bin`，把 SHA-256 写入 `manifest.json`，保留现有 `rootfs/`、`cache/` 和 `Data/`。

### 修复旧运行目录中 Safari 的 Dock 问号

部分固件将 Safari 放在单独的 `Cryptex1,AppOS` 镜像中。新版 `install` 会自动提取该镜像。已有运行目录若缺少 Safari，请先退出 WSM 桌面，再用准备该目录时的同一份 IPSW 补齐应用和框架路径。此操作保留 `Data/`、Dock 偏好和 dyld 缓存。

```powershell
cargo run --locked -p wsm-fwprep --release -- app-cryptex --ipsw $ipsw --dir runtime-out
cargo run --locked -p wsm-fwprep --release -- verify --dir runtime-out
cargo test --locked --release --test phase2_firmware -- safari_bundle --ignored
```

### Safari 能启动但页面空白

Safari 和 WebKit 分别位于 App 和 System Cryptex。WSM 需要这两个卷对应的信任缓存来核对程序签名和权限。新版 `install` 和 `app-cryptex` 会从同一份 IPSW 提取这些缓存。

如果旧目录中已有 Safari，但 `runtime-out/manifest.json` 缺少 `cryptex_trust_cache_sha256`，先关闭 WSM，再用原固件补齐信任缓存。此操作保留账户、浏览记录和应用数据。

```powershell
cargo run --locked -p wsm-fwprep --release -- trust-cache --ipsw $ipsw --dir runtime-out
cargo run --locked -p wsm-fwprep --release -- verify --dir runtime-out
cargo test --locked --release --lib firmware_cryptex_helpers -- --ignored
```

## 设计资料

- [开发路线图与阶段规划（Phase 0 – Phase 6）](docs/07-roadmap.md)定义从固件准备管线、Mach-O 装载、跨任务 Mach IPC 到桌面合成的里程碑与验收标准。
- [iDroid 的参考范围与工作分配](docs/06-idroid.md)列出可沿用的调研结论、ABI 观测和未来的并行任务。
- [架构取舍与本机数据](docs/05-tradeoffs.md)说明已作出的决定、候选方案和改选条件。
- [源码调研](docs/01-research.md)与[总体设计](docs/02-design.md)说明项目范围和桌面验收标准。
- [AArch64 转译器](docs/03-translator.md)与[Darwin 兼容层](docs/04-darwin.md)分别记录执行器设计和当前支持的调用。

## 许可证

WSM 主体采用 [MIT License](LICENSE)。

感谢 [iDroid](https://github.com/tiann/iDroid) 提供用户态内核的架构思路和 macOS ABI 实测记录。WSM 独立实现了兼容层和测试，详见[参考范围](docs/06-idroid.md)。

第三方组件保留各自的许可证。[Dynarmic](https://github.com/yushu789/dynarmic/blob/47c2f4228f5ca99f4dafbcce0382b00275149ae5/LICENSE.txt) 采用 0BSD。可选图形后端中的 reims-vgpu 和 metal2vulkan 选用 LGPL-3.0-or-later，分发 DLL 和客体插件时请参阅[图形后端许可说明](docs/reims-vgpu.md#许可与再分发)。
