# WSM 用户态转译器 · AArch64 到 Windows x64

[总体设计](02-design.md) · [Darwin 兼容层](04-darwin.md) · 设计草案

**只翻译 Apple Silicon 用户进程的 EL0 指令。** 设计目标是读取 Mach-O 和共享缓存中实际执行的 AArch64 代码，生成 Windows 进程内的 x86-64 机器码。arm64e 还约定了哪些指针需要签名、用什么信息鉴别。转译器与装载器必须遵守同一套约定。

**当前范围。** [A64 解码与单步解释器](../src/arm.rs) 已覆盖 MOVZ、立即数加减及条件码、无符号偏移读写、部分直接分支、SVC 和 NOP。第 2 节的后索引读、寄存器加法和热点优化仍属设计，尚无 WSM 与 QEMU 的同条件实测。

**选型更新。** Phase 2 采用 [x86sim/dynarmic](05-tradeoffs.md) 执行真实 Mach-O，保留解释器与基线 JIT 做差分回归。下文的分层编译是性能研究备选，正式运行时只依赖执行器应提供的行为。此前的小型 JIT 不定义正式架构。

## 1. 三层执行共用一份线程状态

每个客体线程持有 X0–X30、SP、PC、NZCV、V0–V31、FPCR/FPSR、线程寄存器和独占访问状态。地址空间与认证密钥按 Darwin 规定的作用域关联。执行器接收线程、地址空间及预算，返回系统调用、访存异常、断点、未实现指令或时间片用尽。退出记录包含客体 PC、恢复点和原因。遇到 `svc` 时保留陷入 PC、下一 PC、立即数和寄存器，由 Darwin 层按 X16 等信息分派并设置结果和条件码。阻塞时交还调度权。

| 层级 | 工作方式 | 如何验证 |
|---|---|---|
| 解释器 | 逐条执行自编测试所需的整数、分支、访存和陷入指令。区分 XZR 与 SP，写 W 寄存器时清高半部 | 比对手算向量和可用的原生 ARM 参考结果。未知指令停在原 PC |
| Baseline JIT | 解码到带位宽、访存顺序和异常点的中间表示，按基本块分配寄存器，缓存已生成代码，直接链接稳定目标 | 在块出口和异常处与解释器比对寄存器、脏内存和退出原因 |
| 热点区域 JIT | 统计回边和分支去向，合并常走的多个块，跨块保留活跃值，移除重复检查，按需计算 NZCV | 罕见分支按状态表回到基线。分别统计编译耗时、命中次数、代码体积及提前退出次数 |

若未来采用自研分层方案，首次启动先用基线编译。只有预计节省的执行时间能覆盖编译成本时才升级。后台编译完成后复查代码页版本，再原子替换入口。动态调用点缓存最近的客体目标与宿主入口，返回地址可用软件栈预测。必须验证实际目标及代码版本，认证分支还须先通过指针认证。未命中回到通用查找。回边和长直线段设有界的调度检查，避免链接后无法暂停线程。

## 2. 一次缺页能否恢复到正确的 ARM 指令

设 X0 指向无标签的 64 位数组，X1 为正的元素个数，X2 为初始和。每轮按模 2⁶⁴ 累加。X3 在循环后仍可观察。

```asm
loop:
    ldr  x3, [x0], #8
    add  x2, x2, x3
    subs x1, x1, #1
    b.ne loop
```

在已经验证映射范围和访问条件的短循环中，令 R14 为宿主地址偏移，R8、R9、R10、R11 分别保存 X0、X1、X2、X3。下面是拟生成的 Intel 语法片段，省略入口、预算检查和出口。

```asm
loop_x64:
    mov  r11, qword ptr [r14+r8]
    lea  r8, [r8+8]
    add  r10, r11
    sub  r9, 1
    jne  loop_x64
```

此处的收益来自迭代间保留四个值，让 `jne` 直接消费 `sub` 的 ZF。若 `mov` 缺页，R11 仍是旧 X3，R8 也尚未递增。用宿主指令地址查恢复表，将 PC 指回 `ldr`，保留已完成的累加。

同一个 `mov` 对应两种条件码来源。进入区域时保留初始 X1 和 NZCV。故障时若 R9 等于初始 X1，恢复入口 NZCV。否则用 `(R9 + 1) - 1` 重建上一次 `subs` 的标志。这里依赖计数器从正值递减到零的前提。正常退出也要保留最后一次 `subs` 的标志，ARM 减法的 C 等于 x86 CF 的反值。测试分别让第一个、第二个元素缺页，修复映射后重试，检查每项恰好加了一次。

## 3. Windows 约束与正确性

- **地址。** 先用显式映射表实现 16 KiB 客体页，在本机对应四个 4 KiB 宿主页。映射视图还受 Windows 分配粒度约束。仅对可连续映射的窗口使用上述偏移寻址。跨界、别名和写时复制走受检路径。代码缓存按地址空间、PC、执行模式及源页版本索引。写入可执行页的别名或更改映射时撤销相关链接，等所有线程离开旧代码再回收。
- **宿主调用。** JIT 内部可自定寄存器分工。进出 [Windows x64 ABI](https://learn.microsoft.com/en-us/cpp/build/x64-calling-convention?view=msvc-170) 时保存用到的非易失寄存器，调用前保持 16 字节栈对齐并留 32 字节影子空间。非叶代码按需[注册展开表](https://learn.microsoft.com/en-us/windows/win32/api/winnt/nf-winnt-rtladdfunctiontable)。生成页写完再切到可执行并刷新指令缓存。只接管已登记的客体访存故障点。
- **arm64e。** 按 [Clang 指针认证 ABI](https://clang.llvm.org/docs/PointerAuthentication.html) 让装载器的认证重定位与 PAC、AUT、认证跳转及返回共用签名语义。覆盖正确签名、错密钥、错修饰值、地址变化和认证失败后使用指针的行为，不能只靠跑通普通 arm64 来替代验收。
- **原子操作。** 先串行轮转，切换时处理独占保留。并行前验证 LL/SC 的冲突与重试，验证 LSE 的 CAS、LDADD 及成对原子操作。两个任务把同一对象映射到不同地址时仍须相互同步。用消息传递测试检查 acquire、release 与屏障，记录禁止结果和无进展循环——单靠普通计数器结果正确，还验证不了内存序语义。
- **向量。** 本机 Ryzen 5 5600 有 SSE4.1、AVX2、BMI2 和 FMA，缺少 AVX-512F。先将常用 NEON 整数运算映射到 XMM，浮点逐项核对舍入、NaN、非正规数及异常标志。仅在精度和舍入语义匹配时使用 FMA。按客体实际需求决定 SVE 范围。

### arm64e 装载与认证

Windows x64 使用固定版本的 Dynarmic 子模块。Dynarmic 负责译码和执行指令，WSM 的 [`GuestPointerKeys`](../src/dynarmic.rs) 为每个客体地址空间分别生成 IA、IB、DA、DB 和通用密钥。重建 CPU 时沿用同一组密钥。软件模型使用 HMAC-SHA-256 计算标签，保留 47 位地址、位 55 的地址范围选择和数据指针的顶字节。签名仅在对应的客体地址空间内有效，与 Apple 硬件产生的签名不互通。

1. [预处理工具](../crates/wsm-fwprep/src/cache/dsc.rs)在共享缓存副本中写入零滑移目标。原始文件保留每个指针的密钥类型、鉴别值和地址多样化标记。预处理和运行时共用 V3/V5 链解析器。
2. [装载器](../src/loader.rs)核对原件和副本的 UUID、映射表和滑移信息。[虚拟内存](../src/vm/cache_fixups.rs)首次读取相关页面时核对认证槽中的目标，按原始记录和客体储存地址签名。重定位页仅属于当前进程，首次写入时复制，磁盘文件保持不变。未通过核对的页面不能读取。
3. Dynarmic 的认证调用分别返回成功状态和 64 位结果，允许客体正常使用 `-1` 和 `-2`。校验失败在原指令处报告异常，认证分支不会跳转，认证加载不会读内存。`bsdthread_register` 在登记前验证带签名的线程和工作队列入口，并检查目标可执行。

在仓库根目录执行 `cargo test --locked --release --test vm_and_dynarmic --test loader_semantics --test phase4_threads --test fp16_arithmetic --test fp16_compare --test fp16_conversion` 可验证签名往返、失败路径、共享缓存重定位、线程注册以及 Dynarmic 原生 FEAT_FP16 和 FEAT_FRINTTS 指令。

Dynarmic 直接译码并执行 FP16 和 FRINTTS 指令。JavaScriptCore 生成的 `FRINT32Z D31, D0` 与其他 `FRINT32X/Z`、`FRINT64X/Z` 标量和向量指令共用舍入逻辑。每个有效通道先舍入，再判断有符号整数范围。越界或输入为 NaN、无穷大时，结果为对应的有符号最小值，该通道置 `IOC`。仅范围内的非精确舍入置 `IXC`。用 `cargo test --locked --release --test vm_and_dynarmic frintts` 可单独复测。

x64 分派器在查找和编译客体块时切换到宿主 MXCSR，并在执行客体块前恢复客体 MXCSR。`vm_and_dynarmic` 的 pairwise FADDP 用例覆盖了快速分派缓存未命中后的异常标志，信号 NaN 仅置位 `IOC`。

## 4. 与 QEMU TCG 比较，哪些地方可能更快

比较对象选 QEMU v11.1.4 的 AArch64 用户态执行。下列机制它已经实现，WSM 能否获益取决于工作负载。

| 已有机制及源码 | WSM 要测的差异 |
|---|---|
| [同页直接块链接和动态查找](https://github.com/qemu/qemu/blob/v11.1.4/docs/devel/tcg.rst#L33-L122)，后者带 [每 CPU 的跳转缓存](https://github.com/qemu/qemu/blob/v11.1.4/accel/tcg/cpu-exec.c#L217-L268) | 调用点缓存对单一目标、双目标和随机目标分别能省掉多少分派，误预测会多花多少时间 |
| [x64 用户态地址生成](https://github.com/qemu/qemu/blob/v11.1.4/tcg/x86_64/tcg-target.c.inc#L1915-L1948) 已可直接用基址加客体地址，整机的软件 TLB 成本不适用于此处 | 比较 WSM 映射表与连续窗口，检查边界、故障恢复和映射变更带来的代价 |
| [调用辅助函数](https://github.com/qemu/qemu/blob/v11.1.4/docs/devel/tcg-ops.rst#L151-L179) 默认同步全局状态，也允许声明免同步的条件 | 检查热路径反汇编，统计跨块寄存器回写、重载与辅助函数调用。单个短块循环可能几乎没有改善 |
| [SVE 加减](https://github.com/qemu/qemu/blob/v11.1.4/target/arm/tcg/translate-sve.c#L709-L714) 等已走 [gvec](https://github.com/qemu/qemu/blob/v11.1.4/tcg/tcg-op-gvec.c#L476-L511) 选择宿主向量宽度，部分复杂操作另调辅助函数 | 检验连续 NEON 运算间保留向量值的收益。对照双方启用的扩展和向量长度，避免误判 |

### 同方向的实测先例

[XEF 作者公布的结果](https://github.com/sunshineinabox/xef/blob/4befbafbac3a3b101c59093360f855ae0194bb76/README.md#L129-L150)来自 Fedora 44 上的 Ryzen 7 5800X。XEF 和 QEMU 10.2.2 用户态转译器 `qemu-aarch64` 在 x86-64 上运行相同的 Debian trixie AArch64 程序。下表摘录原始秒数及作者按未舍入时间计算的比值，大于 1 表示 XEF 更快。

| 负载 | XEF | QEMU | QEMU 耗时 / XEF 耗时 |
|---|---:|---:|---:|
| 启动 `ls -l` 20 次 | 1.29 s | 0.67 s | 0.52× |
| 启动 `python3 -c pass` 10 次 | 2.74 s | 2.31 s | 0.84× |
| CoreMark 20 万次迭代 | 15.22 s | 24.34 s | 1.60× |
| 单线程 `xz -6` 压缩 16 MB | 15.35 s | 35.41 s | 2.31× |
| 纯 Python 混合负载 | 2.57 s | 10.20 s | 3.98× |

[计时脚本](https://github.com/sunshineinabox/xef/blob/4befbafbac3a3b101c59093360f855ae0194bb76/bench/run.py#L110-L141)测量启动子进程到退出的实际经过时间，包含进程创建、装载与运行时翻译，按负载核对退出码或输出摘要。[汇总逻辑](https://github.com/sunshineinabox/xef/blob/4befbafbac3a3b101c59093360f855ae0194bb76/bench/run.py#L154-L197)默认每项最多三轮，任一轮超过 20 秒即停，取各执行器最短时间。两边样本数可能不同。

同一转译器在短进程启动时落后，在持续计算时领先。这说明冷启动与稳态性能应当分开衡量。需要注意的是，以上数据来自上游 Linux 环境，未在本项目复现，也没有覆盖 Windows、Darwin 服务或 arm64e，因此不能直接套用来估算 WSM 的加速比。

## 5. 先比正确性，再比时间

使用同一段无系统调用、位置无关的 AArch64 机器码，外层分别封装为测试入口。固定输入、布局、循环次数和结果摘要。用独立的 [Unicorn 2.1.4](https://github.com/unicorn-engine/unicorn/blob/2.1.4/README.md#L12-L31) 测试进程做可选差分，记录 CPU 模型和版本。它基于 QEMU，采用 GPLv2。其[默认翻译标志](https://github.com/unicorn-engine/unicorn/blob/2.1.4/qemu/include/exec/exec-all.h#L377-L381)下 [CAS 可分解为普通读写](https://github.com/unicorn-engine/unicorn/blob/2.1.4/qemu/tcg/tcg-op.c#L3174-L3196)，故仅作单线程参考。

| 负载 | 主指标 |
|---|---|
| 第 2 节循环、跨页链表、跳转表、嵌套调用 | 每元素或每次调用纳秒数、分派次数、缓存未命中率 |
| NEON 整数、浮点归约、认证返回、共享计数器 | 吞吐量、结果差异、每次成功更新的重试次数 |
| 无操作陷入、Mach 消息往返、动态程序启动 | 单独记录 WSM 的陷入、等待、装载和编译耗时，给出中位数与 P95 |

Windows 上先用同一构建依次关闭热点编译、调用点缓存及直接映射，每轮只改一个开关。[QEMU 用户态](https://github.com/qemu/qemu/blob/v11.1.4/docs/user/main.rst#L6-L18) 面向 Linux 和 BSD。要做同宿主比较，可把 WSM 纯计算测试器移植到同机原生 Linux，与 `qemu-aarch64` 同核运行、交替采样。此前跨系统结果只作旁证。

记录 CPU 特性、频率策略、版本和编译选项，关闭跟踪。分别报告新进程首次完成时间与预热后至少 30 批的每单位耗时，计时区内排除输入输出。用相同的空循环外壳估算计时开销。仅对结果一致、工作量等同的样本报告比值 `T_TCG / T_WSM`，同时列出绝对时间和波动。若稳态更快，按额外编译时间除以每次节省时间，估算热点需要执行多少次才能抵消编译成本。

**启用条件。** 先要求差分测试无偏差，再用多次独立启动验证。若真实会话里的执行次数低于上述收支平衡点，保留基线代码。若稳态提升落在测量波动内，或启用优化后首个可交互窗口持续变慢，将该优化保留为实验开关。后台编译还要单列 CPU 时间和内存峰值，防止把耗时转移到其他线程误判为节省。
