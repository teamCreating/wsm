# Darwin 兼容层

[项目设计与验证计划](02-design.md) · [AArch64 转译器](03-translator.md) · [实现与单元测试](../src/darwin.rs)

Phase 2 的 [DarwinProcess](../src/runtime.rs) 使用统一的 16 KiB `VmSpace` 和 Dynarmic 执行真实 CLI。它实现了单进程启动所需的 BSD 调用、Mach 陷阱和一部分同步 MIG 请求。[集成测试](../tests/macho_loader_and_mig.rs) 使用客体 SVC 检查 `mach_msg2_trap`。装载器在 `apple[]` 中以 WSM 扩展键 `dyld_shared_cache_uuid` 提供缓存标识。

第 1 至 3 节记录 Phase 0 的差分测试模型，第 4 至 8 节介绍真实程序使用的会话和运行时。差分模型中的每个 `Darwin` 实例只表示一个任务。它拥有两条标准输出缓冲区和一张端口表，使用调用方提供的 `Cpu` 和 `Memory`。可在仓库根目录运行 `cargo test --lib darwin` 复核差分模型。这些单元测试直接操作寄存器和内存。

## 1. 调用入口与返回值

执行器先把 PC 推到下一条指令，再调用 `Darwin::svc`。只识别 `svc #0x80`，其他立即数报告执行错误。`x16` 低 32 位按有符号整数解释，负数选择 Mach 陷阱，BSD 调用取低 16 位编号。`x16` 为零时，BSD 编号改取 `x0`，参数从 `x1` 开始。

| BSD 编号 | 已实现行为 |
|---|---|
| 1 · `exit` | 把退出码交还执行器，由它结束本次运行 |
| 4 · `write`，397 · `write_nocancel` | 文件描述符 1、2 分别写入 `stdout`、`stderr`。检查长度与来宾地址，返回写入字节数。尚无阻塞和线程取消 |
| 20 · `getpid` | 返回测试用的固定 PID 100 |

正常返回时，BSD 把结果放在 `x0` 并清除 NZCV 的 C 位。失败时置 C 位，`x0` 返回正的 Darwin 错误码。两种情况都清零 `x1`。无效描述符、越界访存、长度超过 `INT_MAX`、未知调用分别返回 `EBADF`、`EFAULT`、`EINVAL`、`ENOSYS`。Mach 只改 `x0`，保留标志位，未实现的陷阱返回 `KERN_NOT_SUPPORTED`。

编号与调用约定参考 Apple XNU 固定提交 `f6217f8` 的 [BSD 调用表](https://github.com/apple-oss-distributions/xnu/blob/f6217f891ac0bb64f3d375211650a4c1ff8ca1ea/bsd/kern/syscalls.master)、[ARM64 返回路径](https://github.com/apple-oss-distributions/xnu/blob/f6217f891ac0bb64f3d375211650a4c1ff8ca1ea/bsd/dev/arm/systemcalls.c#L468-L531) 和 [Mach 陷阱表](https://github.com/apple-oss-distributions/xnu/blob/f6217f891ac0bb64f3d375211650a4c1ff8ca1ea/osfmk/kern/syscall_sw.c#L122-L186)，具体细节与目标系统版本可能存在细微出入。

## 2. 端口名与权利

端口名是当前任务内的 32 位值。本版按顺序分配，不复用已经释放的名字。涉及目标任务的操作只接受有效的自身任务端口。

| 陷阱 | 本版范围 |
|---|---|
| -26 · `mach_reply_port` | 每次创建带接收权的新端口 |
| -27、-28、-29 | 分别取线程、任务、宿主自身端口。同一对象重复获取时增加发送权的用户引用计数 |
| -16 · `allocate` | 创建接收权、端口集或失效名称。只保留端口集的名称与类型 |
| -21 · `insert_right` | 仅支持同名 `MAKE_SEND`（20）与 `COPY_SEND`（19） |
| -18 · `deallocate`，-19 · `mod_refs` | 释放一次发送权或失效名称引用，或按指定类型调整引用计数 |
| -76 · `type` | 向来宾内存写入 32 位权利掩码 |

例如，端口既有接收权又有两个发送引用。执行 `mod_refs(RECEIVE, -1)` 后，队列随接收权销毁，原名保留两个失效引用。两次 `deallocate` 后查询该名称会返回 `KERN_INVALID_NAME`。参见 [端口类型](https://github.com/apple-oss-distributions/xnu/blob/f6217f891ac0bb64f3d375211650a4c1ff8ca1ea/osfmk/mach/port.h) 与 [端口操作](https://github.com/apple-oss-distributions/xnu/blob/f6217f891ac0bb64f3d375211650a4c1ff8ca1ea/osfmk/ipc/mach_kernelrpc.c)。

## 3. 同任务消息

`-31` 对应 `mach_msg_trap`。`x0` 至 `x6` 依次为缓冲区地址、选项、发送长度、接收容量、接收端口名、超时值及通知端口。支持发送（1）、接收（2）和先发后收（3）。发送阶段完成后，接收失败不会撤回发送。

- 发送只接受 `COPY_SEND`，要求 24 字节头、总长按 4 字节对齐，回复端口和 voucher 均为零。长度以陷阱参数为准。每条最多 64 KiB，每端口最多 5 条，先进先出。
- 接收时把目的端口名写入 `msgh_local_port`，`msgh_remote_port` 清零，`msgh_bits` 变为 `17 << 8`。消息 ID 与正文保持原样。24 字节头加 4 字节正文的 `msgh_size` 为 28，另有 8 字节格式 0 尾部，接收容量至少要 36 字节。容量不足返回 `MACH_RCV_TOO_LARGE` 并消费该消息。
- 零超时发送用 `0x11`，零超时接收用 `0x102`。队列满或空时分别报告发送或接收超时。未指定超时且必须等待时返回 `KERN_NOT_SUPPORTED`。非零定时等待、通知、复杂描述符、附带权利和其他选项均未实现。

可用单元测试 `inline_messages_are_copied_and_received_in_order` 检查队列寿命。先发送一条消息，再修改源缓冲区并发送第二条。第一次接收应读到修改前的正文。随后释放最后一个发送引用，只要接收权仍在，第二条消息就能正常读出。再次接收时，零超时请求应立即报告队列为空。

协议字段与错误码见 [XNU message.h](https://github.com/apple-oss-distributions/xnu/blob/f6217f891ac0bb64f3d375211650a4c1ff8ca1ea/osfmk/mach/message.h)。以上长度和队列限制描述 WSM 当前实现。

## 4. Phase 3 会话与端口生命周期

[会话服务](../src/session.rs)通过本机回环连接收发有长度上限的控制消息，启动时为会话生成随机令牌。每个连接对应一个任务，服务端分配客体 PID 和独立的端口名称表。单命令模式下，`wsm run` 在父进程托管服务，通过 Windows 的 `std::process::Command` 创建工作进程。多任务模式由宿主调用 `Session::start` 启动独立的 `wsm-sessiond`，再用 `Session::configure` 向各工作进程提供连接信息。Phase 3 测试使用 `publish` 和 `lookup` 交换初始发送权。客体 `launchd` 使用第 8 节的引导端口。

[端口内核](../src/ipc/kernel.rs)持有任务和端口对象。发送时根据当前任务的权利解析目的地、回复端口和端口描述符。权利变更与消息入队一起生效。端口集可以重叠，接收时选择各成员队首中最早入队的消息，并返回实际成员名。接收方写入客体内存失败时，服务端回收此次交付的权利。断连检测和阻塞等待分别运行，工作进程遭到强杀时，服务端仍可清理队列、递归销毁队列里的接收权、唤醒等待者，并向登记方发送 `MACH_NOTIFY_DEAD_NAME`。

复杂消息的内联端口描述符和 OOL 端口数组都支持死名 copyin。死名按 `COPY_SEND` 传递时保持死名引用数，按 `MOVE_SEND` 或 `MOVE_SEND_ONCE` 传递时消费一个引用。接收消息中的端口槽位为 `MACH_PORT_DEAD`，其接收处置分别为 `PORT_SEND` 或 `PORT_SEND_ONCE`。对死名执行 `MOVE_RECEIVE`、`MAKE_SEND`、`MAKE_SEND_ONCE` 仍返回 `MACH_SEND_INVALID_RIGHT`。内核侧 `mach_port_extract_right` 等操作也继续拒绝死名。

[共享映射](../src/shared.rs)使用具备随机名称的 Windows 文件映射。控制消息携带映射引用，客体只看到自己地址空间里的指针。Mach OOL 数据在发送时创建字节快照，包括使用 `MACH_MSG_VIRTUAL_COPY` 的整页数据。接收方打开映射并确认后，服务端释放中转引用。双方后续写入互不影响。

需要双向共享时，发送方通过 `mach_make_memory_entry_64` 导出共享内存端口，接收方通过 `mach_vm_map` 映射它。使用 `MAP_MEM_USE_DATA_ADDR` 时，端口记录首个数据字节相对于页首的偏移。接收方指定 `VM_FLAGS_RETURN_DATA_ADDR` 时，映射覆盖偏移和请求长度所需的完整页面，返回值指向数据首字节。参见[内存条目测试](../tests/phase5_memory_entry.rs)。

[Mach 分派](../src/runtime/mach.rs)处理 `mach_msg`、`mach_msg_overwrite` 和 `mach_msg2`。用户端口按队列收发，内核端口按同步 MIG 处理。支持常用主机和任务信息、时钟、信号量、匿名 VM 分配与映射、同任务重映射。内联消息上限为 64 KiB，默认队列长度为 5。尚未提供延迟内核回复、跨任务任意地址重映射或完整 voucher 支持。

## 5. 客体线程与工作队列

[线程调度器](../src/runtime/threads.rs)为同一任务中的客体线程保存独立的 ARM64 寄存器、TLS 和 Mach 线程端口。每个任务使用一个虚拟 CPU，在系统调用返回或 Dynarmic 时间片耗尽时轮转。等待 Mach 消息、信号量或 `kevent` 时，其他就绪线程仍能运行。组合收发进入接收阶段后，重试时只等待回复。进程内的 `ulock` 使用独立的等待队列。

[进程内 `psynch` 等待队列](../src/runtime/psynch.rs)处理互斥锁、条件变量和读写锁的慢路径。读写锁按 libpthread 保留的序号分配锁，一次唤醒排在下一写者之前的读者。如果线程尚未入队，解锁请求保留到对应的等待者抵达。

`bsdthread_register` 记录 libpthread 的普通线程入口、工作线程入口及线程专用数据偏移。`bsdthread_create` 支持自定义栈和带保护页的运行时分配栈。`workq_kernreturn` 可申请工作线程、交还线程并复用原栈。工作队列和工作循环可直接投递 `kevent_qos_s`，工作线程也可在返回时提交变更列表。同一工作循环按次串行投递。`NOTE_WL_SYNC_WAIT` 和 `NOTE_WL_SYNC_WAKE` 按工作循环编号和事件标识匹配等待者，允许唤醒请求先到。

目前每个任务最多容纳 128 条线程，QoS 只传递基础优先级，暂不支持挂起创建和跨进程共享锁。`pthread_kill` 可中断目标线程的 `sigsuspend`，尚未实现完整的信号处理程序调用约定。验证用例见 [phase4_threads](../tests/phase4_threads.rs)。

## 6. 事件队列

[事件分派](../src/runtime/events.rs)将 `kevent`、`kevent64`、`kevent_qos` 和 `kevent_id` 的客体结构转换为同一组注册项。`dup` 复制的队列描述符共享注册项。队列支持文件读写、定时器、用户触发、进程映像替换（`NOTE_EXEC`）与退出（`NOTE_EXIT`）以及 Mach 端口消息。Mach 事件可以返回就绪的端口名，也可以将消息直接写入客体缓冲区。缓冲区过小时保留队首消息供重试。

等待期间，调度器可切换至其他客体线程，并保留原调用的超时起点。没有其他线程可运行时，运行时使用 Windows 可等待计时器。文件、会话端口和进程状态仍需轮询，单次等待最长为 5 毫秒。验证用例见 [phase4_events](../tests/phase4_events.rs)。

## 7. 文件与进程派生

[GuestVfs](../src/vfs.rs) 从只读 `rootfs/` 和 `fsmeta.bin` 读取系统文件。客体 `/private/var`、`/private/tmp`（含 `/tmp` 别名）、`/Users` 和 `/Library/Preferences` 的写入落在当前会话的可写卷中。普通命令行默认使用运行目录的 `Data/`，`WSM_DATA_DIR` 可覆盖该路径。图形会话按[启动入口](../README.md#数据存放位置)选择独立的持久目录。通过 `/System/Volumes/Data` 访问这些目录时，仍使用相同的文件 ID 和可写卷内容。合并视图中的 `stat` 和普通文件属性查询返回 System 的逻辑设备 ID。`statfs` 和显式查询物理设备的调用可区分 System 和 Data。`F_GETPATH` 和 `fsgetpath` 默认返回合并后的路径。`F_GETPATH_NOFIRMLINK` 和启用 `FSOPT_NOFIRMLINKPATH` 的 `fsgetpath_ext` 可返回 Data 卷下的路径。

新建的客体符号链接使用 Windows 文件的 `:wsm.symlink` 数据流，运行目录所在卷需支持备用数据流。运行时支持文件描述符关闭时机标志 `FD_CLOEXEC`，也支持 `guarded_open_np` 和对应的写入、关闭操作。guard ID 暂未强制校验。

[fileport](../src/ipc/kernel/fileport.rs) 通过 Mach 发送权交付文件描述符。对于普通文件，会话服务保留 Windows 句柄的副本，接收方取得同一个已打开文件的句柄，共享文件位置。即使原路径被替换或发送进程退出，接收方仍能访问原文件。`shm_open` 的名称仅在会话内可见，`shm_unlink` 后已有描述符和共享映射仍有效。参见[文件测试](../tests/phase4_files.rs)。

[进程派生](../src/runtime/spawn.rs)按顺序应用 `open`、`close`、`dup2`、`inherit`、`fileport_dup2`、`chdir` 和 `fchdir` 等文件动作。普通 `posix_spawn` 创建新工作进程，通过管道传递客体参数和环境，并凭一次性票据从会话服务取得父任务准备的特殊端口与注册端口。`execve` 与带 `POSIX_SPAWN_SETEXEC` 的调用在当前进程内替换映像，保留客体 PID，重建地址空间、线程和事件队列。加载失败时保留原映像和描述符表。父进程可通过 `wait4` 收取退出码，资源使用量目前以零填充。参见[派生测试](../tests/phase4_spawn.rs)。

## 8. 核心服务启动与查询

当新会话的首个任务装载 `/sbin/launchd` 时，会话服务将其映射为客体 PID 1。运行时通过 `sysctl` 和 `sysctlbyname` 提供一组预设的 Darwin 版本、硬件型号、CPU 数及页大小等信息。宿主已经准备好系统文件和可写数据目录，客体没有原始块设备，因此 `kern.netboot` 返回 1，选择无盘启动路径。

启动时，运行时将固件自带的 `Search.plist` 和 `Contacts.plist` 复制到 `Data/Library/Preferences/OpenDirectory/Configurations`，已有文件保持不变。仅当本地用户和组目录都为空时，才从固件的 `DefaultLocalDB` 初始化这两类记录。

[默认核心服务配置](../src/runtime/boot.rs)只作用于 PID 1 的 `/sbin/launchd`。运行时过滤 `/System/Library/xpc/launchd.plist` 中的系统作业和 `LaunchDaemons` 目录枚举，保留 `com.apple.notifyd`、`com.apple.configd`、`com.apple.opendirectoryd`，并在临时 plist 中为 `notifyd` 设置 `RunAtLoad`。其他进程仍读取原始配置。每个作业都需要独立的 Windows 工作进程，限制作业数量可避免在启动时耗尽宿主内存。

`launchd` 通过 `xpcproxy` 启动服务。同一会话中由宿主直接接入的客户进程继承引导端口。当 PID 1 清空自己的引导端口槽位时，会话服务使用其第一个注册端口。由 `posix_spawn` 创建的子进程则接收父进程准备的端口快照。Mach 消息可附带发送方的审计信息。若服务为接收权登记了备用端口，服务退出时可通过 `MACH_NOTIFY_PORT_DESTROYED` 将接收权和队列交还登记方。

[固件测试](../tests/phase4_firmware.rs)在同一会话中启动独立的 `notifyutil`。它通过 XPC 向 PID 1 查询 `com.apple.system.notification_center`，取得发送权后通过 Mach 消息与 `notifyd` 交互。测试保留一个注册令牌，在写入、读回状态后发布并接收一次通知。最后一个令牌注销后，服务可丢弃该名称的状态。该检查覆盖启动、服务查询、通知往返与进程存活。[独立的服务查询测试](phase5-services.md#launchctl-查询)在客户端使用本地文件查询用户的条件下，已验证 `launchctl print system` 和 `launchctl print system/com.apple.notifyd`。会话结束时，Windows 作业对象负责回收仍在运行的工作进程和后代，见[会话测试](../tests/phase4_session.rs)。运行命令见[启动与 XPC 测试](testing.md#启动与-xpc)。
