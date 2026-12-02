# CYDnote 源码审计

基准版本为 `9ddbfd3536256ecbd601e39d84e13d57c94369f8`。下面区分能从调用路径确认的行为和需要实机归因的耗时。上游没有给出这些路径的延迟分布。[审计版本](https://github.com/shiftz300/CYDnote/tree/9ddbfd3536256ecbd601e39d84e13d57c94369f8)

| 部件 | 代码和历史依据 | 对 Kura 的影响 |
|---|---|---|
| SPI 分配 | 卡通过全局 `SPI` 和 `SdSpiConfig(5, DEDICATED_SPI, …)` 启动。声明的 SD_SCK/MISO/MOSI（14/12/13）没有进入该调用，全工程也没有用三者初始化 SD。TFT 的配置启用 `USE_HSPI_PORT`，触摸又在另一组引脚上显式初始化 HSPI。关于触摸“独占 host”的注释与实际配置冲突。 | 标准卡槽依板级资料使用 SPI3，SCK 18、MISO 19、MOSI 23、CS 5。屏幕 14/12/13 和触摸 25/39/32 是另外两组信号。当前固件只初始化卡槽。源代码能确认两个组件选择同一 host，实际重配和争用时序仍需带 UI 的测量。 |
| SD 与内部 Flash | `SdFs` 能识别 FAT 和 exFAT。配置请求 25 MHz，降速重试默认关闭。内部 `L:` 使用 LittleFS，“spiffs”是分区标签，挂载失败调用 `LittleFS.begin(true)`。 | 不在 Kura 中自动格式化或挂载旧内部卷。IDF v6.1.1 默认 FatFs 关闭 exFAT；仍可单独初始化卡并读取裸扇区。对生产支持的介质格式须按实际卡对照。 |
| 文件 I/O | `readFile` 先 reserve 文件长度，用 1 KiB 缓冲追加 String；分页路径逐页 open/seek/close，内部 512 B 循环。两者遇到负 read 也会退出循环并返回成功。写文件先截断，检查写入长度，未传播 close 结果。 | 长期持有文件句柄、调用者缓冲和显式偏移消除重新查目录和中间文本复制。精确读区分 EOF、范围错误和介质失败，写入与同步分别报告结果。 |
| 空间查询与目录 | FAT32 使用率通过 `freeClusterCount()` 获取，UI 已有 12 秒节流及忙时跳过。目录扫描把名称和属性放入 vector 后排序。 | 无有效缓存时，分配表遍历和大目录仍可能阻塞。保留原来的节流思路，容量统计不进入 Kura 的数据读取路径。 |
| 无线共享 | SoftAP、DNS 和同步 WebServer 由应用更新回调驱动。SD 下载每次读 1024 B。上传根据空闲堆以 256/128 B 切片，通常再合并到 2048 B 缓冲；SD 累积 8192 B 发起 sync。中途和最终 sync 的返回值被忽略。上传以目标名截断，取消会删除目标。 | 小切片并不等于每片都有一次卡写入。基准用 2 KiB 请求分别测 8 KiB 一次屏障和文件结束一次屏障。网络读服务只访问一个固定资源。远程覆盖写入尚需独立事务和提交语义。 |
| 内存 | 240×320、16 bpp、draw divisor 2 时每个绘图缓冲 76,800 B。启动先加载字体，再探测 PSRAM，失败回退内部堆和单缓冲。文件复制对象另含 24 KiB 缓冲。编译参数声明 PSRAM 并不能证明板上有 PSRAM。 | 基准用一块 16 KiB DMA 缓冲，另有 16 KiB 延迟采样表；它们是测试开销。核心本身不分配堆。 |
| 调度 | LVGL 与 app update 在 Arduino loop 内。文件管理器有固定在 core 1、优先级 1、栈 10240 B 的后台任务；D: 目录扫描同步运行，单文件复制在 UI 定时器中，最多每次 12×24 KiB，源注释明确提及 SPI task ownership assert。目录复制另有 1 KiB 路径。 | 单个卷由一个任务控制生命周期，同一资源句柄一次一个调用者。网络服务工作任务取得已打开文件的独占使用权。音频回调只能消费已到齐的缓冲，仍需 FM-1 测截止时间。 |

历史记录解释了几项容易被误读的选择。分段阅读用于大文本导航，随后修复了 UTF-8 边界。2026-03 的改动继续优化 FAT32 浏览。显示 DMA 因屏幕损坏回退到同步 pushColors，证据限定于显示路径。AP 分享本来面向浏览器文件管理。以上都不能直接确定 SD 驱动的性能排名。[分段阅读](https://github.com/shiftz300/CYDnote/commit/08e02a1) · [UTF-8 修正](https://github.com/shiftz300/CYDnote/commit/f12dac5) · [显示 DMA 回退](https://github.com/shiftz300/CYDnote/commit/8dc4ddf) · [AP 分享](https://github.com/shiftz300/CYDnote/commit/5e1cac7) · [FAT32 浏览](https://github.com/shiftz300/CYDnote/commit/9ddbfd3)

源码入口：[板配置](https://github.com/shiftz300/CYDnote/blob/9ddbfd3/src/config.h) · [TFT 配置](https://github.com/shiftz300/CYDnote/blob/9ddbfd3/src/Setup_ESP32_2432S028R_ILI9341.h) · [启动及 LVGL 适配](https://github.com/shiftz300/CYDnote/blob/9ddbfd3/src/main.cpp) · [存储](https://github.com/shiftz300/CYDnote/blob/9ddbfd3/src/utils/storage.h) · [浏览与调度](https://github.com/shiftz300/CYDnote/blob/9ddbfd3/src/ui/files.h) · [无线传输](https://github.com/shiftz300/CYDnote/blob/9ddbfd3/src/utils/share.h) · [板级接线](https://github.com/witnessmenow/ESP32-Cheap-Yellow-Display/blob/main/PINS.md)
