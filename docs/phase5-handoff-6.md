# Phase 5 交接记录 6（登录页恢复、Finder 主目录异常与应用菜单缺失）

更新于 2026-12-21。承接[交接记录 5](phase5-handoff-5.md)，早期记录见 [1](phase5-handoff.md)、[2](phase5-handoff-2.md)、[3](phase5-handoff-3.md)、[4](phase5-handoff-4.md)。工作区为 Windows x64 上的 `E:\wsm`，分支 `main`，基线 `697e412`，客体为 macOS 27.3（26C62，j313ap）。

**Phase 5 尚未通过验收。** 修复 MIG `4817` 后，`login24` 和 `login25` 都能从空 Data 卷启动，经真实登录页进入 `gui/501`。两轮均停在 `Submitted` 等待左上角应用菜单，**都没有发出注销快捷键**。桌面上有 Finder 主目录警告，Dock 中有多枚禁止符号和问号。下一步先复现 Finder 为什么把 `/Users/wsmtest` 查成 `/System/Volumes/Data/wsmtest`，再验证它与菜单缺失是否相关。

来源为 Antigravity 对话 `b48d5cfd-da32-4831-9542-022a54090f2a`（2026-12-20 至 21 日，主对话步骤 494、504、1578、1622，协作记录 #18–20、#30、#32、#34–37）。会话最后一次探针进度停在 `login25` 运行中。下文根据已落盘的日志、帧和工作区代码补齐结果。交接整理期间没有重新启动固件或跑 Cargo 测试。

## 一、验收现状和现场文件

按[路线图的 Phase 5 验收标准](07-roadmap.md#phase-5系统服务显示输出hid-输入与图形登录)，首帧显示和图形登录分别验收。完整服务集、网络配置、目录认证、`launchctl print` 四项沿用记录 5 的 `regression22-*.log` 结果。本轮在 `4817` 改动后只做了下述定向回归与两次图形实测，最终代码仍需全量复测。

| 检查项 | `login24` 正式冷启动 | `login25` 短诊断 |
|---|---|---|
| 运行条件 | 12 月 20 日，观察 2100 s | 12 月 21 日，观察 900 s，启用 `WSM_DEBUG_MENUBAR=1` |
| WindowServer / reims-vgpu | PID 131，L2101 首次 DXGI Present，第 6782 帧检测到大面积内容 | PID 131，L1664 首次 DXGI Present，第 6851 帧检测到大面积内容 |
| 6 点客体光标延迟 | 中位 26.17 ms，最大 48.05 ms | 中位 32.73 ms，最大 55.50 ms |
| 提交登录 → 首次观测到 `gui/501 Running` | 416.49 s → 468.12 s，UserEventAgent-Aqua PID 168 | 398.87 s → 438.84 s，UserEventAgent-Aqua PID 167 |
| `iconservicesagent` | PID 215，启动一次，未见 `login22` 的反复崩溃 | PID 214，启动一次，未见同类崩溃 |
| 等待菜单 / 最终结果 | 24 次，L236211 在 2101.43 s 超时，`Submitted { agent: 157 }` | 5 次，L177364 在 900.04 s 超时，`Submitted { agent: 156 }` |

表中时间取自登录状态机，行号分别对应 `target/phase5/login24.log`（UTF-16LE）和 `target/phase5/login25.log`（UTF-8）。两个测试最终都为 `FAILED`，超时时 `gui/501` 仍在运行。

**目视复核**。以下链接指向本机 `target/phase5/`，该目录已被 Git 忽略。清理构建产物前保留两份日志与关键帧。

- [login24 登录页 007000](../target/phase5/login24-frames/wsm-29720-frame-007000.png) 可见金门大桥壁纸、时钟、WSM Test 和空密码框。
- [login24 桌面 008787](../target/phase5/login24-frames/wsm-29720-frame-008787.png) 与 [末次采样 010079](../target/phase5/login24-frames/wsm-29720-frame-010079.png) 可见右上状态区、`Macintosh HD` 和底部 Dock。左上角缺少苹果图标、Finder 和 File/Edit 等菜单，Dock 多个项目显示禁止符号或问号。Finder 提示用户 `wsmtest` 的主目录位置异常或无法访问。截图中未见协作记录所写的错误码 `-50`，也不能据此认定所有应用图标已正常加载。
- [login25 弹窗前 008250](../target/phase5/login25-frames/wsm-34632-frame-008250.bmp) 已有 Dock 和状态区，左上仍空白。[末次采样 008526](../target/phase5/login25-frames/wsm-34632-frame-008526.bmp) 可见同一主目录警告。按 [`menu_visible`](../tests/phase5_graphics.rs#L670) 重算 008156、008250、008344、008422、008526 五张 1920×1080 原始 BMP，顶部 27 行的五个分区边缘计数均为 `[0, 0, 0, 0, 0]`。当前门槛为至少三个分区各达到 40，画面与测试判断一致。

## 二、记录 5 遗留问题的处理结果

### 1. `login23` 黑屏与只读内存条目

会话对照了客体 `libsystem_kernel`、QuartzCore 和 WSM 的代码。未发现 `4815` / `4816` 的回复布局错误。`SecurityAgent` 仍产出图层，`no-copy-buffers 1` 和 `TEXTURE_FROM_BUFFER (0x208)` 也出现在调查范围内。能解释黑屏并得到后续冷启动支持的是这条链路。

1. `mach_vm_region`（4816）开始成功报告只读区域后，QuartzCore 的 `CA::Render::Shmem::new_shmem` 能选中只读图像。`Shmem::port()` 以 `MAP_MEM_VM_SHARE | MAP_MEM_USE_DATA_ADDR | VM_PROT_READ`（`0x0050_0001`）调用 `mach_make_memory_entry_64`（4817）。此前区域查询失败时可退回普通 OOL 编码。
2. 旧实现尝试将源页提升为实时共享映射。`export_shared` 遇到只读页取消提升，后续 `shared_mapping` 取不到映射，返回 `KERN_PROTECTION_FAILURE (2)`。按客体反汇编，若提交中编码了空端口，WindowServer 的 `Shmem::decode` 会使该次解码失败。这是静态分析出的失败路径，`login23.log` 没有直接打印解码器报错。
3. [`VmSpace::entry_is_immutable`](../src/vm.rs#L1597) 逐页要求当前可读且最大权限不含写。[MIG 4817](../src/runtime/mach.rs#L895) 在复制与共享分支前统一检查权限和 `VM_PROT_IS_MASK`。仅对符合上述条件的只读请求创建只读 `SharedMapping`，保留 `data_offset` 和有效长度，保持源页不变。仍可写的共享页继续要求实时别名，写权限不能升级。
4. [新增回归](../tests/phase5_memory_entry.rs#L459) 覆盖只读文件跨页子区间、非零偏移、不可变匿名页和拒绝写入。后续两轮均保留区域查询与 no-copy 路径，登录页恢复，Dock 出现。无需为重现旧画面撤销 `4815` / `4816`。

### 2. 静帧等待与 Vulkan 单测

- [`snapshot`](../tests/phase5_graphics.rs#L708) 在 30 秒无新帧时返回 `None`。只有 [Aqua 菜单轮询](../tests/phase5_graphics.rs#L573) 会记录空闲并推迟 45 秒再查。登录页和返回页的输入验证仍严格要求截图。两轮最终触发的是总观察时限，未复现 `login22` 的单次截帧 panic。
- [`wsm-vgpu` 测试](../crates/wsm-vgpu/src/lib.rs#L191) 用测试专用 `VULKAN_TEST` 互斥锁串行化 `native_control_and_context_lifetime` 与 `reims_vulkan_bgra_blit`。默认并行测试复测通过，未再遇到 `HostResources (-2)`。生产桥接层未改，具体 Vulkan Loader 竞态机制仍缺直接运行证据。

协作记录 #20 报告在 `login24` 前依次执行下列测试，均通过。最后一组设置了 `WSM_REIMS_DLL`，使用默认测试线程数。

| 测试目标 | 结果 |
|---|---|
| `--test phase5_memory_entry` | 12 通过 |
| `--lib vm::region_tests` | 5 通过 |
| `--test phase5_graphics` | 17 通过，1 个固件测试忽略 |
| `-p wsm-vgpu -p wsm-display -- --include-ignored` | vGPU 3 通过，显示 6 通过 |

## 三、`login25` 新证据与接手顺序

### P0　先复现 Finder 主目录解析失败

按 `login25.log` 顺序看，主目录查询失败发生在前台切换和警告框出现之前。

| 行号 | 观测 |
|---|---|
| L108385–108410 | `TGlobalNodes::HomeNode → TNode::GetNodeFromURL → GetNodeFromPath → FindChild → TFSInfo::FetchProperties` 查询 `/System/Volumes/Data/wsmtest`，得到 `fnfErr`、Cocoa 260、POSIX 2（ENOENT）。Finder 随即报告 `invalid path returned by NSFileManager.defaultManager.homeDirectoryForCurrentUser`，原始 URL 显示 `/Users/w{5}t`。 |
| L108386–140359 | 全日志精确匹配 `NSFilePath=/System/Volumes/Data/wsmtest,` 共 30 行。路径中缺少 `Users` 这一层。L108647 已可查到 `/Users/wsmtest/Library/Group Containers/…` 下的容器。 |
| L110090、110115、110139 | `/Users/wsmtest/Desktop`、`Documents`、`Downloads` 也各有 ENOENT。与父目录被解析到其他位置的问题分开验证。 |
| L144266、145550、145687 | Finder 开始模态窗口，`_NSAlertPanel` 记录 `from a non-active application`，随后 `Alerts::GetStandardErrorMessage` 报 `nil node`。错误值为 `<private>`。 |

**下一步先做无需启动固件的最小复现。** [测试账户](../tests/common/directory.rs#L24) 创建 Data 卷下的 `Users/wsmtest` 并[登记主目录](../tests/common/directory.rs#L69)。[`prepare_user`](../src/runtime/boot.rs#L98) 为普通用户预置 Library 下的两个容器目录。[VFS](../src/vfs.rs#L570) 将 `/Users` 及其子路径映射到可写卷，[卷信息](../src/runtime/files.rs#L978) 将 Data 挂载点报告为 `/System/Volumes/Data`。目前还不能确定哪一步丢了 `Users`。

1. 从 [`phase4_files` 卷测试](../tests/phase4_files.rs#L344) 扩展一个含 `/Users/wsmtest` 的最小目录树。逐级对照 `/`、`/Users` 和主目录的设备号、卷挂载点、文件 ID、父 ID、完整路径和目录枚举结果。检查 [`getattrlist`](../src/runtime/files/attrs.rs#L49)、[`F_GETPATH` / `F_GETPATH_NOFIRMLINK`](../src/runtime.rs#L1816) 和 [`fsgetpath`](../src/runtime.rs#L1983) 返回的路径能否再次解析到同一对象。
2. 如仍无法定位，用一次仅针对 Finder 的短诊断核对 `HomeNode` 首次失败前的文件调用。已有 [`WSM_TRACE_IMAGE=Finder`](../src/runtime/spawn.rs#L381) 可跟踪该镜像的系统调用。先确定是卷边界、父子关系、路径转换还是用户目录初始化引起，再写对应回归。避免为 `wsmtest` 硬编码路径或创建第二份主目录。
3. 修复后验证主目录警告消失、Finder 可交互，并复查菜单和 Dock 图标。警告框出现之前菜单已经空白，尚无证据证明消除警告就能恢复菜单。

### P0　核实 Finder 是否真正提交菜单项

客体静态分析指向 `MenuBarQFA` 路径。Finder 的 AppKit `-[NSMenu(MenuBarAgent) _agent_pushMenuBarItems]` 经 `MenuBarClientCore` 的 `MBMenuBarItemManager`，连接 Mach 服务 `com.apple.MenuBarAgent.systemservices` 下的 `com.apple.MenuBarAgent.menu-items`，由 MenuBarAgent 的 `MenuBarItemXPCServer` 关联应用身份并交给视图绘制。仅检查服务进程存活、旧式菜单提交或 RGFX 绘制次数，无法证明菜单项已送达。

- **前台编号对得上。** `login25.log` L109753、L110041 的 Finder PID 189 注册 ASN `0x0-0x16016`，L130825 发出 `SignalReady`，L132517 请求置前。MenuBarAgent PID 186 在 L125921 记录 `frontApp=none`，L133765 更新为 `frontApp=(0, 90134) appState=missing`。`0x16016 = 90134`。这说明前台编号已传播，尚不能证明 AppKit 激活完成或菜单项已接收。
- **缺少菜单连接证据。** L117500–117535 可见服务启动和自身握手。L137673 是 PID 184 的 `VisibilityRestrictionServer` 连接。未找到来自 Finder 的 `systemservices.peer[189]`、菜单项接收记录或 `No application record`。日志缺失本身不能判定客户端从未调用。另在 `login24.log` L194358、L195466，Finder PID 189 正常退出后以 PID 365 重启，末帧仍缺菜单。
- **如果主目录正常后仍无菜单**，按顺序核对主菜单是否建立、`_agent_pushMenuBarItems` 是否调用、`setItems` 是否发出、服务端是否接收并解析同一 ASN、`AppMenuItemView` 是否绘制。对话给出的 26C62 静态定位点为 AppKit `0x18ae02874`、MenuBarAgent `0x10004af80` 与文本绘制 `0x10004598c`。先找首个失败环节，再决定修复位置。暂不因 `FileProvider` 查找失败次数多而扩充服务白名单，也不要降低 `menu_visible` 门槛。

## 四、工作区与复测

整理时 `git diff --stat` 相对 `697e412` 为 23 个已跟踪文件修改（+2362 / −455），含记录 5 的未提交改动。记录 5 与本文件均未跟踪。`git diff --check` 无空白错误，Git 提示 LF/CRLF 转换。不要用整文件还原覆盖前一轮工作。

**两处临时探针尚未清理。** [`src/runtime/spawn.rs`](../src/runtime/spawn.rs#L311) 在开关启用时给 Finder 和 MenuBarAgent 注入日志环境并重定向 stderr。[`src/runtime.rs`](../src/runtime.rs#L1225) 在同一开关下改变客体 AMFI call 90 的返回写入行为，作用范围更广。诊断轮与正式轮条件有差异。取证完成后只移除这两处临时分支，检查 `rg -n WSM_DEBUG_MENUBAR src` 无残留。若该系统调用另有兼容性问题，独立验证和测试。

在 `E:\wsm` 下可先用这两条命令复核现有日志，无需重启。

```powershell
rg -n -F 'NSFilePath=/System/Volumes/Data/wsmtest,' target/phase5/login25.log --count
rg -n 'invalid path returned|CHECKEDIN: pid=189|frontApp=|begin modal window|nil node|^login: (requested logout|timed out)' target/phase5/login25.log
```

**正式复测**按[键鼠登录与注销](reims-vgpu.md#键鼠登录与注销)操作。宿主 16 GB 内存，整理时 E 盘约余 4.4 GiB。先检查空间，串行启动，避免并行构建或并跑固件。仅使用测试生成的一次性随机口令，输入期间不录屏、不追踪按键，不将物理鼠标移入测试窗口。用新目录留存证据，保留 `login24` 和 `login25`。

```powershell
Set-Location -LiteralPath E:\wsm
Remove-Item Env:WSM_DEBUG_MENUBAR, Env:WSM_TRACE_IMAGE -ErrorAction SilentlyContinue
$run = "target/phase5/login26-$(Get-Date -Format yyyyMMdd-HHmmss)"
$env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
$env:WSM_TEST_LOGIN = '1'
$env:WSM_OBSERVE_SECONDS = '2100'
$env:WSM_CAPTURE_FRAMES_DIR = "$run-frames"
try {
    cargo test --locked --release --test phase5_graphics window_server_desktop -- --ignored --nocapture --test-threads=1 2>&1 |
        Tee-Object -FilePath "$run.log"
    if ($LASTEXITCODE -ne 0) { throw "图形验收失败，查看 $run.log" }
} finally {
    Remove-Item Env:WSM_TEST_LOGIN, Env:WSM_OBSERVE_SECONDS, Env:WSM_CAPTURE_FRAMES_DIR, Env:WSM_REIMS_DLL
}
```

**通过条件**见[图形状态机](../tests/phase5_graphics.rs#L483)和[会话判定](../tests/common/gui_session.rs#L132)。

1. 目视核对真实登录页和光标反馈，登录后确认同一 `gui/501` Aqua 进程稳定、Finder 可用、应用菜单可见。确认发出 `⌥⇧⌘Q` 并出现 `login: requested logout`，状态进入 `LoggingOut`。
2. 原 Aqua 进程退出，`launchctl print gui/501` 返回 112 且明确报告该域不存在，进入 `Returning`。过渡期超时或 125 不能算作注销成功。
3. 新 PID 的 SecurityAgent 绘制稳定登录页。非敏感测试字符输入和退格使密码框像素产生可逆变化，日志出现 `returned login page accepted and cleared input`，测试通过。留存登录页、可用桌面和返回页证据。
4. 在最终代码上按[记录 5 第五节](phase5-handoff-5.md)串行复跑工作区、服务、LaunchServices、Vault、GPU、显示和 IOKit 回归，完成 `git diff --check`。五项集成验收全部通过后再更新路线图与 README。
