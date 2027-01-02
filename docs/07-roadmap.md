# WSM 开发路线图与阶段规划（Phase 0 – Phase 6）

[总体设计](02-design.md) · [技术调研](01-research.md) · [架构取舍](05-tradeoffs.md) · [iDroid 参考范围](06-idroid.md) · [回归测试](testing.md)

**项目目标**：在 Windows x64 上通过用户态兼容层与 AArch64→x86_64 动态翻译，运行从官方 Apple Silicon macOS 固件（IPSW）提取的用户空间程序，完整启动 `launchd`、系统守护进程与 `WindowServer`，在原生 Windows 窗口中呈现可交互的 macOS 桌面（Finder、Dock、Terminal）。

**核心约束**：
- 运行 macOS 程序需要官方 IPSW 或已准备的运行目录，可通过[启动器固件库](../launcher/README.md#固件库)下载、导入或关联。WSM 仓库不包含 Apple 专有代码或二进制文件。
- WSM 借鉴 iDroid（`fwprep` + `ikernel`）与 Apfelkern 的架构经验，使用 Rust 独立实现 Windows 运行时、Darwin 兼容层与转译器适配。

---

## 1. 用户态 XNU 实现路径对照

| 维度 | iDroid `ikernel` 路线（独立重写 XNU 接口） | Darling `darlingserver` 路线（复用移植版 XNU 源码） | WSM（Windows x64 + AArch64 转译）的决策 |
|---|---|---|---|
| **IPC 与内核对象** | 独立 C++ 实现，共享内存区存放端口表、消息队列与进程表，用 `tests/abi/` 594 条真机探针校准边界行为 | 将真实 XNU 的 Mach IPC 与调度器编译为 Linux 用户态微线程，客户端通过 `SCM_RIGHTS` 发起 RPC | **采用独立实现（Rust 会话服务）+ 真机 ABI 探针校准**。Windows 无 `SCM_RIGHTS` 与 `ptrace` 语义，集中式会话服务管理跨任务端口权更契合 Win32 句柄模型 |
| **系统调用拦截** | 改写 `libsystem_kernel` 与 `dyld` 中的 `svc #0x80` 为快速调用，其余通过 Linux `seccomp` `SIGSYS` 捕获 | 替换 `libsystem` 直接走 `dserver_rpc_*`（或经由 Dynarmic 拦截 `svc`） | **CPU 翻译器内联拦截**：AArch64→x86_64 转译器遇到 `svc #0x80` 时直接退出执行块并保存完整 EL0 寄存器上下文，零信号开销 |
| **进程模型与地址空间** | `fork()` 派生子进程，单一 `mmap` 共享区，来宾 16 KiB 页 | Linux 进程 + `process_vm_readv/writev` 跨进程读写内存 | **每个 Darwin 任务对应独立 Windows 进程**，由 WSM 会话服务协调跨进程对象；针对 Windows 64 KiB 分配粒度与 4 KiB 硬件页实现 16 KiB 虚拟页管理 |
| **时间基准与 Commpage** | 在特定高地址映射 `commpage`，提供 `mach_absolute_time` 乘除因子与 CPU 特性位 | 内核模块或用户态映射模拟 commpage | 必须在客体地址空间准确映射 macOS ARM64 `commpage`，将宿主 `QueryPerformanceCounter` / `RDTSC` 换算为单调时钟 |
| **图形与窗口合成** | 无 GPU 时走 `IOMobileFramebuffer` + CoreAnimation CPU 渲染；GPU 模式走 `reims-vgpu` / `metal2vulkan` | AppKit 兼容层或 `x86Sim` 集成 `reims-vgpu` | **Phase 5 采用 `reims-vgpu` 作为 GPU 后端**，由 WSM 对接客体图形接口和 Windows 窗口呈现 |

---

## 2. 里程碑总览

Phase 0 至 Phase 5 已通过相应的阶段验收。Phase 5 的图形登录测试使用预置账户。后续[独立桌面验证](08-launcher.md#6-首次设置决定能否日用)还覆盖了空数据卷建号及同一会话内的重新登录。WinUI 首次设置、冷启动登录和多实例验收见[日常使用的交付标准](08-launcher.md#7-日常使用的交付标准)。

| 阶段 | 名称 | 核心目标 | 关键验收产物 |
|---|---|---|---|
| **Phase 0** | 执行器原型（已完成） | 验证 A64 解码、解释器与基础 x86-64 JIT 块缓存一致性 | `src/arm.rs`、`src/jit.rs`、`tests/execution.rs` 双执行器差分通过 |
| **Phase 1** | 固件准备工具链（`wsm-fwprep`） | 解析官方 macOS IPSW，提取并预处理只读系统根与共享缓存 | 可独立运行的 `wsm-fwprep` CLI，输出 slide-0 共享缓存、`registry.bin` 与 `Data` 目录 |
| **Phase 2** | 统一虚拟内存与真实 Mach-O / `dyld` 装载 | 合并取指/数据空间，实现 16 KiB 页与 `commpage`，运行真实 `/usr/lib/dyld` | 静态及动态链接的官方 macOS CLI 工具（如 `/bin/echo`、`/bin/ls`）在 Windows 上退出码为 0 |
| **Phase 3** | 多进程架构与跨任务 Mach IPC | 拆分 WSM 会话服务与任务工作进程，实现完整 Mach 端口权与跨进程消息 | 双进程 Mach 客户端/服务端通过端口传递消息与共享内存，通过 iDroid 端口集 ABI 测试集 |
| **Phase 4** | POSIX/BSD 完备化与 `launchd` 系统启动 | 补齐 `kqueue`、pthread 工作队列、`posix_spawn`、文件描述符与 XPC 引导 | 客体 PID 1（真实 `launchd`）启动核心系统服务，完成一次端到端 XPC Bootstrap 查询 |
| **Phase 5** | 系统服务、显示输出、HID 输入与图形登录 | 接入 `reims-vgpu`，实现共享帧缓冲与 Windows 窗口呈现，验证完整系统服务集、网络配置、目录认证和 `launchctl print` | `WindowServer` 提交首帧，键鼠可操作登录界面，完成图形登录并通过系统服务测试 |
| **Phase 6** | 完整桌面交互与性能优化 | 跑通 Finder、Dock、Terminal 闭环，优化热点 JIT 与桌面图形性能 | 在 Terminal 写入持久化文件并重启验证；完成与 QEMU TCG 的同负载基准对比 |

---

## 3. 各阶段详细拆解

### Phase 0：执行器原型（已完成）
- **已完成工作**：
  - 实现基础 A64 指令解码器与单步解释器（`src/arm.rs`）。
  - 实现基于 `iced-x86` 的基本块 JIT 编译器与 Win64 ABI 边界切换（`src/jit.rs`）。
  - 实现单任务 `svc #0x80` 分派器，覆盖基础 `write`/`exit`/`getpid` 与同任务内联 `mach_msg`（`src/darwin.rs`）。
- 这个阶段的原型将代码区与数据区分离，仅支持单任务单线程。后续阶段加入了 Mach-O 装载和多进程支持。

---

### Phase 1：固件准备工具链（`wsm-fwprep`）
[固件准备工具](firmware.md)参考 iDroid `tools/fwprep` 的处理流程，在本地将官方 IPSW 转换为运行目录。加密镜像缺少所需材料时，工具会联网从 Apple 获取。
1. **IPSW 与 AEA/APFS 解包（`wsm-fwprep install`）**
   - 解析 `BuildManifest.plist`，定位系统卷、System Cryptex、可选 App Cryptex 和对应的信任缓存。
   - 实现 AEA 镜像解密与只读 APFS 卷提取，还原 macOS 目录树与符号链接（在 Windows NTFS 上妥善处理大小写敏感与符号链接权限）。
2. **dyld 共享缓存预处理**
   - 读取 `dyld_shared_cache_arm64e` 及子缓存（subcaches），将其预先 rebase 至固定基址（`slide 0`）。
   - `wsm-fwprep install` 默认保留 TLS 和指针认证指令，由 Dynarmic 直接执行。独立的 `wsm-fwprep cache` 子命令仍采用旧的静态改写路径。原始缓存保留认证信息，运行时核对预处理副本后按进程生成签名，详见 [arm64e 装载与认证](03-translator.md#arm64e-装载与认证)。
3. **IOKit 设备注册表与 Data 卷生成（`wsm-fwprep registry` 和 `wsm-fwprep data`）**
   - 从 IPSW 提取目标 Mac 机型（如 `MacBookAir10,1`）的 DeviceTree，编译生成二进制 `registry.bin`，注入虚拟显示帧缓冲与 HID 设备节点。
   - 初始化可写的 `Data` 目录（`/private/var`）。新卷的 `overrides.plist` 和 `disabled.plist` 均为空字典，服务按固件原有策略启动。再次初始化时保留已有的服务设置和 `WindowServer` 偏好。
- **Phase 1 验收标准**：
  - 给定官方 macOS IPSW 文件，执行 `wsm-fwprep install` 能在无人工干预下生成完整的 `rootfs/`、`Data/` 与 `registry.bin`，并输出各子缓存的 UUID 与哈希校验报告。

---

### Phase 2：统一虚拟内存与真实 Mach-O / `dyld` 装载
打通单进程执行真实 Apple 二进制文件的全链路：
1. **统一客体地址空间（16 KiB 页管理）**：
   - 废弃分离的取指/数据缓冲区，建立以 16 KiB 为粒度、支持 `R/W/X` 权限位、共享别名与写时复制（COW）的虚拟内存管理器，适配 Windows 64 KiB `VirtualAlloc` 分配粒度。
   - 实现执行器接入层（集成 `x86sim/dynarmic` AArch64 后端，保留自研解释器做差分回归），确保访存缺页能精确回溯到引发异常的客体 PC。
2. **Commpage 与线程状态初始化**：
   - 在 macOS 规定的高地址映射 ARM64 `commpage`，填充硬件参数、时间基准因子（对接 Win32 `QueryPerformanceCounter`）及用户态快速时间计算所需字段。
   - 维护完整的 EL0 线程上下文（`X0–X30`、`SP`、`PC`、`NZCV`、`V0–V31`、`FPCR/FPSR`、`TPIDR_EL0`、`TPIDRRO_EL0`）。
3. **Mach-O 与 `dyld` 装载器**：
   - 解析主程序 Mach-O 头（`LC_SEGMENT_64`、`LC_LOAD_DYLINKER`、`LC_MAIN`、`LC_UUID`），映射预处理后的 `dyld_shared_cache` 与 `/usr/lib/dyld`。
   - 按 macOS ABI 构造初始用户栈（`argc`、`argv`、`envp`、`apple[]` 向量含 `executable_path`、缓存 UUID 等），跳转至 `dyld` 入口执行。
- **Phase 2 验收标准**：
  - 使用苹果官方固件中的 `/usr/lib/dyld` 与 `libSystem.B.dylib`，成功装载并执行固件自带的动态链接命令行程序（如 `/bin/echo hello`、`/bin/pwd`），输出正确且退出码为 0。
  - **2026-12-18 验证记录**　Windows x64 与 macOS 27.3（26C62）通过 [真实固件回归](../tests/phase2_firmware.rs)，覆盖 `echo`、`pwd` 和 `ls`。按[固件命令行测试](testing.md#固件命令行测试)复测。静态 `LC_UNIXTHREAD` 的入口栈和执行由[合成测试](../tests/loader_semantics.rs)覆盖，尚未验证官方静态 CLI。

---

### Phase 3：多进程架构与跨任务 Mach IPC
将内核状态从单进程剥离，建立支撑 macOS 微内核通信的多进程基础设施：
1. **WSM 会话服务（`wsm-sessiond`）与工作进程模型**：
   - 每个 Darwin 任务对应一个独立的 Windows 工作进程（`CreateProcessW`），局部 CPU 执行与私有内存访问留在工作进程内。
   - `wsm-sessiond` 作为中央协调者，持有全局任务表、全局端口对象（`ipc_port`）、消息队列、共享内存对象（Win32 File Mapping）及事件通知状态。
2. **完整 Mach IPC 与 MIG 协议栈**：
   - 实现任务局部端口名称空间（`mach_port_name_t`）与全局端口权利（`SEND`、`RECEIVE`、`SEND_ONCE`、`PORT_SET`、`DEAD_NAME`）的引用计数与权限校验。
   - 支持 `mach_msg` 复杂消息（Out-of-Line 内存描述符、端口权利传递、一次性回复权）、端口死亡通知（`MACH_NOTIFY_DEAD_NAME`）及进程异常退出时的孤儿端口清理。
   - 实现核心 MIG（Mach Interface Generator）内核对象例程（`host_info`、`task_info`、`vm_allocate`、`vm_map`、`mach_vm_remap`、`semaphore_*`、`clock_get_time`）。
- **Phase 3 验收标准**：
  - 运行双进程 IPC 测试套件：进程 A 向进程 B 传递端口发送权与 16 MiB OOL 共享内存块；强杀进程 B 后，进程 A 准确收到 `DEAD_NAME` 通知且无内存/句柄泄漏。
  - 复现并 100% 通过 iDroid `tests/abi/` 中的端口集（portsets）与信号量（semaphore）边界测试用例。
  - **2026-12-18 验证记录**　Windows x64 上的[双进程测试](../tests/phase3_ipc.rs)通过三轮 16 MiB 共享、反向写入、强杀与回收检查。[ABI 复测](../tests/phase3_abi.rs)通过端口集 18/18 和信号量 45/45 条观测。采用固定版本 `834398f` 的 macOS 预期值，按[跨任务通信测试](testing.md#跨任务通信)复测。

---

### Phase 4：POSIX/BSD 完备化与 `launchd` 系统启动
补齐 Darwin 系统服务所需的 BSD 语义与事件驱动机制，启动真实用户态初始化进程：
1. **异步事件与并发原语**：
   - 实现 `kqueue` / `kevent` / `kevent_qos`（支持 `EVFILT_READ`、`EVFILT_WRITE`、`EVFILT_MACHPORT`、`EVFILT_PROC`、`EVFILT_TIMER`、`EVFILT_USER`），桥接 Win32 IOCP / Waitable Objects。
   - 实现 `bsdthread_create`、`bsdthread_register` 及 `workq_kernreturn`（libdispatch / GCD 线程池依赖）。
2. **文件系统、沙盒与进程派生**：
   - 实现 Darwin 虚拟文件系统视图：将 `/System` 映射至只读解压目录，`/private/var`、`/tmp`、`/Users` 映射至可写 `Data` 目录；提供 `getattrlist`、`fsgetpath`、`fcntl`（`F_GETPATH` 等）及 `fileport`（通过 Mach 端口传递文件描述符）。
   - 实现 `posix_spawn` 与 `execve`（支持 `POSIX_SPAWN_SETEXEC` 与文件动作继承），满足 `launchd` 按需拉起子进程的需求。
3. **`launchd` 与 XPC 引导**：
   - 映射 `launchd` 为客体 PID 1，提供特权引导端口（Bootstrap Port）与 `sysctl` 硬件/内核查询表。
- **Phase 4 验收标准**：
  - 真实 `launchd` 启动并保持存活，成功拉起 `xpcproxy`、`notifyd`、`configd`、`opendirectoryd` 等基础后台服务，完成一次跨进程 XPC 服务查找与消息往返。
  - **2026-12-18 验证记录**　Windows x64 上使用本地 27.3（26C62，j313ap）固件通过[启动与 XPC 集成测试](../tests/phase4_firmware.rs)。`xpcproxy` 在原 PID 上切换到上述三个服务。独立的 `notifyutil` 查找通知服务、写入并读回状态值 `4198461`，收到一次通知。为控制宿主内存，PID 1 仅加载三个核心作业，`notifyd` 设为加载时启动。范围及复测方法见[启动与 XPC 测试](testing.md#启动与-xpc)。

---

### Phase 5：系统服务、显示输出、HID 输入与图形登录
在 Phase 4 核心服务启动的基础上，验证系统服务、`WindowServer` 首帧和用户登录流程。

**图形后端决策（2026-12-18）**　Phase 5 已选定 [`reims-vgpu`](https://github.com/steelbrain/reims-vgpu) 作为 GPU 后端。接入工作从本阶段开始，与 `IOSurface` 共享和 Windows 窗口呈现同步推进。Phase 0 至 Phase 4 的无图形运行路径保持独立。

1. **IOSurface 与虚拟显示服务（`IOMobileFramebuffer`）**：
   - 在 `wsm-sessiond` 中实现 `IOSurfaceRoot` IOKit 用户客户端，基于 Win32 共享内存分配多平面/单平面像素表面（支持 `BGRA8` 及记录 `b3a8` 等 10 位格式），维护表面 ID（`IOSurfaceID`）的跨进程查找与引用计数。
   - 实现帧缓冲交换（Swap）通知与同步原语，确保呈现端读取完成前生产者不覆盖缓冲区。
2. **Windows 原生窗口宿主与 IOHID 输入**：
   - 创建原生 Win32 窗口（D3D12 / DXGI SwapChain 呈现），将 `IOSurface` 像素数据上传并显示到窗口客户区，独立处理硬件光标层。
   - 捕获 Windows 鼠标移动、点击、滚轮及键盘扫描码，转换为 macOS `IOHIDEvent` 结构体并投递至 IOKit HID 事件队列。
3. **接入 `reims-vgpu` 并验证 `WindowServer` 合成**
   - 确定上游版本及 Windows 构建方式，对接客体 IOKit 加速器请求、`IOSurface` 共享和帧同步。
   - 启动真实 `WindowServer` 与 `loginwindow`，记录加速器查询、`reims-vgpu` 处理图形请求及 Windows 窗口呈现首帧的日志。

#### Phase 5 集成测试范围

| 测试项 | 通过条件 |
|---|---|
| 完整系统服务集 | 使用固件原始作业清单及启动策略，解除 Phase 4 的三个作业限制和 `notifyd` 强制启动设置。逐项核对注册与运行状态，按需服务在触发后能响应，禁用或条件不满足的作业记录原因。 |
| 网络配置 | 通过 `configd` 和 SystemConfiguration 读取客体接口、地址与 DNS 配置。更改测试配置后，订阅者收到通知，重新查询的值与变更一致。应用联网和 Winsock2 桥接仍在 Phase 6 验证。 |
| 目录认证 | 通过 `opendirectoryd` 查询本地测试用户及所属组，确认正确密码能通过认证、错误密码被拒绝。 |
| `launchctl print` | 在同一客体会话内运行 `launchctl print system` 和 `launchctl print system/com.apple.notifyd`，两条命令均正常退出。核对服务标签、运行状态及运行中服务的 PID。 |
| 图形登录 | 在 Windows 窗口中用键鼠操作真实 `loginwindow`，以测试用户登录，确认进入该用户的图形会话，注销后返回登录界面。 |

**Phase 5 验收标准**

- 通过日志确认 `reims-vgpu` 参与首帧渲染。`WindowServer` 在 Windows 窗口内稳定显示 macOS 登录界面或基础桌面背景，移动鼠标时客体光标位置实时同步。
- 上述五项集成测试逐项通过并记录结果。首帧显示与图形登录分别验收。
- **2026-12-24 验证记录**　Windows x64 上使用本地 macOS 27.3（26C62，j313ap）固件完成全部五项 Phase 5 验收：完整系统服务集、网络配置、目录认证与 `launchctl print` 见[服务与网络实测](phase5-services.md)；图形登录通过[图形集成测试](../tests/phase5_graphics.rs)与 `reims-vgpu` / DXGI 验证，跳过首次登录设置向导后正常进入 `gui/501` Aqua 桌面，`WindowManager`、`Dock`、`ControlCenter`、`MenuBarAgent`、`SystemUIServer` 与 `Finder` 均正常拉起，顶部可见并可交互点击展开/关闭苹果菜单与 Finder 菜单栏，触发注销后销毁 `gui/501` 会话并返回新 `loginwindow` / `SecurityAgent` 登录界面。全工作区 `release` 常规测试同步通过。

---

### Phase 6：完整桌面交互与性能优化

图形桌面默认使用[三级服务策略](phase5-login-services.md)，保留精简和完整服务集作为对照。

实现可用的 macOS 桌面应用环境，并完成性能基准评估与编译器优化：
1. **桌面核心组件与网络/音频桥接**：
   - 跑通 `Dock`、`Finder`、`SystemUIServer` 与 `Terminal.app`；处理应用启动所需的 `LaunchServices` 与 `cfprefsd` 持久化配置。
   - 桥接 BSD Socket / `NECP` 至 Winsock2，使客体程序可访问网络；按需实现用户态音频输出桥接（WASAPI）。
2. **分层 JIT 编译器与缓存优化**：
   - 基于真实桌面负载的指令热点分析，推进自研分层编译或优化执行器后端（跨基本块寄存器分配、惰性 NZCV 计算、间接调用点内联缓存）。
   - 探索基于 `dyld_shared_cache` UUID 的跨进程只读翻译缓存共享，降低多进程启动冷开销。
3. **同宿主基准测试与文档沉淀**：
   - 在同一硬件上对比 WSM 与 QEMU TCG 用户态的执行吞吐、系统调用往返延迟、进程启动时间与桌面帧率。
- **Phase 6 验收标准**：
  - 在 Windows 窗口内通过 Dock 点击打开 Finder，拖动窗口无撕裂；打开 Terminal 执行命令并向桌面写入带时间戳的验证文件；完整关闭 WSM 会话并重新启动后，验证文件与哈希值完好保留。
