# Phase 5 苹果菜单与 Finder 菜单延迟研究

[桌面点击延迟测试](reims-vgpu.md#桌面点击延迟) · [iDroid 参考范围](06-idroid.md) · [执行器设计](03-translator.md)

2026-12-29，macOS 26C62，1920×1080，Windows x64，Ryzen 5 5600，16 GiB 内存。源码基准为 WSM `014bce7`、Dynarmic `47c2f42`、reims-vGPU `85d71eb`。本文根据已有日志、诊断栈和源码分析可行性，候选方案尚未逐项实测。

**目标是预热后两个菜单各 6 次均在 1000 ms 内展开，但已有完整实验中尚无一次达标（0/12）。** 建议先分别验证匿名页回收和 GPU 内存按需提交，再评估 Dynarmic 的访存与间接分支开销。具体每项优化能省下多少毫秒，还需要实际测量才能知道。

## 1. 测量结果与适用范围

| 操作 | 最快（ms） | 中位数（ms） | 最慢（ms） | < 1000 ms | 中位数需缩短约 | 最慢样本需缩短约 |
|---|---:|---:|---:|---:|---:|---:|
| 苹果菜单 | 1304.3 | 1394.6 | 1785.9 | 0/6 | 28.3% | 44.0% |
| Finder 菜单 | 1226.7 | 1323.3 | 1747.3 | 0/6 | 24.4% | 42.8% |
| 计算器数字键 | 436.7 | 583.9 | 784.3 | 6/6 | 已达标 | 已达标 |

下表按点击顺序保留正式样本。每轮先开苹果菜单，关闭后再开 Finder 菜单。达标按未舍入的耗时严格小于 1000 ms 计数。

| 操作（ms） | 第 1 轮 | 第 2 轮 | 第 3 轮 | 第 4 轮 | 第 5 轮 | 第 6 轮 |
|---|---:|---:|---:|---:|---:|---:|
| 苹果菜单 | 1785.9 | 1461.6 | 1439.6 | 1304.3 | 1304.4 | 1349.5 |
| Finder 菜单 | 1747.3 | 1226.7 | 1276.5 | 1536.6 | 1231.1 | 1370.2 |

原始基线 `baseline.log` 的两个菜单预热及关闭用时 38.946 秒，第一次正式点击苹果菜单在 90 秒内未检测到响应，无法计算正式基线。上表来自 `burst.log`，该轮预热及关闭用时 9.795 秒，菜单文字、关闭和计算器读数校验均通过。

该实验同时包含 JIT 代码区增量提交、寄存器读写消除、返回地址预测和输入后的后台进程等待（后台等待随后已撤销）。因此表中数据只反映当时这套组合版本，没法拆开归因到某一项改动，也不能直接代表撤销等待后的表现。另外，不同历史会话用过不同的 LaunchServices 缓存，也不适合直接对比计算加速比。

### 计时与等待

[测试驱动](../tests/phase5_graphics.rs#L1703)在菜单栏下方观察 384×322 像素。任一 RGB 通道变化超过 32 的像素占比超过 5% 时，记录首次满足条件的 [DXGI 呈现时间](../src/ipc/kernel/display.rs#L627)。起点为[投递鼠标按下消息之前](../tests/common/win_input.rs#L89)的宿主性能计数器（QPC）。两者之差衡量可见响应，菜单文字和关闭另做校验。

| 等待 | 位置及影响 |
|---|---|
| 移动指针后 150 ms | [计时起点之前](../tests/common/latency.rs#L24)，影响整轮用时 |
| 按住鼠标 75 ms | 属于输入过程，按下即展开的菜单可以在松开前完成计时 |
| 每 20 ms 查询一次 | [读取已记录的呈现时间](../tests/common/latency.rs#L28)，查询返回时间不作为终点 |
| 每 400 ms 截图检查 | [正式点击结束后](../tests/phase5_graphics.rs#L1732)检查文字和关闭状态，影响样本间隔 |

后台进程主动等待会改变 CPU 竞争、服务响应和内存活动。后续对照实验应保持输入时序、画面阈值和功能检查一致，避免同时调整调度策略。

## 2. 内存压力与 CPU 活动

从预热关闭截图到最后一次正式展开截图，约 38.5 秒内，宿主可用物理内存的最低值为 **9 MiB**，中位数为 **256 MiB**，最高值为 **713 MiB**。最后三次点击附近的可用内存最低值均超过 400 MiB，耗时仍为 1231 至 1370 ms。内存压力确实值得优化，但仅凭目前的数据还看不出消除换页后能不能压进 1 秒。

| 宿主进程 | 12 次打开期间 | 相邻打开之间（含截图、关闭等操作） |
|---|---:|---:|
| Finder | 47.1% | 15.5% |
| WindowServer | 45.2% | 45.2% |
| launchservicesd | 13.4% | 12.3% |
| wsm-sessiond | 100.6% | 109.1% |

按累计 CPU 秒数增量除以对应区间总秒数计算，100% 代表一个逻辑核。Finder 在打开期间的 CPU 占用增幅最明显。多个进程可以并行运行，不能相加得到点击延迟。调度统计中的 `sched` 也包含正常阻塞。

资源采样间隔约 100 ms。用前一张关闭截图和随后第一张展开截图的写入时间，结合点击前后的等待、相邻 launchd 日志和实测 QPC 时长，估算各次打开区间。在边界处对累计 CPU 时间做线性插值。截图写入晚于呈现，区间存在误差。将所有区间前后平移 100 ms，Finder 打开期间仍约为 47% 至 48%。

采样中的 `faults` 同时包含软缺页和硬缺页，无法直接换算磁盘读取耗时。共享页可同时出现在多个进程的[工作集](https://learn.microsoft.com/en-us/windows/win32/memory/working-set)中。后续应分开记录系统提交量、可用物理内存、私有工作集和硬缺页。

## 3. 从 iDroid 核对匿名页回收

[XNU 的 madvise 定义](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/mman.h#L202-L208)区分释放、重新使用和清零。[iDroid 参考版本](https://github.com/tiann/iDroid/blob/834398f123d02d449437b4c7cfeef511346d1b64/kernel/bsd.cpp#L1849-L1872)将 5、7 转交 Linux 的 `MADV_FREE`，由宿主在内存紧张时回收符合条件的私有匿名页。[WSM 的 syscall 75](../src/runtime.rs#L1098)对 0 至 9 直接返回成功。

| 客体请求 | 编号 | WSM 现状与建议 |
|---|---:|---|
| `MADV_FREE` | 5 | 未回收。可对完整、独占的私有匿名页试验释放 |
| `MADV_FREE_REUSABLE` | 7 | 未回收。优先统计可回收页数和重新写入频率 |
| `MADV_FREE_REUSE` | 8 | 表示重新使用。若引入延迟回收，需取消待回收状态，防止丢失后续写入 |
| `MADV_ZERO` | 11 | [已跳过未分配页](../src/vm.rs#L1404)，其余合格页原地清零。成功返回必须保证读零和别名一致 |

### 固件确实发出了回收请求

在上述 38.5 秒内，汇总完全落入区间的 [`interval` 记录](../src/runtime/boot_diagnostics.rs#L72)，至少有 **6884 次** `svc 75`。每个进程每约 4 秒只保留耗时前 16 项，[诊断没有记录该调用的 advice 参数](../src/runtime.rs#L379)。另取同一时段 60 个 `stack` 样本，按返回地址核对本地 26C62 共享缓存中的调用指令。

| 调用路径 | 栈样本数 | 参数证据 |
|---|---:|---|
| malloc 释放空闲块 | 53 | 返回地址 `0x181ed1938`，下游 `0x181ead394` 设置 `w2 = 7` |
| malloc 释放小块中的空闲页 | 6 | 返回地址 `0x181ed219c`，下游 `0x181ead314` 设置 `w2 = 7` |
| Finder 的 AttributeGraph 重新使用页面 | 1 | 返回地址 `0x19368016c`，调用者传入 0，`make_pages_reusable` 选择 8 |

59 个释放样本来自其他服务进程，说明可以从后台服务的内存占用入手。不过栈样本比例不代表全部调用的参数分布，而且多次请求可能落在同一页上，不能简单把调用次数乘以页大小来估算节省量。

### Windows 上的实现边界

1. 只处理请求完全覆盖的 16 KiB 客体页。首轮限定为可写、不可执行、无别名、非写时复制的私有匿名页。排除文件、共享区、设备页和受保护区域。
2. 在客体暂停且没有使用旧指针的访问时，通过 [`update_page_table_entry`](../src/vm.rs#L775) 清除 JIT 页表项和读取缓存，再释放旧存储。保留地址、权限和区域身份。可复用 [`LazyZero` 首次读取](../src/vm.rs#L1763)和[首次写入](../src/vm.rs#L1810)路径。
3. 立即丢弃会增加短期复用的重新分配成本。若改为延迟回收，必须能观察到重新写入，包括绕过 Rust 回调的 JIT 直接写入。不能只靠超时后释放。
4. [匿名页由 Rust 分配器管理](../src/vm.rs#L428)。释放对象后，分配器可能保留内存。若需要精确控制提交量，可评估专用页池，禁止对普通堆对象直接调用 [`VirtualFree`](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualfree)。

## 4. 降低 GPU 和映射的内存开销

### GPU 的 1 GiB BAR2

[WSM 按进程创建图形设备](../crates/wsm-vgpu/bridge/control.rs#L32)。reims-vGPU 的 [BAR2 大小为 1 GiB](https://github.com/steelbrain/reims-vgpu/blob/85d71eb0220e3e71d7670c792057a36fe324b54c/crates/reims-vgpu-graphics/src/device.rs#L343)。Windows 路径由 [Region::with_tail](https://github.com/steelbrain/reims-vgpu/blob/85d71eb0220e3e71d7670c792057a36fe324b54c/crates/reims-vgpu-graphics/src/region.rs#L127-L137) 对核心区[一次性提交](https://github.com/steelbrain/reims-vgpu/blob/85d71eb0220e3e71d7670c792057a36fe324b54c/crates/reims-vgpu-graphics/src/region/windows.rs#L18-L43)，额外尾区按需提交。

正式测量前日志累计出现 17 次 `opened RGFX context=1 region=1073741824`。这里的打开次数不等于同时存活的设备数；另外，[Windows 的 MEM_COMMIT](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualalloc) 消耗的是提交额度，物理页要到实际访问时才分配，所以不能直接按此推算占用了 17 GiB 物理内存。

建议保留 BAR2 的完整长度和稳定基址，预先提交控制环、设备信息、扫描输出和光标等固定区域。在[授权或共享块](../crates/wsm-vgpu/bridge/control.rs#L195)之前提交对应范围，失败时回滚。回收要等释放成功、[客体映射撤销](../src/runtime/mach/iokit/rgfx.rs#L459)且异步命令、队列和其他引用全部结束。先记录实际授权峰值，再估算可节省的提交量。

### 避免提前分配或复制零页

[iDroid PR #4870](https://github.com/tiann/iDroid/pull/4870) 于 2026-12-25 合并。它限制可执行重映射时的缓存维护范围，并对特定共享匿名映射回收页面，保留 GPU 可能持有的存储。作者在 Pixel 8 上报告 Safari WebContent 共享内存从 512 MB 降至采样最多 8 MB，该构建还包含其他改动。WSM 可以借鉴按实际使用量分配的原则，需在 Windows 上独立测量收益。

| WSM 路径 | 现状 | 可验证的改动与约束 |
|---|---|---|
| [map_anon_fixed](../src/vm.rs#L938) | 超过 64 页已延迟分配，1 至 64 页且有访问权限时逐页分配 | 比较不同阈值。统计未访问比例和首次写入成本，检查[小映射页表测试](../src/vm/zero_table.rs#L210) |
| [remap_pages](../src/vm.rs#L1312) | 共享重映射会先分配实际存储，复制重映射会复制可读存储 | 共享视图需共用同一份延迟分配状态。复制视图可研究双向写时复制，同时撤销源端旧写指针，覆盖重叠映射 |
| [zero_pages](../src/vm.rs#L1404) | 已分配页原地写零 | 独占匿名页可退回零页。保留整段权限预检和[共享别名可见性](../src/vm.rs#L2267) |
| [export_shared](../src/vm.rs#L2067) | 每 16 KiB 经过临时缓冲区写入目标，包括已知零页 | 限定在 [Mach 消息](../src/ipc.rs#L1114)及[内存条目](../src/runtime/mach.rs#L942)创建的全新零初始化区，跳过已知全零的完整页。已有内容的目标、非对齐快照和尾页补零保留原语义 |

## 5. Dynarmic 的 x86-64 热点

以下占比来自较早版本的高频客体 PC 采样 `edges200-hot.txt`。Finder 有 21774 个样本，WindowServer 有 29482 个。这份客体 PC 分布只用来挑出热点研究对象，并不代表本次实验的宿主 CPU 耗时或端到端加速比。

| 进程 | 主要模块及采样占比 |
|---|---|
| Finder | CoreFoundation 21.11%，两个 libobjcMsgSend 合计 18.87%，libobjc.A 15.75%，malloc 8.62%，SwiftCore 6.20%，QuartzCore 5.58%，AppKit 5.08% |
| WindowServer | QuartzCore 20.82%，malloc 14.92%，CoreFoundation 13.69%，libsystem_platform 11.65%。其中 `__platform_memmove` 占总样本的 8.42% |

**成对访存。** 26C62 的热点 `0x1855eadb8` 位于每轮搬运 32 字节的 `STNP/LDNP` 循环。[前端](https://github.com/yushu789/dynarmic/blob/47c2f4228f5ca99f4dafbcce0382b00275149ae5/src/dynarmic/frontend/A64/translate/impl/load_store_no_allocate_pair.cpp#L18)将其交给[成对访存翻译](https://github.com/yushu789/dynarmic/blob/47c2f4228f5ca99f4dafbcce0382b00275149ae5/src/dynarmic/frontend/A64/translate/impl/load_store_register_pair.cpp#L124-L130)，每条指令拆成两次访存。[x86-64 页表路径](https://github.com/yushu789/dynarmic/blob/47c2f4228f5ca99f4dafbcce0382b00275149ae5/src/dynarmic/backend/x64/emit_x64_memory.cpp.inc#L168)分别查询地址。可试验同页内共用一次地址及权限检查，保留原访问顺序。跨页、特殊映射和异常继续走原路径，核对故障 PC、寄存器及故障前已完成的写入。

**间接分支。** 两处消息发送热点 `0x190000844`、`0x188000844` 所在的 arm64e 路径包含指针认证和不同的选择器散列。[上游手写 objc_msgSend](https://github.com/yushu789/dynarmic/blob/47c2f4228f5ca99f4dafbcce0382b00275149ae5/src/dynarmic/backend/x64/a64_emit_x64.cpp#L499)针对模拟器布局，直接解引用地址，不能直接用于 WSM。可先测[通用间接分派](https://github.com/yushu789/dynarmic/blob/47c2f4228f5ca99f4dafbcce0382b00275149ae5/src/dynarmic/backend/x64/a64_emit_x64.cpp#L3155)的命中率、失误成本和代码膨胀。保留指针认证、页权限、FPCR、指令预算与代码失效语义。

**跨进程代码共享。** [会话缓存](../src/session/blocks.rs#L14)已有 768 MiB 未链接翻译存储。[RestoreBlock](../crates/wsm-dynarmic-sys/cpp/block_cache.inc#L124) 仍把机器码复制到进程私有区并重建链接。每进程 [384 MiB 代码区](../src/dynarmic.rs#L278)按需提交。进一步共享可执行页涉及进程私有回调、线程局部存储、跳转修补和失效同步，先测重复代码的实际驻留量。

## 6. 验证顺序与验收

下表按建议的实验顺序排列。收益潜力是依据源码和采样作出的定性判断。优先验证内存项，是为了先控制系统内存压力对后续 JIT 对照的干扰。

| 优先级 | 单项改动 | 内存收益潜力 | 延迟收益潜力 | 主要验证指标 | 主要风险 |
|---|---|---|---|---|---|
| P0 | 匿名页释放与复用 | 高 | 中至高 | 按 advice 统计请求字节、去重后可回收页、实际释放量、重写间隔 | 误回收别名、重复分配 |
| P0 | BAR2 按授权提交 | 很高，主要是提交额度 | 中 | 同时存活设备数、已授权字节峰值、系统提交峰值 | 固定区域遗漏、GPU 仍在访问 |
| P1 | 小映射延迟分配 | 高 | 中 | 未访问页比例、首次写入耗时、私有工作集 | 首次写入变慢 |
| P1 | 共享区跳过零页 | 中至高 | 中 | 实际复制字节、目标区驻留页数 | 快照内容或尾页补零错误 |
| P1 | 成对访存共用页表查询 | 低至中 | 中至高 | 宿主指令数、生成代码字节数、慢路径次数 | 故障状态错误 |
| P1 | 间接分支快速分派 | 低 | 中至高 | 分派命中率、未命中代价、代码体积 | 分派到失效代码、代码膨胀 |
| P2 | 共享不可变机器码 | 很高 | 待验证 | 重复驻留字节、恢复块耗时、失效次数 | 进程私有地址泄漏到共享块、旧代码继续执行 |

1. 重新建立不含后台主动等待的可复现基线。记录提交和补丁、固件、服务配置、LaunchServices 缓存来源、JIT 预编译配置、诊断开关及宿主负载。每组从相同缓存快照开始，冷启动与预热结果分开报告。
2. 先检查[零页和别名](../src/vm.rs#L2267)、[共享区与非对齐快照](../src/shared.rs#L149)、[内存条目](../tests/phase5_memory_entry.rs)、[JIT 权限与故障](../tests/vm_and_dynarmic.rs#L730)和[画面判定](../src/ipc/kernel/display.rs#L799)。补充释放后立即重写、复用后延迟回收、跨页第二次访问故障和 GPU 在途引用的回归用例。
3. 按[现有完整测试](reims-vgpu.md#桌面点击延迟)交替运行基线和单项改动，重复独立会话。逐轮保留 12 次点击、两个菜单各自的中位数、最大值和达标次数。超时单列，保留启动与预热耗时。计算器继续作为对照。
4. 若提交量下降而菜单仍慢，按同一时间轴记录输入投递、Finder 处理、WindowServer 合成、GPU 完成和 DXGI 呈现，定位剩余等待。只有画面校验通过且两个菜单各自 6/6 严格小于 1000 ms，才记该轮菜单达标。

### 本次证据索引

原始记录位于实验机临时目录，未随仓库分发。上文保留了样本和统计口径，便于临时文件清理后复核结论。

| 位置 | 用途 |
|---|---|
| `%TEMP%\wsm-menu-1s\baseline.log` | 第 25341、29825 行附近的预热和超时 |
| `%TEMP%\wsm-menu-1s\burst.log` | 第 25673 至 27588 行的正式点击与汇总，末尾含计算器和功能测试结果 |
| `%TEMP%\wsm-menu-1s\burst-cpu.csv`、`burst\` | 累计 CPU、工作集、缺页、可用内存和各次截图。统计窗口从帧 016887 到 017884，约为 05:33:47.009 至 05:34:25.483 UTC |
| `%TEMP%\wsm-menu-1s\burstdiag\*.tsv` | 按 `unix_us` 截取栈样本。对 `interval` 要求整个区间落入窗口，只汇总 `svc 75` 的调用次数字段 |
| `%TEMP%\wsm-desktop-26C62\edges200-hot.txt` | 历史 PC 热点分布，与本次延迟结果分开使用 |
