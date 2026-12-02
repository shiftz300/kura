# CYD 节点管理 API v1

`cyd_monitor` 提供 FAT32/exFAT 文件的只读 UDP 发布和本地管理。通过 USB 串口连接（115200、8N1），以换行结束命令。每个命令最后返回 `command errno=0` 或正 errno。下表列出日常操作。首次上电处于空闲状态，插卡后重新启动节点以挂载。

| 命令或动作 | 结果 |
|---|---|
| `info /folder/name.bin` | 用只读句柄获取元信息，返回 `FILE {"v":1,"directory":0,"bytes":1048576}` 形式的记录，随即关闭句柄。 |
| `serve /folder/name.bin` | 发布该文件，USB 输出临时 WPA2 接入点的 SSID、密码、IP 和 UDP 端口。连接该接入点后即可下载。 |
| `serve64 /folder/name.bin` | 使用 64 KiB 分页读缓存发布一个文件。 |
| `stop` | 关闭发布与无线服务，释放文件和缓存。 |
| `stats` | 返回 `NODE`、一个空格以及一行 JSON。 |
| `monitor off` / `monitor stats` / `monitor screen` | 开始一个新统计周期，依次对应关闭采集、只采集、采集并显示。 |
| `view live` / `view details` | 请求显示任务切页，可以轮询快照的 `view` 确认生效。 |
| 轻触屏幕 | 在两个视图之间切换。触摸只负责浏览，发布与停止通过 USB 操作。 |

以下预览使用固件的绘图代码和内置字库，数值来自示例流量。实时页约每 33 ms 推进一个时间点，右侧为最新数据。进入详情后可再次轻触返回。

![流量视图](images/cyd-traffic.png)
![节点详情视图](images/cyd-details.png)

## 写入与读取托管对象

在 USB 串口输入 `objects`。节点建立临时 WPA2 接入点，并在 USB 输出 `OBJECT_READY`、地址、端口和本次会话的 64 个十六进制字符组成的密钥。把密钥放入客户端环境变量 `KURA_OBJECT_KEY`。例如在 macOS 的 zsh 中执行 `read -rs 'KURA_OBJECT_KEY?Session key: '; export KURA_OBJECT_KEY` 后粘贴密钥。每次重新启动对象服务都使用新的密钥。设备一次运行文件发布或对象服务中的一种，USB 输入 `stop` 可退出当前模式。

```sh
kura-object 192.168.4.1:9042 put preset-a ./preset.bin
kura-object 192.168.4.1:9042 stat preset-a
kura-object 192.168.4.1:9042 get preset-a ./downloaded-preset.bin
```

对象使用 1–32 字节小写键、大小不超过 16 MiB，每次可以暂存一个上传事务。首次创建和更新沿用同一个 `put`，客户端自动取得旧代并提交，提交后重新下载并比较 SHA-256。远程客户端只能访问专用对象目录。KUD1 的 `serve /path` 仍以只读形式发布普通文件。在现有无线网测试时可通过 USB 发送 `objects-lan SSID_HEX PASSWORD_HEX`，参数为原始字节的十六进制编码。[KOW1 报文与事务约定](object-protocol.md)

## 快照字段

| 字段 | 单位与含义 |
|---|---|
| `v`, `epoch_us`, `time_us`, `rates_at_us` | 版本、统计周期起点、快照时刻、最近一次速率采样。时间为启动后单调微秒数。重启或开启新周期后，重新取差分基线。 |
| `tx_bytes`, `rx_bytes`, `tx_packets`, `rx_packets`, `send_errors` | 本服务 socket 提交成功的报文和取出的报文。包含协议头与重复传输；超长接收报文按实际复制字节数统计。 |
| `sd_write_bytes`, `sd_write_Bps` | 对象 payload 已确认写入字节及写速率，提交校验回读计入读取。 |
| `sd_bytes` | 发布文件在缓存之下由适配器确认读取的字节数。RAM 测试源为零。 |
| `tx_Bps`, `rx_Bps`, `sd_Bps` | 以相邻采样的实际间隔计算的字节/秒。数值显示采用 KiB/s，曲线的 RX 分量放大 16 倍。 |
| `mode`, `view`, `mounted`, `online`, `touches` | 采集模式、显示视图、SD 挂载状态、发布状态、本统计周期已处理的触摸操作。 |
| `frames`, `missed`, `frame_p99_le_ms`, `gap_max_us`, `render_max_us` | 显示任务已处理的帧、跳过的时隙、帧间隔 p99 的毫秒上界、最长间隔及最长帧执行耗时。这些是 MCU 侧时序。 |
| `min_heap`, `service_core`, `display_core` | 本周期采样到的最低内部可用堆字节数、服务任务所在核、显示任务绑定核。关闭采集时仅取周期起点的堆值。 |

服务任务独占文件和 UDP socket，每约 250 ms 发布一份值拷贝。显示核通过深度为 1 的队列取得最新快照，绘图和触摸都在该核执行。串口直接向服务任务请求统计。软件不需要从屏幕回读像素，也无需在文件 I/O 热路径中等待渲染。屏幕缓动后的曲线只供观察，程序取数请使用快照原值。

## 从桌面验证

```sh
kura-fetch 192.168.4.1:9042 ./download.bin
```

地址以节点实际输出为准。有源文件的 SHA-256 时，使用 `kura-fetch --sha256 HEX HOST:PORT NEW_FILE`。设备一次只发布一个资源。适合可信设备间的本地连接，UDP 协议本身以发布代号区分会话。
