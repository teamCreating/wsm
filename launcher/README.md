# WSM 启动器

在 Windows 11 x64 上打开 `target\launcher\Wsm.Launcher.exe`。运行时请保留整个输出目录，包含 WinUI、C++ 运行库、WSM 宿主、工作进程和图形插件。客户机需要支持 Vulkan 和 D3D12 的显卡与驱动。

## 首页

在主窗口的任何页面都可以点击侧栏“首页”，回到 **Windows Subsystem for macOS**。侧栏顶部依次是“首页”“新建实例”和各实例，底部固定“固件库”和“设置”。

| 首页操作 | 用途 |
|---|---|
| 创建新的 WSM 实例 | 打开独立的新建窗口，为新实例分配空数据卷。 |
| 导入一个 WSM 实例 | 选择原实例目录，保留已有账户、文件和显示设置。 |
| 管理 macOS 固件 | 在主窗口切换到固件库，准备或校验可供多台实例共用的系统。 |

## 创建实例

点击首页“创建新的 WSM 实例”或侧栏“新建实例”。重复点击会回到同一窗口。创建前可以在窗口中更换系统来源，已填写的实例名会保留。切换实例或关闭主窗口不影响创建。

| 来源 | 适用情况 |
|---|---|
| 在线下载（默认） | 左侧选择机型，右侧选择系统版本。版本目录和校验信息来自 ipsw.me，固件从 Apple 下载。已有相同机型和构建的系统时直接复用。 |
| 本地 IPSW | 选择本机文件。优先使用内置清单或缓存的校验信息，缺失时自动查询 ipsw.me。准备前检查清单和完整 SHA-256，保留原件。 |
| 现有运行目录 | 选择含 `manifest.json`、`rootfs`、`cache` 的已准备目录，例如仓库内的 `runtime-out`。校验成功后共享系统文件。 |

下载默认使用 6 个线程，可在“设置”中调整为 1 至 16 个。准备 IPSW 时缺少的材料会自动从 Apple 获取。关联或复用已有运行目录无需联网。

填写名称，确认实例目录位于可写的本地 NTFS 卷，点击“创建实例”。创建成功后，新建窗口关闭，仍打开的主窗口会选中新实例。**新实例保持关机**，点击“启动”才会打开客户机。暂停下载后，再次使用相同存储位置和来源，可复用通过检查的下载进度。

每个新实例从独立的空 `Data` 开始。关联已有运行目录只复用系统，不接管旧版 `DesktopData`。默认索引位于 `%LOCALAPPDATA%\WSM\library.json`，默认数据位于 `%LOCALAPPDATA%\WSM\Instances\<id>\Data`。不要用普通文件复制迁移数据卷，权限和符号链接等信息依赖 NTFS 数据流。数据盘离线时请重新连接原盘。

## 导入已有实例

先关闭待导入的客户机。在首页点击“导入一个 WSM 实例”，选择同时包含 `instance.json` 和 `Data` 的**原实例目录**，例如 `%LOCALAPPDATA%\WSM\Instances\<id>`。启动器核对数据卷和关联的系统，校验通过后在原位置登记并选中实例。原有账户、文件和显示设置均保留。重复导入同一实例只会选中已有记录。

请保留原目录和系统路径。目录已移动、数据卷被占用或身份冲突时，导入会停止。只有 IPSW 文件或 `runtime-out` 时，请在新建窗口或固件库中选择对应的系统来源。

## 固件库

点击首页“管理 macOS 固件”或侧栏底部“固件库”，主窗口会显示机型、版本、构建号和路径。右键单击固件列表项，在菜单中选择“新建实例”或“校验”。使用键盘时，聚焦列表项后按菜单键。

在“添加固件”中可关联已有运行目录、导入本地 IPSW，或从 Apple 下载并准备。即使尚未创建实例，也可以先准备好系统。固件库在 `%LOCALAPPDATA%\WSM\runtimes.json` 登记校验过的路径和清单标识。外部磁盘离线时，对应系统暂时不出现在可用列表中，重新连接后可再次使用。

## 使用窗口

- 在主窗口中，点击标题栏返回键或按 Alt+← 可返回上一个页面。关闭主窗口不结束已运行的客户机。重新打开后，单击预览可切回对应窗口。
- 点击“编辑”打开独立的实例详情窗口。左侧选择“常规”“显示”或“数据与诊断”，右侧可修改名称、调整显示设置或查看存储信息和最近会话摘要。切换分组时保留草稿，右下角的“保存”和“取消”对所有分组生效。关闭主窗口后仍可保存详情。
- 客户机内单击画面交给 macOS 操作。Ctrl+Alt 释放输入，F10 打开菜单，F11 切换全屏。
- “适应窗口”和“原始像素”即时生效。跟随窗口、手动分辨率和 HiDPI 在下次启动时应用。手动尺寸使用逻辑点，2 倍倍率下最大为 1920 × 1080 点。
- 关闭客户机窗口时，可保持运行并最小化，或确认强制结束。**强制结束会丢失未保存的更改。** 当前尚无可靠的客体正常关机或重启请求，相应菜单项暂时禁用。
- “帮助”中的本次会话诊断可预览并导出文本。实例目录的 `Logs` 最多保留最近两次会话的数值摘要，包含首帧耗时、画面参数、设置进度和退出码。预览帧仅存在于内存中。

首次配置使用 macOS 自带的设置助理。设置进度只依据实际进程和客体生成的标记。已有账户的图形登录、Finder 和注销已有独立验证，详见[图形登录记录](../docs/phase5-login-services.md)。从空数据卷创建个人账户和重启登录仍需单独验收。如遇客体提示磁盘安全策略问题，保留数据卷，不要修改 Windows 磁盘。

## 使用 Visual Studio 构建

开发机需要 Visual Studio 2026 或 Build Tools 的 MSVC v145 x64、Windows SDK 10.0.26100.0、NuGet CLI，以及仓库的 [Rust 工具链](../README.md#在-windows-x64-运行)和[图形桥依赖](../docs/reims-vgpu.md#构建与复测)。在仓库根目录使用 x64 Developer PowerShell，保持 Cargo 默认输出目录。

```powershell
git submodule update --init --recursive
cargo build --locked --release --workspace
rustup toolchain install 1.98.1-x86_64-pc-windows-msvc --profile minimal
./scripts/build-vgpu.ps1
nuget restore launcher/packages.config -PackagesDirectory target/packages -NonInteractive
msbuild launcher/Wsm.slnx /p:Configuration=Release /p:Platform=x64
```

图形桥和依赖已就绪时可以直接打开 [Wsm.slnx](Wsm.slnx) 构建 Release x64。修改 Rust 后先重新运行 Cargo 构建。WinUI 采用非 MSIX 的 Windows App SDK 自包含部署。发布前还需核对[图形依赖许可和对应源码](../docs/reims-vgpu.md#许可与再分发)，不要把固件、账户数据和准备材料放入程序目录。

## 回归测试

```powershell
cargo test --locked --release --workspace --all-targets
./launcher/tests/Resources.ps1
./launcher/tests/Launcher.ps1
```

资源测试检查共享文案、占位符和 XAML 属性。界面测试使用独立 Windows 桌面和临时实例库，可用 `-Directory` 指定一份单独的生成目录。若该目录的启动器正在运行，测试会跳过。

传入 `-RuntimeDirectory ./runtime-out` 时，测试还会检查固件列表排版，按菜单键执行“校验”，确认未创建实例，再从刷新后的列表执行“新建实例”并核对带入的路径。校验会读取完整的共享缓存，最多等待 5 分钟。

[下载测试](tests/DownloadTests.cpp)使用内存响应。[进程测试](tests/ProcessTests.cpp)使用两个同名实例验证重连和缩略图隔离。[客户机窗口测试](tests/GuestTests.cpp)配合[模拟宿主](tests/GuestHost.cpp)验证 WinUI 交换链、预览和退出码。这些测试须在独立临时目录运行，模拟文件不能覆盖正式程序。真实固件、双实例和干净机器的验收范围见[启动器设计文档](../docs/08-launcher.md)。
