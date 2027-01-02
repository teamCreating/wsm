# Phase 5 图形登录实测与精简服务集三级策略

Windows x64 · Ryzen 5 5600 · 16 GiB 内存 · macOS 27.3（26C62）· 1920×1080

**Phase 5 图形启动默认采用[三级服务管理](#三级服务管理)。** 26C62 的固件注册表测试核对了 69 项核心作业和 34 项按需作业。与精简集相比，三级配置增加 30 项作业和 59 个按域计数的 Mach 端点声明。原始固件和[无图形完整服务验收](phase5-services.md)保持不变。

## 原始完整集与精简集对照

2026-12-29 在 WSM `2d953db` 加临时诊断的版本上，两组登录测试均通过。提交密码后，完整集用 **413.95 秒**通过桌面就绪检查，精简集用 **95.84 秒**，相差约 **5 分 18 秒**。完整集在登录早期出现约 82 秒的日志锁等待，进入 Aqua 后又经历了长时间的内存紧张和桌面加载。这些历史数据未包含三级配置。

## 登录时间花在哪里

以密码输入完毕按下回车为零点。进程时间取自 `launchd` 日志，画面时间取自能完整解析的呈现帧。表中各行都是累计时间，不相加。

| 事件 | 完整集（秒） | 精简集（秒） |
|---|---:|---:|
| 画面主体开始接近全黑 | 20.77 | 3.46 |
| 创建 `user/501` | 21.39 | 3.90 |
| 启动 `UserEventAgent-Aqua` | 106.40 | 4.83 |
| 启动 Finder 进程 | 111.28 | 7.59 |
| 画面主体首次出现明显内容 | 176.46 | 31.33 |
| 首次检测到菜单栏文字特征 | 242.08 | 38.02 |
| 桌面壁纸采样点首次恢复亮度 | 411.52 | 94.37 |
| Finder、Aqua 会话和桌面画面通过就绪检查 | **413.95** | **95.84** |

**完整集黑屏约 156 秒，精简集约 28 秒。** 诊断在菜单栏下方抽取 1,800 个像素，任一颜色通道大于 32 计为亮点。两组从采样点首次全黑到明显内容出现之前，记录到的每帧最多只有 3 个亮点，随后分别升至 65 和 78 个。期间 WindowServer 仍有画面提交。由于采样存在时间间隔，表中记录的是首次观测到的时间点。

**登录早期卡在日志调用。** 从创建用户域到启动 Aqua 代理，完整集等了 85.01 秒，精简集只等了 0.93 秒。完整集第 21.82 至 104.20 秒的 409 个 `loginwindow` 主线程样本都停在同一条路径上：钥匙串检查调用 `syslog`，随后在 `_asl_evaluate_send` 等互斥锁，另一线程同时在 `_asl_mt_shim_send_message` 的同步 XPC 调用中等待回复。精简集查询 `com.apple.system.logger` 时直接返回服务不存在。采样能看出卡在哪个调用上，但暂时还查不清具体是哪个服务或哪条消息拖慢了回复。

**Finder 启动后仍有等待。** 完整集的菜单栏和壁纸信号相隔约 169 秒。第 247 至 407 秒，Finder 主线程的 779 个样本中有 778 个在应用事件循环等待。测试还对临时账户的钥匙串提示执行了 23 次取消，精简集仅 1 次。每次取消后[测试驱动](../tests/phase5_graphics.rs)等待 4 秒再检查，这段时间可以与后台加载重叠。因此不能把整段等待都算作黑屏，目前也拆不开壁纸加载、提示框和内存吃紧各自占了多少时间。

## 宿主机内存为什么紧张

每个客体进程对应一个 Windows 工作进程。下表按约 0.5 秒一次的采样汇总 `wsm.exe` 和 `wsm-sessiond.exe`。峰值按各列独立计算，回车和就绪时取最近一次采样。

| 指标 | 完整集 | 精简集 |
|---|---:|---:|
| 回车时进程数 → 运行峰值 | 144 → 326 | 55 → 94 |
| 回车时私有提交量 → 运行峰值 | 13.30 → 39.17 GiB | 7.41 → 20.56 GiB |
| 私有工作集峰值 | 4.46 GiB | 5.15 GiB |
| 测试前宿主可用物理内存 | 5.32 GiB | 7.12 GiB |
| 桌面就绪时宿主可用物理内存 | 约 13 MiB | 约 1.28 GiB |

完整集同时运行的进程峰值约为精简集的 3.5 倍。除常驻开销外，`watchdogd`、`metadata.mds` 和 `UserEventAgent-System` 等系统作业在完整集这一轮各有 16 次非零退出。现有启动退避只能延长重试间隔。完整集第 120 至 413 秒，宿主可用物理内存中位数约 **107 MiB**。

**39.17 GiB 是私有提交量。** 物理驻留需另看工作集，私有工作集不包含共享页，直接相加各进程总工作集又会重复计算共享页。完整集第 233 秒开始的一次地址空间扫描覆盖 280 个进程，其中 11 个各有一块已提交的 1 GiB 私有区域，与[每进程 vGPU BAR2 的分配方式](phase5-menu-latency.md#gpu-的-1-gib-bar2)一致。由于没有逐块追踪分配来源，还不能断定这 11 GiB 物理内存都被 GPU 占了，或者存在内存泄漏。

## 三级服务管理

启用 Phase 5 且设置了 `WSM_REIMS_DLL` 时，[引导代码](../src/runtime/boot.rs)只对 PID 1 的 `/sbin/launchd` 应用图形策略。合并注册表 `/System/Library/xpc/launchd.plist` 的 `LaunchDaemons` 字典同时包含系统作业和会话代理。加载缓存、枚举作业目录和单独打开 plist 时都按目录和文件名判断，保留实际 `Label`。改写只发生在临时文件中。

| `WSM_GRAPHICS_SERVICES` | 图形引导行为 |
|---|---|
| `tiered`（默认） | 沿用精简集的桌面启动条件，按下表恢复应用依赖。 |
| `minimal` | 对照用的原精简集，保留这组作业原来的启动条件。 |
| `full` | 保留固件清单和图形模式原有的提前启动与重试退避。 |

未指定服务配置时，兼容旧的 `WSM_GRAPHICS_PROBE=1`（精简）和 `=0`（完整）。[共享 IPC 邮箱](../src/session.rs)由 `WSM_GRAPHICS_MAILBOX` 独立控制，图形模式默认开启，设为 `0` 可关闭。比较服务策略时固定同一个邮箱设置。复现旧完整集对照需同时指定 `full` 和 `0`。

- **核心**保留固件会话限制、启动条件和保活。仅系统域已知同步依赖可以通过 `eager_graphics_job` 提前启动。Dock、Finder 和菜单栏仍由相应会话加载。
- **按需**保留程序、参数、`MachServices` 字典及其端点选项、会话限制、禁用条件和节流设置。去掉 `RunAtLoad`、`KeepAlive`、旧式 `OnDemand` 覆盖、定时器、挂载和路径触发。首批只依赖 Mach 请求，移除 `LaunchEvents` 和 `PublishesEvents`。系统 `lsd` 继续发布 LSObserver，用户 `lsd` 不再尝试重复注册。按需作业不会经过提前启动逻辑。
- **禁用**的作业不进入缓存或目录列表，单独打开返回 `ENOENT`。例如 `watchdogd` 在完整集多次非零退出，[WSM 的 IOKit 服务表](../src/runtime/mach/iokit.rs)缺少该作业声明的 `IOWatchdog`。图形精简与三级配置均不注册其两个端点。待核对的作业也暂时保持不可见，包括涉及登录日志等待的 `syslogd`，可用完整配置单独复核。

### 26C62 首批依赖

路径以 `/System/Library/` 为根。表中 D 和 A 分别表示 `LaunchDaemons` 和 `LaunchAgents`，文件名省略 `.plist`，服务名省略 `com.apple.`。列出的是代表性端点，固件测试会输出完整声明。

| 域与文件 | 实际 Label | 代表性端点 | 依据 |
|---|---|---|---|
| system · D/lsd | lsd | lsd.mapdb | 系统建库同步依赖，保留提前启动 |
| user/501 · A/lsd | lsd | lsd.mapdb、lsd.open | Background 会话，记录到用户请求和回复 |
| gui/501 · A/Dock | Dock.agent | dock.server | 保留桌面原有保活及端点选项 |
| gui/501 · A/wallpaper | wallpaper.agent | wallpaper、wallpaper.public | WindowManager 请求后启动，按桌面画面验收 |
| gui/501 · A/pboard、A/pbs | 同文件名 | pasteboard.1、pbs.fetch_services | 剪贴板与服务菜单，保留原有 Mach 入口 |
| gui/501 · A/akd | akd | ak.auth.xpc | 首次设置时，选择稍后登录 Apple 账户也会请求 AuthKit。保留固件的 Aqua 会话限制 |
| system · D/audio.AudioComponentRegistrar.daemon | audio.AudioComponentRegistrar | audio.AudioComponentRegistrar | `auvaltool -a` 首次请求后列出内置组件 |
| system · D/FileCoordination | FileCoordination | FileCoordination、ProgressReporting | Finder、Dock 收到回复，保留 `HostSpecialPort` 选项 |
| gui/501 · A/quicklook.ThumbnailsAgent | quicklook.ThumbnailsAgent | quicklook.ThumbnailsAgent | Finder 收到回复，移除定时清理和垃圾篓事件 |
| gui/501 · A/FontWorker | FontWorker | FontWorker、FontWorker.ATS | `fontd` 收到回复，保留 Aqua 和 CryptexContainer 限制 |
| system · D/watchdogd | watchdogd | watchdogd.optin.registration、unblock | 核对作业和两个端点均未注册 |
| system · D/syslogd | syslogd | system.logger | 单独保留为待复核项 |

其余新增入口覆盖 Quick Look、字体校验、拼写、用户音频组件、ColorSync、帮助和打印。它们通过固件声明检查，尚未逐个验证应用功能。新增一批前，按[参考清单](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tools/fwprep/macos.go#L534-L566)和[作业处理逻辑](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tools/fwprep/macos.go#L983-L1051)核对实际调用方、域、唤起入口和回复。若只靠事件启动或所有端点都需进程先报到，应先查明依赖。即使移除自启动条件，登录期间的真实请求也会产生工作进程。

### 三级配置实测

在 `8a1045a` 加本次修改的版本上，固件测试从 923 个缓存条目中保留 88 项，逐一核对了目录扫描与直接打开的结果。69 项核心作业与精简配置逐字段相同。19 项按需作业的 42 个 Mach 端点声明全部保留，包含跨域同名项。首次诊断还按收发进程和回复端口配对，确认上表的文件协调、字体、缩略图等服务有回复（端口配对只能确认消息有来有回，还看不出具体返回的内容是否正确）。

单独运行 `WSM_TEST_DEMAND=1` 的 Aqua 测试时，系统音频组件注册服务从无 PID、端点 `D` 转为 PID 180、端点 `A`，客户端列出了 `AUDelay`。密码提交后 50.42 秒通过苹果菜单与 Finder 菜单的开合检查。注销后原 `gui/501` 域已移除，返回的登录界面可以输入并清空文字。该检查不等待桌面壁纸，耗时与下方 AppKit 测试分开计算。

下表各轮使用同一份图形缓存初始副本、LaunchServices 数据库来源和 AppKit 探针，开启共享邮箱，关闭请求跟踪和登录前音频检查。按三级第一轮、精简、三级第二轮的顺序串行测量，期间另跑了功能测试。每轮均首次启动探针并通过 100 次按钮文字切换。时间从提交密码起算，峰值取启动到桌面就绪期间每约半秒的采样。

| 指标 | 精简 | 三级第一轮 | 三级第二轮 |
|---|---:|---:|---:|
| 首次检测到菜单栏文字（秒） | 39.59 | 38.22 | 39.36 |
| 壁纸采样点恢复亮度（秒） | 95.16 | 215.77 | 96.85 |
| 桌面就绪（秒） | 96.48 | 216.60 | 98.33 |
| 工作进程数（提交密码 → 峰值，含会话服务） | 57 → 93 | 56 → 97 | 57 → 96 |
| 私有提交量峰值（GiB） | 20.40 | 20.65 | 20.64 |
| 宿主可用物理内存（启动前 → 就绪，GiB） | 5.65 → 0.24 | 5.66 → 1.99 | 5.76 → 0.26 |
| AppKit P50 / P95（毫秒） | 75.2 / 96.7 | 73.2 / 92.9 | 74.0 / 122.6 |
| AppKit P99 / 最大值（毫秒） | 158.2 / 266.0 | 116.6 / 181.8 | 130.8 / 144.1 |

三级配置中，缩略图、字体工作进程和文件协调服务各由 Mach 请求唤起一次。**进程峰值增加 3–4 个，按钮中位数相近，P95 有波动。** 三级第一轮的图片扩展在第 87.94 秒启动，壁纸又等了约 128 秒才出现；不过第二轮没有再遇到这么久的等待。仅凭现有数据还说不清原因，也不能保证每次登录都在 100 秒内完成。

原始记录在本机 `%TEMP%\wsm-tiered-8a1045a` 的 `lean2`、`tiered`、`tiered2` 及 `menu` 目录。另一次早期精简对照因菜单栏未稳定而中止，未计入上表。带临时消息跟踪且额外开放壁纸导出服务的试验也未纳入对照。两种配置在探针结束、会话退出期间都记录到了客体子进程异常，长期运行的稳定性还有待进一步验证。

### 复测

在仓库根目录用准备好的 26C62 运行目录执行。第一条命令读取固件并核对三种加载路径。图形测试使用一次性 Data 卷，在登录前用 `launchctl print system` 检查服务未运行、端点为 `D`，执行 `auvaltool -a` 并核对 `AUDelay`，随后要求 PID 存活且端点为 `A`。它还检查禁用作业和端点，再继续登录、菜单与注销测试。

```powershell
cargo test --locked --release --lib tiered_firmware -- --ignored --nocapture
$env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
$env:WSM_GRAPHICS_SERVICES = 'tiered'
$env:WSM_GRAPHICS_MAILBOX = '1'
$env:WSM_TEST_AQUA = '1'
$env:WSM_TEST_DEMAND = '1'
try {
    cargo test --locked --release --test phase5_graphics window_server_desktop -- --ignored --nocapture --test-threads=1
} finally {
    Remove-Item Env:WSM_TEST_DEMAND, Env:WSM_TEST_AQUA, Env:WSM_GRAPHICS_SERVICES, Env:WSM_GRAPHICS_MAILBOX, Env:WSM_REIMS_DLL
}
```

比较性能时清除 `WSM_TEST_DEMAND`，避免登录前的客户端改变进程数。分别使用 `minimal` 和 `tiered` 运行[同一份 AppKit 探针](appkit-probe.md)，固定固件、缓存初始副本和邮箱开关。记录密码提交到桌面就绪的耗时、进程数、私有提交量、可用物理内存以及 100 次按钮切换的分位数。

## 原始对照的测量范围与证据

- 两组串行各跑一次 `window_server_desktop`，使用相同的图形缓存初始副本和 LaunchServices 缓存来源。先跑 `FullGraphics`（`WSM_GRAPHICS_PROBE=0`），再跑 `MinimalGraphics`（`WSM_GRAPHICS_PROBE=1`）。两组起始可用内存不同，运行时长也不同。当时的精简开关还会为部分图形进程启用[共享 IPC 邮箱](../src/session.rs#L210-L238)，因此这轮数据反映的是两种配置的整体差异，没法把服务裁剪的单独效果拆出来。
- 本地诊断位于 `%TEMP%\wsm-login-2d953db\` 下的 `full` 和 `lean` 子目录。时间线来自 `run.log`，内存来自 `usage.csv` 与 `full\map.tsv`，调用栈来自 `diag\`。临时诊断在桌面就绪后退出，本轮未测点击、注销或长期稳定性。
- 较早的独立按钮测试中，`target/appkit-52514369766/run2.log` 的完整集 P50/P95 为 183.5/310.2 ms，`lean-mail.log` 的精简集为 64.9/82.8 ms，各有 100 个有效样本。另一次 `lean-relative.log` 在 99 个样本后超时，未计入分位数。不同实验版本的结果仅作背景，[菜单延迟记录](phase5-menu-latency.md)也有独立的测量条件。
