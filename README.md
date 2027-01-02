# Kura

每个平台和架构只需一份 `kura`。同一份 Linux 程序可以管理目录、挂载文件系统、提供存储、迁移文件，也能访问 CYD 和测试本地介质。路由和存储池随程序编译。远端可以通过 SSH 按需启动，也可以用 `kura listen` 建立[双向认证的内网连接](docs/pool.md#原生内网连接)。macOS 支持除 FUSE 挂载外的上述功能，Windows 支持 `fetch`、`object` 和 `probe`。CYD 板上的固件单独构建。

```sh
cargo build --locked --release -p kura
target/release/kura --help
```

## 局域网文件系统预览

按[使用指南](docs/pool.md)创建独立卷和目录索引。Linux 上执行 `kura mount POOL DIRECTORY`，在同一挂载进程内进行选址、性能学习和后台迁移。已有大文件支持增量改写。冷文件可迁到 HDD，追加 `--promote-mib=256` 可让反复改写较慢、大小不超过 256 MiB 的文件回到 SSD。用 `kura put POOL 90MB/s FILE...` 批量导入。KURA4 及以上节点可选用 `kura put --blake3 POOL 90MB/s FILE...`。用 `kura get POOL A ./a B ./b` 复用卷连接提取多个文件。每个文件长期只保留一份，试用时请保留原件。

先用 `kura cow POOL` 探测卷能力。未挂载时运行 `kura clone POOL SOURCE NEW_NAME` 可在原卷克隆文件。Linux 挂载可选 `--cow=auto`，优先使用原生克隆，并在支持硬链接的卷上提供[增量覆盖层](docs/pool.md#写时复制与同卷克隆)。[写入量与掉盘验证](docs/validation.md#写时复制验证)

用 `kura wear POOL` 查看[各卷写入量与软目标](docs/pool.md#介质与写入统计)。升级所有节点后，用 `kura protect POOL` 开启[元数据冗余](docs/pool.md#单盘故障与目录恢复)。单盘离线时健康盘仍可读写。用 `kura audit POOL` 查受影响的文件。协调目录丢失时可从幸存卷的快照和增量日志重建目录，坏盘上的唯一文件仍需从独立备份恢复。

KURA5 支持小文件合并确认、跨卷并行取回和导入期间读取已提交文件。终端中的 `put` 和 `get` 会报告实际 MB/s。混合池导入还会分别显示 SSD 和 HDD 接收的文件数与数据量。Linux 挂载可同时跟踪最多 8 个文件的连续读取，双向 TLS 节点可提前接收下一段请求。可查看 [Linux 挂载与 Mac 双机实测](docs/validation.md)。已保护的池升级前先卸载，更新所有参与方后再写入。[如何加盘与当前限制](docs/lan-routing.md#横向扩展与成熟度)

[路由策略](docs/lan-routing.md) 根据路径吞吐、排队、同步延迟与写入预算选址。运行 `cargo run --locked --release -p kura --example placement` 回放模拟负载。

## 连接 CYD

刷入集成节点固件后，在触摸屏点 **Network**，选择 **Join Wi-Fi** 加入已有网络，或选择 **Start hotspot** 让 CYD 自建热点。节点会在屏幕显示服务地址，可点 **Show credentials** 查看本次会话的凭据。也可以经 USB 运行配网工具。发布包里的脚本在根目录，源码仓库中在 `tools/`。安装 Python 3 和 pyserial（`python3 -m pip install pyserial`），将命令里的 `PORT` 换成本机串口。Windows 可用 `py -3` 代替 `python3`。

| 连接方式 | 源码仓库中的命令 | 电脑如何访问节点 |
|---|---|---|
| 加入已有 Wi-Fi（STA） | `python3 tools/kura_wifi.py PORT --mode sta` | 在提示处输入 2.4 GHz 网络的 SSID 和口令；电脑保持联网，按工具给出的地址连接。 |
| CYD 自建热点（AP） | `python3 tools/kura_wifi.py PORT --mode ap` | 加入 `Kura-CYD`，用工具给出的临时 WPA2 口令和节点地址连接。 |

两种模式默认启动对象读写。把 USB 返回的会话密钥通过隐藏输入设置为 `KURA_OBJECT_KEY`，再用 `kura object HOST:PORT put preset-a ./preset.bin` 上传，或用 `kura object HOST:PORT get preset-a ./copy.bin` 下载到新文件。会话密钥与 Wi-Fi 口令分别用于认证对象请求和连接网络。[配网与隐藏输入步骤](docs/cyd-firmware.md) · [对象协议](docs/object-protocol.md)

FM‑1 固件可以链接无堆分配的 C 对象驱动，在主循环中异步读写 Kura 外存。[固件接入](docs/firmware-storage.md)

若要只读发布卡上的普通文件，可在任一配网命令末尾加 `--file /music/sample.wav`，再用 `kura fetch HOST:PORT ./sample.wav` 下载。更换模式或文件时加 `--stop-first`，工具会先结束当前服务；也可在串口输入 `stop`。主屏底部显示最新三条文件读写记录。点 **Details** 查看节点详情，点 **Files** 只读浏览 SD 卡的目录和文件名。串口 `stats` 可读取同一份统计。[节点管理 API](docs/node-api.md) · [实板对照](docs/cyd-validation.md) · [各平台包与发布](docs/release.md)

## 代码边界

| 组件 | 职责 |
|---|---|
| [kura-backend](backend/lib.rs) | 无堆分配的会话、64 位范围检查、已确认字节数和提交语义。关闭默认 feature 可在裸机使用。 |
| [传输调优](backend/tuning.rs) | 在介质约束和调用预算内选分块，读写分别采样。驱动、文件系统和网络运行时都可以独立替换。 |
| [桌面文件适配器](backend/file.rs) | 独占使用已打开的普通文件，在 Unix 和 Windows 按偏移读写，显式同步调用 `sync_all`。 |
| [kura-sd](adapters/sd/src/lib.rs) | 把实现 `BlockDevice` 的设备映射为对齐的字节范围。支持整卡只读视图和调用方明确指定的可写扇区范围，缓冲由调用方提供。 |
| [CYD 板级入口](boards/cyd/src/main.rs) | 用 esp-hal 初始化 SPI3，用 embedded-sdmmc 初始化卡并打开只读后端，串口输出容量、读耗时和选择的分块。 |

板级接线以 ESP32-2432S028R 卡槽为准。SCK 为 GPIO18，MISO 为 GPIO19，MOSI 为 GPIO23，CS 为 GPIO5。Rust 构建从同一张引脚表生成受 esp-hal 类型检查的 GPIO 绑定，现有 C/C++ 驱动和 DMA 基准也使用这张表。时钟和 I/O 分块属于驱动及会话策略。板上实际芯片为经典 ESP32 rev 3.1。[引脚定义](include/kura/boards/cyd_sd.h) · [板卡接线资料](https://github.com/witnessmenow/ESP32-Cheap-Yellow-Display/blob/main/PINS.md#sd-card)

## 运行与集成

```sh
cargo test --locked --workspace --all-features
cargo run --locked --release -p kura -- probe . 65536
```

`kura probe` 在指定目录所在文件系统创建一个独占的 8 MiB 临时文件，流式写入、显式同步，再逐字节验证读取。最后一个参数为单次驱动调用的字节上限。输出包括读写选择、吞吐、128 KiB 应用请求的延迟和单独的同步成本。桌面读数包含操作系统页缓存。[实测与口径](docs/rust-backend.md)

```rust
use kura_backend::{Access, Backend, Request, file::FileDevice};
use std::time::Instant;

let file = FileDevice::open(path, false)?;
let epoch = Instant::now();
let mut storage = Backend::open(file, Request {
    access: Access::Read,
    max_transfer: 64 * 1024,
    latency_ns: Some(2_000_000),
}, || epoch.elapsed().as_nanos() as u64)?;
storage.read_exact_at(offset, &mut buffer)?;
```

`Backend` 独占适配器，应用提供数据缓冲；同一会话串行调用。每次换卡或重新打开资源都重新协商。`Failure.confirmed` 表示这次调用已确认的前缀。写操作返回成功后，由调用方决定何时提交；同步失败时提交状态未知。要求 `ReadWriteSync` 的会话只能绑定提供同步能力的适配器。原始块接口只提供读写，申请持久提交会在打开时失败。

## CYD 构建

安装支持经典 ESP32 的 Xtensa Rust 工具链及对应链接器后，从板级包目录构建。该包独立锁定依赖，桌面编译不需要交叉工具链。[Espressif Rust 工具链](https://docs.espressif.com/projects/rust/book/getting-started/toolchain.html#xtensa-devices)

```sh
cd boards/cyd
cargo +esp build --locked --release
esptool --chip esp32 elf2image --output target/kura-cyd.bin target/xtensa-esp32-none-elf/release/kura-cyd
```

当前 Rust 板级入口是只读扇区探针，使用 CRC，在 400 kHz 初始化后切到 20 MHz，每轮顺序读取最多 16 MiB，交替使用 4 KiB 与 16 KiB 请求，核对各轮 CRC32。它用 16 KiB 扇区暂存、16 KiB 调用方缓冲和基准专用耗时数组。块设备、桌面文件与未来的远端资源适配器共用同一个后端接口。网络服务与具体文件系统的集成由上层提供。

现有 FAT32/exFAT、UDP 窗口 6 和已验证的 SPI3 优化保留在 C/C++ 参考固件中，可用于与新适配器做同卡对照。[参考固件构建与运行](docs/cyd-reference.md) · [CYD 实板基准](docs/benchmarks.md) · [CYDnote 源码审计](docs/cydnote-audit.md)

## 许可证

Kura 自有代码采用 [Apache License 2.0](LICENSE)。第三方依赖适用各自的许可证。
