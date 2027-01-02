# 升级与故障排查

先确认问题发生在哪个入口。WinUI 实例、独立桌面和命令行的[默认数据目录](../README.md#数据存放位置)各不相同。系统文件可以共用，账户、文件和偏好设置保存在各自的可写卷中。

## 账户或文件不见了

- **在固件库添加系统后找不到旧账户**　新建实例会从空 `Data` 开始。已有 WinUI 实例请[导入含 `instance.json` 和 `Data` 的原目录](../launcher/README.md#导入已有实例)。关联 `runtime-out` 不会接管旧版 `DesktopData`。请保留原目录，普通文件复制可能丢失 NTFS 备用数据流中的权限和符号链接信息。
- **一直停在“正在创建账户”**　首次提交可能需要几分钟。旧版 WSM 会忽略超过 1 MiB 的本地账户记录。26C62 的 8 号球头像本身就超过了这个大小，可能导致主目录已经出现，设置助理却无法进入个人会话。请更新实例实际使用的 `wsm.exe`，保留原实例和 `Data`。不要手动删除账户记录或修改 `.AppleSetupDone`。
- **旧版设置中断后无法登录**　旧账户可能缺少主目录或密码记录，升级不会自动修复。保留原实例，用已就绪的固件另建实例验证[首次设置](08-launcher.md#6-首次设置决定能否日用)。

## 独立桌面无法启动

[`start.bat`](../target/start.bat) 先检查运行目录中的 `manifest.json` 和图形 DLL。缺少前者时先[准备固件](firmware.md)，缺少后者时先[构建图形后端](reims-vgpu.md#构建与复测)，保留 DLL 同级的 `GPUBundles`。启动后查看 `target\wsm.log`。使用 WinUI 启动实例时，请先查看实例页的错误提示。首帧耗时和画面参数保存在实例目录的 `Logs\latest.json` 中。

出现 `cannot lock` 时，先确认使用同一数据目录的客户机是否仍在运行。桌面使用的 `WSM_DATA_DIR` 必须在运行目录之外，两个目录不能相互包含。不要让两个会话同时写入同一数据卷。

## 修复旧运行目录

先退出使用该系统的所有会话。在仓库根目录打开 PowerShell，将以下变量改为实际路径。修复需使用生成该目录的原 IPSW，版本、构建号和板型必须匹配。`WSM_RUNTIME_DIR` 让后续固件测试也指向本次修复的目录。

```powershell
$ipsw = '.\firmware\UniversalMac_27.3_26C62_Restore.ipsw'
$env:WSM_RUNTIME_DIR = (Resolve-Path .\runtime-out).Path
cargo run --locked -p wsm-fwprep --release -- verify --dir "$env:WSM_RUNTIME_DIR"
```

### 共享缓存缺失或版本不符

装载器需要 `rootfs/` 中的原始 dyld 共享缓存和 `cache/` 中的预处理副本。缺少原件时无法从副本恢复全部认证信息。请保留旧目录和用户数据，用同一份 IPSW 在新目录[重新准备并校验系统](firmware.md#安装到运行目录)，避免混用不同构建的缓存。

### Safari 在 Dock 中显示问号

如果 `/Applications/Safari.app` 或相关框架缺失，先确认固件包含 `Cryptex1,AppOS`。当前 `install` 会自动提取该镜像，旧目录可单独补齐应用、框架路径和对应的 Cryptex 信任缓存。此操作保留 `Data/`、Dock 偏好和 dyld 缓存。

```powershell
cargo run --locked -p wsm-fwprep --release -- app-cryptex --ipsw $ipsw --dir "$env:WSM_RUNTIME_DIR"
cargo run --locked -p wsm-fwprep --release -- verify --dir "$env:WSM_RUNTIME_DIR"
cargo test --locked --release --test phase2_firmware safari_bundle -- --ignored
```

最后一条命令通过客户机的 `ls -1L` 检查 Safari 可执行文件、图标及 Safari 和 WebKit 框架路径。

### 补齐信任缓存

出现以下情况时，检查运行目录中的 `manifest.json`。

- 旧目录缺少 `static_trust_cache_sha256`，或缺少 `StaticTrustCache.bin`。旧清单未声明该字段时，`verify` 会跳过这项检查。
- Safari 能启动但页面空白，且清单缺少 `cryptex_trust_cache_sha256`。Safari 和 WebKit 分属 App 和 System Cryptex，运行时要分别检查两卷的信任缓存。

```powershell
cargo run --locked -p wsm-fwprep --release -- trust-cache --ipsw $ipsw --dir "$env:WSM_RUNTIME_DIR"
cargo run --locked -p wsm-fwprep --release -- verify --dir "$env:WSM_RUNTIME_DIR"
cargo test --locked --release --lib firmware_cryptex_helpers -- --ignored
```

[`trust-cache`](../crates/wsm-fwprep/src/trust_cache.rs) 提取固件声明的静态和分卷信任缓存，将摘要写入 `manifest.json`，保留 `rootfs/`、`cache/` 和 `Data/`。最后的[签名测试](../src/runtime/signature.rs)适用于同时包含两个 Cryptex 的固件。它检查 Safari 和 WebKit 网络进程是否匹配各自的信任缓存。网页加载仍需在桌面中单独验证。

### 旧版解包产生全零文件

如果容器管理服务启动失败，且旧目录中的 `Container.User.Data.plist` 等文件内容全为零，请按[内联文件修复指南](phase5-services.md#旧版解包目录中的内联文件)先预览可恢复项，再决定是否写入。
