# 在 GitHub Actions 上验收本地固件

[Windows 回归](../.github/workflows/windows-ci.yml) 使用 GitHub 托管的 Windows 虚拟机。它运行默认工作区测试，并检查 runner 安装包，无需固件或注册令牌。[固件验收](../.github/workflows/firmware.yml) 需要一台能访问本地 Apple 固件、Vulkan 和 D3D12 的 Windows x64 机器。GitHub 负责调度，已登录的 Windows 桌面负责运行 CLI、launchd / XPC 和 Aqua 登录、菜单、注销测试。

## 限定可以使用 runner 的工作流

由组织管理员在 [teamCreating 的 runner 组设置](https://github.com/organizations/teamCreating/settings/actions/runner-groups) 创建自托管组 `wsm-firmware`。仓库是公开的，请只授权选定仓库 `teamCreating/wsm`，并在该组允许这个公开仓库使用 runner。将工作流访问范围限制到下面这一条完整引用。

```text
teamCreating/wsm/.github/workflows/firmware.yml@refs/heads/main
```

组权限由 GitHub 管理。自定义标签 `wsm-interactive` 只负责匹配机器。若组织无法限制工作流，请先解决组权限，避免把个人桌面暴露给公开仓库的 PR。参见 [GitHub 的 runner 组访问配置](https://docs.github.com/en/actions/how-tos/manage-runners/self-hosted-runners/manage-access)。

## 准备专用 Windows 桌面

使用独立的非管理员账户，安装 x64 PowerShell 7.2 或以上版本、Git、Rustup、CMake、Visual Studio C++ 构建工具、Windows SDK 和显卡驱动。工作流会安装 Rust 1.90.0 MSVC x64 工具链。准备好 [WSM 固件目录](../README.md) 和 [Reims 图形后端](reims-vgpu.md#构建与复测)，保留 DLL 旁边的 `GPUBundles`。请把两者放在 runner 目录之外，以免被检出清理覆盖。

在可信的 WSM 检出根目录打开 PowerShell 7。将下例路径替换成机器上的实际路径。为避免 MSVC 的路径长度限制，使用短的 runner 路径。

```powershell
$env:WSM_RUNTIME_DIR = 'D:\wsm-assets\runtime-out'
$env:WSM_REIMS_DLL = 'D:\wsm-assets\graphics\wsm_reims.dll'
$runner = 'D:\gha\wsm'
./scripts/firmware-runner.ps1 -Mode Check
./scripts/firmware-runner.ps1 -Mode Install -RunnerDir $runner
```

`Check` 检查桌面访问、常用构建工具和固件路径。实际 GPU 呈现由 Aqua 测试验证。`Install` 校验官方 Windows x64 压缩包的 SHA-256 后解压到新目录，不注册机器。更新安装包时需一起更新脚本中的版本和 [GitHub 发布的文件摘要](https://github.com/actions/runner/releases)。

## 运行一次验收

1. 从[组织的新 runner 页面](https://github.com/organizations/teamCreating/settings/actions/runners/new)获取短期注册令牌。在同一 PowerShell 窗口执行下列命令，在隐藏输入提示中粘贴令牌。不要把令牌写入仓库、命令行或工作流。

   ```powershell
   ./scripts/firmware-runner.ps1 -Mode Start -RunnerDir $runner
   ```

2. 看到 `Listening for Jobs` 后，在 [Local firmware acceptance](https://github.com/teamCreating/wsm/actions/workflows/firmware.yml) 选择 `Run workflow`，分支选择 `main`。也可以从另一台机器执行 `gh workflow run firmware.yml --repo teamCreating/wsm --ref main`。
3. 保持桌面已登录、解锁，避免在此期间断开远程桌面、最小化 WSM 窗口或运行其他固件任务。请勿开启录屏或输入追踪。固件、Aqua 原始日志和无损 WebP 截图留在执行机上。工作流会输出 CLI 与 XPC 测试日志以及 Aqua 诊断摘要。
4. runner 以前台进程运行，不安装系统服务。它用 `--ephemeral` 注册，处理一个任务后自动注销并退出。GitHub 注销不会擦除本机文件。验收结束后重置专用机器，或清理运行目录及临时数据。下一次在干净环境中重新注册。

若作业一直排队，先核对组的仓库和工作流权限，以及 runner 的在线状态和 `self-hosted`、`Windows`、`X64`、`wsm-interactive` 四个标签。若验收因桌面不可用而停止，请在交互式会话下解锁桌面并重新检查。
