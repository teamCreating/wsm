# iDroid 替 WSM 省下哪些工作

[总体架构](02-design.md) · [执行器取舍](05-tradeoffs.md) · [参考版本 834398f](https://github.com/tiann/iDroid/tree/834398f123d02d449437b4c7cfeef511346d1b64)

[苹果菜单与 Finder 菜单延迟研究](phase5-menu-latency.md#3-从-idroid-核对匿名页回收)对照了 iDroid 与 WSM 的 `madvise` 处理，列出 26C62 固件实际发出的回收请求和 Windows 上的实现边界。

**最大收益在于提前知道要观察什么、哪些边界最容易出错，以及什么结果可以拿来验收。** WSM 可以把一部分开放式排查改成有明确输入和预期结果的工作。这里的评估以 WSM 独立实现为前提，不打算直接引入 iDroid 的 GPL 代码、脚本或测试数据，因此也很难把省下的工作量折算成具体的完成百分比。

## 1. 可沿用的研究成果

| 领域 | 省下的探索 | WSM 仍要回答的问题 |
|---|---|---|
| Mac 系统准备 | [设备样本](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/app/src/dev/idroid/panel/Device.java#L49-L52)提供机型、构建号和系统组件线索。[准备过程](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tools/fwprep/macos.go#L1713)描述了数据目录和桌面会话所需状态 | 目标构建的文件、路径、符号链接与元数据如何在 Windows 保存和验证 |
| 程序装载 | [启动流程](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/proc.cpp#L421-L480)给出了主程序、共享缓存、初始栈和 dyld 入口的关系 | 统一地址空间、映射权限、缓存重定位与 arm64e 认证如何配合第三方执行器 |
| Darwin 接口 | [调用分派](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/trap.cpp#L63-L136)和 [Mach IPC](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/ipc.cpp)指出参数、错误路径、对象与生命周期 | 如何在 Windows 上保持跨任务所有权、阻塞、超时和退出清理的一致性 |
| 服务依赖 | [核心服务与裁剪说明](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tools/fwprep/macos.go#L534-L565)能帮助区分启动即需、按需启动和可暂缓的服务 | 在选定版本上，哪些服务真的影响当前启动阶段。保留调用方、服务名和第一条未完成的请求 |
| 显示与输入 | [显示服务注册](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tools/fwprep/macos.go#L331-L353)、[桌面与光标交换](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/iokit.cpp#L3639-L3706)及像素格式已有实例 | Windows 共享表面、键鼠事件与呈现仍需独立实现。缺少 Metal 设备时 WindowServer 是否会出帧还要验证 |

例如，iDroid 维护者记录了 macOS 27 的部分设置面板会等待特定服务的 XPC 回复。删掉这些服务会使面板挂起，保留其 Mach 服务注册并允许按需启动可以避免这项问题。WSM 在遇到相似停顿时，可以先查服务注册、请求与回复，再考虑 CPU 或图形性能。不过这份裁剪清单对应的是特定版本，不能直接当成所有 macOS 版本的通用最小依赖。

## 2. 可以转成验收标准的证据

[ABI 测试说明](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tests/abi/README.md)记录了在真实 Mac 上采集 XNU 行为、再与 iKernel 对照的方法。固定版本有 26 对探针与预期记录，扣去结束标记共 594 条观测。另有 [14 条已知差异](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tests/abi/deviations.txt)。WSM 已在 [Phase 3 ABI 测试](../tests/phase3_abi.rs)中独立复现端口集和信号量共 63 条 macOS 观测，其余探针不在本轮验收范围。版本敏感项须注明来源，按目标构建重新确认。

| 场景 | 可用的独立验收事实 | 工程影响 |
|---|---|---|
| [端口集](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tests/abi/expected/portsets.txt) | 同一端口加入两个集合后，状态字段仍为 1。重复加入返回 11，重复移除返回 12 | 成员关系要能表示多个集合，状态字段不能直接返回集合数量 |
| [用户事件](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tests/abi/expected/kquser.txt) | 注册时带 EV_CLEAR，两次轮询得到 1、0。仅更新时添加该标志，得到 1、1 | 注册和更新必须分别测试 |
| [信号量](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/tests/abi/expected/semaphore.txt#L45) | 重复销毁时 Mac 记录为 268435466，iKernel 记录为 15 | 要区分消息发送阶段与对象处理阶段的失败。优先核对目标 XNU 的行为 |

另有 [BSD 与 Mach 名称表](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/gen/trap_names.inc)和 [MIG 消息表](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/gen/mig_names.inc)。固定版本有 457 个命名 BSD 槽位、62 个命名 Mach 槽位和 367 个 MIG ID。MIG 表中仍有 7 项名称是未展开的宏。按子系统和编号核对，保留缺项与冲突。这些名称表主要用来辅助日志诊断，不能拿来推算实际已实现的功能量或启动所需的最小接口集。

## 3. 正式实现时如何分工

第一轮可让三个子代理各交付一份互不覆盖的成果。主代理先确定目标构建、来源优先级和验收记录格式，再审核冲突。以下是未来工作分配，本轮不执行。

| 负责人 | 可独立交付的内容 | 验收方式 |
|---|---|---|
| 子代理 A | 从对应 XNU 的 syscall 表、Mach 陷阱表与 MIG 定义整理编号索引 | 逐项可追溯到来源和版本。报告条件编译、编号空洞、未展开宏和重复名称，禁止按名字合并 |
| 子代理 B | 将 ABI 观测按前置状态、动作、可观察结果、版本差异分类，优先端口集和用户事件 | 18 条端口集观测、4 组事件观测分别可追溯。将 iKernel 特例与 Mac 结果分列 |
| 子代理 C | 整理 Mac 服务依赖和显示条件，记录服务名、请求方、触发方式、缺失症状与证据 | 每条都区分源码事实、上游实测和 WSM 推断。未确认的依赖保持未知 |
| 主代理 | 维护线程状态、地址空间、任务与权利、阻塞与恢复的共同规则，审核集成 | 同一次请求的权限检查、入队、接收、退出和回收可以连贯解释。每个可变对象有确定的负责人 |

接口确定后，可继续并行分配结构体布局、常量、错误码、消息编解码和单项事件测试。涉及等待者唤醒、发送权转移、映射失效的变更由同一负责人整合。实现者不能自行修改验收记录来消除差异。

## 4. 哪些职责必须留在 WSM

| 模块 | 负责的状态和行为 | 不向其他模块暴露的细节 |
|---|---|---|
| 程序装载与地址空间 | 映像、客体页权限、共享对象、别名和映射版本。取指、普通读取和系统调用查同一份权限 | Windows 页分配策略、执行器的映射句柄 |
| 执行器适配 | 运行指定线程，报告系统调用、故障、暂停和未支持指令。提供故障 PC、恢复位置与已完成的状态变化 | Unicorn 回调和寄存器编号。首阶段只验证一个可运行线程 |
| 任务与调度 | 线程寄存器、等待原因、取消、恢复和退出。阻塞时释放执行权 | 宿主具体线程、等待对象和唤醒实现 |
| Darwin 服务 | 按 ABI 解释调用，处理 BSD 文件描述符、错误码、Mach 请求与返回状态 | 具体执行器及 Windows 句柄值 |
| 会话与跨任务对象 | 管理端口对象、任务内名称、队列、共享内存引用和死亡通知 | 跨进程传输方式。先验证对象语义，再决定是否用共享队列提速 |
| 显示与输入 | 跟踪 IOSurface 来源、格式、帧序号、同步、回收和 IOHID 事件 | 宿主窗口、D3D12 资源与设备实现 |

iDroid 的同架构执行、Linux 系统调用拦截、fork 与共享内存实现都依赖其宿主条件。它的 [Mac 图形插件构建](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/scripts/build-gpu.sh#L135-L141)还依赖 reims-vGPU。WSM 需要自行解决跨指令集执行、Windows 多进程语义和独立图形后端。第三方执行器最多承担第一部分中的指令执行工作。
