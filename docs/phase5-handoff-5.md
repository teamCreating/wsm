# Phase 5 交接记录 5（容器权限与 FP16 闭环、Aqua 桌面首现、全量非图形回归通过与 `mach_vm_region` 新阻断排查）

更新于 2026-12-20。承接[交接记录 1](phase5-handoff.md)、[交接记录 2](phase5-handoff-2.md)、[交接记录 3](phase5-handoff-3.md)与[交接记录 4](phase5-handoff-4.md)。工作区为 Windows x64 上的 `E:\wsm`，客体为本地官方 macOS 27.3（26C62，j313ap），仓库基线 `HEAD` 为 `697e412`（交接记录 4 的修复已全部提交）。**Phase 5 尚未完成**，验收依据为[路线图 Phase 5](07-roadmap.md#phase-5系统服务显示输出hid-输入与图形登录)。

**一句话现状**：本轮彻底打通了容器初始化（`open_dprotected_np`/`fchown`/`fchmod`/`setattrlist` 符号链接模式持久化/`removexattr`）、进程信号与枚举（`kill`/`proc_terminate`/`KERN_PROC_ALL`）、RenderBox FP16 补全及 Dynarmic 异常 PC 恢复修复，并已在**无缓存冷启动**（`login22`，所有临时诊断已清理）下**首次目视看到真实 Aqua 桌面**（金门大桥壁纸、右上角状态栏、`Macintosh HD` 图标）；同时**重跑并通过了全部非图形 Phase 5 回归**（工作区全量单测、5 项固件服务测试、LaunchServices、Vault、IOKit 及串行 `wsm-vgpu`/`wsm-display`）。随后为解决 `login22` 中 `iconservicesagent` 触发 Metal `newBufferWithBytesNoCopy` 空指针崩溃，实现了 `mach_vm_region`（MIG `4816`）与 `mach_vm_region_recurse`（MIG `4815`）及 `VmRegion` 区域表；但接入后的首次冷启动 `login23` 在 `SecurityAgent` 首次命中 `no-copy-buffers` 后长时间未画出登录页（34 分钟仍近乎全黑），会话在此中断，**尚待排查 `login23` 回归并完成“完整 Aqua 桌面 → 注销 → 返回可交互登录页”端到端闭环**。

---

## 一、Phase 5 验收清单最新状态

| 验收项 | 通过条件 | 当前证据与结论 |
|---|---|---|
| 1. 完整系统服务集 | 使用固件原始清单和启动策略，核对注册、运行或未启动原因，触发按需服务并验证响应。 | **本轮已重跑通过**（`target/phase5/regression22-services.log`：`full_service_inventory` 423 labels、383 registered、67 running、40 disabled/conditional、686 endpoints/24 active；`full_service_preferences_demand` `com.apple.cfprefsd.xpc.daemon` dormant → PID 198 读写回验通过；`phase5_launchservices` + `phase5_vault` 全过）。注意 `WSM_GRAPHICS_PROBE=1` 的服务白名单不影响原始 `Unfiltered` 验收。 |
| 2. 网络配置 | 通过 `configd` 和 SystemConfiguration 读写接口、地址、DNS 并验证订阅通知。 | **本轮已重跑通过**（`target/phase5/regression22-services.log`：`network_configuration` ok）。 |
| 3. 目录认证 | 通过 `opendirectoryd` 查询用户与组，正确密码通过、错误密码拒绝。 | **本轮已重跑通过**（`target/phase5/regression22-services.log`：`directory_authentication` ok；且 `login19`–`login22` 均走通真实图形登录一次性随机口令认证）。 |
| 4. `launchctl print` | 同一会话执行 `launchctl print system` 与 `launchctl print system/com.apple.notifyd`，核对退出码、状态与 PID。 | **本轮已重跑通过**（`target/phase5/regression22-services.log`：`print_system_and_notifyd` 30.40s 通过，`com.apple.notifyd` PID 123）。 |
| GPU / 显示 / IOKit 基础回归 | 工作区全量无固件测试、`wsm-vgpu`/`wsm-display` 与 `phase5_iokit` 全部通过。 | **本轮已重跑通过**（`regression22-workspace.log`、`regression22-iokit.log` 4/4、`gpu23.log` `--test-threads=1` 9/9、`check23.log` 与 `memory23.log` 11/11；另需注意 `wsm-vgpu` 默认并行线程下存在 `HostResources` `-2` 竞争，见第三节）。 |
| 首帧来源与稳定登录画面 | 记录加速器匹配、RGFX、`reims-vgpu`、`SwapEnd`、DXGI 首帧，稳定显示真实登录界面并经前台目视确认。 | **在 `login22` 无缓存冷启动下已验证通过**（`wsm-27696-frame-003450.png` 目视确认金门大桥壁纸、时钟、`WSM Test` 账户与密码框），**但接入 `4815`/`4816` 后的 `login23` 出现登录页长时间未绘出，需先排查**。 |
| 客体光标实时跟随 | 移动鼠标时客体光标位置实时同步。 | **已通过冷启动实测**。`login22`（清理诊断后无缓存冷启动）6 点测量：中位数 **`23.57 ms`**（最大 `34.13 ms`，`[30.04, 17.78, 34.13, 29.36, 16.84, 16.88] ms`）；`login21` 中位数 `42.48 ms`；`login20` `32.74 ms`；`login19` `26.39 ms`。 |
| 5. 端到端图形登录与注销 | 在 Windows 窗口用键鼠操作真实 `loginwindow` 登录测试用户，确认进入用户图形会话并可见可用桌面，注销后返回可交互登录界面。 | **进行中（未通过）**。`login20`（缓存）与 `login22`（无缓存冷启动）均已**目视确认真实 Aqua 桌面**（金门大桥壁纸、右上角状态栏、`Macintosh HD` 图标），`gui/501` 稳定存活超 1,100 秒；但 `login22` 左上角应用菜单栏与 Dock 尚未出现（受 `iconservicesagent` 崩溃拖累），且注销回登录页闭环尚未跑通。 |

---

## 二、本轮已完成修复与实测脉络（均在工作区未提交）

本轮以 `697e412` 为起点，共经历了 `login18` → `login19` → `mcm1–6` → `login20` → `login21` → `login22` → 全量串行回归 → `login23` 的完整迭代，共修改 **22 个文件**（`+2178 / -443`）。

### A. 容器初始化与 Data 卷 POSIX 权限持久化（彻底打通 `MenuBarAgent`/`WallpaperAgent` 沙盒容器）

- **问题现象**：`login18`/`login19` 中虽然交接记录 4 修复了 `secinitd` 侧的 `__persona`/`__gettid`/`Sandbox` 扩展，但真实登录页和 Aqua 会话下的 `MenuBarAgent`、`WallpaperAgent` 仍于 `libsystem_secinit 0x2d1899514` 反复 `exit(1)`，且容器目录中留下大量仅有空 `Data` 子目录的临时 staging 容器。
- **逐层定位**（`WSM_TRACE_IMAGE=containermanagerd_system` 短启动 `target/phase5/mcm1.log`–`mcm6.log`）：
  1. `mcm1`：`MCMErrorDomain Code=34 (WRITE_METADATA_DICTIONARY)`，根因是 BSD syscall `#216`（`open_dprotected_np`）未实现；
  2. `mcm2`：补齐 `#216` 后，写入元数据阶段调用 BSD `#123`（`fchown`）同 UID/GID 重申权限失败；
  3. `mcm3`/`mcm4`：推进至 `MCMErrorDomain Code=104 (CONTAINER_SCHEMA_UPDATE_FAILED)`，根因是在容器内创建 `AddressBook` 符号链接后调用 BSD `#221`（`setattrlist` + `FSOPT_NOFOLLOW`）设置 `ATTR_CMN_ACCESSMASK = 0x20000`（`0700`）失败，且必须只修改符号链接自身而不能跟随至目标目录；
  4. `mcm5`：补齐权限持久化后卡在 BSD `#238`（`removexattr`）移除 `com.apple.metadata:com_apple_backup_excludeItem` 未实现。
- **已实施修复**：
  - [src/vfs.rs](../src/vfs.rs)、[src/runtime/files.rs](../src/runtime/files.rs)、[src/runtime/files/attrs.rs](../src/runtime/files/attrs.rs)、[src/runtime/spawn.rs](../src/runtime/spawn.rs)：使用 NTFS `:wsm.mode` ADS 持久化客体 Data 卷文件/目录/符号链接的 `rwx` 权限（不改动 Windows ACL、与 guest xattr 隔离），支持 `umask` 创建掩码与 `spawn` 继承、`fchmod`（`#124`）、`setattrlist`（`#221`）按 `FSOPT_NOFOLLOW` 修改符号链接自身模式并保持 Data 卷边界；
  - [src/runtime.rs](../src/runtime.rs)：补齐 `#216`（仅默认保护类 `class == -1 && dpflags == 0` 委托至 `sys_openat`，显式加密类仍拒绝）、`#123`（`fchown` 校验 Data 卷与当前所有者）、`#238`（`removexattr` 对存在文件返回 `ENOATTR = 93`，不存在返回 `ENOENT`）；
  - [src/runtime/boot.rs](../src/runtime/boot.rs)：`prepare_user` 为 root 与 `uid >= 501` 预置 `Library/Containers` 与 `Library/Group Containers`（`0700`）。
- **验证结果**：`mcm6.log` 首帧短启动确认 `MenuBarAgent` 越过 `secinit` 容器初始化不再异常退出且目录正常写出；新增回归单测通过（[tests/phase4_files.rs](../tests/phase4_files.rs) 3 项、[tests/phase4_spawn.rs](../tests/phase4_spawn.rs) `umask` 继承、[tests/phase5_vault.rs](../tests/phase5_vault.rs) `container_metadata_uses_default_protection_and_preserves_link_target`）。

### B. 进程终止信号、`KERN_PROC_ALL` 与图形服务白名单

- **信号与进程枚举**（[src/runtime.rs](../src/runtime.rs)、[src/ipc.rs](../src/ipc.rs)、[src/ipc/kernel.rs](../src/ipc/kernel.rs)、[tests/phase4_spawn.rs](../tests/phase4_spawn.rs)）：
  - 补齐 BSD `#37`（`kill`，支持正 PID 的信号 `0`/`9`/`15`）与 `#336` `call=7`（`proc_terminate`），复用内核权限校验与 `wait4` 退出状态编码，消除 `login18` 中 `launchd` 清理旧登录服务时的 `Unknown signal: 0` / `Abandoning`；`login19` 起确认旧服务正确收到 `SIGTERM (15)`。
  - 补齐 `sysctl [1, 14, 0]`（`KERN_PROC_ALL`），返回 648 字节 Darwin LP64 `user64_kinfo_proc`（仅枚举同会话已加载镜像的客体任务，过滤宿主与观察连接），对接 `sessionlogoutd` 清理用户会话进程。
  - 新增跨进程单测 `kill_and_proc_terminate_check_permissions_and_report_the_delivered_signal` 与 `kern_proc_all_reports_only_guest_images_with_real_and_effective_ids` 并通过。
- **图形服务白名单**（[src/runtime/boot.rs](../src/runtime/boot.rs)）：
  - `GRAPHICS` 新增 `com.apple.mobile.usermanagerd`（消除 `containermanagerd` 3,317 次失败查找）与 `com.apple.runningboardd`（解决 `login19` 中 `ControlCenter` 越过 `hw.product` 后在 `FrontBoard` `pc=0x1bf0f2564` 因查不到 `com.apple.runningboard` 触发 `brk` 断言的崩溃）。
  - 曾临时加入 `com.apple.FileProvider`，因其在 `login20` 中仍持续 `exit(1)` 刷屏且非登录必要组件，已从 `GRAPHICS` 撤回（完整服务集验收仍按固件原始清单运行）。

### C. RenderBox FP16 补全与 Dynarmic 异常恢复 PC 修复

- **补全 RenderBox FP16 指令**（[src/runtime/fp16.rs](../src/runtime/fp16.rs)）：
  - `login19` 暴露 `iconservicesagent` 触发 `0x0f339060`、`0x5f309001`（indexed `fmul`），`login20` 暴露 `0x9ee302c0`（`ucvtf h0, x22`）。
  - 本轮补齐 indexed/vector/scalar `FMLA`/`FMLS`/`FMUL`/`FMULX`、`FADDP`、`FCMLT`、`FNEG` 及标量/SIMD 整数与 FP16 互转指令，修复 two-reg 零比较掩码，新增多组单测（默认近偶舍入，未模拟 FPCR 自定义舍入或 FPSR 标志；不修改 `vendor/dynarmic`）。
- **修复 Dynarmic 异常后双倍步进 PC 的严重 Bug**（[src/runtime.rs](../src/runtime.rs)、[tests/phase4_threads.rs](../tests/phase4_threads.rs)）：
  - `login21` 中 `iconservicesagent` 越过 `0x196e520d8`（`ucvtf h0, x22`）后立刻在 `0x196e520e0`（`str h0, [x9, #0x10]`）写 `addr=0x110` 触发访存故障。
  - **根因**：`vendor/dynarmic` 在 `TranslatorVisitor::RaiseException` 抛出 `UnallocatedEncoding` 前已把 live PC 设为 `pc + 4`；WSM 的 `StepExit::UndefinedInsn` 模拟完成后又在当前 `ctx.pc` 上再加 4，直接跳过了 `0x196e520dc`（`ldp x9, x8, [x19, #0x10]`）！
  - **修复**：统一从异常报告的故障 `pc` 退休单条指令（恢复至 `pc + 4`），并在 [tests/phase4_threads.rs](../tests/phase4_threads.rs) 新增真实执行器回归测试 `fp16_fallback_resumes_at_the_next_instruction` 通过。

### D. Mach 虚拟内存区域查询 MIG `4815` / `4816`（应对 `iconservicesagent` Metal 免拷贝缓冲区崩溃）

- **现象与根因**：`login22` 中 `iconservicesagent` 越过 FP16 后，在 `RenderBox` `pc=0x196f0c434`（`ldr x2, [x0, #0x10]`，`x0=0`）反复崩溃 36 次；反汇编 `0x196e91310` 确认调用 `MTLDevice newBufferWithBytesNoCopy:length:options:deallocator:` 返回 `nil`。对照客体插件源码 `target/reims-vgpu/guest/bundle/src/RgfxBuffer.mm`（`rgfxMappedReadable`）与 `RgfxRegion.cpp`，插件必须调用 `mach_vm_region`（MIG `4816`）与 `mach_vm_region_recurse`（MIG `4815`）检查地址空洞、读写权限、`object_id_full` 与 `external_pager`，此前 WSM 均未实现。
- **已实施修复**：
  - [src/vm.rs](../src/vm.rs)：新增 `VmRegion` 区域区间表与 `region_at_or_after`（追踪权限、最大权限、对象偏移、唯一 `object_id`、`shared`/`external_pager`、remap 别名/拷贝与稀疏保留区间），新增 5 项单测全部通过；
  - [src/runtime/mach.rs](../src/runtime/mach.rs)：实现 MIG `4815`（`mach_vm_region_recurse`，按容量返回 `V2`/`V1`/`V0`/`SHORT` 布局）与 MIG `4816`（`mach_vm_region`，返回含 `MACH_PORT_NULL` 端口描述符的复杂消息与 `VM_REGION_BASIC_INFO_64`）；
  - [tests/phase5_memory_entry.rs](../tests/phase5_memory_entry.rs)：新增 `metal_buffer_queries_observe_permissions_holes_and_object_offsets` 并通过（`memory23.log` 11/11 通过）。

### E. 图形验收状态机完善、临时诊断全清与文档同步

- [src/session.rs](../src/session.rs)：新增 `Session::start_phase5_with_capture`，自动创建当前会话帧目录（解决 `login18` 目录缺失导致截图被禁用的问题）。
- [tests/common/gui_session.rs](../tests/common/gui_session.rs)：将 `launchctl print gui/501` 域切换期间的精确退出码 `125` 与超时归为 `Transient`/`Pending`（解决 `login18` 过早 panic），同时保持注销判定严格要求精确退出码 `112` 与域不存在报错。
- [tests/common/win_input.rs](../tests/common/win_input.rs)：新增客体注销组合键（`⌥⇧⌘Q`：`0x38` + `0x2a` + `0xe05b` + `0x10`，仅 `PostMessageW` 投递本会话窗口）。
- [tests/phase5_graphics.rs](../tests/phase5_graphics.rs)：
  - 完整实现 `Login → Submitted → LoggingOut → Returning` 状态机、注销后返回登录页密码框非敏感字符输入/退格像素可逆校验（`field_responded`）与 17 项无固件单测；
  - 新增 `menu_visible` 检测左上角前台应用菜单栏多标签文本边缘，防止 `login20` 将黑底顶部渐变误判为就绪桌面而过早触发注销；
  - **已移除 `WSM_LS_FIXTURE` 缓存分支**，全部按无缓存冷启动运行。
- **已清理全部临时诊断**：`src/runtime.rs` 的 `WSM_SAMPLE_IMAGES`/采样循环/`container failure` 退出诊断/`audit-check` 与 `src/runtime/threads.rs` 的 `sample_stacks` 均已删除（`git grep` 验证零残留）。
- [docs/reims-vgpu.md](../docs/reims-vgpu.md)：已补充无缓存冷启动键鼠登录注销验收说明。

---

## 三、当前未解阻断与关键现场分析（接手首要排查项）

### 1. 【P0 阻断】`login23`（引入 MIG `4815`/`4816` 后）登录页长时间未画出

- **对比事实**：
  - `login22`（**不含** `4815`/`4816`）：无缓存冷启动在 **479s** 完成登录页渲染、光标测量（中位 `23.57 ms`）并提交登录，进入 `gui/501` 并呈现金门大桥 Aqua 桌面；
  - `login23`（**加入** `4815`/`4816` 后）：同样无缓存冷启动，`WindowServer`（PID 132）于 `08:59:37` 输出 `DXGI Present frame=1`，`SecurityAgent`（PID 157）于 `09:04:16` 启动并打开 RGFX 上下文，日志第 41693 行首次出现 `reims-vgpu: degradation counts: no-copy-buffers 1, ... rt-imports 1`（证明 `newBufferWithBytesNoCopy` 首次走通 `mach_vm_region`/`mach_vm_region_recurse`）；但此后直至 `17:32`（运行约 **34 分钟**，`SwapEnd` 达到 `9474`）画面一直停在近全黑（`wsm-15816-frame-002510.bmp` 仅 299 / 2,073,600 即 0.01% 非零像素），从未出现 `WindowServer widespread content`，也未报错或崩溃，最后被主动中止。
- **重点怀疑方向**：
  1. **首要核查 `4815`/`4816` 与 `reims-vgpu` `no-copy-buffers` / `rt-imports` 的交互**：此前 `mach_vm_region` 返回未实现时，`SecurityAgent` / `WindowServer` 的 `newBufferWithBytesNoCopy` 直接失败回退到了复制路径，因而正常画出登录页；接入 `4815`/`4816` 后，`SecurityAgent` 首次进入 `RgfxBuffer` / `RgfxMemoryShadow` / `RgfxFilePages` 的 `no-copy` 路径（`rt-imports 1`、`selector=0x102` 仅 102 次后停滞，对比 `login22` 为 272 次），需检查：
     - [src/runtime/mach.rs](../src/runtime/mach.rs) 中 `4815`/`4816` 的回复结构偏移、字段语义（尤其是 `VM_REGION_BASIC_INFO_64` 的 `offset` 对齐、复杂消息端口描述符长度、`VM_REGION_SUBMAP_V2` 的 `share_mode`/`external_pager`/`object_id_full` 是否与 Darwin ARM64 ABI 完全一致）；
     - [src/vm.rs](../src/vm.rs) 中 `VmRegion` 的 `object_id`、`offset`、`shared`、`external_pager` 在文件映射/匿名映射/共享内存/`mach_vm_remap` 场景下是否误导了 `RgfxFilePages` / `RgfxMemoryShadow`（例如误判写权限、误缓存只读页或漏同步脏页导致 Metal 缓冲区读到全零）；
     - `target/reims-vgpu/guest/bundle/src/RgfxBuffer.mm`、`RgfxFilePages.cpp`、`RgfxRegion.cpp`、`RgfxMemoryShadow.hpp` 对 `mach_vm_region` / `mach_vm_region_recurse` 返回值的精确期望。
  2. **确认 `SecurityAgent`（PID 157）与 `WindowServer`（PID 132）在 `login23` 中的真实阻塞点**：必要时做极短诊断复现（或在独立单测中对照 `tex_probe nocopy` 逻辑测试 `4815`/`4816` + `reims-vgpu`），不要盲目跑 30 分钟长测。

### 2. 【P0 阻断】`login22` Aqua 桌面菜单栏/Dock 未就绪与 `snapshot()` 静止画面超时

- **菜单栏与 Dock**：`login22` 已目视确认金门大桥桌面、右上角系统状态栏与 `Macintosh HD` 图标（见 `target/phase5/login22-frames/wsm-27696-frame-004619.png`），但左上角应用菜单栏与底部 Dock 尚未绘出，原因是 `iconservicesagent` 每次启动均因 `newBufferWithBytesNoCopy` 返回 `nil` 崩溃（36 次），拖住了 `Dock` / `Finder`。解决上面 #1（让 `4815`/`4816` 既不拖垮 `SecurityAgent` 又能让 `iconservicesagent` 正常工作）后，应立即观察左上角应用菜单栏与 Dock 是否出现。
- **`tests/phase5_graphics.rs:728` `snapshot()` 30 秒超时缺陷**：
  - 在 `login22` 运行到 `1752.98s` 时，`tests/phase5_graphics.rs:728` 的 `snapshot()` 发出 `capture_next_frame()` 后，因桌面画面静止超过 30 秒没有新的 `SwapEnd` 帧提交，直接 panic `"no desktop capture for Aqua"`。
  - **建议修复**：当 `menu_visible` 轮询阶段再次等待截帧时，若 `WindowServer` 在 30 秒内未产生新帧（画面静止），说明与上一帧相比无变化，不应直接 panic 终止等待，而应允许取消/跳过本次静帧采样继续轮询状态机，或仅在超过总 `WSM_OBSERVE_SECONDS` 时报告完整阶段上下文。
- **注销快捷键实际验证**：`login20` 因早期 `menu_visible` 尚未加入而在黑底渐变期过早发出了 `⌥⇧⌘Q`，至今尚无在**菜单栏已就绪的真实 Aqua 桌面**下触发 `⌥⇧⌘Q` 的实测记录。等菜单栏与 Dock 出现后，需观察 `⌥⇧⌘Q` 是否被 `WindowServer`/`loginwindow` 消费、是否出现确认弹窗（若有弹窗可查截图确认），以及 `sessionlogoutd` 退出 `gui/501` 后新 `SecurityAgent` 能否重绘并返回可交互登录页。

### 3. 【P1 已知问题】`wsm-vgpu` 并行单测触发 `HostResources`（code `-2`）

- `regression22-gpu.log` 中默认多线程跑 `cargo test --locked --release -p wsm-vgpu -p wsm-display -- --include-ignored --nocapture` 时，`wsm_vgpu::tests::native_control_and_context_lifetime` 失败于 `crates/wsm-vgpu/src/lib.rs:195:38`（`reims-vgpu device init failed HostResources`，code `-2`）；加入 `--test-threads=1`（`gpu23.log`）后全绿通过（`wsm_display` 6/6、`wsm_vgpu` 3/3）。
- **原因**：`crates/wsm-vgpu/bridge/control.rs` 的 `RGFX` 互斥锁与 `crates/wsm-vgpu/bridge/lib.rs` 的 `PLATFORM` 在同进程多线程同时初始化 Vulkan / 主机资源时发生冲突。
- **处理建议**：确认是在 `crates/wsm-vgpu` 测试/桥接中串行化设备初始化，还是在回归命令与文档中明确要求 `--test-threads=1`。

---

## 四、当前工作区与本机状态

- **Git 状态**：`HEAD` 为 `697e412`，工作区共 **22 个已修改文件**、无未跟踪文件，`git diff --check` 干净。**切勿 `git reset` 回退已有提交或改动 `vendor/dynarmic`**。
  - 主要改动清单：
    - 容器与权限：[src/vfs.rs](../src/vfs.rs)、[src/runtime/files.rs](../src/runtime/files.rs)、[src/runtime/files/attrs.rs](../src/runtime/files/attrs.rs)、[src/runtime/spawn.rs](../src/runtime/spawn.rs)、[src/runtime/boot.rs](../src/runtime/boot.rs)、[tests/phase4_files.rs](../tests/phase4_files.rs)、[tests/phase5_vault.rs](../tests/phase5_vault.rs)；
    - 进程信号、`KERN_PROC_ALL` 与 FP16：[src/ipc.rs](../src/ipc.rs)、[src/ipc/kernel.rs](../src/ipc/kernel.rs)、[src/runtime.rs](../src/runtime.rs)、[src/runtime/fp16.rs](../src/runtime/fp16.rs)、[src/runtime/threads.rs](../src/runtime/threads.rs)、[tests/phase4_spawn.rs](../tests/phase4_spawn.rs)、[tests/phase4_threads.rs](../tests/phase4_threads.rs)；
    - Mach VM 区域查询：[src/vm.rs](../src/vm.rs)、[src/runtime/mach.rs](../src/runtime/mach.rs)、[tests/phase5_memory_entry.rs](../tests/phase5_memory_entry.rs)；
    - 图形验收与文档：[src/session.rs](../src/session.rs)、[tests/common/gui_session.rs](../tests/common/gui_session.rs)、[tests/common/win_input.rs](../tests/common/win_input.rs)、[tests/phase5_graphics.rs](../tests/phase5_graphics.rs)、[docs/reims-vgpu.md](../docs/reims-vgpu.md)。
  - **待格式化**：部分修改文件尚未统一执行 `rustfmt --edition 2024 --config skip_children=true <modified_files>`（注意仓库有大量历史未格式化文件，**不要**跑全仓 `cargo fmt --all`）。
- **无残留进程**：已核实当前无运行中的 `wsm*`、`cargo*`、`rustc*` 进程。
- **磁盘空间与日志清理**：`E:` 盘当前可用 **3.86 GiB**（空间偏紧）。`target/phase5/` 中保留了本轮日志（`login18`–`login23.log`、`mcm1`–`mcm6.log`、`regression22-*.log`、`gpu23.log`、`check23.log`、`memory23.log`）及对应 `*-frames/` 目录。**建议开工前先清理旧轮次冗余 `.bmp` 帧**（保留关键 `.png` 证据图如 `login22-frames/wsm-27696-frame-003450.png`、`004619.png`），防止长测写满磁盘。
- **宿主机资源限制**：本机 16 GB 内存，单轮图形冷启动约占 8–15 GB。**严禁同时启动两组固件测试或并行构建同一 `target`**；自动键鼠登录期间切勿将物理鼠标移入 `WSM — macOS` 窗口。

---

## 五、接手执行清单（直至 Phase 5 验收完成）

> **重要验收准则**：
> 1. **必须目视实际画面**（优先将捕获 BMP 转为缩放 PNG 查看，避免抢夺焦点或全局键鼠操作），不得仅凭进程存活、`launchctl print` 或帧计数宣称桌面或返回登录页可用；
> 2. **严格保护凭证安全**：仅使用 `tests/common/directory.rs` 随机生成的一次性口令，严禁在日志与文档中输出口令明文、扫描码或输入期连续截图。

### P0　定位并修复 `login23` 登录页停滞（`4815`/`4816` 与 `no-copy-buffers` 路径）

1. 核对 `src/runtime/mach.rs` 的 `4815`/`4816` 消息编解码与 `src/vm.rs` 的 `VmRegion` 字段语义（特别是 `object_id`、`offset`、`prot`/`max_prot`、`shared`/`SM_SHARED`、`external_pager`、`VM_REGION_BASIC_INFO_64` 的 64-bit `offset` 与对齐），对照 `target/reims-vgpu/guest/bundle/src/RgfxBuffer.mm`、`RgfxFilePages.cpp`、`RgfxRegion.cpp` 和 `RgfxMemoryShadow.hpp` 排查 `SecurityAgent` 在 `no-copy-buffers 1` / `rt-imports 1` 后未画出登录页的精确原因。
2. 必要时对比 `login22.log` 与 `login23.log` 中 `SecurityAgent`（PID 157）与 `WindowServer`（PID 132）的 RGFX / `IOConnect` / Mach 差异，补足对应无固件单测（例如在 `tests/phase5_memory_entry.rs` 覆盖文件映射、匿名映射、只读/读写切换、remap 与偏移边界）。
3. 同步修复 [tests/phase5_graphics.rs](../tests/phase5_graphics.rs) 中 `snapshot()` 在桌面静止 30 秒无新 `SwapEnd` 时直接 panic `"no desktop capture for Aqua"` 的问题。

### P1　跑通无缓存冷启动端到端图形“登录 → 可用 Aqua 桌面 → 注销 → 返回可交互登录页”闭环

1. 清理旧轮次冗余 `.bmp` 后，用 [docs/reims-vgpu.md](../docs/reims-vgpu.md) 中的正式无缓存冷启动命令运行 `phase5_graphics::window_server_desktop`（`WSM_TEST_LOGIN=1`、`WSM_OBSERVE_SECONDS=2100`、`WSM_CAPTURE_FRAMES_DIR=target/phase5/login24-frames`）：
   - 目视确认登录页截图（壁纸、时钟、账户、密码框）与 6 点光标实时跟随延迟；
   - 确认 `iconservicesagent` 不再崩溃，目视确认登录后的 Aqua 桌面出现完整壁纸、顶部应用菜单栏、状态栏及 Dock/Finder 桌面内容；
   - 验证 `⌥⇧⌘Q` 触发真实注销（若客体弹出确认框或未响应快捷键，抓取单帧排查并补齐正确交互/缺失系统接口），确认原 Aqua 进程退出、`launchctl print gui/501` 返回精确 `112`（`Absent`），新 `SecurityAgent` 重绘登录页且密码框对非敏感测试字符和退格产生可逆像素变化；
   - 留存登录页、Aqua 桌面与返回登录页的清晰 PNG 证据图。

### P2　处理 `wsm-vgpu` 并行单测、最终全量串行回归与文档收尾

1. 处理 `wsm-vgpu::tests::native_control_and_context_lifetime` 并行触发 `HostResources`（`-2`）的问题（在桥接/测试侧串行化，或明确 `--test-threads=1`）。
2. 确认无任何临时诊断代码残留，对本轮全部改动文件运行 `rustfmt --edition 2024 --config skip_children=true <files>` 与 `git diff --check`。
3. 串行重跑全部回归确认零回归（尤其在修改 `src/vm.rs` / `src/runtime/mach.rs` 之后）：
   ```powershell
   Remove-Item Env:WSM_REIMS_DLL -ErrorAction SilentlyContinue
   git diff --check
   cargo test --workspace --locked --release --all-targets --no-fail-fast
   cargo test --locked --release --no-fail-fast --test phase5_launchctl --test phase5_services -- --ignored --nocapture --test-threads=1
   cargo test --locked --release --test phase5_vault --test phase5_launchservices -- --include-ignored --nocapture --test-threads=1

   $env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
   cargo test --locked --release -p wsm-vgpu -p wsm-display -- --include-ignored --nocapture --test-threads=1
   cargo test --locked --release --test phase5_iokit -- --include-ignored --nocapture --test-threads=1
   ```
   并保证最终代码上跑通一次无缓存冷启动 `phase5_graphics::window_server_desktop`。
4. 全套验收与目视确认通过后，按实测结果同步更新 [docs/07-roadmap.md](07-roadmap.md)、[docs/reims-vgpu.md](reims-vgpu.md)、[docs/phase5-services.md](phase5-services.md) 与 [README.md](../README.md) 的阶段状态与复测命令（并按需说明限制项，如 FP16 兜底暂不模拟 FPCR/FPSR、已打开描述符权限缓存语义等）。
