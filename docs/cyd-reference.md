# CYD 存储与 UDP 参考实现

本文记录现有 C/C++ 固件与网络基准。以下命令从仓库根目录运行。新开发入口见 [Kura backend](../README.md)。

Kura 为小内存设备提供本地与远程资源的定址访问。实测后，CYD 节点采用 **C11 核心、C++ 板级适配、Arduino-ESP32 2.0.17（基于 ESP-IDF 4.4.7）、SdFat 2.3.1、FreeRTOS 和 lwIP**。PlatformIO 固定 Espressif32 6.12.0。节点同时支持 FAT32 和 exFAT，文件长度及请求偏移使用 64 位。SD 使用独占 SPI3、SdFat 多块传输及带 CRC 的 64 B FIFO 突发收发。节点先以 20 MHz 初始化卡，资格检查通过后使用实测 26.67 MHz，失败时回退 20 MHz。热点由底层 ESP-IDF Wi-Fi API 建立。仓库另有原生 ESP-IDF v6.1.1 的 SDSPI/FatFs 后端及测试固件。主机工具使用 C11/POSIX 和 CMake。FM-1 可以通过其 BSP 接入 C 接口。

[源码审计](cydnote-audit.md) · [实测结果与选型](benchmarks.md)

## 使用 CYD 存储节点

节点固件位于 `firmware/cyd-node`。从仓库根目录运行：

```sh
pio run -d firmware/cyd-node
```

固件启动后通过 115200 波特串口等待命令。输入 `serve /目录/文件名` 会从 SD 只读打开指定文件，启动 WPA2 热点，在串口输出本次连接的口令和 IP。将客户端连上该热点，然后运行 `build/kura-get <串口显示的IP> 9042 新文件名`。网络请求只能指定当前文件中的位置和长度。节点持续持有只读文件，逐个处理 UDP 请求，同时轮询串口。热点允许一台客户端设备接入。输入 `stop` 关闭服务和无线电。热点 WPA2 口令在同一次开机内保持有效，板子重启后重新生成。下载工具在目标目录中创建临时文件，完成同步后通过 POSIX 硬链接发布到一个全新的文件名，已有目标始终保留。

串口 `selftest` 需一张可写入的测试卡，独占创建 KURATMP.BIN，写入并同步 1 MiB，启动同一个服务，由本板 UDP 客户端校验每个字节，随后清理临时文件并关闭热点。该路径检验服务初始化、文件共享与重连。无线空口测量需要另一台已连接的设备。

## 接口与所有权

`include/kura/resource.h` 描述有界字节资源。精确读写返回正 errno 或 0，`done` 保存后端确认的字节数，包括失败前已完成的部分。区间越界在发起 I/O 前返回 ERANGE。资源范围内提前结束返回 ENODATA。只读资源拒绝写入。不支持的操作返回 ENOTSUP。写入成功后由调用者选择何时调用 `kura_sync`；同步失败意味着提交状态未知。

可选的只读窗口在第一次请求时只读取所需字节，检测到相邻或位于同一页的小读取后，按页对齐填充调用者提供的缓冲。CYD 默认使用 4 KiB 缓冲。跨区域随机 miss 回到按需读取。窗口绑定期间源须保持不变，换卡、修改文件或重连后重新绑定。

可选的顺序写入适配器允许调用者提供 staging buffer。小写入先被内存接受，大请求直接提交；显式 sync 排空缓冲并调用后端同步。它只接受顺序偏移，错误会锁定句柄，调用者可检查已提交的前缀再决定如何恢复。丢弃未同步的句柄会丢失缓冲中的数据。

句柄、缓冲和底层文件描述符由调用者持有，同一句柄一次由一个任务操作。文件适配器借用可定位的独占 fd，连续 I/O 保持游标；随机访问才重新定位。禁止外部同时移动游标和 O_APPEND。后端位宽和文件系统可能进一步限制可访问范围。CYD 卡驱动先初始化物理卡，允许只读整扇区访问，之后独立挂载文件系统；卸载前关闭文件。默认不访问内部 LittleFS。

## UDP 范围读取

CYD 通过 UDP 9042 提供一个只读文件。每个数据报有 32 B 大端头部，由 `KUD1`、32 位操作码、64 位发布代号、64 位偏移或文件长度、32 位请求号、32 位长度或错误码组成。HELLO 返回带发布代号和总长度的 INFO。READ 最多请求 1024 B，DATA 回显代号、请求号、偏移和长度。每次重新发布都产生新代号，旧请求会收到过期错误。

客户端默认允许 6 个请求在途，上限为 16。直接运行 `build/kura-get "$IP" 9042 output.bin` 即使用默认窗口。按偏移放置乱序结果，仅重发逾期请求，用无重传请求的往返时间调整超时，每个请求最多发 6 次。错误返回时只确认连续前缀。重试耗尽或源发生变化时，下载器清理临时文件。热点使用 WPA2，协议用于受控网络；跨公网的身份验证、拥塞控制与断点续传仍待实现。实时音频回调应从预先填好的缓冲区读取。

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

## 保持 Mac 联网的无线实测

`bench/lan.py` 通过 USB 临时给 CYD 配置 STA 模式。CYD 加入支持 2.4 GHz 的 WPA2 个人网络并通过 DHCP 获取地址，Mac 沿当前网络访问板子。路由器需要允许客户端互访。串口用于配网、发起测试和取得结果，文件内容经 Wi-Fi UDP 传输。[Espressif Wi-Fi STA](https://docs.espressif.com/projects/esp-idf/en/v4.4.7/esp32/api-guides/wifi.html)

```sh
cmake --build build
python3 bench/lan.py "$PORT" lan.csv --mib 8 16 --cache 4 64 64p --runs 2 --burst-csv burst.csv
```

Python 环境需要 pyserial。工具在终端隐藏输入 SSID 和口令，凭据经 USB 交给板上的 Wi-Fi RAM 配置，仅在测试期间使用。每个用例独立复位并加入网络。RAM 和 SD 两种测试源在每个 1 KiB 数据块中编码其绝对偏移。SD 用例独占创建 `KURALAN.BIN`，同步并重新打开；结束时关闭发布、删除本次文件并停止无线电。同名文件已存在会报错。每次下载写入主机临时目录，逐字节内容通过独立计算的 SHA-256 验证。

用 `--source sd --mib 8 --cache 4 --window 4 8 --runs 2` 可在一次关联、同一个测试文件上比较两个请求窗口。测量顺序为 4、8、8、4，每次独立下载并校验。

`lan.csv` 记录 8/16 MiB 下载的字节数、耗时、有效吞吐、Kura 请求重试数、启动时的 RSSI、信道和内部可按字节寻址堆。计时从 UDP 握手后开始，到主机文件同步和发布完成为止。RAM 一栏包含 Kura 的请求/回复成本。可选的 `burst.csv` 另外记录 CYD 向主机单向连续发包的到达率，固定负载 1024 B，以 2–24 Mbit/s 分档发送，理想发送时长为每档 2 秒，发送受限时会延长。分别按板端发送历时和主机首末成功包间隔计算有效速率，用序号处理乱序、重复及缺包。

`4` 与 `64` 分别选 4 KiB 和 64 KiB 单窗口。`64p` 将 64 KiB 分作 16 个 4 KiB 页，按偏移直接映射到槽，单个 miss 最多填充一页。节点的 `serve /path` 继续使用 4 KiB；需要较大热区的文件可用 `serve64 /path`。服务结束时释放额外堆。存储层独立对照固件为 `pio run -d bench/sdfat -e cyd_windows64`。

在卡上复跑 8/16 MiB 长读对照使用 `pio run -d bench/sdfat -e cyd_long_reads` 构建测试镜像。该固件独占创建一个 16 MiB 的 `KURALONG.BIN`，同步后分别验证 8 和 16 MiB 前缀，输出读取耗时及最长单次调用，最后删除测试文件。

### UDP 板端耗时诊断

`pio run -d firmware/cyd-node -e cyd_node_profile` 构建 ESP32 诊断镜像。将该镜像刷入已确认的应用分区，重新构建主机下载器，再在现有 Wi-Fi 上运行：

```sh
cmake --build build
python3 bench/lan.py "$PORT" lan-profile.csv --profile board-profile.jsonl \
    --mib 8 --source both --cache 4 --window 4 8 --runs 2
```

用 `python3 bench/profile_report.py board-profile.jsonl` 汇总每轮首发与补发请求的队列拒收次数，以及最终由哪次回复完成读取。

用串口在每次下载前开始采集，下载校验结束后再读取统计。每行 JSON 对应一次下载。计时单位为微秒，`total_us`、`max_us` 为实测值，`p50_le_us`、`p99_le_us` 为直方图上界。`recv_read` 计成功 READ 的 recvfrom 调用（含等包），`recv_timeout` 单列首次 READ 后直至采集结束的空轮询。`queue_to_recv` 从该 READ 进入 lwIP 套接字接收队列前计至 recvfrom 返回。`resource` 包含缓存，`sdfat` 单列缓存之下的文件调用。`send_data` 计 sendto，`queue_to_send_done` 从成功入队前计至 sendto 返回。嵌套区间会重合。

诊断客户端把尝试次数编码进 32 位请求号高三位，服务端照常回显。每个逻辑 ID 对应 1 KiB。`ids` 中保留重试和异常 ID，`received_mask`、`refused_mask` 的第 0 位表示首次尝试，第 1 位表示第一次补发。`winning_attempt=0` 表示触发补发后，下载器接受了原始 DATA。普通 ID 省略，表示第一次请求成功且无重试。板端另记当前套接字在 lwIP 邮箱拒收的请求号。sendto 成功表示本地栈接受回复，空口交付仍需由接收端确认。采集支持单客户端的 8/16 MiB 顺序基准，同一时刻只跟踪一次下载；普通 `cyd_node` 镜像不链接队列探针。
