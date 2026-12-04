# CYD 固件与安装

适用目标为经典 ESP32 的 ESP32-2432S028R、ILI9341 屏、XPT2046 触摸和 SPI3 microSD。两个二进制均为应用镜像。

| 镜像 | 上电行为 |
|---|---|
| `kura-cyd-node.bin` | 启动 FAT32/exFAT 存储节点与状态屏。USB 串口输入 `serve /文件名` 即可发布文件，经 UDP 只读访问。屏幕提供流量、节点详情与只读文件树。`objects` 启动独立的已认证对象读写服务，配合桌面 `kura-object`。 |
| `kura-cyd-probe.bin` | Rust 裸机探针，只读原始扇区，在串口输出耗时、分块和 CRC32。正常结束标志为 `sweep=ok`。 |

烧录前备份 Flash 并读取当前分区表。下面命令适用于已有兼容的启动加载器、应用分区位于 `0x10000` 且容量足够的设备。当前测试板的 factory 分区大小为 `0x300000`。空白 Flash 或 OTA 布局需要对应的启动和分区配置。用 Release 附带的 SHA256SUMS 校验下载文件后，只写应用分区。

```sh
esptool --chip esp32 --port PORT -b 460800 write-flash 0x10000 kura-cyd-node.bin
```

`PORT` 为本机对应的 USB 串口。打开 115200 波特率串口等待 `Kura ready.`。日常使用和统计字段见[节点管理 API](node-api.md)，原始存储性能见[后端实测](rust-backend.md)。

## 文件树与读写日志

在主屏点 **Files** 浏览当前 SD 卡。点子目录进入，**Up** 返回上一级，**Prev** 和 **Next** 每次切换六项，**Back** 返回原来的视图。普通文件只显示名字，点击文件不会打开内容。浏览器以只读方式枚举目录，发布和对象写入继续走现有接口。

主屏底部显示最近三条文件或对象读写记录，例如 `[+00:01:23] read sloop3-344`。时间从本次开机起算。同一个目标的连续分块读取合在一行，提交成功后才显示对象的 `write` 记录。

## 在 CYD 屏幕上联网

流量页上图的网络收发共用 0–512 KiB/s 纵轴，下图的 SD 读写共用 0–2 MiB/s 纵轴。轻触右下角 **Network** 进入无线管理。

| 使用场景 | 触摸操作 |
|---|---|
| 已有 2.4 GHz 网络 | 选择 **Join Wi-Fi**，点选网络名称，或点 **Enter SSID** 输入。用键盘输入密码，点 **Connect** 并等待连接。**Show** 可临时查看输入。 |
| CYD 自建热点 | 选择 **Start hotspot**。启动后在 **Connection** 页点 **Show credentials** 查看保存的 WPA2 口令，电脑或 FM-1 加入 `Kura-CYD`。 |

**Connection** 显示 UDP 地址和端口；点击 **Show credentials** 可查看对象会话密钥。**Hide credentials** 隐藏密钥，**Back** 回到原来的页面。**Stop service** 需要再点 **Stop** 才会中断连接。通过屏幕启动的是对象服务，普通文件发布可通过 USB 选择。

![CYD 无线管理](images/cyd-network.png)
![CYD 触摸键盘](images/cyd-keyboard.png)

### 保存 Wi-Fi 和输入网络名

屏幕键盘覆盖英文字母、数字、标点和空格。用 **Shift** 切换大小写，用 **123** 和 **More** 切换数字与符号。密码默认遮挡。在扫描列表选中网络时，设备直接使用扫描到的 SSID 字节。内置字库把无法显示的字符画成问号，并显示列表行号。隐藏的中文 SSID，或需要输入法的密码，可以在电脑终端输入或粘贴，再由 USB 工具提交。

密码页默认开启 **Remember**。成功接入并启动对象服务后，节点把一个 STA 网络保存在内部 Flash 的 LittleFS。以后开机可点 **Network → Saved Wi-Fi → Reconnect**。可关闭 **Remember** 做一次性连接，也可用 **Saved Wi-Fi → Forget** 删除保存的 STA 网络。

CYD 首次启用热点或对象服务时在 LittleFS 保存热点口令和对象密钥。重新启动对应服务和设备后仍会使用这组凭据。FM‑1 对固定地址的 `Kura-CYD` 配对一次即可复用。启用 Flash 加密可以保护设备内部保存的凭据。

通过 USB 串口发送 `hotspot-boot on`，以后开机会在 SD 卡挂载后自动开启 `Kura-CYD` 和对象服务。发送 `hotspot-boot off` 恢复下次开机等待手动选择。两条命令只保存启动偏好，当下可用 **Start hotspot** 或 **Stop service** 切换连接。

## 从 USB 选择无线连接方式

STA 对象服务可加 `--remember` 保存设置，或加 `--saved` 用之前保存的网络连接，直接跳过 SSID 和密码输入。

在电脑上安装 Python 3 与 pyserial（`python3 -m pip install pyserial`）。关闭占用板卡的串口监视器，在解压后的目录里运行下面一条命令。源码 checkout 将 `kura_wifi.py` 替换为 `tools/kura_wifi.py`。Linux、macOS 的端口示例为 `/dev/ttyUSB0`、`/dev/cu.usbserial-1340`，Windows 示例为 `COM3`，Windows 的 Python 命令也可写作 `py -3`。

| 无线模式 | 命令 | 如何连接 |
|---|---|---|
| STA | `python3 kura_wifi.py PORT --mode sta` | 按提示输入 2.4 GHz Wi-Fi 的 SSID 和口令，板子从路由器获取地址。电脑可保持现有联网方式，网络须允许它访问板卡。 |
| AP | `python3 kura_wifi.py PORT --mode ap` | 板子创建 `Kura-CYD` 热点。电脑用 USB 输出的 WPA2 口令加入，板子重启后继续使用同一口令。 |

默认启动 KOW1 对象服务。工具通过串口配置板子并取得对象密钥。复制 64 个十六进制字符，在下载桌面包的电脑上用对应命令隐藏输入。

```sh
# Bash / zsh，执行后粘贴密钥并按回车
read -rs KURA_OBJECT_KEY && export KURA_OBJECT_KEY
```

```powershell
$env:KURA_OBJECT_KEY = [System.Net.NetworkCredential]::new('', (Read-Host 'Session key' -AsSecureString)).Password
```

将 `HOST:PORT` 替换为工具返回的 IP 和端口，上传用 `kura-object HOST:PORT put preset-a ./preset.bin`，下载到新文件用 `kura-object HOST:PORT get preset-a ./copy.bin`。结束服务时通过 USB 串口发送 `stop`，Bash / zsh 执行 `unset KURA_OBJECT_KEY` 或 PowerShell 执行 `Remove-Item Env:KURA_OBJECT_KEY` 清除本次密钥。

如果要发布已有文件，在任一配网命令后加 `--file /music/sample.wav`。已有服务运行时，追加 `--stop-first` 来结束它并切换。再用 `kura-fetch HOST:PORT ./sample.wav` 从板上下载。通过 USB 提示输入凭据，命令历史只记录上述命令。[对象接口](object-protocol.md) · [节点管理 API](node-api.md)
