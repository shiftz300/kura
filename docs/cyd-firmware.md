# CYD 固件与安装

适用目标为经典 ESP32 的 ESP32-2432S028R、ILI9341 屏、XPT2046 触摸和 SPI3 microSD。两个二进制均为应用镜像。

| 镜像 | 上电行为 |
|---|---|
| `kura-cyd-node.bin` | 启动 FAT32/exFAT 存储节点与状态屏。USB 串口输入 `serve /文件名` 即可发布文件，经 UDP 只读访问。轻触屏幕切换状态页。`objects` 启动独立的已认证对象读写服务，配合桌面 `kura-object`。 |
| `kura-cyd-probe.bin` | Rust 裸机探针，只读原始扇区，在串口输出耗时、分块和 CRC32。正常结束标志为 `sweep=ok`。 |

烧录前备份 Flash 并读取当前分区表。下面命令适用于已有兼容的启动加载器、应用分区位于 `0x10000` 且容量足够的设备。当前测试板的 factory 分区大小为 `0x300000`。空白 Flash 或 OTA 布局需要对应的启动和分区配置。用 Release 附带的 SHA256SUMS 校验下载文件后，只写应用分区。

```sh
esptool --chip esp32 --port PORT -b 460800 write-flash 0x10000 kura-cyd-node.bin
```

`PORT` 为本机对应的 USB 串口。打开 115200 波特率串口等待 `Kura ready.`。日常使用和统计字段见[节点管理 API](node-api.md)，原始存储性能见[后端实测](rust-backend.md)。
