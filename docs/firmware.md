# 准备和校验 macOS 固件

运行 macOS 程序时，WSM 从官方 Apple Silicon IPSW 提取 `/usr/lib/dyld`、共享缓存、`launchd`、`WindowServer` 和系统框架。只运行[内置指令示例](../README.md#从源码运行示例)无需固件。

使用 WinUI 时，直接在[固件库](../launcher/README.md#固件库)添加系统，等待状态变为就绪。已有包含 `manifest.json`、`rootfs` 和 `cache` 的运行目录时，可直接关联该目录。以下命令用于手动准备系统，均在仓库根目录的 PowerShell 中执行。

## 选择固件

仓库的[实测清单](../crates/wsm-launcher/src/tested-ipsw.json)记录了 macOS 27.3（26C62）、机型 `MacBookAir10,1` 和板型 `j313ap`。机型用于选择下载项，板型用于从 IPSW 的 `BuildManifest.plist` 中选择对应的 `BuildIdentity`。其他组合的兼容性需要单独验证。

[本机样本](08-launcher.md#21-本次核对了什么)中，IPSW 占 24.18 GiB，解包后的运行目录占 35.71 GiB。保留两者约需 60 GiB，另需为 `.work` 临时目录、构建产物和用户数据预留空间。

### 下载指定构建

已有对应 IPSW 时，跳到[安装到运行目录](#安装到运行目录)。要复现实测环境，下载时指定构建号。

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\fetch-ipsw.ps1 -Device MacBookAir10,1 -Build 26C62 -OutDir .\firmware
```

[下载脚本](../scripts/fetch-ipsw.ps1)从 ipsw.me 查询版本和校验信息，从 Apple CDN 分段下载文件。未指定 `-Build` 或 `-Version` 时，脚本优先选择目录中仍签署的版本，结果可能与示例不同。下载完成后，脚本计算 SHA-256 和 SHA-1，逐项比对可用的预期值，并将结果写入 IPSW 旁的 `.manifest.json` 文件。

## 安装到运行目录

先准备[构建工具](../README.md#从源码运行示例)。将 `$ipsw` 换成实际文件路径。首次安装使用新目录，已有目录需要修复时参阅[升级与故障排查](troubleshooting.md)。

```powershell
$ipsw = '.\firmware\UniversalMac_27.3_26C62_Restore.ipsw'
cargo run --locked -p wsm-fwprep --release -- inspect --ipsw $ipsw --board j313ap
cargo run --locked -p wsm-fwprep --release -- install --ipsw $ipsw --board j313ap --out .\runtime-out
```

`inspect` 只读取固件清单。示例的 `version`、`build` 和 `board` 应分别为 `27.3`、`26C62` 和 `j313ap`，`hasSystemCryptex` 和 `hasAppCryptex` 均为 `true`。

`install` 在本地解包。处理加密的 AEA 镜像时，如果没有提供所需材料且 IPSW 旁没有可用的 `.fcs.pem` 缓存，[预处理工具](../crates/wsm-fwprep/src/lib.rs)会调用 Windows 系统的 `curl.exe` 从 Apple 获取材料并尝试缓存。离线准备前需备齐相应材料和构建依赖。

| 输出 | 用途 |
| --- | --- |
| `rootfs/`、`fsmeta.bin` | 保存系统文件、原始 dyld 共享缓存和文件元数据。固件包含 App Cryptex 时也会提取其中的应用。 |
| `cache/` | 存放按零滑移预处理的共享缓存副本及补丁索引。 |
| `registry.bin` | 保存按板型生成的设备注册表，包含虚拟显示和输入设备。 |
| `StaticTrustCache.bin` 和各卷信任缓存 | 供运行时核对程序身份。具体文件取决于固件清单。 |
| `Data/` | 普通 `wsm run` 的默认可写卷。图形桌面有[独立的数据目录](../README.md#数据存放位置)。 |
| `manifest.json` | 记录版本、板型、预处理结果和后续校验所需的摘要。 |

**请同时保留 `rootfs/` 和 `cache/`。** 装载器要核对原件与副本，从原始 V3/V5 链读取认证信息，再为每个进程生成签名。详见 [arm64e 装载与认证](03-translator.md#arm64e-装载与认证)。

## 校验运行目录

```powershell
cargo run --locked -p wsm-fwprep --release -- verify --dir .\runtime-out
```

[校验程序](../crates/wsm-fwprep/src/manifest.rs)按运行目录的 `manifest.json` 核对共享缓存、补丁索引、文件元数据、设备注册表、信任缓存和 `Data/` 初始化状态。成功时打印 `Verified` 和各项计数。旧清单未声明的信任缓存会被跳过，升级时请查看[如何补齐信任缓存](troubleshooting.md#补齐信任缓存)。

校验通过后，可[运行命令行程序](../README.md#运行命令行程序)、[启动独立桌面](reims-vgpu.md#启动独立桌面)或在启动器的固件库中选择“现有运行目录”。运行目录可以共享，账户和用户文件由各实例单独保存。
