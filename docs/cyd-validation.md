# CYD 同卡验证

实测设备为 ESP32-D0WD-V3 rev 3.1、4 MiB Flash、7,988,051,968 字节 FAT32 卡。USB 承载控制命令和测量记录，端到端下载通过设备加入的 2.4 GHz 网络完成。原始扇区测试只读，文件测试独占创建临时文件，写入后同步并重新打开校验。原机完整 Flash 备份在写入前通过 SHA-256 校验，实板分区表与备份一致，刷写均限于 factory 应用分区。

## 存储

Rust 探针在 20 MHz SPI3 上对相同的 16 MiB 范围运行 4、16、16、4 KiB 四个请求序列。旧选择器在 4 KiB 请求下选到 2 KiB，两次吞吐约 0.691 MiB/s。新增候选后，两次都选到 4 KiB，最终 CRC32 版约 0.835 MiB/s，请求 p99 从约 8.8 ms 降至约 6.0 ms。16 KiB 请求约 1.03 MiB/s，p99 约 18.9 ms。最终四轮全范围 CRC32 一致，计时区间仅包括读操作。[逐轮数据](results/cyd-rust-tuning.csv)

可发布文件的 SdFat 节点在同卡以 26.67 MHz 独立测量。两轮共 46 条，覆盖原始扇区和文件、顺序和随机、512 B 至 16 KiB 请求及文件同步。首轮 8 KiB 请求的顺序文件读为 2.00 MiB/s，顺序写含末次同步为 2.22 MiB/s。2 KiB 请求每 8 KiB 同步一次时下降至 0.287 MiB/s，写请求 p99 为 57.2 ms。Rust 扇区和 SdFat 文件路径使用的驱动、SPI 时钟及工作负载均有差异。[存储原始结果](results/cyd-management-storage.csv)

在重复访问 64 KiB 热区的测试中，直接文件读取约 2.00 MiB/s，64 KiB 单窗口约 26.03 MiB/s，64 KiB 分页约 25.41 MiB/s。这是包含 RAM 命中的逻辑读速。分页模式整个 1 MiB 工作负载只从文件适配器读了 65,536 字节。[热区测试](results/cyd-management-hot.csv) · [底层读计数](results/cyd-management-hot-counts.txt)

## UDP 和显示

每次下载 8 MiB，客户端窗口为 6。独立生成的 SHA-256 用于核对落盘文件。计时包括客户端文件同步与发布，READ p99 从该块首次发送计至接受有效 DATA，包含重试等待。板端帧间隔使用毫秒直方图，报告 p99 上界；FPS 是两个快照之间的实际帧数除以实际秒数。各模式交替运行，同组使用相同文件和无线关联。

初版显示与服务共用任务，一次带屏下载得到 29.98 FPS、43 ms 帧间隔 p99。将亮屏时 socket 等待从 10 ms 降到 2 ms 后，同核轮换九次，亮屏三轮的吞吐中位数为 0.225 MiB/s，帧间隔 p99 中位数为 38 ms。随后将渲染和触摸迁到核心 0 的低优先级任务，核心 1 继续运行存储和 UDP，socket 等待恢复至 10 ms。[初版](results/cyd-management-v1.csv) · [同核轮换](results/cyd-management-final.csv)

## 复现

```sh
pio run -d bench/sdfat -e cyd_bursts_o2 -e cyd_windows64
pio run -d firmware/cyd-node -e cyd_monitor
cmake -S . -B build
cmake --build build
python3 bench/monitor.py PORT samples.csv --mib 8 --runs 3
```

先在对应步骤刷入正确的应用镜像。主机需要安装 pyserial。输入的无线凭据经 USB 发送，设备使用 RAM 配网。故障测试可运行 `python3 tests/fetch.py build`，覆盖丢包、重排、重复、超时、会话失效及超过 4 GiB 的偏移。以上数据来自单块卡和单个无线环境。此次验证未包含断电恢复或连续多日运行。
