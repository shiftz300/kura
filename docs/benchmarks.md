# CYD 存储与网络实测

2026-12-03，ESP32-2432S028R，ESP32-D0WD-V3 rev 3.1，240 MHz，实际探测到 4 MiB SPI Flash。板主更换过 Flash 并拆除了 LED。SD 卡为 ASTC SDHC，15,601,664 个 512 B 扇区，FAT32，每簇 32 KiB。下表的驱动对照均使用这张卡。其它介质与热读结果单列。

## 从逐字节收发到独占 SPI3

下表为文件层 16 KiB 请求的三轮中位数。每轮每个方向传 1 MiB。顺序写入吞吐量包含最终同步，写 p99 是单次 write 耗时，未加末尾的独立 sync。每轮只有 64 个 16 KiB 请求，此时最近秩 p99 等于该轮最大值。不同后端可有不同的簇分配与卡内缓存状态。

| 同卡数据路径 | 顺序读 MiB/s | 顺序写 MiB/s | 写 p99 ms | 逐轮数据 |
|---|---:|---:|---:|---|
| CYDnote 风格 SdFat 逐字节，25 MHz 请求 | 0.728 | 0.736 | 42.59 | [逐字节](results/cyd-sdfat.csv) |
| SdFat 数组收发，20 MHz | 1.616 | 1.628 | 38.83 | [数组](results/cyd-bulk.csv) |
| SdFat 直接 FIFO，20 MHz | 1.650 | 1.694 | 41.14 | [FIFO](results/cyd-direct.csv) |
| 同一 SdFat、IDF SPI3 同步 DMA，20 MHz | 1.261 | 1.318 | 55.25 | [DMA](results/cyd-dma.csv) |
| IDF v6.1.1 SDSPI/FatFs，20 MHz | 1.417 | 0.509 | 53.48 | [原生 IDF](results/cyd-idf.csv) |
| SdFat HAL FIFO，26.67 MHz | 1.960 | 2.118 | 27.74 | [提频](results/cyd-mid.csv) |
| SPI3 寄存器，64 B 突发，26.67 MHz | 1.997 | 2.147 | 32.77 | [突发收发](results/cyd-bursts.csv) |
| **节点采用的 SPI3 突发，速度优化编译，26.67 MHz** | **2.028** | **2.201** | **27.04** | [突发与 -O2](results/cyd-bursts-o2.csv) |

逐字节组复现 CYDnote 的传输配置，所有 SdFat 组统一启用数据 CRC，关闭 UI 和其它应用负载。这个基线描述可复现的驱动路径，不能用来推算原版 CYDnote 整机耗时。原版请求 25 MHz，同配置的数组和直接 FIFO 组从分频器读回 20 MHz。测试记录中的频率来自控制器配置。

在同一时钟下，首先把整扇区交给 SPI HAL，已取得大部分收益。进一步将只读源直接送入 FIFO、避免接收前填充目标缓冲，16 KiB 写又从 1.628 提到 1.694 MiB/s。同步 DMA 组每次提交并等待 SPI 事务完成，CPU 与下一次 I/O 缺少重叠。本次数据支持当前 FIFO 选型；若要评估异步 DMA，应同时测队列深度、任务 CPU 时间和音频截止时间。[板级驱动](../ports/sdfat/cyd_spi.hpp) · [DMA 对照](../bench/sdfat/dma_spi.hpp) · [SdFat 源码](https://github.com/greiman/SdFat/tree/2.3.1/src/SdCard)

节点上电以 20 MHz 挂载，先读 16 个横跨全卡的扇区，经 CMD6 查询、选择高速功能后设置新分频，逐字节复核同一组扇区，再开放服务。请求 27 MHz 时读回 26,666,666 Hz，三轮完整基准和最终固件三轮自测均通过。40 MHz 通过了 CMD6 选择，在首次高速扇区资格检查阶段返回 SdFat READ_TOKEN 错误，测试随即结束，未以该频率写卡。节点的资格检查失败会重新初始化到 20 MHz。实板数据尚不足以区别布线、时序裕量和卡本身的影响。[40 MHz 原始错误](results/cyd-40mhz-probe.txt) · [SD 简化物理层规范](https://www.sdcard.org/downloads/pls/) · [CYD 引脚](https://github.com/witnessmenow/ESP32-Cheap-Yellow-Display/blob/main/PINS.md)

## 实体 exFAT 卡与热数据

第二张物理卡报告 124,669,952 个 512 B 扇区，共 63,831,015,424 B（59.45 GiB），exFAT，每簇 128 KiB。SPI3 仍为单线 26.67 MHz，数据 CRC 开启。每轮在新建文件内以 512 B 为单位读取，热区实验循环读取偏移 8192 起的同一组 8 个扇区，共 256 遍。每个读数都包含首次取数，核对每一字节的 CPU 时间另计。[三轮样本](results/cyd-exfat-hot.csv) · [后端调用次数](results/cyd-exfat-counts.txt)

| 读缓冲 | 热区逻辑吞吐 MiB/s | 热区 p99 / 最大耗时 ms | 热区后端调用 / 总字节 | 1 MiB 顺序读 MiB/s | 随机读 MiB/s |
|---|---:|---:|---:|---:|---:|
| 无额外窗口 | 1.917 | 0.450 / 0.466 | 2048 / 1,048,576 | 2.133 | 0.998 |
| **4 KiB** | **111.707** | **0.004 / 2.012** | **2 / 4,608** | **2.147** | **0.967** |
| 16 KiB | 69.974 | 0.004 / 7.355 | 2 / 16,896 | 2.153 | 0.806 |

4 KiB 窗口先按需读 512 B，确认局部访问后填充对齐的 4 KiB。随后 2,046 次调用都从 RAM 取数。111.7 MiB/s 表示应用反复读取同一热区时的有效吞吐。16 KiB 窗口拉入了热区以外的数据，初次填充和随机 miss 成本更高。节点选用 4 KiB，停止发布或换文件会丢弃该窗口。随机读涵盖测试文件的 1 MiB 范围，各层比较使用相同的固定种子。各列报告三个单轮统计量的中位数。

早期未对齐的窗口在 FAT32 卡上的 4 KiB 热区测得 4.36 MiB/s，观察到绕回热区起点时反复访问卡。对齐后的同卡测试为 101.71 MiB/s，后端同样只读取 4,608 B。两轮编译优化选项也有变化，后端调用数独立于计时反映缓存行为。[早期窗口](results/cyd-windows.csv) · [对齐窗口](results/cyd-window-aligned.csv) · [FAT32 后端调用](results/cyd-window-counts.txt)

大文件另在同一颗 ESP32 上用 SdFat 创建 64 GiB 稀疏 RAM 块设备和 4,294,983,680 B exFAT 文件。测试经过真实文件写入、sync、关闭、重新挂载，验证 4 GiB 边界两侧不同内容、超出范围的错误，以及高地址热区 256 KiB 逻辑读回。物理卡上的临时文件保持为 1 MiB。[大文件测试输出](results/cyd-exfat-large-file.txt) · [测试实现](../bench/sdfat/exfat.cpp)

## 小请求、随机访问与提交频率

- 26.67 MHz 下，16 KiB 多块裸顺序读为 2.035 MiB/s，文件顺序读为 1.960 MiB/s。两者读取不同的物理区域。512 B 文件随机读由 20 MHz 下的 0.390 降至 0.344 MiB/s，单次读 p99 从 6.64 增至 10.30 ms。更高的顺序吞吐并不能直接提高实时性。[20 MHz](results/cyd-direct.csv) · [26.67 MHz](results/cyd-mid.csv)
- 同一 26.67 MHz 后端，2 KiB 连续写、文件结束时同步为 2.030 MiB/s。每累计 8 KiB 就同步降至 0.302 MiB/s。后者每 MiB 有 128 次提交，累计 sync 时间中位数 634 ms，后续 write 的等待时间也发生变化。接口将提交时机交给调用者。[提交频率对照](results/cyd-mid.csv)
- 原生 FatFs 接收 512 B 请求时顺序写 0.0311 MiB/s。调用者提供 16 KiB 合并缓冲后达到 0.5151 MiB/s，两者均含最终 sync。16 KiB 合并后三轮的单轮最大写耗时中位数仍为 60.0 ms。每轮都重新打开、读回校验、删除临时文件及重新挂载检查。修复了原生 SDSPI 退出时 GPIO5 的所有权冲突，三轮重新挂载通过。[原生基线](results/cyd-idf.csv) · [合并写入](results/cyd-stage.csv)
- 原生 FatFs 加 8 KiB 连续读窗口后，512 B 顺序读从 0.350 增至 1.249 MiB/s，单次请求 p99 从 1.64 增至 7.10 ms。相同随机序列约为 0.337 MiB/s。同步填充窗口的最坏耗时需要由音频线程以外的任务承担。[读窗口](results/cyd-idf.csv)

## UDP 网络路径

当前 UDP 固件在上述实体 exFAT 卡上连续三次独占创建、同步并完整校验 1 MiB。服务端使用 4 KiB 缓冲，客户端使用 4 个在途请求。每轮读回及校验耗时 2.162–2.204 s，记录到的请求重试次数均为 0，内部可按字节寻址堆的低水位最低为 116,164 B。固件静态 RAM 为 61,668 B，镜像为 745,376 B。该测试启动热点，数据在板内经 UDP 回环，两台设备之间的无线链路尚待测量。[本次实板自测](results/cyd-exfat-udp.txt)

主机 UDP 中继双向施加合计 20 ms RTT、每向 ±2 ms 抖动、每向 8 Mbit/s 带宽和每个数据报 1% 丢弃概率。固定种子 19，两个窗口测试均实际丢弃 13 个数据报，客户端补发 13 次。1 MiB 文件的 1 KiB 请求窗口从 1 增至 8，吞吐从 0.0404 增至 0.2376 MiB/s，请求 p99 从 113.09 增至 115.72 ms。两次下载都与源逐字节一致。该计时从首个数据请求到最后一个有效回复交付，排除握手及最终文件同步。单独的故障测试覆盖重复、乱序、错误代号、截短响应、持续丢包及源重新发布。[窗口 1](results/udp-window-1.csv) · [窗口 8](results/udp-window-8.csv) · [内存资源](results/udp-memory.csv)

## 早期 TCP 对照与 CPU 计数

原生 IDF 板内文件到 lwIP TCP 客户端，16 KiB 逻辑读取划为四次 4 KiB 请求，窗口深度 1 和 4 分别为 0.543 和 0.606 MiB/s。早期 TCP 版 SdFat 节点另测三次完整启动、连接、逐字节校验 1 MiB、清理和停止。客户端读回及校验用时 1.066–1.075 s，内部可按字节寻址堆的历史低水位最低 112,048 B。该测试启动 Wi-Fi AP，客户端连接本板 IP，数据通过本地 TCP 栈。无线空口吞吐、重传和距离效应仍需第二台设备测量。[原生 TCP](results/cyd-idf.csv) · [早期 TCP 固件自测](results/cyd-node-selftest.txt)

IDF 完整基准每轮墙钟 94.12–96.80 s，基准所有者任务运行时间 80.37–82.88 s，含测试图样生成、验证和排序。这里的任务计数不能代表 SPI 驱动单项 CPU 开销。IDF 返回的内部堆低水位为 289,192–289,700 B，口径含其它内部内存能力，与上段的 8-bit 堆不同。早期 TCP 节点静态 RAM 为 61,968 B，刷入的应用镜像为 761,824 B。[任务计数及重挂载](results/cyd-runtime.txt)

主机基准分别用内存资源及实际文件运行同一 C 读服务。在回环 TCP 上为每个连接模拟 8 Mbit/s、20 ms RTT、±2 ms 抖动，按固定种子给约 2% 的响应额外增加一个 RTT。8 KiB 文件请求的流水线深度由 1 增至 4，吞吐从 0.236 增至 0.854 MiB/s，请求 p99 从 62.26 增至 64.46 ms。这是应用层等待模型；真实丢包、TCP 拥塞控制、空口争用和 FM-1 音频截止时间需要另测。无人工延迟的单、双客户端回环和主机文件基准也保留了原始样本；主机文件可能命中系统页缓存。[深度 1](results/window-1.csv) · [深度 4](results/window-4.csv) · [单客户端](results/loopback.csv) · [双客户端](results/loopback-2.csv) · [主机文件](results/host-storage.csv)

## 复现与解释

1. 按 README 固定工具链和版本。使用同一张测试卡保留现有格式。逐组构建和刷入测试应用，每组独立复位三次。SdFat 的环境名依次为 `cyd`、`cyd_bulk`、`cyd_direct`、`cyd_dma`、`cyd_mid_speed`；`cyd_high_speed` 用于资格检查，失败即退出。原生 IDF 分别使用 scratch 和 coalesce 配置。[构建步骤](../README.md)
2. 每次运行 `python3 bench/serial_capture.py "$PORT" run-1.log`，为三次复位分别使用新文件名。需要 Python 和 pyserial。然后运行 `python3 bench/collect.py run-1.log run-2.log run-3.log > results.csv`。按 layer、op、chunk 分组，分别取三个单轮吞吐和分位数的中位数。板端时钟精度为微秒，CSV 统一存纳秒。[计时实现](../bench/storage.c)
3. 每个 chunk 单独独占创建 1 MiB 文件，写入与位置相关的图样、显式同步、关闭再打开、校验顺序及固定种子的随机读。裸设备仅执行读。计时将图样计算和逐字节验证放在请求计时之外。first 是首次数据调用，不含挂载、查找路径或打开文件。吞吐分母是数据调用耗时之和，可另加 sync。单轮 p99 不含单列的显式 sync。
4. 复跑主机网络模型使用 README 中相同的网络参数，启动客户端前构建发布模式的主机工具。板内测试从串口发送 `selftest`。外部实测时使用一台客户端加入热点，再通过 `kura-get` 下载指定基准文件并校验摘要。[UDP 中继](../bench/udp.py) · [下载工具](../host/get.c)

吞吐测试使用 1 MiB 短文件。分离卡内擦除、文件系统分配和调度延迟还需要总线追踪；整卡范围随机访问、长时间运行、突然断电和多卡兼容性也仍待验证。下一项值得做的底层实验是在卡忙期间释放 CPU，并测量计算任务获得的时间。下一版可改布线的硬件可另测 4-bit SDMMC，需要可用的 DAT0–DAT3、CMD 和 CLK 连接。[Espressif SDSPI](https://docs.espressif.com/projects/esp-idf/en/v6.1.1/esp32/api-reference/peripherals/sdspi_host.html)
