# Kura

Kura 为小内存设备提供本地与远程资源的定址访问。实测后，CYD 节点采用 **C11 核心、C++ 板级适配、Arduino-ESP32 2.0.17（基于 ESP-IDF 4.4.7）、SdFat 2.3.1、FreeRTOS 和 lwIP**。PlatformIO 固定 Espressif32 6.12.0。节点同时支持 FAT32 和 exFAT，文件长度及请求偏移使用 64 位。SD 使用独占 SPI3、SdFat 多块传输及带 CRC 的 64 B FIFO 突发收发。节点先以 20 MHz 初始化卡，资格检查通过后使用实测 26.67 MHz，失败时回退 20 MHz。热点由底层 ESP-IDF Wi-Fi API 建立。仓库另有原生 ESP-IDF v6.1.1 的 SDSPI/FatFs 后端及测试固件。主机工具使用 C11/POSIX 和 CMake。FM-1 可以通过其 BSP 接入 C 接口。

[源码审计](docs/cydnote-audit.md) · [实测结果与选型](docs/benchmarks.md)

## 使用 CYD 存储节点

节点固件位于 `firmware/cyd-node`。从仓库根目录运行：

```sh
pio run -d firmware/cyd-node
```

固件启动后通过 115200 波特串口等待命令。输入 `serve /目录/文件名` 会从 SD 只读打开指定文件，启动 WPA2 热点，在串口输出本次连接的口令和 IP。将客户端连上该热点，然后运行 `build/kura-get <串口显示的IP> 9042 新文件名`。网络请求只能指定当前文件中的位置和长度。节点持续持有只读文件，逐个处理 UDP 请求，同时轮询串口。热点允许一台客户端设备接入。输入 `stop` 关闭服务和无线电。每次启动热点重新生成口令。下载工具在目标目录中创建临时文件，完成同步后通过 POSIX 硬链接发布到一个全新的文件名，已有目标始终保留。

串口 `selftest` 需一张可写入的测试卡，独占创建 KURATMP.BIN，写入并同步 1 MiB，启动同一个服务，由本板 UDP 客户端校验每个字节，随后清理临时文件并关闭热点。该路径检验服务初始化、文件共享与重连。无线空口测量需要另一台已连接的设备。

## 接口与所有权

`include/kura/resource.h` 描述有界字节资源。精确读写返回正 errno 或 0，`done` 保存后端确认的字节数，包括失败前已完成的部分。区间越界在发起 I/O 前返回 ERANGE。资源范围内提前结束返回 ENODATA。只读资源拒绝写入。不支持的操作返回 ENOTSUP。写入成功后由调用者选择何时调用 `kura_sync`；同步失败意味着提交状态未知。

可选的只读窗口在第一次请求时只读取所需字节，检测到相邻或位于同一页的小读取后，按页对齐填充调用者提供的缓冲。CYD 默认使用 4 KiB 缓冲。跨区域随机 miss 回到按需读取。窗口绑定期间源须保持不变，换卡、修改文件或重连后重新绑定。

可选的顺序写入适配器允许调用者提供 staging buffer。小写入先被内存接受，大请求直接提交；显式 sync 排空缓冲并调用后端同步。它只接受顺序偏移，错误会锁定句柄，调用者可检查已提交的前缀再决定如何恢复。丢弃未同步的句柄会丢失缓冲中的数据。

句柄、缓冲和底层文件描述符由调用者持有，同一句柄一次由一个任务操作。文件适配器借用可定位的独占 fd，连续 I/O 保持游标；随机访问才重新定位。禁止外部同时移动游标和 O_APPEND。后端位宽和文件系统可能进一步限制可访问范围。CYD 卡驱动先初始化物理卡，允许只读整扇区访问，之后独立挂载文件系统；卸载前关闭文件。默认不访问内部 LittleFS。

## UDP 范围读取

CYD 通过 UDP 9042 提供一个只读文件。每个数据报有 32 B 大端头部，由 `KUD1`、32 位操作码、64 位发布代号、64 位偏移或文件长度、32 位请求号、32 位长度或错误码组成。HELLO 返回带发布代号和总长度的 INFO。READ 最多请求 1024 B，DATA 回显代号、请求号、偏移和长度。每次重新发布都产生新代号，旧请求会收到过期错误。

客户端默认允许 8 个请求在途，上限为 16。按偏移放置乱序结果，仅重发逾期请求，用无重传请求的往返时间调整超时，每个请求最多发 6 次。错误返回时只确认连续前缀。重试耗尽或源发生变化时，下载器清理临时文件。热点使用 WPA2，协议用于受控网络；跨公网的身份验证、拥塞控制与断点续传仍待实现。实时音频回调应从预先填好的缓冲区读取。

## 主机构建与验证

```sh
cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build build
ctest --test-dir build --output-on-failure
build/kura-bench
python3 tests/fetch.py build
python3 bench/udp.py --window 1 --rtt-ms 20 --mbps 8 --jitter-ms 2 --loss .01
python3 bench/udp.py --window 8 --rtt-ms 20 --mbps 8 --jitter-ms 2 --loss .01
```

本地基准创建私有临时文件。若需制作实机只读基准文件，从空目录运行 `/path/to/kura-bench KURA.BIN`，再复制到测试卡根目录。工具以独占创建保护同名文件。

## 原生 ESP-IDF 对照固件

使用官方 ESP-IDF v6.1.1（提交 `051e4c4eb20346e043cdd47bc388fde75ff8af63`）及其 ESP32 工具链，在已激活的 IDF 环境内运行。以下构建目录均相对于 `firmware/cyd`。

```sh
cd firmware/cyd
idf.py set-target esp32
idf.py build
# 带临时写入及 TCP 回环的独立测试配置
idf.py -B build-scratch -D SDKCONFIG="$PWD/build-scratch/sdkconfig" \
  -D 'SDKCONFIG_DEFAULTS=sdkconfig.defaults;sdkconfig.scratch' build
```

默认启动测试裸读，并在卡上存在 KURA.BIN 时验证文件读取。写入配置只以 O_EXCL 创建 KURATMP.BIN，文件同步、关闭、重新打开逐字节验证后删除。异常中断可能留下该文件；再次运行会报错，须先检查。两种模式都不格式化卡。分区表与 4 MiB CYDnote 布局一致，应用位于 0x10000。已有设备刷写前读出并核对实际分区表及完整备份。

```sh
# 仅适用于已确认兼容、factory 应用位于 0x10000 的板。替换实际端口。
esptool --chip esp32 -p "$PORT" -b 115200 --after no-reset write-flash 0x10000 build-scratch/kura_cyd.bin
python ../../bench/serial_capture.py "$PORT" run-1.log
```

Arduino 对照固件保留 CYDnote 的 Arduino、全局 VSPI、SdFat 专用模式和 25 MHz 请求，启用数据 CRC，并使用同一套基准、校验与同步策略。仅用于允许写测试临时文件的卡。

```sh
pio run -d bench/sdfat -e cyd -e cyd_bulk -e cyd_direct -e cyd_dma -e cyd_mid_speed -e cyd_high_speed
```

`cyd`、`cyd_bulk`、`cyd_direct`、`cyd_dma` 分别测试逐字节、数组传输、直接 FIFO 和原生 SPI3 DMA。`cyd_mid_speed` 和 `cyd_high_speed` 先用 CMD6 检查并选择高速，再逐字节比对提速前后读取的 16 个分散扇区；资格检查失败即停止。测试命令、时钟和原始样本见实测记录。原生 IDF 的 `sdkconfig.coalesce` 可替代 `sdkconfig.scratch`，专测 512 B 请求合并和同一启动周期内重新挂载。

`cyd_bursts_o2` 测节点的 SPI3 寄存器路径。`cyd_windows` 在测试卡上对比 0、4、16 KiB 读窗口，记录文件后端调用次数，并校验 4 KiB 热区。`cyd_exfat_ram` 只访问 RAM 中的稀疏块设备，用同一版 SdFat 创建 64 GiB exFAT，写入、重新挂载并验证跨 4 GiB 文件偏移。原生 IDF 和主机的 TCP 工具保留用于复现早期对照。

使用板卡 SD 引脚与 IDF 数据路径的依据见[CYD 引脚表](https://github.com/witnessmenow/ESP32-Cheap-Yellow-Display/blob/main/PINS.md)、[IDF FatFs](https://docs.espressif.com/projects/esp-idf/en/v6.1.1/esp32/api-reference/storage/fatfs.html) 和 [FM-1 BSP](https://github.com/charlesvestal/fm1-base)。
