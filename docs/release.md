# 构建与发布

`Build and release` 在 PR、main 推送和版本标签推送时运行。五个宿主 runner 分别执行 Rust 工作区测试、构建原生 release 二进制并运行临时文件探针。Linux 另跑 POSIX 协议、UDP 下载和图表/计数器测试，并验证 KOW1 报文认证、对象写事务及异常恢复。固件 job 构建屏幕节点及 Xtensa Rust 原始存储探针，执行镜像检查。测试包可从 Actions 的 `release-files` 下载。

| 包 | 内容 |
|---|---|
| `kura-linux-x64.zip` | Linux x86_64，Ubuntu 24.04 原生构建 |
| `kura-linux-arm64.zip` | Linux aarch64，Ubuntu 24.04 ARM64 原生构建 |
| `kura-windows-x64.zip` | Windows x64，MSVC |
| `kura-macos-arm64.zip` | Apple Silicon，macOS 15 runner |
| `kura-macos-x64.zip` | Intel Mac，macOS 15 Intel runner |
| `kura-cyd-esp32.zip` | CYD 节点和探针应用镜像、烧录指南与节点 API |

六个包的根目录都带有 Apache‑2.0 许可证 `LICENSE` 和 USB 配网工具 `kura_wifi.py`。配网工具需要 Python 3 和 pyserial。每个桌面包只有一个原生程序 `kura`（Windows 为 `kura.exe`），内含 `fetch`、`object` 和 `probe` 子命令。Linux 和 macOS 支持局域网存储，Linux 还支持 FUSE 挂载。解压后，从以下两种网络方式中选择其一。

| 方式 | 命令 | 接下来 |
|---|---|---|
| 加入现有 2.4 GHz 网络 | `python3 kura_wifi.py PORT --mode sta` | 根据提示输入 SSID 和 Wi-Fi 口令，电脑通过已有网络访问节点。 |
| 由 CYD 自建热点 | `python3 kura_wifi.py PORT --mode ap` | 电脑加入 `Kura-CYD`，使用工具显示的临时 WPA2 口令。 |

`PORT` 为节点的 USB 串口。Windows 上可用 `py -3`。两种方式默认启动对象读写，按包内 README 的隐藏输入步骤载入会话密钥，使用工具实际报告的节点 IP 和端口执行 `put`、`stat` 或 `get`。两种方式也都可以追加 `--file /music/sample.wav` 发布一个只读文件。切换已有服务时加 `--stop-first`，结束服务时在串口输入 `stop`。[固件与接入步骤](cyd-firmware.md) · [对象协议](object-protocol.md)

外层 `SHA256SUMS` 验证发布的六个归档，每个包内也有文件级摘要。Unix 上可运行 `shasum -a 256 -c SHA256SUMS`。Windows 可使用 `Get-FileHash -Algorithm SHA256 文件名` 与摘要对照。

首次发布时先推送 main，检查五个平台和 CYD 构建、测试及归档验证都通过，再为相同提交推送版本标签，例如 `v0.1.0`。标签工作流重新构建并通过全部检查后，上传资产至 draft，再发布 GitHub Release。发布 job 使用仓库自带的 GITHUB_TOKEN，具有 contents 写权限。

本地可在干净 checkout 重现打包。在当前平台运行 `cargo build --workspace --all-features --release --locked`，再运行 `python3 tools/package_release.py macos-arm64 --output /tmp/kura-dist`，将包名替换为实际构建的平台。固件包使用与 CI 相同的两个应用构建输出。打包脚本固定 ZIP 条目顺序、时间戳与权限。

## 从 macOS 构建两台 Linux 测试节点

内网验证脚本可直接传送静态 musl 程序，在 macOS 端还需要本机版协调程序。准备好 Xcode 命令行工具和 Rust 工具链，在仓库根目录运行以下命令。已有 `llvm-ar` 时可以通过 `LLVM_AR` 指定其绝对路径。

```sh
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
rustup component add llvm-tools-preview
tools/build-linux-musl.sh
```

脚本按架构写入 `target/<架构>-unknown-linux-musl/release/kura` 并生成 `target/release/kura`。Actions 的两个 Linux 包仍使用对应 Ubuntu runner 上的原生构建。详见[实机验证说明](pool.md#迁移故障与局域网测试)。

从 macOS 交叉编译时，若没有 ARM64 musl 头文件，脚本会为 ARM64 选用 BLAKE3 的可移植实现。若已有包含 `bits/alltypes.h` 的 AArch64 musl 头文件目录，可设置 `MUSL_ARM64_INCLUDE` 启用默认的 NEON 实现。这里只需要头文件，不会替换系统运行库。

```sh
MUSL_ARM64_INCLUDE=/path/to/aarch64-musl/usr/include tools/build-linux-musl.sh
```

本次验证使用 [musl 1.2.6 发布源码](https://musl.libc.org/releases.html)，比对了 [Buildroot 记录的源码包摘要](https://github.com/buildroot/buildroot/blob/master/package/musl/musl.hash)。在解压目录内执行 `make ARCH=aarch64 prefix=/usr DESTDIR="$PWD/stage" install-headers`，再使用生成的 `stage/usr/include` 目录。
