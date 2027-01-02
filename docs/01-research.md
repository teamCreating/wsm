# WSM 技术调研 · 在 x86_64 Windows 上运行 macOS 用户空间

2026-12-15 · [项目设计与验证计划](02-design.md) · [翻译器设计](03-translator.md) · [开发路线图](07-roadmap.md)

**WSM 采用用户态兼容层，把 Apple Silicon 版 macOS 的用户程序和系统服务放在 Windows 上运行。** 项目借鉴 iDroid 的内核服务分工，独立实现 AArch64 用户态执行、Darwin 接口和显示通路。不启动 XNU，不创建虚拟 Mac，也不依赖 reims-vGPU 的驱动、协议或构建系统。

目前从源码来看，iDroid 已经解决了 Mac 特有的启动与图形难题。但 WSM 还需要亲自验证两个核心问题：跨指令集翻译的实际开销，以及在没有现成 Metal 驱动的情况下，真实的 WindowServer 能否顺利合成桌面。（本轮调研仅做源码分析，尚未在 Windows 上实际运行 macOS。）

## 1. iDroid 如何运行 Mac 用户程序

以下分析基于 [iDroid 834398f](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/docs/architecture.md)。[设备配置](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/app/src/dev/idroid/panel/Device.java#L49-L52) 中包含 M1 MacBook Air（`MacBookAir10,1`），对应 macOS 27.2.1 构建 `26B131`。这里以该版本为对照样本，其他版本的兼容性需要单独确认。

1. **准备系统文件。** `fwprep` 处理映像、数据目录和服务配置。[Mac 专用准备逻辑](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tools/fwprep/macos.go#L1711) 和 [缓存适配](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tools/fwprep/cache.go#L649) 都涉及具体系统版本。复用 Apple 用户空间仍需记录哪些文件和行为受到调整。
2. **进入程序。** [进程装载代码](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/proc.cpp#L421-L480) 映射 dyld 共享缓存与 Mach-O 主程序，构造初始栈，加载 `/usr/lib/dyld`，把程序计数器设为 dyld 入口。Android 和 Apple Silicon 共享 AArch64 指令集，绝大部分用户指令可直接运行。
3. **处理内核请求。** [加载器](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/loader.cpp#L485-L487) 将部分 `svc #0x80` 改写为用户态快速调用。其余落在来宾地址范围内的系统调用由 Linux [seccomp 过滤器](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/signals.cpp#L1640-L1653) 触发 `SIGSYS`，再转入 [Darwin 分发器](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/trap.cpp#L63-L136)。分发器按调用约定处理 BSD 系统调用和 Mach 陷阱。
4. **维护跨进程状态。** iDroid 用 [fork](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/proc.cpp#L58-L71) 创建宿主进程，通过[共享内存](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/shm.cpp#L168-L171) 协调进程表、端口、消息和 IOSurface。以 [Mach IPC](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/ipc.cpp) 为例，同一端口在不同任务中可有不同名字。发送时要检查权利，传递描述符时要更新归属，接收方退出时还要处理未投递的消息和等待者。

## 2. Windows 上要重做什么

| 边界 | iDroid 的宿主条件 | WSM 需要验证的行为 |
|---|---|---|
| 执行 | Arm 主机直接执行用户指令 | 输入为 AArch64，输出为 x86_64。解码 `svc` 时保存来宾状态并交给 Darwin 分发器，不需要 Linux 信号机制 |
| 线程 | Arm 寄存器和 Linux 线程环境 | 独立维护来宾线程寄存器，核对 arm64e 指针认证、原子操作、内存顺序及异常恢复 |
| 地址空间 | [来宾页为 16 KiB](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/vm.h#L11-L18)，Mac 预留大地址范围 | 区分来宾页、Windows 宿主页和[地址分配粒度](https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/ns-sysinfoapi-system_info)。验证共享别名、写时复制、页权限和译码缓存失效 |
| 进程 | `fork` 继承地址空间和描述符 | [CreateProcessW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessw) 启动新程序。`posix_spawn`、`exec` 和 `fork` 的状态继承各有要求，需逐项验证 |
| 会话 | Linux 提供底层调度与同步 | `launchd`、XPC、登录会话及 WindowServer 依赖 Mach 消息、事件等待、工作队列和 IOKit 服务。单个程序成功退出只覆盖其中一小部分 |

## 3. 显示与 Metal 分开验证

iDroid 的 [Mac 图形构建脚本](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/scripts/build-gpu.sh#L135-L141) 会构建 `reims-graphics.bundle`。启用 GPU 时，[IOKit 注册加速器](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/iokit.cpp#L552-L567)，[图形宿主](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/gpu/README.md) 接收命令并通过 metal2vulkan 执行。照搬这部分会把外部驱动及通信协议一起引入 WSM。

独立实现的第一个可测对象是**已合成的一帧**。[交换缓冲区代码](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/iokit.cpp#L1785-L1797) 在没有 GPU 宿主和等待事件时可以直接提交画面。[Mac 帧缓冲设置](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tools/fwprep/macos.go#L1980-L1985) 说明双平面 10 位 `b3a8` 与单平面显示器之间存在格式限制。可以先让测试进程写入共享 BGRA8 图案，检查另一进程呈现后的像素、行距、同步和资源释放。

**谁来生成这帧仍是独立问题。** [加载器](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/loader.cpp#L648-L657) 明确区分了 macOS 与 iOS 的 QuartzCore 适配。iOS 能用 CPU 渲染，并不意味着 macOS 的 WindowServer 离开 Metal 设备后也能出图。需要记录真实会话查询的 IOKit 服务、首次失败的调用及是否产生有效 IOSurface，据此判断是否要补充图形设备、资源管理、着色器执行或同步功能。同样，Windows 窗口能显示测试图案，也只说明呈现链路通畅，不代表已经支持任何 Metal 特性。

## 4. 性能证据与历史旁证

[TCG](https://www.qemu.org/docs/master/devel/tcg.html) 是 QEMU 的动态翻译框架。[此前的 Windows 贡献者报告](https://github.com/steelbrain/reims-vgpu/pull/203) 采用整机模式，翻译范围包括内核和驱动，并处理虚拟设备。[上游说明](https://github.com/steelbrain/reims-vgpu/blob/aa9938785424748db8c74f6fda71510e345581b5/docs/qemu.md#L3692-L3734) 引用的是同一份结果。该记录仅作历史旁证，WSM 无需复现这套环境。

WSM 只翻译用户态代码，减少了翻译范围，但会付出兼容层调度、跨进程通信和内存管理的成本。应在同一主机和固定负载下，分别测量首次翻译、缓存命中后的执行、系统调用往返、跨进程消息延迟及连续帧时间。整机截图和 iDroid 同指令集运行的帧率都无法预测这些数值。

上轮本机预检环境为 Windows 11、Ryzen 5 5600、15.9 GiB 可见内存、RX 6750 GRE 10 GB。驱动报告 Vulkan 1.4.315，覆盖了当时核对的 [metal2vulkan 布尔特性清单](https://github.com/steelbrain/metal2vulkan/blob/a8ff253277bad736023ab2a0365fe148d4fb28c9/crates/metal2vulkan-runtime/src/floor.rs)。不过这次只做了静态特性枚举，还没有实际创建设备、跨进程共享资源或执行渲染，这份清单也不等于 WSM 的最低硬件要求。

[Apfelkern](https://github.com/m1ga/apfelkern) 记录了 x86_64 Linux 上的 Intel macOS 会话，[树莓派移植](https://github.com/yrlmz14/MacOS-on-Raspberry-Pi) 记录了 ARM64 Linux 上的软件 Vulkan 路径，两者都没有涉及 Windows x64 上的 AArch64 转译。

## 5. 许可与材料来源

[iDroid 主体许可](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/README.md#L181-L198) 为 GPL-3.0-or-later，部分第三方代码另有条款。WSM 参考架构和可观察行为，独立编写实现，记录所依据的接口、版本与测试结果。后续若引入代码或二进制依赖，须逐项核对许可与分发义务。

Apple 系统文件不随 WSM 分发，但**官方 macOS Apple Silicon IPSW 固件是 WSM 正式运行的必需前置输入资产**。参考 iDroid `tools/fwprep` 流程，WSM 通过离线本地预处理（AEA 解密 + APFS 只读镜像提取 + `dyld_shared_cache` rebase 与指令适配 + IOKit 注册表编译 + 可写 `Data` 卷初始化）从用户自备 IPSW 构建运行时根目录。自备固件只解决文件获取来源，具体的适用硬件、使用场景和再分发权限需自行对照相应版本和地区的 [Apple 软件许可协议](https://www.apple.com/legal/sla/) 确认。
