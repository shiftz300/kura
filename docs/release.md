# 构建与发布

`Build and release` 在 PR、main 推送和版本标签推送时运行。四个宿主 runner 分别执行 Rust 工作区测试、构建原生 release 二进制并运行临时文件探针。Linux 另跑 POSIX 协议、UDP 下载和图表/计数器测试，并验证 KOW1 报文认证、对象写事务及异常恢复。固件 job 构建屏幕节点及 Xtensa Rust 原始存储探针，执行镜像检查。测试包可从 Actions 的 `release-files` 下载。

| 包 | 内容 |
|---|---|
| `kura-linux-x64.zip` | Linux x86_64，Ubuntu 24.04 原生构建 |
| `kura-windows-x64.zip` | Windows x64，MSVC |
| `kura-macos-arm64.zip` | Apple Silicon，macOS 15 runner |
| `kura-macos-x64.zip` | Intel Mac，macOS 15 Intel runner |
| `kura-cyd-esp32.zip` | CYD 节点和探针应用镜像、烧录指南与节点 API |

桌面包包含 `kura-fetch`、`kura-object`、`kura-probe` 和平台对应的命令示例。使用对象接口时，在板端 USB 串口运行 `objects`，用板端输出的 WPA2 口令加入 Kura-CYD，然后按包内 README 的隐藏输入命令把 USB 显示的 32 字节会话密钥（64 个十六进制字符）填入 `KURA_OBJECT_KEY`。桌面工具可对当前会话执行 `put`、`stat` 和 `get`，串口 `stop` 结束服务。[对象协议](object-protocol.md)

外层 `SHA256SUMS` 验证发布的五个归档，每个包内也有文件级摘要。Unix 上可运行 `shasum -a 256 -c SHA256SUMS`。Windows 可使用 `Get-FileHash -Algorithm SHA256 文件名` 与摘要对照。

首次发布时先推送 main，检查四个平台和 CYD 构建、测试及归档验证都通过，再为相同提交推送版本标签，例如 `v0.1.0`。标签工作流重新构建并通过全部检查后，上传资产至 draft，再发布 GitHub Release。发布 job 使用仓库自带的 GITHUB_TOKEN，具有 contents 写权限。

本地可在干净 checkout 重现打包。在当前平台运行 `cargo build --workspace --all-features --release --locked`，再运行 `python3 tools/package_release.py macos-arm64 --output /tmp/kura-dist`，将包名替换为实际构建的平台。固件包使用与 CI 相同的两个应用构建输出。打包脚本固定 ZIP 条目顺序、时间戳与权限。
