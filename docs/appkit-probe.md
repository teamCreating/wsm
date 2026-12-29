# WSM 的 AppKit 按钮响应延迟

[probe.m](../probe.m) 在窗口里只放一个原生 `NSButton`。初始文字为 `false`，每次收到鼠标左键按下事件就切换为 `true` 或 `false`。关闭按压高亮，保留 AppKit 自身的事件处理和文字绘制。

## 构建与运行

[构建工作流](../.github/workflows/probe.yml) 在修改探针或工作流后自动运行。工作流进入默认分支后，也可在 Actions 的 **Build WSM Latency Probe** 页面选择 **Run workflow**。macOS runner 使用系统 SDK 编译，检查 arm64 和 arm64e 两个切片，做临时签名并验证，再上传 `probe-arm64`。固件、Data 卷和桌面截图都留在本机。

使用含两个切片的构建。WSM [优先装载 arm64e](../src/loader.rs)。在 26C62 上，仅含 arm64 的早期构建在显示窗口前触发客体异常，无法测量。

先按[图形后端说明](reims-vgpu.md#构建与复测)准备 Windows x64 环境、对应的 26C62 固件运行目录和 GPU 桥接库。以下命令在仓库根目录的 PowerShell 中执行。选择自己信任的构建，确认提交后下载。也可从 Actions 页面下载 ZIP，解压出同名 tar 包。

```powershell
gh run list --limit 20 --json databaseId,workflowName,headSha,conclusion |
    Where-Object { $_.workflowName -eq 'Build WSM Latency Probe' -and $_.conclusion -eq 'success' }
$run = Read-Host '输入选定构建的 databaseId'
$dir = New-Item -ItemType Directory -Path ".\target\appkit-$run" -Force
gh run download $run --name probe-arm64 --dir $dir.FullName
tar -xzf (Join-Path $dir.FullName 'probe-arm64.tar.gz') -C $dir.FullName probe
```

在交互式桌面运行，保持 WSM 窗口可见。测试只给自己创建的 WSM 窗口发鼠标消息。不要同时设置 `WSM_TEST_LATENCY`、`WSM_TEST_LOGIN` 或 `WSM_TEST_STARTUP`。可选用同固件的 [LaunchServices 缓存](reims-vgpu.md#桌面点击延迟)。

```powershell
$env:WSM_REIMS_DLL = (Resolve-Path .\target\wsm-vgpu\release\wsm_reims.dll).Path
$env:WSM_APPKIT_PROBE = (Resolve-Path (Join-Path $dir.FullName 'probe')).Path
$env:WSM_TEST_AQUA = '1'
$log = Join-Path $dir.FullName 'probe.log'
try {
    cargo test --locked --release --test phase5_graphics window_server_desktop -- --ignored --nocapture --test-threads=1 *> $log
    $result = $LASTEXITCODE
    Select-String -Path $log -Pattern '^probe:|^test result:|panicked at|^error:' | ForEach-Object { $_.Line }
    if ($result -ne 0) { throw "测试失败，详见 $log" }
} finally {
    Remove-Item Env:WSM_APPKIT_PROBE, Env:WSM_TEST_AQUA, Env:WSM_REIMS_DLL
}
```

## 计时和校验

1. [测试驱动](../tests/common/appkit.rs)在一次性 Data 卷中放入探针，启动完整 Phase 5 图形会话。登录后等待 Finder、壁纸和菜单栏，在登录用户的 `gui/501` 域启动应用，并核对进程的审计会话。
2. 在 1920×1080 桌面中心截取 152×54 像素。连续两帧确认初始文字稳定，点击取得较窄的 `true` 模板，再点击确认能回到 `false`。只有预热时允许重试用于激活窗口的点击。
3. 正式测试交替测量两个方向各 50 次。计时起点为 Windows 投递 `WM_LBUTTONDOWN` 前的 QPC 时间戳，终点为 DXGI 首次呈现与目标模板相符的帧时记录的 QPC 时间戳。任一 RGB 通道相差超过 32 算一个不同像素。允许的不同像素数为两个模板之间差异像素数的 10%。画面已经匹配时拒绝开始下一次计时。
4. 每次按住 75 毫秒，松开前即可结束计时。点击前等待 150 毫秒，结果查询间隔 20 毫秒。预热、查询和截图编码用时不计入样本。结果覆盖输入转发、客体执行、AppKit、WindowServer 和宿主呈现，不包含物理鼠标与显示器扫描输出的延迟。

只接受测试通过、日志有 100 行 `probe: sample=` 和一行 `probe: n=100` 的完整轮次。将耗时从小到大排序，P50、P95 和 P99 分别取第 50、95 和 99 个样本。每次点击最多等待 90 秒，整轮上限为 40 分钟。正式样本超时即失败，不丢弃慢样本或补测。比较不同版本时，保持固件、缓存、服务配置和宿主负载一致。
