# Phase 5 交接记录 4（MIG `3215` / syscall `520` 修复、Aqua 黑屏根因定位与收尾待办）

更新于 2026-12-20。承接[交接记录 1](phase5-handoff.md)、[交接记录 2](phase5-handoff-2.md)与[交接记录 3](phase5-handoff-3.md)。工作区为 Windows x64 上的 `E:\wsm`，客体为本地官方 macOS 27.3（26C62，j313ap）。**Phase 5 尚未完成**，验收依据为[路线图 Phase 5](07-roadmap.md#phase-5系统服务显示输出hid-输入与图形登录)。

**一句话现状**：交接记录 3 遗留的两个 P0 崩溃（**MIG `3215` 缺失导致 `loginwindow` 崩溃**与 **BSD syscall `520` 误杀导致 `launchd` 自杀**）已全部修复并通过实机验证（`login17` 中 `loginwindow`、`WindowServer`、`launchd` 及 `gui/501` 均稳定存活超 440 秒无崩溃）。随后针对 `login17` **登录后仍停在黑屏**定位出了三组核心根因——**`secinitd`/容器接口缺口（`__persona`/`__gettid`/`ATTR_CMN_DATA_PROTECT_FLAGS`/`Sandbox` 扩展签发）导致 `WallpaperAgent` 与 `MenuBarAgent` 循环 `exit(1)`**、**`sysctl hw.product` 缺失导致 `ControlCenter` 崩溃**、以及 **`dynarmic` 未译码 FP16 SIMD（`fcmgt v0.4h`）导致 `iconservicesagent` 崩溃并拖死 `Dock`**——这三组修复代码均已落地且通过无固件单测（且 `MenuBarAgent` 已在真实 `launchd`+`secinitd` 下验证不再 `exit(1)`），**尚未跑新一轮图形登录实测（`login18`）与注销闭环**。

---

## 一、Phase 5 验收清单最新状态

| 验收项 | 通过条件 | 当前证据与结论 |
|---|---|---|
| 1. 完整系统服务集 | 使用固件原始清单和启动策略，核对注册、运行或未启动原因，触发按需服务并验证响应。 | **此前已通过，待最终全量串行回归**。注意 `WSM_GRAPHICS_PROBE=1` 的 `LaunchAgents` 白名单仅作用于图形探测，不影响原始 `Unfiltered` 服务验收。 |
| 2. 网络配置 | 通过 `configd` 和 SystemConfiguration 读写接口、地址、DNS 并验证订阅通知。 | **此前已通过，待最终回归**。 |
| 3. 目录认证 | 通过 `opendirectoryd` 查询用户与组，正确密码通过、错误密码拒绝。 | **已通过**（含 `login15`/`login17` 真实图形登录走通 `authorizationhost` → `pam_opendirectory.so.2` 随机口令认证）。 |
| 4. `launchctl print` | 同一会话执行 `launchctl print system` 与 `launchctl print system/com.apple.notifyd`，核对退出码、状态与 PID。 | **此前已通过，待最终回归**。 |
| 首帧来源与稳定登录画面 | 记录加速器匹配、RGFX、`reims-vgpu`、`SwapEnd`、DXGI 首帧，稳定显示真实登录界面并经前台目视确认。 | **已通过登录页验证**（`frame90.log`、`login17.log`、`docs/images/lock-screen.png`）。 |
| 客体光标实时跟随 | 移动鼠标时客体光标位置实时同步。 | **已通过登录页实测**。`login17` 6 点延迟测量：中位数 `31.00 ms`（最大 `35.49 ms`，`[35.49, 29.99, 30.46, 17.90, 34.19, 31.55] ms`）。 |
| 5. 端到端图形登录与注销 | 在 Windows 窗口用键鼠操作真实 `loginwindow` 登录测试用户，确认进入用户图形会话并可见可用桌面，注销后返回可交互登录界面。 | **进行中（未通过）**。`login17` 已验证 `gui/501`（`UserEventAgent-Aqua` PID 197，UID 501，ASID 100003）从 `344.5s` 连续稳定存活至 `785.1s` 无崩溃，但 Aqua 画面停在黑屏；三组 Aqua 黑屏根因修复已合入工作区，**待跑 `login18` 目视确认真实 Aqua 桌面并实现注销回登录页闭环**。 |

---

## 二、本轮已完成修复与根因记录

### A. 交接记录 3 遗留的两个 P0 缺陷（已修复并经 `login17` 图形实测验证）

1. **补齐 MIG `3215`（`mach_port_extract_right`）**
   - 修改文件：[src/runtime/mach.rs](../src/runtime/mach.rs)、[src/ipc.rs](../src/ipc.rs)、[src/ipc/kernel.rs](../src/ipc/kernel.rs)、[tests/phase5_identity.rs](../tests/phase5_identity.rs)。
   - 实现：`request_size(3215)` 设为 `40` 字节；`mig_call` 分发至 `Client::extract(name, disposition)` → `Request::Extract`；内核校验 `disposition ∈ 16..=21`，原子调用 `Space::take`、`disposition == 20` 时递增 `make_send_count`，再 `Space::grant` 回当前任务，以现有 `Reply::Port(extracted, kind)` 编码 40 字节复杂消息（`msgh_id = 3315`）。
   - 验证：新增单测 `mach_port_extract_right_creates_and_moves_rights_with_correct_reply_layout` 通过；`login17` 中 `loginwindow` 在切入 `gui/501` 后不再触发 `CAContextInternal.mm:4066` 断言崩溃，持续运行至测试手动结束。

2. **拆分并实现 BSD syscall `520`（`terminate_with_payload`）**
   - 修改文件：[src/runtime.rs](../src/runtime.rs)、[src/ipc.rs](../src/ipc.rs)、[src/ipc/kernel.rs](../src/ipc/kernel.rs)、[src/ipc/kernel/queue.rs](../src/ipc/kernel/queue.rs)、[src/runtime/events.rs](../src/runtime/events.rs)、[src/runtime/threads.rs](../src/runtime/threads.rs)、[src/runtime/spawn.rs](../src/runtime/spawn.rs)、[tests/phase4_spawn.rs](../tests/phase4_spawn.rs)。
   - 实现：将 `520` 与 `521`（`abort_with_payload`）拆开；`520` 校验 `target_pid <= 0 -> EINVAL`，通过会话内核 `Request::TerminateProcess(pid, 9)` 执行 XNU `cansignal_nomac` 权限检查（严禁终止 PID 1 `launchd` 返回 `EPERM`；仅允许自身、root 或 `ruid`/`euid` 匹配目标 `ruid`/`svuid`），标记 `Task::terminated`、记录 `WTERMSIG = 9` 至 `exit_status`、递增 4 字节共享原子 `termination_epoch` 并唤醒阻塞在 Mach `send`/`receive`/信号量/`kevent`/线程休眠中的目标 worker，使其干净退出且父进程 `sys_wait4` 收到精确的 Darwin 信号终止状态 `9`。
   - 验证：新增跨进程单测 `terminate_with_payload_enforces_permissions_and_kills_target_only` 通过；`login17` 中 `launchd` 不再在清理进程时自杀。

### B. `login17` 暴露的 Aqua 黑屏三组根因（已定位并完成代码修复，待 `login18` 图形验证）

`login17`（日志 `target/phase5/login17.log`，90,637 行）虽然彻底解决了 `loginwindow` 崩溃与 `launchd` 退出，但进入 `gui/501` 后 `1013`–`1907` 帧均为全黑（均值 `[0, 0, 0]`，仅 `1089`/`1149` 出现轻微加载转圈像素）。通过分析 `login17.log`、反汇编 `dyld_shared_cache_arm64e` 及独立追踪 `MenuBarAgent`/`secinitd`，定位出以下三个阻塞 Aqua 桌面渲染的根因：

1. **`secinitd` / `ContainerManager` 沙盒容器初始化失败，导致所有 App-Sandbox 代理循环 `exit(1)`**
   - **现象**：`login17` 中 `WallpaperAgent` 启动并 `exit(1)` 高达 **85 次**、`MenuBarAgent` **33 次**、`AmbientDisplayAgent` 退出，桌面壁纸与菜单栏完全无法拉起。
   - **精确根因**（独立追踪 `MenuBarAgent` 与 `secinitd` 确认）：
     - `MenuBarAgent` 在 `libsystem_secinit.dylib!_libsecinit_appsandbox` 向 `secinitd` 发送注册请求，收到 704 字节错误回包后在 `0x2d1899510` 调用 `_exit(1)`；
     - 追踪 `secinitd` 处理该请求的系统调用暴露出 4 处内核接口缺口：
       1. BSD syscall `494`（`__persona`：`kpersona_get` op=4 与 `kpersona_pidinfo_audit_token` op=10）返回 `ENOTSUP (45)`，而 `libsystem_containermanager.dylib!_container_audit_token_get_launch_persona`（`0x18714f888`）仅将 **`ESRCH (3)`** 视为“当前无 persona”并继续流程，遇到 `45` 直接报错；
       2. BSD syscall `286`（`__gettid` / `pthread_getugid_np`）返回 `ENOTSUP (45)`，XNU 在线程无独立凭据时应返回 **`ESRCH (3)`**；
       3. `getattrlist` 查询 `ATTR_CMN_DATA_PROTECT_FLAGS`（`0x4000_0000`）因不在 [src/runtime/files/attrs.rs](../src/runtime/files/attrs.rs) 的 `VALID` 掩码中而返回 `EINVAL (22)`；
       4. `__mac_syscall("Sandbox", 5, args)`（`_sandbox_extension_issue`）与 `call == 6`（`_sandbox_extension_consume`）直接返回 `0` 未写入 `out_token`（`args+0x20`）和 `out_handle`（`args+0x10`），空字符串扩展会被 `libsystem_secinit` 判定为非法扩展。
   - **已实施修复**：[src/runtime.rs](../src/runtime.rs) 补齐 `286`/`494 -> ESRCH (3)` 及 `__mac_syscall("Sandbox", 5/6)` 写回非空扩展字符串与正句柄；[src/runtime/files/attrs.rs](../src/runtime/files/attrs.rs) 将 `0x4000_0000` 加入 `VALID` 并返回 `0u32`。
   - **已验证**：修复后在真实 `launchd` + `secinitd` 环境下单独运行 `MenuBarAgent`，不再于 `secinit` 阶段 `exit(1)`，稳定存活满 15 秒探测期。

2. **`ControlCenter` 因缺失 `sysctl hw.product` 触发 `brk #1` 反复崩溃（4 次）**
   - **现象**：`login17` 中 `ControlCenter` 反复在 `ControlCenter.framework` `0x20b682af0` 触发 `guest exception code=8 (brk #1)`。
   - **精确根因**：反汇编确认 `0x20b682a50` 调用 `libMobileGestalt.dylib!_MGCopyAnswer("ProductType")` → `0x186ec99e0` 查询 `sysctlbyname("hw.product")`，缺失返回 `nil` 后直接触发 `cbz x24, brk #1`。
   - **已实施修复**：[src/runtime.rs](../src/runtime.rs) 将 `"hw.product"` 映射至 `[6, 2]`（与 `hw.model` 共享 `"MacBookAir10,1\0"`）。

3. **`iconservicesagent` 在 `RenderBox` 的 FP16 SIMD 指令触发未译码异常（18 次），导致 `Dock` 主线程死等图标生成**
   - **现象**：`login17` 中 `iconservicesagent` 反复在 `RenderBox.framework` `pc=0x196e2bf64 insn=0x2eca2580` 触发 `guest exception code=0`（`UnallocatedEncoding`）；同时 `Dock` 主线程 8 次采样全部停在 `IconServices.framework!___46-[ISConcreteIcon generateImageWithDescriptor:]_block_invoke` 同步等待 `iconservicesagent`。
   - **精确根因**：`0x2eca2580` 为 ARMv8.2-A FEAT_FP16 向量指令 `fcmgt v0.4h, v12.4h, v10.4h`（扫描 `RenderBox` `__text` 另含 `fadd/fsub/fmul/fcmeq/fmla .4h`）。当前 `vendor/dynarmic`（处于 `.gitignore`，本轮按用户要求不修改 `vendor/dynarmic`）的 `a64.inc` 注释掉了上述 FP16 SIMD 译码。
   - **历史记录**：早期版本曾在 [src/runtime.rs](../src/runtime.rs) 的 `StepExit::UndefinedInsn { code: 0 }` 分支使用 Rust FP16 回退。该路径已由 Dynarmic 原生 FEAT_FP16 译码和执行取代，当前版本不再包含 `src/runtime/fp16.rs`。
   - **状态更新（2026-12-25）**：Dynarmic 集成已补齐原生 FP16 执行，`src/runtime/fp16.rs` 及运行时 fallback 已删除。FP16 算术、比较与转换直接执行测试分别为 6/6、4/4、5/5 通过。转换回归还覆盖负数转无符号整数的舍入边界，`FCVTNU(-0.5)` 舍入到零只报告 IXC，`FCVTAU(-0.5)` 舍入到负一报告 IOC。

---

## 三、待排查的潜在隐患（`login18` 重点观察项）

1. **`Finder` 主线程阻塞在 `stateDirectoryAtLaunch` 及 `containermanagerd` 高频查询 `usermanagerd`**
   - 在 `login17` 末尾连续 5 次栈采样中，`Finder` 主线程均停在 `AppKit!-[NSPersistentUIRemoteStorageClient stateDirectoryAtLaunch]`（调用 `svc=0x177` `kevent_id` 同步等待 `talagentd` 的 `com.apple.appkit.restoration_storage`），阻止了 `-[NSWindow _reallyDoOrderWindow:]`。
   - 此外，`login17` 进入 `gui/501` 后，`containermanagerd`（PID 208）累计发起了 **3,317 次**对 `com.apple.mobile.usermanagerd.xpc` 的失败查找（因为 [src/runtime/boot.rs](../src/runtime/boot.rs) 的 `GRAPHICS` 白名单未包含 `com.apple.mobile.usermanagerd`）。
   - **排查方向**：先跑 `login18` 验证上述三组修复（特别是 `secinitd`/`__persona`/`Sandbox` 扩展修复后 `talagentd` 和 `WallpaperAgent` 能否恢复正常）是否已使桌面成功渲染；若 `Finder` 仍卡在 `stateDirectoryAtLaunch` 或 `containermanagerd` 持续报错，在 `WSM_SAMPLE_IMAGES` 中加入 `talagentd` 查看其卡点，并评估是否需在 `GRAPHICS` 放行 `com.apple.mobile.usermanagerd`（`com.apple.mobile.usermanagerd.plist` 存在于固件 `LaunchDaemons` 中）。
2. **`login16` 暴露的自动输入与宿主机负载注意事项**
   - 本机内存 16 GB，跑 32–50 个软件 JIT 客体进程占用约 9.6 GB 内存，且几十个进程在 `kevent` 中每 5ms 轮询 `wsm-sessiond` 会使宿主机感觉偏卡。
   - 自动图形登录期间切勿将物理鼠标移入 `WSM — macOS` 窗口，否则会干扰 `win_input` 点击密码框坐标（`login16` 曾因此导致口令未进入密码框）。

---

## 四、当前工作区与本机状态

- **Git 状态**：基于提交 `429c994`（无新增提交），工作区共 20 个已修改文件与 6 个未跟踪路径。**切勿 `git reset` 回退已有提交或用户修改（如 `README.md` 与 `docs/images/lock-screen.png`）**。
  - 本轮新增/主要改动：
    - [src/ipc.rs](../src/ipc.rs)、[src/ipc/kernel.rs](../src/ipc/kernel.rs)、[src/ipc/kernel/queue.rs](../src/ipc/kernel/queue.rs)、[src/runtime/mach.rs](../src/runtime/mach.rs)、[src/runtime/spawn.rs](../src/runtime/spawn.rs)、[src/runtime/events.rs](../src/runtime/events.rs)、[src/runtime/threads.rs](../src/runtime/threads.rs)：MIG `3215` 与 syscall `520` 完整实现；
    - [src/runtime.rs](../src/runtime.rs)、[src/runtime/files/attrs.rs](../src/runtime/files/attrs.rs)：`__persona`/`__gettid` 返回 `ESRCH`、`__mac_syscall("Sandbox", 5/6)`、`ATTR_CMN_DATA_PROTECT_FLAGS`、`hw.product` 与当时的 FP16 回退（现由 Dynarmic 执行）；
    - [tests/phase5_identity.rs](../tests/phase5_identity.rs)、[tests/phase4_spawn.rs](../tests/phase4_spawn.rs)：对应单元测试（均已通过，且最新 `release` 版 `wsm.exe` / `wsm-sessiond.exe` 已编译就绪）。
- **无残留进程**：当前无运行中的 `wsm.exe`、`wsm-sessiond.exe` 或 `cargo.exe`。
- **磁盘空间**：`E:` 盘当前可用 **5.07 GiB**（已清理 `login16`/`login17` 及早期冗余 `.bmp` 帧，保留关键 `.png` 证据图与 `target/phase5/cache86`、`login17.log`）。

---

## 五、接手待完成项（直至 Phase 5 验收完成）

> **重要验收准则**：
> 1. **必须目视实际画面**，不得仅凭进程存活、`launchctl print` 或帧计数宣称桌面或登录界面可用；查看窗口或转换捕获帧时不得抢夺焦点或注入全局输入。
> 2. **严格保护凭证安全**：仅使用 `tests/common/directory.rs` 随机生成的临时口令，严禁在日志与文档中输出口令明文、扫描码或输入期连续截图。

### P0　运行 `login18` 验证 Aqua 桌面渲染

1. 先用 `WSM_LS_FIXTURE=target/phase5/cache86` 跑一轮 `phase5_graphics::window_server_desktop`（`WSM_TEST_LOGIN=1`、`WSM_MEASURE_CURSOR=1`、`WSM_CAPTURE_FRAMES_DIR=target/phase5/login18-frames`、`WSM_OBSERVE_SECONDS=660`、`WSM_SAMPLE_IMAGES=loginwindow,Dock,Finder,SystemUIServer,WindowManager,talagentd`），输出至 `target/phase5/login18.log`（注意用 `cmd /c "... > log 2>&1"` 生成 UTF-8 日志，避免 PowerShell `*>` 写出 UTF-16）。
2. 检查 `login18.log` 与 `login18-frames`：
   - 确认 `WallpaperAgent`、`MenuBarAgent`、`ControlCenter`、`iconservicesagent` 不再循环崩溃/退出；
   - 将进入 `gui/501` 后捕获的最新 BMP 转为 PNG 并**目视检查**是否出现真实 Aqua 桌面（壁纸、菜单栏、Dock 或 Finder）；
   - 若仍黑屏：优先检查 `talagentd` / `Finder` 的 `stateDirectoryAtLaunch` 阻塞、是否需要放行 `com.apple.mobile.usermanagerd`，以及 `WallpaperAgent` / `Dock` / `WindowManager` 是否有新的缺失接口或异常。

### P1　完成“登录 → 稳定 Aqua → 注销 → 返回可交互登录界面”端到端闭环

1. **补充客体注销组合键**：在 [tests/common/win_input.rs](../tests/common/win_input.rs) 中为当前会话窗口补充组合键发送辅助（`⌥⇧⌘Q` 对应左 Alt `0x38` + 左 Shift `0x2a` + 左 Win `0xe05b` + `Q` `0x10`，已核验 `MapVirtualKeyW` 与 `wsm-display/src/input.rs` / `src/ipc/kernel/hid.rs` 修饰键链路匹配；需注意按住修饰键再敲击 `Q` 后按逆序释放），仅通过 `PostMessageW` 投递至本会话 `WSM.DXGI`。
2. **完善 [tests/phase5_graphics.rs](../tests/phase5_graphics.rs) 验收状态机**：
   - 登录页广域内容稳定后，执行 `cursor::measure` 验证光标实时跟随，再点击密码框提交当轮随机口令；
   - 使用 [tests/common/gui_session.rs](../tests/common/gui_session.rs) 的 `gui_session::Stable` 确认同一 UID 501、真实登录 ASID 的 Aqua 作业连续存活满 5 秒，并确认 Aqua 桌面呈现广域非黑内容且留存/目视核验桌面截图；
   - 发送客体注销快捷键，等待原 Aqua 进程退出、`gui_session::probe` 返回精确 `State::Absent`（退出码 `112`）；
   - 处理注销期间 `WindowServer` 与新 `loginwindow` 实例重启后的 PID 更新（同时兼容 `WINDOW_SERVER` 与 `RESOLVED_SERVER`），确认新 `SecurityAgent` 重新呈现广域稳定登录页，并通过非敏感字符输入+退格及目视截图验证返回后的登录页可交互。
3. **无缓存冷启动验证**：移除 `WSM_LS_FIXTURE` 临时缓存分支，留足 `WSM_OBSERVE_SECONDS`（冷启动建库 + 登录 + Aqua 驻留 + 注销重绘），完整跑通一次冷启动图形登录与注销闭环。

### P2　清理临时诊断、全量串行回归与文档收尾

1. **清理所有临时诊断**：
   - 移除 [src/runtime.rs](../src/runtime.rs) 的 `exit` 栈采样（`loginwindow` 退出采样）、`audit-check` 打印与 `WSM_SAMPLE_IMAGES`；
   - 移除 [src/runtime/threads.rs](../src/runtime/threads.rs) 的 `sample_stacks`；
   - 清理 [src/ipc/kernel/queue.rs](../src/ipc/kernel/queue.rs) 残留的临时诊断分支；
   - 确认 [tests/phase5_graphics.rs](../tests/phase5_graphics.rs) 已删除 `WSM_LS_FIXTURE`。
2. **格式与差异检查**：对改动文件执行 `rustfmt --edition 2024 --config skip_children=true` 与 `git diff --check`。
3. **全量串行回归**（切勿并行启动多组固件或并行构建同一 `target`）：
   ```powershell
   Remove-Item Env:WSM_REIMS_DLL -ErrorAction SilentlyContinue
   git diff --check
   cargo test --workspace --locked --release --all-targets --no-fail-fast
   cargo test --locked --release --no-fail-fast --test phase5_launchctl --test phase5_services -- --ignored --nocapture --test-threads=1
   cargo test --locked --release --test phase5_vault --test phase5_launchservices -- --include-ignored --nocapture --test-threads=1

   $env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
   cargo test --locked --release -p wsm-vgpu -p wsm-display -- --include-ignored --nocapture
   cargo test --locked --release --test phase5_iokit -- --include-ignored --nocapture --test-threads=1
   ```
   随后在可交互 Windows 桌面运行无缓存冷启动的 `phase5_graphics` 正式验收（含光标延迟测量、登录、目视 Aqua 桌面与注销回登录页闭环）。
4. **同步更新文档**：全套回归与目视验收通过后，更新 [docs/07-roadmap.md](07-roadmap.md)、[docs/reims-vgpu.md](reims-vgpu.md)、[docs/phase5-services.md](phase5-services.md) 与 [README.md](../README.md) 的阶段状态。
