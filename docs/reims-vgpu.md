# Windows 图形后端测试

WSM 的 [GPU 桥接库](../crates/wsm-vgpu/bridge/lib.rs) 使用 [reims-vgpu 85d71eb](https://github.com/steelbrain/reims-vgpu/tree/85d71eb0220e3e71d7670c792057a36fe324b54c) 的 `reims-vgpu-vulkan` 和该版本指定的 [metal2vulkan 1d75f20](https://github.com/steelbrain/metal2vulkan/tree/1d75f200c12d139ebdf0ed71e0e1db5debbe4f61)。[窗口宿主](../crates/wsm-display/src/lib.rs) 用 Win32 和 D3D12/DXGI 呈现，并在独立线程中处理键鼠消息。两个上游仓库均采用 GPL-2.0-or-later 或 LGPL-3.0-or-later 许可。

## 许可与再分发

WSM 自编的桥接源码采用 [MIT License](../LICENSE)。构建 `wsm_reims.dll` 时，对静态链接的 [reims-vgpu](https://github.com/steelbrain/reims-vgpu/blob/85d71eb0220e3e71d7670c792057a36fe324b54c/LICENSE) 和 [metal2vulkan](https://github.com/steelbrain/metal2vulkan/blob/1d75f200c12d139ebdf0ed71e0e1db5debbe4f61/LICENSE) 选用 LGPL-3.0-or-later。从 reims-vgpu 提取的客体插件 `reims-graphics.bundle` 同样适用该许可。

[构建脚本](../scripts/build-vgpu.ps1) 在 DLL 同级的 `licenses/` 中放置 WSM 和这两个上游项目的许可声明及 GPLv3、LGPLv3 正文。再分发图形组件时，请一并提供这些文件、其他所含依赖的必要声明，以及与二进制对应的完整源码和构建材料，包括本地修改、桥接源码、锁文件和构建脚本。用户应能修改库、重新链接 DLL 并用 `WSM_REIMS_DLL` 指向兼容的替代版本，也应能为调试这些修改进行逆向工程。

## 构建与复测

在 Windows x64 上准备 Git、Rustup、MSVC 的 C++ 桌面开发工具、Windows SDK、CMake、Ninja 和支持 Vulkan 的显卡驱动。仓库根目录的常规构建无需下载图形后端源码。桥接库使用自己的 Cargo 工作区和锁文件，可与 WSM 使用不同的编译器版本。在 PowerShell 中运行下列命令。

```powershell
rustup toolchain install 1.98.1-x86_64-pc-windows-msvc --profile minimal
$env:WSM_REIMS_DLL = & .\scripts\build-vgpu.ps1
cargo test --locked --release -p wsm-vgpu -p wsm-display -- --include-ignored --nocapture
```

[构建脚本](../scripts/build-vgpu.ps1) 将固定提交浅检出到 `target/reims-vgpu` 和 `target/metal2vulkan`，把前者的两项 Git 依赖改为指向后者的路径依赖，校验清单的 Git 对象哈希，再构建 `target/wsm-vgpu/release/wsm_reims.dll`。首次运行需要联网。脚本只在构建期间使用单独的 `target/vgpu-cargo` 缓存。重用现有构建可执行下列命令。

```powershell
$env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
```

只将 `WSM_REIMS_DLL` 设置为受信任的宿主 DLL 绝对路径。加载器检查版本化入口 `wsm_reims_bgra_v1`，进程运行期间保留库引用。未指定路径时 `Reims::from_env` 返回 `None`。指定路径后，加载失败和 GPU 提交失败均作为错误返回。

## 启动独立桌面

先[准备运行目录](firmware.md)并按上节构建图形后端。在仓库根目录运行 [`.\target\start.bat`](../target/start.bat)。脚本检查 `manifest.json` 和图形 DLL，只编译 Release 版 `wsm` 二进制及其依赖，然后以 `--desktop` 启动 `/sbin/launchd`。它不运行图形测试。保留控制台窗口，启动日志写入 `target\wsm.log`。

若要直接启动同一桌面，先设置上节的 `WSM_REIMS_DLL`，然后执行以下命令。

```powershell
cargo run --locked --release -- run --runtime .\runtime-out --desktop
```

| 选项 | 独立桌面的默认行为 |
| --- | --- |
| `WSM_RUNTIME_DIR` | 脚本默认使用仓库的 `runtime-out`。直接运行命令时用 `--runtime` 指定。 |
| `WSM_DATA_DIR` | 默认使用 `%LOCALAPPDATA%\WSM\DesktopData`。可指定运行目录之外的独立可写目录，账户和文件保留在这里。 |
| `WSM_REIMS_DLL` | 脚本默认使用 `target\wsm-vgpu\release\wsm_reims.dll`。直接调用 `--desktop` 时需显式设置。 |
| `WSM_DISPLAY_MODE` | [默认模式](../src/ipc/display.rs)为 `1920x1080@1`，即 1920×1080、1 倍缩放。只影响客户机。WinUI 新实例默认在启动时跟随窗口并自动选择倍率。 |
| `WSM_GRAPHICS_SERVICES` | 默认使用[三级服务管理](phase5-login-services.md)。可用 `minimal` 对照旧精简集，或用 `full` 检查完整清单。 |

首次启动空数据卷时由 macOS 设置助理创建账户，详见[首次设置记录](08-launcher.md#6-首次设置决定能否日用)。持久数据卷以外，每个桌面会话还提供一块 [512 MiB 稀疏内存盘](../src/ipc/disk.rs)和一个临时虚拟 APFS 卷。[临时挂载](../src/vfs/mount.rs)使用宿主临时目录，挂载点由客体请求决定，结束会话后不会保留，也无法导出完整的 APFS 磁盘镜像。

## 客体 Metal 插件

构建脚本校验上游 `RgfxGate` 镜像的 SHA-256 为 `d0eeddc789d2235d3b5aa2771acf7678ec3a12a1b7e1b746a556226905795339`，随后提取内嵌的通用 Mach-O、Info.plist、协议版本标记和签名资源，存放在 DLL 同级的 `GPUBundles/reims-graphics.bundle`。整个过程不加载内核扩展，不修改固件。

`--desktop` 启动时由[会话服务](../src/session.rs)为工作进程设置 `WSM_SYSTEM_SERVICES=1`。配置 `WSM_REIMS_DLL` 绝对路径后，客体通过只读路径 `/Library/GPUBundles/reims-graphics.bundle` 访问插件。[RGFX 用户客户端](../src/runtime/mach/iokit/rgfx.rs)管理上下文、共享区、命令队列和完成通知。GPU 写入期间保留 IOSurface 写锁，退役时释放。

## 真实固件验证

26C62 的[隔离会话测试](../tests/phase5_graphics.rs)中，`WindowServer` 通过 reims-vgpu 和 DXGI 呈现了 1920×1080 的登录画面。键鼠登录后进入 `gui/501`，可见 Dock 和访达菜单栏（`Finder File Edit View Go Window Help`）。苹果菜单和访达菜单都能展开并按 Esc 关闭，注销后返回登录界面。

使用本地 26C62 固件、可交互的 Windows 桌面和上文构建的 DLL。探测程序在临时可写卷上建立本地测试账户和安装完成标记，按[三级服务策略](phase5-login-services.md)向 PID 1 提供作业清单，使用客体 launchctl 启动 WindowServer。固件按原始策略启动 logind，由它请求独立的 loginwindow 控制台实例。图形启动会提前拉起 lsd、coreservicesd、cfprefsd 和 trustd。作业注册和按需启动由[系统服务测试](phase5-services.md)另行核对。

```powershell
cargo test --locked --release --test phase5_iokit -- --include-ignored --nocapture --test-threads=1
cargo test --locked --release --test phase5_graphics -- --ignored --nocapture

# 可选。在窗口客户区移动鼠标，同时检查持续内容及客体光标位移
$env:WSM_OBSERVE_SECONDS = '600'
$env:WSM_REQUIRE_STABLE_CONTENT = '1'
$env:WSM_REQUIRE_CURSOR_MOVEMENT = '1'
try {
    cargo test --locked --release --test phase5_graphics -- --ignored --nocapture
} finally {
    Remove-Item Env:WSM_OBSERVE_SECONDS, Env:WSM_REQUIRE_STABLE_CONTENT, Env:WSM_REQUIRE_CURSOR_MOVEMENT
}
```

实测日志包含 `IOAccelerator` 匹配、`reims-vgpu opened RGFX context=1`、RGFX 命令与队列完成、`SwapEnd token=1`、`Vulkan BGRA8 1920x1080 upload and readback completed` 和 `reims-vgpu -> DXGI Present frame=1`。测试比对提交者 PID 与 WindowServer 的可执行文件路径，并检查 launchd、WindowServer 和 loginwindow 是否存活。

图形测试默认在首帧后观察 600 秒。首次启动时，LaunchServices 需要建库，登录画面可能几分钟后才出现。请在 Windows 前台查看 `WSM — macOS`，确认壁纸、时钟、账户和密码框实际可见。测试结束后窗口自动关闭。

默认启用 `WSM_REQUIRE_STABLE_CONTENT=1`。在观察结束时，至少连续三帧需有超出单个 256×256 光标范围的颜色变化，且持续至少五秒。会话服务忽略 alpha、行尾填充和独立光标层，用累计计数检测轮询间隔内的中断。`WSM_REQUIRE_STABLE_CONTENT=0` 可单独跑首帧检查，默认观察十秒。此时加 `WSM_REQUIRE_CONTENT=1` 只要求出现一次非纯色帧，光标也可能满足条件。`WSM_REQUIRE_CURSOR_MOVEMENT=1` 要求同一个 WindowServer 进程提供的可见独立光标层在尺寸不变时，沿至少一条轴移动 32 像素。

如需核对像素，可将 `WSM_CAPTURE_FRAMES_DIR` 设为独立目录，图形测试会自动创建。会话服务将成功呈现的首帧、非纯色帧和超出光标范围的帧各自的第 1、8、64 张保存为无损 WebP，排除独立光标。截图可能包含客体屏幕上的个人信息，诊断结束后清除此变量。

### 60 秒启动验收

图形启动默认选择 `tiered`。设置 `WSM_GRAPHICS_SERVICES=full` 可复测完整的 LaunchDaemons 和 LaunchAgents 列表。PID 1 读取作业配置时，WSM 仅为部分显示、登录和 LaunchServices 核心依赖设置 `RunAtLoad`，让它们并行初始化。

WSM 为已核实本地目录记录的服务账户补齐主目录、缓存和临时目录。26C62 的安装协调服务需要 `/var/db/installcoordinationd`，缺失时会在解析主目录时退出。目录归属依据已安装的账户名、UID 和固定路径确定。

完整图形配置为[反复异常退出的作业](../src/runtime/boot.rs)设置 `ThrottleInterval` 下限。原有 14 个后台作业为 30 秒，新增 8 个系统作业和 9 个代理为 60 秒，保留固件指定的更长间隔。首次启动条件、KeepAlive、服务端点和固件文件保持原样。该间隔在整次图形会话中有效，服务退出后的恢复可能延后。WindowServer 和 loginwindow 都同步读取偏好，因此当固件未指定间隔时，为 `cfprefsd` 设置 3 秒间隔以便更快恢复。可以运行以下检查，逐项核对本地固件作业和默认壁纸。

```powershell
cargo test --locked --release --lib -- --ignored graphical_registry_keeps_every_firmware_job_and_endpoint tiered_firmware decoded_stock_still_is_local_to_security_agent --test-threads=1 --nocapture
```

当 `xpcproxy` 通过 `exec` 切换到目标程序时，WSM 会重建客体页表映射并逐条核对已翻译的指令及其执行权限。发生变化的页会使关联代码块失效。若指令记录不完整或无法保留页表地址，WSM 会创建新的 JIT。

图形会话在进程间共享一块 768 MiB 的非可执行内存，缓存可重定位的翻译结果。各进程重新核对指令与执行权限，在私有 JIT 中重建分支和回调。空闲服务可以释放大块私有翻译缓存。退出时只将实际用过的客体代码位置和浮点控制位保存到 `%LOCALAPPDATA%\WSM\graphics-v1.pcs`。下次启动从当前固件映射并行预编译，不从磁盘加载宿主机器码。首次没有位置缓存时按需编译。设置 `WSM_DISABLE_BLOCK_CACHE=1` 可关闭共享翻译、预编译及配套工作进程调度优化。

launchd 预创建等待任务的宿主进程，登录后继续复用这条启动路径。启动早期优先调度登录依赖。会话运行 90 秒后，工作线程在下次系统调用时切换到桌面调度策略，执行新映像后重新判定。WindowServer、Finder、Dock、系统应用及其部分同步依赖的模拟线程优先级高于普通线程。同一次启动只共享只读 System 和 usr/lib 目录中查无此文件的结果，Data 卷仍按当前内容解析。

Mach 消息、端口销毁和信号量操作唤醒对应端口的等待者。调度器按本轮解析到的对象复用监听登记，每次都重新检查队列和定时器。仅有 GPU 完成队列需要轮询时，空闲重试间隔逐步延长至最多 16 毫秒。Mach 输入可提前唤醒等待，文件和表面锁重试仍以 1 毫秒为上限。

图形会话中，WindowServer、Finder、Dock、launchd、lsd、launchservicesd 和 runningboardd 的专用会话线程也提高一级调度优先级。后台模拟线程使用较低的 Windows 内存优先级。工作线程归还后，如果其他线程都在等事件，调度器会一起检查它们的等待条件。工作队列唤醒时，内核一并返回直到首个就绪项的只读检查结果。仅在直接复用已停驻的工作线程且查询顺序一致时使用这批结果。消息仍由原接收路径取出，接收后会丢弃同批尚未使用的结果。

仅当原厂两个壁纸符号链接都匹配时，SecurityAgent 才使用固件配套的 DefaultAerial.jpg。宿主按虚拟显示器的 1920×1080 尺寸预解码，进程结束时删除临时位图。链接变更、文件缺失或解码失败均沿用原路径。账户、头像、密码框及整个登录界面仍由本次启动的客体生成和合成。

以下测试使用已初始化的 Data 卷和当前选定的图形服务配置，从启动宿主会话前开始计时。测试记录 WindowServer 首次呈现和 SecurityAgent 启动时间，并观察 SecurityAgent 启动后本次会话实际呈现的画面。自动探测要求广域画面持续至少五秒，目视验收用 `WSM_CAPTURE_FRAMES_DIR` 留下的帧确认账户入口或登录控件已出现。目标是第一张可确认的登录界面帧早于 60 秒。流程无需键鼠输入，首次启动和 LaunchServices 首次建库不计入验收。

```powershell
$env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
$env:WSM_TEST_STARTUP = '1'
$env:WSM_STARTUP_DATA_DIR = (Resolve-Path .\target\phase5\startup-data).Path
$env:WSM_CAPTURE_FRAMES_DIR = "target/phase5/startup-$(Get-Date -Format yyyyMMdd-HHmmss)"
try {
    cargo test --locked --release --test phase5_graphics window_server_desktop -- --ignored --nocapture --test-threads=1
} finally {
    Remove-Item Env:WSM_TEST_STARTUP, Env:WSM_STARTUP_DATA_DIR, Env:WSM_CAPTURE_FRAMES_DIR, Env:WSM_REIMS_DLL
}
```

第一次准备持久测试卷时，创建空目录并同时设置 `WSM_STARTUP_INITIALIZE=1`。如果测试卷已有 `.AppleSetupDone`，初始化会保留原账户。出现登录画面后，初始化会继续等到 root 的 LaunchServices 正式主库带有当前固件的构建号，临时库不计。初始化完成后移除该变量。普通启动直接使用 `WSM_STARTUP_DATA_DIR`，不等待建库。做前后对照时，每次启动前从同一份已完成初始化的快照还原测试卷，并指定新的帧目录。设置 `WSM_STARTUP_OBSERVE_SECONDS` 可延长失败诊断的观测时间，验收时限仍为 60 秒。

清除 `WSM_TEST_STARTUP` 和 `WSM_STARTUP_DATA_DIR` 后，可设置 `WSM_TEST_AQUA=1` 检查登录后的桌面。测试用一次性预配置本地账号（写入当前固件版本的 `loginwindow.plist` 版本戳与 `~/.skipbuddy` 以跳过首次登录设置向导）登录，要求同一 Finder 进程在 Aqua 审计会话内持续运行至少 5 秒。验收还要求顶部应用菜单栏可见，点击苹果菜单与 Finder 菜单均会展开下拉菜单、按 Esc 会关闭，并随后触发注销返回登录界面。探测从启动开始最多等待 780 秒。

重复诊断可将 `WSM_AQUA_VAULT_CACHE` 指向同一固件此前测试生成的 `.wsm-vaults` 备份。测试会把已提交的 LaunchServices 数据库和保管库目录的数据流复制到临时卷，再由客体校验缓存。

### 桌面点击延迟

以下测试在 1920×1080 的 Phase 5 图形会话中登录，先交替点击苹果菜单和 Finder 菜单，再由登录用户的 launchd 启动固件自带的 Calculator。测试使用一次性 Data 卷，测完直接结束会话。单独设置 `WSM_TEST_AQUA=1` 仍执行原有的注销检查。

延迟测试针对 26C62 的默认桌面和计算器布局。测试等待壁纸加载，遇到临时账户的缺失钥匙串提示时点击取消。菜单展开后检查下拉文字，点击菜单外的空白处关闭，并核对画面是否恢复。计算器启动后，测试在同一登录会话中连续两帧确认运算键位置，依次点击 1 到 7。第一键用于激活和预热，之后每次都检查显示区的数字位数，忽略千位分隔符。测试不需要另行提供坐标文件。

```powershell
$env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
$env:WSM_TEST_AQUA = '1'
$env:WSM_TEST_LATENCY = '1'
$env:WSM_CAPTURE_FRAMES_DIR = Join-Path $env:TEMP "wsm-latency-$(Get-Date -Format yyyyMMdd-HHmmss)"
try {
    cargo test --locked --release --test phase5_graphics window_server_desktop -- --ignored --nocapture --test-threads=1
} finally {
    Remove-Item Env:WSM_TEST_AQUA, Env:WSM_TEST_LATENCY, Env:WSM_CAPTURE_FRAMES_DIR, Env:WSM_REIMS_DLL
}
```

每组预热一次，记录随后六次点击的中位数、最大值和各次耗时。起点为向本次会话的窗口投递鼠标按下消息前，终点为目标区域首次达到变化阈值的 DXGI 帧完成呈现调用时。两端共用宿主性能计数器。按键保持 75 毫秒，按下即展开的菜单可在松开前完成计时。计算器只观察数字显示区，排除按钮高亮。截图校验和轮询耗时不计入结果，测量也不包含实体显示器扫描输出时间。做前后对比时应保持固件、服务配置、缓存来源和主机负载一致。

菜单的观察区为左上角菜单栏下方的 384×322 像素，变化超过 5% 时触发。计算器的观察区由键盘位置计算，变化至少 60 像素时触发。像素变化要求任一 RGB 通道相差超过 32。启动、登录和预热耗时单独看日志，正式样本以测试成功且三条 `latency: … n=6` 汇总齐全为准。整轮超时为 40 分钟。

每组另记一行 `latency: … <=500ms …/6`。按单次点击耗时小于或等于 500 毫秒计数。即使菜单超出目标，也会继续验证计算器。功能测试通过只说明完成了画面校验，达标情况需看三组计数。

针对两个菜单每次展开均小于 1000 毫秒的目标，见[苹果菜单与 Finder 菜单延迟研究](phase5-menu-latency.md)。其中保留了 2026-12-29 的逐次样本、计时边界、内存回收和 Dynarmic 优化的验证顺序。

#### 26C62 完整服务实测

2026-12-28 在同一台宿主上分别运行一次 Release 版完整 Aqua 会话，分辨率均为 1920×1080，复用同一份 LaunchServices 缓存，开启启动诊断。基线取本轮首次跑完三项的中间版本，已包含部分图形、IPC 和事件处理优化。复测加入了发送权查询缓存、局部引用回收、桌面线程调度等改动。每项取预热后的六次点击，表中时间单位为秒。

| 操作 | 基线中位数 | 复测中位数 | 中位数缩短 | 基线最大值 | 复测最大值 |
|---|---:|---:|---:|---:|---:|
| 展开苹果菜单 | 16.38 | 6.42 | 60.8% | 18.61 | 7.15 |
| 展开 Finder 菜单 | 16.49 | 6.81 | 58.7% | 18.31 | 7.93 |
| 计算器按下数字至读数变化 | 3.62 | 1.95 | 46.2% | 4.41 | 4.24 |

两轮苹果菜单在预热时均有两次未能在 90 秒内确认展开。计算器第一键包含窗口激活，分别耗时 22.77 秒和 10.01 秒，这些预热耗时均未计入表中。两轮都依次输入 1 到 7，最终读数均为 `1,234,567`。基线通过坐标文件指定显示区，复测自动定位，两个区域的边界相差至多 2 像素。由于后台服务和宿主负载都会带来波动，这两次数据反映的是整批组合改动的综合效果。

### 键鼠登录与注销

以下命令从空的临时 Data 卷启动，不复用 LaunchServices 数据库。每次创建一次性本地测试账户，用真实的 Windows 窗口消息操作本会话的键鼠。不要同时运行其他固件测试，也不要在口令输入期间录屏或启用输入追踪。

```powershell
$env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
$env:WSM_TEST_LOGIN = '1'
$env:WSM_OBSERVE_SECONDS = '2100'
$env:WSM_CAPTURE_FRAMES_DIR = "target/phase5/login-$(Get-Date -Format yyyyMMdd-HHmmss)"
try {
    cargo test --locked --release --test phase5_graphics window_server_desktop -- --ignored --nocapture --test-threads=1
} finally {
    Remove-Item Env:WSM_TEST_LOGIN, Env:WSM_OBSERVE_SECONDS, Env:WSM_CAPTURE_FRAMES_DIR, Env:WSM_REIMS_DLL
}
```

登录模式自动测量六次鼠标移动，检查同一 WindowServer 提交的新光标层、热点和位置。单独测量可用 `WSM_MEASURE_CURSOR=1`。测试在登录控件稳定且所有自动截图完成后才输入随机口令。后续单帧截图用于核对桌面和返回的登录页，未设置保存目录时使用临时目录。

通过 `launchctl print gui/501` 及作业详情确认同一个 Aqua 进程持续运行，审计令牌的登录 UID、有效 UID 均为 501，并有独立的审计会话。Finder 必须在同一审计会话内稳定运行至少 5 秒。注销前依次点击苹果菜单和 Finder 菜单，检查各自的下拉菜单展开、按 Esc 后消失。

注销时记录原审计会话编号和 Aqua 代理、Finder 的 PID，两进程均须退出。直接查询 `gui/501` 返回 112 且明确报告该域不存在时，测试确认原域已消失。26C62 上普通用户域 `user/501` 留存时，查询可能持续返回 125；只有当诊断匹配，且本次注销后 `launchd` 依次记录了原审计会话的 `cleaning up` 和父域的 `removing child: gui/501` 时，测试才接受 125。查询超时不算注销成功，而新图形会话启动也会使原移除记录失效。

完整登录/注销测试中，新 SecurityAgent 启动后，返回的密码框应对测试字符和退格产生可逆的像素变化。相同分辨率下，注销后的登录页可能从 2 倍缩放切换到 1 倍。测试分别检查两种布局，要求在同一位置看到输入变化和退格后的恢复。输入检查后再次确认原域已消失。最后目视检查各阶段截图，排除黑屏、过渡动画和残留登录页。该交互检查不属于 60 秒启动验收。

## 登录服务的跨进程依赖

libdispatch 需要以事件管理线程身份处理唤醒，才能注册登录界面所依赖的定时器。LoginUIKit 在显示窗口前同步查询桌面图片所在的卷，因此图形测试启动 `diskarbitrationd` 和 `storagekitd`，并提供 `IOPMrootDomain`。Core Animation 通过 `MAP_MEM_USE_DATA_ADDR` 共享图层缓冲区。如果内存条目创建失败，WindowServer 收到空端口后会终止解码，导致登录窗口的根图层为空。

图形诊断使用原始固件作业启动信任、容器和认证服务，使用前请检查[静态信任缓存和内联文件](phase5-services.md)。CarbonCore 登记时把任务身份令牌传给 `coreservicesd`。获取其他任务的控制端口需要调用者经静态缓存与代码页核验，并声明相应权限。远端 `mach_vm_map` 仅接受已有的共享内存对象、页对齐偏移和新分配的地址。由目标工作进程在 Mach 接收时安装映射并返回自己的客体地址。目标退出、无控制权或十秒内未确认均返回错误，尚不支持远端固定地址覆盖和私有复制。

会话内核还提供 `/dev/fsevents` 的订阅、设备过滤、读取及退出清理，当前事件来源为可写卷的改名和删除操作。IPC 协议有变更时应同步构建 `wsm` 和 `wsm-sessiond`。

## 数据与同步

`Reims::blit` 接收从首像素开始的 BGRA8 平面，输入输出使用相同的字节行距。桥接库按行复制有效像素，使用同一个命令缓冲执行从上传缓冲到私有纹理、从纹理到回读缓冲的两次 GPU 拷贝，等待提交完成并检查状态。缓存只在尺寸相同且上次提交成功时复用。输出行尾填充保持不变。

`Window::present` 接收紧密排列的 BGRA8 帧。调用方须先去除行尾填充，持有帧租约到调用返回。窗口线程将像素上传至 DXGI 交换链的当前后缓冲，等待 D3D12 队列栅栏，再调用 `Present`。输入回调在窗口线程执行，应避免等待呈现线程持有的锁。

Windows 管理光标位置。WSM 从最大 256×256 的 BGRA8 光标层读取 IOSurface 图像范围和点击热点，裁掉透明边距后复用相同的 Win32 光标。未提供热点时，以可见图形包围框的左上角为热点。空图像隐藏光标。

客户区的最后一行和最后一列仍可点击。拖动越过任一边界时，WSM 在最后一个有效位置向 macOS 发送松键事件，立即释放 Windows 鼠标捕获。按住按钮移回窗口不会重新开始拖动。

## 本地结果与范围

2026-12-19 在 AMD Radeon RX 6750 GRE 10GB、驱动 26.11.2、Vulkan 1.4.315 上运行上述七项测试，全部通过。测试使用合成像素和隐藏窗口，无需固件。

| 检查 | 验证内容 |
|---|---|
| GPU 桥接库 | 拒绝相对路径和非法平面尺寸，17×11 带填充和紧密行、1280×720、1×1 逐像素回读一致 |
| RGFX | 检查原生控制命令和上下文生命周期 |
| DXGI | 131×51 的三帧后缓冲逐字节读回一致 |
| 联合路径 | `reims_to_dxgi` 连续三帧将 321×241 的 Vulkan 回读结果送至 DXGI 并比对后缓冲 |
| 输入与光标 | 验证扩展扫描码、按键和按钮在失焦后释放、带符号滚轮、鼠标捕获、光标更新与隐藏、窗口关闭后拒绝提交 |

日志 `reims-vgpu Vulkan BGRA8 321x241 upload and readback completed` 仅代表该尺寸下的 GPU 拷贝已完成。上游虚拟机还会使用专用客体驱动和 Metal bundle；这里的测试没有运行这些驱动，也没有覆盖客体 Metal 命令解码、真实 WindowServer 合成或图形登录。Vulkan 与 DXGI 之间目前通过 CPU 回读传递像素。

## IOHID 事件队列

[会话服务的 HID 实现](../src/ipc/kernel/hid.rs) 为每个 IOKit 连接维护独立的 64 KiB 共享内存，按内核端口对象跟踪订阅。队列含 12 字节头部和 28 字节尾部，每条记录以 32 位长度开头。指针服务的发送者 ID 为 `0x100000001`，键盘服务为 `0x100000002`。按键传递 USB usage page 7，滚轮用有符号 16.16 定点数，指针位置归一化到 0 至 1，每个发生变化的按键附带一个按钮子事件。

客体打开事件服务、映射队列并登记通知端口后，窗口事件才开始入队。队列从空变为非空时，内核发送一条 24 字节 Mach 消息。队列满或读写位置异常时，后台线程重试，每条订阅最多暂存 256 个事件。相同按键状态下的连续指针移动可合并。持续拥塞仍可能丢失事件。关闭事件服务会清空待发事件并停止入队，关闭连接会释放映射和订阅。以下单元测试覆盖字节布局、回绕与越界检查、通知、拥塞重试、服务启停和端口回收。

```powershell
cargo test --locked --release -p wsm --lib ipc::kernel::hid
```

在 26C62 隔离会话中，WindowServer 通过 `HIDServiceSupport` 属性匹配两个服务，加载 `IOHIDEventServicePlugin`，以 `0x65737563` 类型打开两条连接，并分别映射队列、注册通知。诊断构建在会话内核中投递 Shift 按下与释放、指针移动和滚轮事件。1 秒后键盘队列读写位置均为 128，指针队列读写位置均为 140，表明客体已取走这些事件。此测试未覆盖 Windows 物理键鼠、客体应用收到事件或屏幕上的光标反馈。
