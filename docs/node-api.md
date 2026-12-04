# CYD 节点管理 API v1

`cyd_monitor` 通过 UDP 提供 FAT32/exFAT 文件的只读发布（KUD1）和托管对象的读写（KOW1）。两种服务都能使用 CYD 自建接入点（AP）或让 CYD 加入现有 2.4 GHz 网络（STA）。通过 USB 串口连接（115200、8N1），以换行结束命令。每个命令最后返回 `command errno=0` 或正 errno。下表列出日常操作。上电处于空闲状态，插卡后重新启动节点以挂载。屏幕和 USB 共用同一个无线与存储服务所有者。

| 命令或动作 | 结果 |
|---|---|
| `help` | 列出 AP 和 STA 的文件、对象服务入口，以及本地管理命令。 |
| `info /folder/name.bin` | 用只读句柄获取元信息，返回 `FILE {"v":1,"directory":0,"bytes":1048576}` 形式的记录，随即关闭句柄。 |
| `serve /folder/name.bin` | 发布该文件，USB 输出临时 WPA2 接入点的 SSID、密码、IP 和 UDP 端口。连接该接入点后即可下载。 |
| `serve64 /folder/name.bin` | 使用 64 KiB 分页读缓存发布一个文件。 |
| `serve-lan SSID_HEX PASSWORD_HEX /path` / `serve64-lan SSID_HEX PASSWORD_HEX /path` | 加入现有网络并发布指定文件，分别使用 4 KiB 或 64 KiB 读缓存。路径始于斜杠，可含空格。 |
| `objects` / `objects-lan SSID_HEX PASSWORD_HEX` | 启动 AP 或加入现有网络，开放同一组 KOW1 对象读写操作。 |
| `objects-key-import KEY_HEX` | 在服务空闲且首次创建持久化凭据前，通过 USB 导入升级前的 32 字节对象密钥。 |
| `objects-lan-save SSID_HEX PASSWORD_HEX` | 启动 STA 对象服务并保存该网络。另返回 `WIFI_SETTINGS errno=N` 报告保存结果，连接状态由命令最后的应答报告。 |
| `objects-saved` / `wifi-forget` | 使用 LittleFS 中保存的网络启动 KOW1，或在服务空闲时删除已保存的网络。 |
| `stop` | 关闭当前服务、取消未提交的上传并停止无线电。已提交的对象保留在卡上，可在同一次开机中改用另一种网络模式。 |
| `stats` | 返回 `NODE`、一个空格以及一行 JSON。 |
| `monitor off` / `monitor stats` / `monitor screen` | 开始一个新统计周期，依次对应关闭采集、只采集、采集并显示。 |
| `screen` | 读取最近绘制的文件页或主屏日志，供串口测试。 |
| `view live` / `view details` / `view files` | 请求显示任务切页，可以轮询快照的 `view` 确认生效。 |
| `tap X Y` | 通过 USB 向显示任务提交一次触点，用于自动验收。原点位于横屏左上角，X 为 0–319，Y 为 0–239。返回成功表示已入队，页面转换以随后的 `stats.view` 为准。 |
| 屏幕上的 `Network` | 选择 `Join Wi-Fi` 扫描或手动输入 SSID，或选择 `Start hotspot` 开启设备接入点。两条路径均启动 KOW1 对象服务。已连接时可查看地址、按需显示会话凭据或停止服务。普通文件发布使用 USB 命令。 |

以下是流量和节点详情页的示意。实时曲线约每 33 ms 推进一个时间点，右端为当前数据。

![流量视图](images/cyd-traffic.png)
![节点详情视图](images/cyd-details.png)

## 选择网络与切换服务

AP 可以直接连接设备。热点名称固定为 `Kura-CYD`。节点首次启动热点或对象服务时，在内部 Flash 的 LittleFS 原子保存 128 位随机 WPA2 口令和 256 位随机对象密钥。KOW1 与 KUD1 共用热点口令，AP 与 STA 共用对象密钥。凭据可跨断电和服务重启复用，经 USB 或屏幕查看。STA 需要开启 DHCP、允许客户端互访的 2.4 GHz WPA2 个人网络，主机沿当前网络访问节点。两种模式都由节点报告实际 IP 和端口。普通文件服务的终点行是 `FILE_READY ip=... port=9042`，对象服务的终点行是 `OBJECT_READY ip=... port=9042 max_bytes=16777216 key=...`。每条串口命令还会返回最终的 `command errno`。

下面的串口序列在同一次开机中依次使用 STA 对象服务、AP 文件发布和 STA 文件发布。示例网络名 `KuraLab` 和口令 `example123` 均为演示值。实际使用时将各自原始 UTF-8 字节编码为十六进制，路径直接输入。SSID 为 1–32 字节，口令通常为 8–63 字节，也可以使用 64 个十六进制字符的 WPA2 PSK。

```text
help
objects-lan 4b7572614c6162 6578616d706c65313233
stop
serve /samples/Room tone.bin
stop
serve-lan 4b7572614c6162 6578616d706c65313233 /samples/Room tone.bin
stop
objects
```

一次发布一种服务。切换前等 `stop` 返回成功。输入无效、关联失败或 DHCP 超时时，串口返回正 errno。纠正网络参数后可重新启动或改用 AP。已发布的 STA 节点收到断链事件时结束服务、关闭文件和未提交事务，并报告断线；再次启动对象服务沿用已保存的对象密钥。另一个服务仍在运行时，新启动命令返回 `EBUSY`。使用 STA 发布单个文件和对象的持续时间由用户通过 `stop` 控制，`lanbench` 测试源另有 180 秒空闲回收。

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
| `tx_Bps`, `rx_Bps`, `sd_Bps`, `sd_write_Bps` | 以相邻采样的实际间隔计算的字节/秒。数值以 KiB/s 显示。上图 RX 与 TX 共用 0–512 KiB/s 线性轴，下图 READ 与 WRITE 共用 0–2 MiB/s 线性轴；超出纵轴上限时曲线贴顶，数字仍显示实际速率。 |
| `mode`, `view`, `mounted`, `online`, `touches` | 采集模式、显示视图、SD 挂载状态、发布状态、本统计周期已处理的触摸操作。 |
| `frames`, `missed`, `frame_p99_le_ms`, `gap_max_us`, `render_max_us` | 显示任务已处理的帧、跳过的时隙、帧间隔 p99 的毫秒上界、最长间隔及最长帧执行耗时。这些是 MCU 侧时序。 |
| `min_heap`, `service_core`, `display_core` | 本周期采样到的最低内部可用堆字节数、服务任务所在核、显示任务绑定核。关闭采集时仅取周期起点的堆值。 |

服务任务独占文件和 UDP socket，每约 250 ms 发布一份值拷贝。显示核通过深度为 1 的队列取得最新快照，绘图和触摸都在该核执行。串口直接向服务任务请求统计。软件不需要从屏幕回读像素，也无需在文件 I/O 热路径中等待渲染。屏幕缓动后的曲线只供观察，程序取数请使用快照原值。

## 从桌面验证

```sh
kura-fetch 192.168.4.1:9042 ./download.bin
```

地址以节点实际输出为准。有源文件的 SHA-256 时，使用 `kura-fetch --sha256 HEX HOST:PORT NEW_FILE`。设备一次只发布一个资源。适合可信设备间的本地连接，UDP 协议本身以发布代号区分会话。

### 同一次开机验收 AP 与 STA

在桌面仓库运行 `cargo build --release -p kura-client`，安装 Python 的 `pyserial`，然后打开终端。CYD 应运行 `cyd_monitor` 固件、插好可写卡且服务空闲。

```sh
python3 bench/wifi_modes.py /dev/cu.usbserial-XXXX mode-switch.csv
```

默认按 STA → AP → STA 顺序测试。`--modes sta` 可只测现有局域网，`--modes ap sta ap` 可从热点开始。串口全程保持打开。脚本在每种模式下使用 `kura-object` 上传和下载 8193 字节（`--bytes` 可调），核对 SHA-256，再通过 `kura-fetch` 下载所有权标记 `/KURA/objects/OWNER.KUR` 并验证其内容。每轮复用本次测试新建的随机 `wifi-…` 对象，检查上一轮的对象代号；该测试对象会保留在卡上。完成每轮后检查节点已经下线且监控周期和启动计时连续。CSV 仅记录成功的传输、模式、测试键、字节数、校验值和客户端耗时，退出状态反映总体是否通过。

STA 的 SSID 和口令在终端输入。脚本检查 KUD1 和 KOW1 共用保存的热点口令，且切换服务、AP 和 STA 后对象密钥保持一致。它提示测试人员连接 `Kura-CYD`、传输结束后恢复原网络，一轮 AP 验收包含两次连接。测试台可以用 `--host-hook /absolute/path/to/program` 指定自有网络控制程序。脚本以 `join` 或 `restore` 作为其唯一参数，通过标准输入传 JSON。`join` 收到 `ssid` 和 `password`，应在主机获得可达板子的路由后返回；`restore` 收到 `{}`，应恢复测试前的连接。脚本会在传输失败时同样请求恢复，未指定 hook 时所有网络切换均由操作人员完成。
