# Kura

Kura 是一个面向不同存储设备的 Rust backend。应用打开一个资源，声明访问权限、单次传输预算和可选的延迟目标。backend 与设备适配器协商出当前会话可用的能力，再用实际业务 I/O 分别调整读、写分块。现阶段聚焦已打开资源的 64 位定址读写与显式同步。

## 从 CYD 取一个文件

使用 CYD 集成节点固件 `cyd_monitor`，在 115200 波特率串口输入 `serve /music/sample.wav`，电脑加入串口给出的临时接入点，然后执行 `kura-fetch HOST:PORT ./sample.wav`。文件名和地址以实际输出为准。轻触屏幕可切换流量与节点详情。`stats` 提供与屏幕共用的统计数据。`stop` 结束发布。[节点管理 API](docs/node-api.md) · [固件安装](docs/cyd-firmware.md) · [实板对照](docs/cyd-validation.md) · [各平台包与发布](docs/release.md)

## 从桌面双向读写

在节点 USB 串口输入 `objects`，连接节点显示的无线接入点，将 USB 返回的会话密钥设置为环境变量 `KURA_OBJECT_KEY`。使用 `kura-object HOST:PORT put preset-a ./preset.bin` 上传，`kura-object HOST:PORT get preset-a ./copy.bin` 取回。对象写入具有版本冲突检查、显式提交和整对象校验。[事务 API](docs/object-protocol.md) · [节点操作](docs/node-api.md)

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
cargo run --locked --release --features probe --bin kura-probe -- . 65536
```

`kura-probe` 在指定目录所在文件系统创建一个独占的 8 MiB 临时文件，流式写入、显式同步，再逐字节验证读取。最后一个参数为单次驱动调用的字节上限。输出包括读写选择、吞吐、128 KiB 应用请求的延迟和单独的同步成本。桌面读数包含操作系统页缓存。[实测与口径](docs/rust-backend.md)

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
