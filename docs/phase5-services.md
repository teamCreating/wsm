# Phase 5 系统服务和网络配置

2026-12-19 在 Windows x64 上用 macOS 27.3（26C62，j313ap）串行复测，当时的 5 个服务测试全部通过。此后增加了[新账户密码写入测试](#本地目录认证)，当前命令共运行 6 项。完整作业清单、按需启动、网络配置、本地目录认证和 `launchctl` 查询覆盖路线图中的 4 项服务验收。[窗口呈现与图形登录](reims-vgpu.md#真实固件验证)需单独验收。

## 固件与静态信任缓存

首次安装按[固件准备指南](firmware.md)执行。`wsm-fwprep install` 会提取所选 `BuildIdentity` 声明的 `StaticTrustCache` 和对应的 Cryptex 信任缓存。已有运行目录可用原固件[补齐信任缓存](troubleshooting.md#补齐信任缓存)。

[提取程序](../crates/wsm-fwprep/src/trust_cache.rs)按现有 `manifest.json` 选择板型并核对系统版本与构建号。它用 `BuildManifest.plist` 中的 SHA-384 校验整个 IM4P，要求类型为 `trst`，核对 v2 条目数、长度和 CDHash 排序，再将去掉 IM4P 封装的内容写入 `runtime-out/StaticTrustCache.bin`。清单新增 `static_trust_cache_sha256`，原有系统文件、共享缓存和可写卷无需重建。旧清单缺少该字段时，`verify` 会跳过静态信任缓存。`trust cache entries` 是所有已校验信任缓存的条目总数，不能单凭这个数判断是否包含静态信任缓存。

26C62 的原始条目为 `Firmware/141-78788-086.dmg.aea.trustcache`。提取后共 445,872 字节、18,577 条记录，SHA-256 为 `bc0bd959479decc440e687e6cc00420e8fb9044f4fea0b8cff789295cd4c61b7`。当时的 `verify` 同时通过 82 个共享缓存文件、542,284 条文件索引和 355 个注册表节点的检查。提取 App Cryptex 后，文件索引数和信任缓存条目总数会变化。

[运行时](../src/runtime/signature.rs)核对缓存的 SHA-256，按 CodeDirectory 的 CDHash 查找记录，并核对签名覆盖的代码页及权限数据后才报告平台身份。当前支持 SHA-256 和 4 KiB、16 KiB 签名页。缓存缺失或校验失败时，该路径不会授予平台身份。这套检查默认本机提供的 IPSW 可信，没有单独验证 `BuildManifest.plist` 的 Apple 签名。

## 旧版解包目录中的内联文件

早期版本会把带 0xCC 标记的 decmpfs 类型 9 文件写成全零。受影响的文件包括容器管理器的 `Container.User.Data.plist`。新安装会直接解码这些文件。已有的本地运行目录可在停止会话后用以下命令预览和修复。

```powershell
cargo run --locked --release -p wsm-fwprep -- repair-inline --dir .\runtime-out
cargo run --locked --release -p wsm-fwprep -- repair-inline --dir .\runtime-out --apply
```

工具核对清单中的 `fsmeta.bin` SHA-256 后，从索引保留的 `com.apple.decmpfs` 扩展属性恢复原始字节。只替换 `rootfs` 内长度匹配且全部为零的普通文件，保留非零内容、缺失文件和可写卷。26C62 本地副本中 33,766 条记录对应 32,928 个路径，其中 32,792 个已恢复，136 个内容原本正确。修复后容器配置可解析，`containermanagerd_system` 已越过原先的初始化退出点。

## LaunchServices 和受保护目录

以下两项诊断使用临时 Data 卷。请先取消 `WSM_REIMS_DLL` 设置。测试使用单独的无窗口引导配置，不启动 WindowServer 和 loginwindow。完整服务集与默认核心配置不采用此筛选。

```powershell
cargo test --locked --release --test phase5_vault --test phase5_launchservices -- --include-ignored --nocapture --test-threads=1
```

26C62 上，`launchctl print system/com.apple.lsd` 显示 `com.apple.lsd.mapdb` 从等待变为活动。固件的 `lsregister -dump` 返回了 20 个 Bundle、16 条 Claim、1,255 个 Type，版本为 27.3（26C62）。测试会核对数据库路径、非空的 Bundle 和 Type 表、实际记录以及运行中的服务 PID，因为光看命令退出码和 “Database is seeded” 看不出库是不是空的。

目录遍历使用 `getfsstat64`、卷能力、卷属性位图和目录挂载标志。运行时按页检查内存快照的权限。接收进程请求私有映射时，运行时立即复制指定页，确保写入彼此隔离。

[用户目录保护](../src/vfs/vault.rs)仅支持 `/private/var/folders/<分片>/<用户目录>/0/<类别>.dv`。客体映像需要通过静态缓存和代码校验，并具有相同名称的 `com.apple.rootless.storage.<类别>.dv` 授权。创建时即将内容隔离到 `Data/.wsm-vaults/`，使用 NTFS 备用数据流保存存储类别和 `UF_DATAVAULT`。禁止跨域改名、删除保护根、传递受保护描述符和跨映像继承。这一实现限制客体内访问，宿主仍可读取本地文件。其他 Data Vault 布局尚未实现。

## 运行服务测试

测试默认使用 `runtime-out`，也可设置 `WSM_RUNTIME_DIR`。以下命令串行运行 `phase5_launchctl` 的 1 项和 `phase5_services` 的 5 项固件测试，任一组失败时仍会执行另一组。

```powershell
cargo test --locked --release --no-fail-fast --test phase5_launchctl --test phase5_services -- --ignored --nocapture --test-threads=1
```

每项测试都通过 `WSM_DATA_DIR` 使用独立的临时可写卷，不安装预处理工具生成的硬件服务禁用项。固件和缓存保持只读。完整启动时约有 70 个 Windows 工作进程并发运行，需保留足够的内存和分页空间。2026-12-19 的记录中，`phase5_launchctl` 用时 81 秒，`phase5_services` 当时的 4 项测试合计约 588 秒，未计入后来增加的密码写入测试。

## 固件作业清单

[完整服务测试](../tests/phase5_services.rs)通过 `Session::start_phase5` 启动 PID 1。[手动观察引导](testing.md#手动观察引导)时，在未设置 `WSM_REIMS_DLL` 的终端运行 `wsm run --runtime .\runtime-out --system-services --trace-exec /sbin/launchd`，保留原始作业清单，沿用现有可写卷和服务设置。省略 `--system-services` 时使用核心服务配置。图形启动默认使用[三级服务管理](phase5-login-services.md)，选择 `WSM_GRAPHICS_SERVICES=full` 可展示完整清单并沿用图形模式的[提前启动与重试策略](../src/runtime/boot.rs)。已有卷的 launchd 设置保持原样。

一次完整启动的 `launchctl print system` 快照返回 383 个注册标签，其中 68 个有活动 PID，包括 `configd`（131）、`opendirectoryd`（160）、`notifyd`（183）。进程数会随一次性作业退出和按需服务启动而变化。测试逐项打印路径、标签、上次退出状态、PID 或启动条件，并向会话服务核实活跃 PID。如果作业在核对期间退出，测试重新读取服务表，确认旧 PID 已消失并核对替代进程。固定设置 `KeepAlive=true` 的服务必须运行。设置 `RunAtLoad=true` 的已注册作业必须有 PID 或上次退出状态。

| 固件清单 | 本机观测 |
|---|---|
| 合并注册表 | 923 项，其中 499 项在 LaunchAgents 目录，424 项在 LaunchDaemons 目录 |
| 系统作业 | 423 个不同标签，两个平台变体共用 `com.apple.sysdiagnose` |
| 未注册的 40 个标签 | 31 个显式禁用，另有 9 个条件作业，详见下表 |
| 已注册但无活动 PID 的 315 个标签 | 311 个未列出上次退出码，`dynamic_pager` 退出码为 0，`pfctl`、`MobileFileIntegrity`、`iomfb_bics_daemon` 退出码为 1 |
| Mach 端点 | 逐项对照固件声明与服务表，686 个有效声明全部注册，16 个标为 `A`，670 个标为 `D`，无额外名称 |
| 通知往返 | 原始 `notifyd` 声明 `PublishesEvents=com.apple.notifyd.matching`，未增加 `RunAtLoad`。启动日志中已出现 `notifyd` 后，`notifyutil` 在同一会话收到 `org.wsm.phase5` |

| 条件作业标签（省略 `com.apple.`） | 本版固件 plist 声明的条件 |
|---|---|
| `SafeEjectGPUStartupDaemon`、`displaypolicyd` | `optional.x86_64=1` |
| `kcgend`、`kernelmanagerd` | 分别要求 `osenvironment=kcgen` 和 `use_kernelmanagerd=1` |
| `DumpPanicRecoveryOS`、`postupgraded` | 分别限定恢复或诊断引导、升级后引导 |
| `swiftuitracingsupport.xpc`、`cameraispdarwinsimd` | 分别限定开发者模式、DarwinOS 变体 |
| `metadata.mds.index.readonly` | `Spotlight/ReadOnlyIndexDaemon` 功能开关关闭时禁用 |

测试只统计已注册系统作业中值为布尔真或字典的 `MachServices` 声明，排除 `sysdiagnose` 的 DarwinOS 变体。固件中 `com.apple.devicemanagementclient.teslad` 的一个端点值是字符串 `YES`，测试单独记录这类声明。端点是否活跃取自 `endpoints` 表的 `A`、`D` 标记。部分 `D` 行已有非零端口号，但光有端口号和 PID 还不能说明服务实际处理过请求。

**服务标签、Mach 端点、通知收发及随机状态读回通过。** 条件归类依据固件声明，没有逐一读取每个开关的实际值。快照中 `WindowServer` 和 `loginwindow` 均已注册，尚无活动 PID。测试尚未逐个触发全部按需服务，也未测试长期运行的稳定性。此次完整引导仍记录到客体写入故障（`pc=0x1804dc758`）、空地址读取（`pc=0x184880370`）和部分子进程断点退出。

## 服务请求与按需启动

- `full_service_inventory` 在同一次完整引导中用 `notifyutil` 注册通知、写入随机数、读回相同值、发布并接收通知。随后核对服务总数、活跃数、端点声明及 `com.apple.system.notification_center` 的活跃标记，再用 `launchctl print system/com.apple.notifyd` 比对状态、程序路径和 PID。该请求验证运行中的通知服务能响应。
- `full_service_preferences_demand` 单独完整引导。首次查询时 `com.apple.cfprefsd.xpc.daemon` 没有 PID，端点 `com.apple.cfprefsd.daemon` 标为 `D`。两个独立的 `defaults` 客户端分别写入和读回临时域中的随机值。测试还读取临时卷 `private/var/root/Library/Preferences/<域名>.plist`，确认磁盘上的 `probe` 值一致。复查端点为 `A`、PID 201 存活，随后 `defaults delete` 成功退出。若请求前服务已运行，测试会失败。

**两项测试均已通过。** `notifyd` 的启动原因为事件发布（`event publisher`）。此前缺少 root 的临时目录，`cfprefsd` 无法通过 `T/TemporaryItems` 原子替换 plist，即使写入命令返回 0，第二个客户端仍找不到域。现在[引导代码](../src/runtime/boot.rs)根据本地目录记录创建账户临时目录，并准备 root 的偏好目录。此项验证同一会话内的读回与落盘，未测试重启后读取。

单独重跑偏好测试可执行 `cargo test --locked --release --test phase5_services -- full_service_preferences_demand --ignored --nocapture`。无需启动固件即可运行 `cargo test --locked --test phase5_services -- inventory_`，检查端点解析、服务计数和硬件条件判断。

## SystemConfiguration 动态存储

**测试配置的读取、订阅、变更和重新查询通过。** 为隔离网络测试，使用核心服务配置启动真实 `configd`，三个独立的 `scutil` 客户端使用同一会话。第一个创建回环接口 `lo0`、IPv4 地址 `127.0.0.1/8` 和测试 DNS 地址 `192.0.2.53`。第二个读回数据，订阅 `State:/Network/Global/DNS`，将地址改为 `192.0.2.54` 并通过 `n.changes` 确认收到对应的 `changedKey`。第三个重新查询新值，删除测试键。

这些客户端使用 `XBS_DISABLE_LIBINFO=YES` 将辅助账户查询限定到本地文件，并设置 `OS_ACTIVITY_MODE=disable`。服务进程沿用固件环境。该测试使用临时动态存储数据，不验证接口自动发现、系统解析器、真实 DNS 连通性、网络持久化或目录认证。

## 本地目录认证

[目录测试](../tests/phase5_services.rs)使用[临时账户](../tests/common/directory.rs)，先复制固件附带的默认用户和组，再将测试记录写入临时 Data 卷的 dslocal 节点。每次生成随机口令和盐，按 `SALTED-SHA512-PBKDF2` 格式保存摘要。启动核心服务后，固件的 `id wsmtest` 和 `id -G wsmtest` 通过默认 Libinfo 后端查询用户和组。实测用户 UID 为 501，主组为 `staff`（20），组列表为 20、12、61、100。测试明确排除 `wheel`（0）。同一会话中，`dscl . -authonly` 对正确口令返回 0，对错误口令返回 10 和 `-14090, eDSAuthFailed`。测试不打印口令。

以上 `directory_authentication` 验证预置账户。新增的 `directory_password_creation` 使用独立的临时卷，在无窗口会话中用 `dscl -create` 创建用户、用 `dscl -passwd` 设置随机密码，检查用户记录中的 `ShadowHashData`，再验证正确密码被接受、错误密码被拒绝。两项测试都可以按[账户回归步骤](08-launcher.md#62-首次设置回归)单独运行，图形登录另行验证。

早期探测中 `dscl -read` 有时会超时，`dscl -passwd` 曾触发目录服务退出。内核事件套接字支持 `configd` 注册过滤器和配置接收缓冲区，当前没有客体链路变更事件。文件锁查询按无冲突返回，尚未实现跨进程记录锁。

## launchctl 查询

[启动服务查询测试](../tests/phase5_launchctl.rs)在同一核心会话执行 `launchctl print system` 和 `launchctl print system/com.apple.notifyd`。两条命令均正常退出。测试仅对查询客户端设置 `XBS_DISABLE_LIBINFO=YES`，让账户查询使用本地文件。两个 XPC 请求仍由 `launchd` 处理，完整目录认证由上面的独立测试覆盖。`configd`、`opendirectoryd`、`notifyd` 分别为 PID 121、122、123。`notifyd` 的启动日志、系统服务表和服务详情中的 PID 一致，状态为 `running`。会话服务确认 PID 1 和表中活动进程仍存活。
