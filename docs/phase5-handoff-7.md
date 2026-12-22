# Phase 5 交接记录 7（Data 卷主目录修复、`psynch` 读写锁补齐与 IPC `MACH_SEND_INVALID_RIGHT` 定位）

更新于 2026-12-22。承接[交接记录 6](phase5-handoff-6.md)，早期记录见 [1](phase5-handoff.md)、[2](phase5-handoff-2.md)、[3](phase5-handoff-3.md)、[4](phase5-handoff-4.md)、[5](phase5-handoff-5.md)。工作区为 Windows x64 上的 `E:\wsm`，分支 `main`，基线 `697e412`，客体为 macOS 27.3（26C62，j313ap）。

**Phase 5 尚未通过验收。** 本轮已清理记录 6 遗留的两处 `WSM_DEBUG_MENUBAR` 临时探针，并先后解决两处关键阻塞：（1）修复 `/System/Volumes/Data` 挂载视图、逻辑设备号与 `fsgetpath_ext` 参数，消除了 Finder 主目录 `ENOENT` 及模态警告弹窗；（2）补齐进程内 `psynch` 读写锁慢路径（syscall `306..=308`），消除了 Finder 在 `libsystem_pthread` 中的连续崩溃。目前登录页与桌面可稳定到达 `gui/501`，但**左上角应用菜单栏仍未出现，各轮均停在 `Submitted` 阶段，未发出注销快捷键**。新暴露的核心阻塞为 Mach IPC 拒收含 `Right::Dead` 的消息体端口描述符并返回 `MACH_SEND_INVALID_RIGHT`（`0x1000000a`），已导致 `WallpaperAgent` 与 `Finder` 在 `libxpc` / `BoardServices` 路径断言崩溃，并在 `login30` 中于 `ControlCenter` 抓到直接拒收日志。

来源为 Codex 对话 `01a2992f-b6fe-7820-aee7-0e212d1d5dba`（2026-12-21 23:19 至 2026-12-22 00:48，本地完整记录为 `C:\Users\linyushu520\.codex\sessions\2026\12\21\rollout-2026-12-21T23-19-30-01a2992f-b6fe-7820-aee7-0e212d1d5dba.jsonl`，9.44 MB / 1,814 行）。该会话于 00:42:54 在检查 `src/ipc/kernel.rs` 与 `src/ipc/kernel/queue.rs` 时因 `cyberPolicy` 风控拦截中止，后台运行的 `login30` 于 00:48:30 超时退出。下文结合会话记录、已落盘的 `login26`–`login30` 日志与帧图以及当前工作区代码整理核实；交接整理期间未重新启动固件或跑 Cargo 测试。

## 一、验收现状和本轮实测现场

按[路线图的 Phase 5 验收标准](07-roadmap.md#phase-5系统服务显示输出hid-输入与图形登录)，完整服务集、网络配置、目录认证、`launchctl print` 四项仍沿用记录 5 的 `regression22-*.log` 基线；最终代码定稿后需全量串行复测。本轮共进行 5 次冷启动图形测试（均在 `E:\wsm\target\phase5\` 留存日志与帧图，UTF-8 编码）：

| 轮次 | 条件与改动 | 呈现 / 6 点光标延迟 | 登录提交 → `gui/501 Running` | 主要观测与结果 |
|---|---|---|---|---|
| `login26-20261221-232751` | 2100 s，初版 Data 挂载 + 全 System 卷改报 `GUEST_DEV_DATA` | PID 131 L1525 首帧（仅 1 帧） | 未出现登录页 | 长时间停在纯色首帧，超时前人工中止（`0xffffffff`）；随即撤回全 System 卷设备号改动 |
| `login27-20261221-234028` | 1030 s，收窄改动 + `WSM_TRACE_IMAGE=Finder` | PID 132 L1546 首帧，第 6698 帧大面积内容；中位 34.85 ms，最大 52.50 ms | 382.30 s → 422.51 s（`UserEventAgent-Aqua` PID 167） | 捕获 Finder[187] 查 `/Users` 后跳 `/System/Volumes/Data` 并查 `/System/Volumes/Data/wsmtest` 的完整跟踪，同时暴露 `fsgetpath_ext` 参数错误；取证后人工中止（`0xffffffff`） |
| `login28-20261221-235325` | 2100 s，正式条件，修复合并逻辑设备号与 `fsgetpath_ext` | PID 132 L1539 首帧，第 6951 帧大面积内容；中位 23.66 ms，最大 34.63 ms | 417.00 s → 457.01 s（PID 167） | **主目录报错与警告弹窗消失**；等待菜单 6 次。`WallpaperAgent[197]` 于 L109647 撞 `libxpc` `0x1000000a`；Finder[187/237/259] 连续 3 次在 `pc=0x18058c4e4`（读写锁慢路径）崩溃重启；定位后人工中止（`0xffffffff`） |
| `login29-20261222-001209` | 2100 s，正式条件，补齐 `psynch` 读写锁（306–308） | PID 132 L1542 首帧，第 6510 帧大面积内容；中位 35.97 ms，最大 55.76 ms | 368.77 s → 408.88 s（PID 167） | **原 `0x18058c4e4` 读写锁崩溃消失**；等待菜单 4 次。Finder[187] 运行近 4 分钟后于 L128614 在 `pc=0x184bc4bd8` 撞 `libxpc` `0x1000000a` 崩溃并重启为 PID 242；定位后人工中止（`0xffffffff`） |
| `login30-20261222-002905` | 1050 s，加入 IPC 发送拒收诊断打印（无环境变量开关） | PID 132 L1547 首帧，第 6486 帧大面积内容；中位 33.36 ms，最大 58.85 ms | 365.98 s → 405.60 s（PID 167） | 等待菜单 9 次，L161037 于 1050.97 s 超时 `FAILED`（`Submitted { agent: 157 }`）。本轮 Finder[189] 未发生异常退出；`ControlCenter[183]` 在 L133717–133720 触发 4 条 `send body rejected ... right=Some(Dead(1))` |

注：`login27`、`login28`、`login29`、`login30` 中 `iconservicesagent`（PID 214）均正常启动一次，未复现早期反复崩溃；`MenuBarAgent` 在 `loginwindow` 域注销后均于 `gui/501` 域正常拉起（PID 184/185）。

**目视复核**（以下路径位于被 Git 忽略的 `target/phase5/`）：

- [login28 登录页 007163](../target/phase5/login28-20261221-235325-frames/wsm-29848-frame-007163.png)：金门大桥壁纸、顶部时钟、`WSM Test` 账户与空密码框完整。
- [login28 桌面 008896](../target/phase5/login28-20261221-235325-frames/wsm-29848-frame-008896.png)、[login29 桌面 007834](../target/phase5/login29-20261222-001209-frames/wsm-7072-frame-007834.png) 与 [login30 末帧 008929](../target/phase5/login30-20261222-002905-frames/wsm-17080-frame-008929.bmp)：蓝绿渐变桌面、右上状态区与底部 Dock 均正常显示，**Finder 主目录异常警告弹窗已彻底消失**；但左上角应用菜单栏仍然完全空白，Dock 上仍有部分应用图标呈白色禁止符或问号。
- 按 [`menu_visible`](../tests/phase5_graphics.rs#L670) 重算 1920×1080 原始 BMP：`login28`（008410、008896、009115）、`login29`（007834、008318）与 `login30`（007845、008929）顶部 27 行五分区边缘计数全部为 `[0, 0, 0, 0, 0]`，与画面一致。

## 二、本轮已解决的问题与回归结果

### 1. 清理 `WSM_DEBUG_MENUBAR` 临时探针

记录 6 提到的 `src/runtime/spawn.rs`（注入 Finder/MenuBarAgent 环境变量与 stderr 重定向）与 `src/runtime.rs`（AMFI call 90 临时分支）均已移除。检查 `rg -n WSM_DEBUG_MENUBAR src tests` 无任何残留。

### 2. 修复 Finder 主目录路径与 Data 卷身份不一致

`login27`（`WSM_TRACE_IMAGE=Finder`）复现了记录 6 中的路径丢失过程：Finder 查询 `/Users` 的设备号、完整路径与挂载状态后，由于 `/Users` 对外暴露的是物理 Data 设备号且 `statfs64` 将 Data 挂载点报在 `/System/Volumes/Data`，Finder 把 `/Users` 误判为 Data 卷根目录，随后剥掉 `Users` 直接访问 `/System/Volumes/Data/wsmtest`（`login27` L199117 起多次命中）并收到 `ENOENT`。同时跟踪还暴露了 `fsgetpath_ext`（syscall 427）的选项参数解析问题。

本轮改动将“合并根逻辑视图”与“物理挂载视图”分离（先期 `login26` 曾将整个 System 卷映射到 `GUEST_DEV_DATA` 导致卡纯色首帧，已撤回）：

1. **VFS 挂载别名与逻辑设备号**：[`src/vfs.rs`](../src/vfs.rs#L80-L118) 定义 `DATA_MOUNT = "/System/Volumes/Data"` 及 4 条 firmlink（`/Users`、`/Library/Preferences`、`/private/tmp`、`/private/var`）；通过 [`canonical_data_alias`](../src/vfs.rs#L95)、[`path_without_firmlink`](../src/vfs.rs#L101) 与 [`data_mount_children`](../src/vfs.rs#L111) 使 `/System/Volumes/Data/...` 与合并路径共享同一可写卷内容与文件 ID，并正确枚举挂载目录项。[`GuestStat::logical_device`](../src/vfs.rs#L160) 对合并路径下的 Data 节点返回 `GUEST_DEV_ROOTFS`，而 [`statfs64`](../src/runtime/files.rs#L451) 与显式物理设备查询保留 `GUEST_DEV_ROOTFS` / `GUEST_DEV_DATA` 的区分。
2. **`getattrlist` 与 `fsgetpath_ext` / `F_GETPATH`**：[`src/runtime/files/attrs.rs`](../src/runtime/files/attrs.rs#L10-L77) 支持 `COMMON_EXTENDED (0x20)` 与 `RETURN_REALDEV (0x200)`，按请求返回物理设备号或无 firmlink 路径；[`src/runtime.rs`](../src/runtime.rs#L1050) 与 [`sys_fsgetpath`](../src/runtime.rs#L1999) 支持 `fsgetpath_ext` 第 5 参数（`NO_FIRMLINK = 0x80`、`REAL_FSID = 0x200`），配合 [`Vfs::path_for_fsid`](../src/vfs.rs#L405) 和 [`F_GETPATH` / `F_GETPATH_NOFIRMLINK`](../src/runtime.rs#L1818)。
3. **测试与文档**：在 [`tests/phase4_files.rs`](../tests/phase4_files.rs#L405) 新增 `mounted_data_and_the_home_firmlink_share_one_directory`，[`src/vfs/vault.rs`](../src/vfs/vault.rs#L68) 增加 Data 挂载点同 inode 断言，同步更新 [`docs/04-darwin.md`](04-darwin.md#L80)。

`login28`–`login30` 全日志均无 `NSFilePath=/System/Volumes/Data/wsmtest`、`invalid path returned by NSFileManager` 或 `_NSAlertPanel` 模态警告。

### 3. 补齐进程内 `psynch` 读写锁慢路径

`login28` 中 Finder（PID 187、237、259）连续三次以同一异常退出（L121112、L137787、L147387）：

```text
wsm child error: guest exception code=8 at pc=0x18058c4e4 insn=0xd4360020
  regs: x0=0xffffffffffffffff x1=0xffffffffffffffff ... lr=0x18058c3ec
```

反汇编 26C62 共享缓存确认该路径为 `libsystem_pthread` 调用 `psynch_rw_rdlock`（306）/ `psynch_rw_wrlock`（307）/ `psynch_rw_unlock`（308）收到不支持的错误后触发 `BUG IN LIBPTHREAD: kernel rwlock returned unknown error`。此前 [`src/runtime.rs`](../src/runtime.rs#L1177) 仅分派了 `301..=305 | 312`。

本轮改动：

1. [`src/runtime.rs`](../src/runtime.rs#L1177) 扩展分派范围为 `301..=308 | 312 => self.sys_psynch(...)`。
2. [`src/runtime/psynch.rs`](../src/runtime/psynch.rs#L23-L36) 与 [`rwlock`](../src/runtime/psynch.rs#L282)（配合 [`src/runtime/threads.rs`](../src/runtime/threads.rs)）补齐进程内读写锁等待队列（`RwWaitQueue`、`RwHandoff`），支持按 libpthread 保留序号移交锁权、批量唤醒排在下一写者之前的读者、先解锁后入队以及 32 位计数回绕。
3. [`src/runtime/psynch.rs`](../src/runtime/psynch.rs#L443-L489) 新增 `rwlock_grants_readers_before_the_next_writer` 与 `rwlock_unlock_before_wait_keeps_ticket_order_across_wrap` 单测，同步更新 [`docs/04-darwin.md`](04-darwin.md#L66)。

**本轮已运行的无固件回归**（落盘于 `target/phase5/login29-20261222-001209-{psynch,unit}.log`，全部通过；`login30` 仅增加诊断打印，未重跑全套单测）：

| 测试目标 | 结果 |
|---|---|
| `--lib runtime::threads::psynch` | 7 通过 |
| `--test phase4_files` | 13 通过 |
| `--test phase4_threads` | 15 通过 |
| `--test phase5_graphics` | 17 通过，1 个固件测试忽略 |
| `--test phase5_vault` | 2 通过，1 个固件测试忽略 |

`login29` 与 `login30` 均未再复现 `0x18058c4e4` 崩溃。

## 三、新暴露问题与接手顺序

### P0　修复 Mach 消息体携带 `Right::Dead` 端口被拒收（`MACH_SEND_INVALID_RIGHT` / `0x1000000a`）

1. **客体崩溃现场一致**：`login28` L109647（`WallpaperAgent[197]`）与 `login29` L128614（`Finder[187]`）均触发完全相同的 `libxpc` 致命断言：
   ```text
   wsm child error: guest exception code=8 at pc=0x184bc4bd8 insn=0xd4200020
     x7_str: "assertion failed: 26C62: libxpc.dylib + 52148 [F6BA6C80-82D5-3EFA-A75F-F886412D0551]: 0x1000000a"
   ```
   两处回溯完全一致：`libxpc.dylib`（`0x184bc605c`, `0x184bc6338`）← `BoardServices`（`0x18cde3ae0`, `0x18cda2110`）← `WindowManagement`（`0x187faac78`）← `AppKit`（`0x18af90470`）。`0x1000000a` 即 `MACH_SEND_INVALID_RIGHT`。

2. **`login30` 捕获到直接拒收日志**：加入发送拒绝诊断打印后，`login30` L133717–133720 抓到 `ControlCenter[183]` 连续 4 次被拒：
   ```text
   [wsm] send body rejected pid=183 id=0x9c44 dst=0x27303 type=0 disposition=19 name=0x28103 right=Some(Dead(1)) error=17
   [wsm] send body rejected pid=183 id=0x9c44 dst=0x23603 type=0 disposition=19 name=0x28103 right=Some(Dead(1)) error=17
   [wsm] send body rejected pid=183 id=0x9c44 dst=0x20b03 type=0 disposition=19 name=0x28103 right=Some(Dead(1)) error=17
   [wsm] send body rejected pid=183 id=0x9c44 dst=0x5603 type=0 disposition=19 name=0x28103 right=Some(Dead(1)) error=17
   ```
   其中 `type=0` 为 `MACH_MSG_PORT_DESCRIPTOR`，`disposition=19` 为 `MACH_MSG_TYPE_COPY_SEND`，源端口名 `0x28103` 在进程端口空间中是 `Right::Dead(1)`。

3. **WSM 内核实现缺陷位置**：对照 [`src/ipc/kernel/queue.rs`](../src/ipc/kernel/queue.rs#L313-L325) 与 [`Space::take`](../src/ipc/kernel.rs#L279-L312)，发送体处理仅对 `source == 0`（`MACH_PORT_NULL`）和 `source == u32::MAX`（`MACH_PORT_DEAD`）放行；当端口名仍留在任务命名空间但已退化为 `Right::Dead(refs)` 时，`right.object()` 返回 `None` 导致 `take` 返回 `INVALID_RIGHT (17)`，外层将其转为 `SEND_INVALID_RIGHT (0x1000000a)` 拒绝整条消息。

4. **建议修复步骤**：
   - 核对 XNU `ipc_object_copyin` / `ipc_kmsg_copyin_port_descriptor` 语义：当消息体端口描述符（`type=0`）或 OOL 端口数组（`type=2`）以 `COPY_SEND (19)`、`MOVE_SEND (17)` 或 `MOVE_SEND_ONCE (18)` 发送一个 `Right::Dead(refs)` 端口名时，不应使 `mach_msg` 失败，而应按处置方式处理发送方 dead-name 引用（`17` / `18` 扣减 1 个 dead-name 引用、归零移除；`19` 保持不变），并将传出的端口槽位写成 `MACH_PORT_DEAD`（`u32::MAX`），同时保留正确的接收端 disposition（17 或 18）。对于 `MOVE_RECEIVE (16)`、`MAKE_SEND (20)`、`MAKE_SEND_ONCE (21)` 指向 `Dead` 仍应返回 `SEND_INVALID_RIGHT`。
   - 一并核查消息头 `msgh_local_port`（reply port）、`mach_port_insert_right` / `mach_port_extract_right` 及 [`src/runtime/mach.rs`](../src/runtime/mach.rs#L266) 对 `Dead` 名称的处理，避免同类问题在回复端口或内核路由消息上重现。
   - 在 [`tests/phase3_ipc.rs`](../tests/phase3_ipc.rs) 或 [`src/ipc.rs`](../src/ipc.rs) 增加针对 `Right::Dead` 的 `COPY_SEND` / `MOVE_SEND` / `MOVE_SEND_ONCE`（内联描述符 + OOL 端口数组）及非法 disposition 拒收的单元测试。
   - 清理临时诊断打印（或保留在测试验证确认无新拒收后移除），重跑固件验证 `ControlCenter`、`WallpaperAgent` 与 `Finder` 不再触发 `0x1000000a`，并观察应用菜单栏是否恢复。

### P0　若修复 `Right::Dead` 发送后菜单栏仍空白，继续按 `MenuBarQFA` 链路定位

注意 `login30` 中 `Finder[189]` 在 1050 s 内未触发 `0x1000000a` 退出，但 9 次桌面采样菜单栏仍为 `[0, 0, 0, 0, 0]`。需确认这是否因其他核心服务（如 `ControlCenter` / `WindowManagement` / `BoardServices` 通道）在 `Right::Dead` 发送失败后卡住前台菜单同步，抑或 `Finder` 自身仍未向 `MenuBarAgent` 推菜单项：

- 延续记录 6 的排查顺序：确认主菜单是否建立、`-[NSMenu(MenuBarAgent) _agent_pushMenuBarItems]`（26C62 静态地址 AppKit `0x18ae02874`）是否调用、`com.apple.MenuBarAgent.systemservices` / `com.apple.MenuBarAgent.menu-items` 是否建立连接、`MenuBarAgent`（`0x10004af80` 与文本绘制 `0x10004598c`）是否收到并绘制。
- `login30` 日志中仍有频繁的 `failed lookup: name = com.apple.FileProvider, requestor = Finder[189]` 以及 L106242 `failed activation: name = com.apple.finder.apple-extension-service ... error = 1: Operation not permitted`。在排除 `MACH_SEND_INVALID_RIGHT` 与菜单提交链路前，暂不要盲目扩充服务白名单，也不要降低 `menu_visible` 门槛。

## 四、工作区现状、临时探针与复测

整理时 `git -c core.safecrlf=false diff --stat` 相对 `697e412` 为 27 个已跟踪文件修改（+2909 / −509），包含记录 5、6 与本轮未提交改动；`docs/phase5-handoff-5.md`、`docs/phase5-handoff-6.md` 与本文件未跟踪。`git -c core.safecrlf=false diff --check` 无空白错误。请勿对工作区做整文件还原。

**当前残留的临时诊断日志**（修复 `Right::Dead` 并验证不再出现其他拒收后移除，最终验收前勿留）：

- [`src/runtime/mach.rs`](../src/runtime/mach.rs#L267)：`[wsm] kernel send right rejected ...`
- [`src/ipc/kernel/queue.rs`](../src/ipc/kernel/queue.rs#L309)、[`#L316`](../src/ipc/kernel/queue.rs#L316)、[`#L353`](../src/ipc/kernel/queue.rs#L353)：`[wsm] send body rejected ...` / `[wsm] send cycle rejected ...`
- [`src/ipc/kernel.rs`](../src/ipc/kernel.rs#L105)：配合上述打印为 `enum Right` 添加的 `Debug` 派生。

在 `E:\wsm` 下可先用以下命令核查本轮关键日志，无需启动固件：

```powershell
rg -n 'guest exception|x7_str|exited due to exit\(1\)' target/phase5/login28-20261221-235325.log target/phase5/login29-20261222-001209.log
rg -n 'send (body|cycle|right) rejected|login: timed out|^test result:' target/phase5/login30-20261222-002905.log
```

**宿主资源与正式复测**：整理时 E 盘剩余约 `3.92 GiB`（C 盘 `23.51 GiB`），宿主 16 GB 内存。再次冷启动前建议先确认空间充足（可按需清理 `target/phase5/frames72`–`frames75`、`login19`–`login22` 等早期旧帧，但保留 `login24`、`login25` 与 `login28`–`login30`）。串行执行，避免并行构建或并跑固件，输入期间不录屏、不追踪按键、不将物理鼠标移入测试窗口：

```powershell
Set-Location -LiteralPath E:\wsm
Remove-Item Env:WSM_DEBUG_MENUBAR, Env:WSM_TRACE_IMAGE -ErrorAction SilentlyContinue
$run = "target/phase5/login31-$(Get-Date -Format yyyyMMdd-HHmmss)"
New-Item -ItemType Directory -Path "$run-frames" | Out-Null
$env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
$env:WSM_TEST_LOGIN = '1'
$env:WSM_OBSERVE_SECONDS = '2100'
$env:WSM_CAPTURE_FRAMES_DIR = (Resolve-Path "$run-frames").Path
try {
    cargo test --locked --release --test phase5_graphics window_server_desktop -- --ignored --nocapture --test-threads=1 2>&1 |
        Tee-Object -FilePath "$run.log"
    if ($LASTEXITCODE -ne 0) { throw "图形验收失败，查看 $run.log" }
} finally {
    Remove-Item Env:WSM_TEST_LOGIN, Env:WSM_OBSERVE_SECONDS, Env:WSM_CAPTURE_FRAMES_DIR, Env:WSM_REIMS_DLL
}
```

**通过条件**沿用[图形状态机](../tests/phase5_graphics.rs#L483)与[会话判定](../tests/common/gui_session.rs#L132)：

1. 目视核对真实登录页和 6 点光标反馈，登录后确认同一 `gui/501` Aqua 进程持续运行、Finder 稳定无警告弹窗、左上角应用菜单可见，日志出现 `login: requested logout` 并进入 `LoggingOut`。
2. 原 Aqua 进程退出，`launchctl print gui/501` 返回 `112` 且明确报告该域不存在，进入 `Returning`（过渡期超时或 `125` 不算注销成功）。
3. 新 PID 的 `SecurityAgent` 绘制稳定登录页，测试字符输入与退格使密码框像素产生可逆变化，日志出现 `returned login page accepted and cleared input` 且测试通过。
4. 在移除临时诊断打印的最终代码上，按[记录 5 第五节](phase5-handoff-5.md)串行复跑工作区、IPC、线程、文件、服务、LaunchServices、Vault、GPU、显示与 IOKit 回归并完成 `git diff --check`；五项集成验收全部通过后再更新路线图与 README。
