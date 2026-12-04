# KOW1 双向对象接口

KOW1 通过 UDP 读写托管对象。KUD1 继续提供单文件范围读。对象键为 1–32 字节小写 ASCII 字母、数字、下划线或连字符，每个对象最多 16 MiB，单报文数据上限 1024 字节。一个节点同时接受一个写事务。

客户端在 STA 和热点模式下使用同一套报文。CYD 可从触屏的 **Network** 页或 USB 启动服务。STA 使用路由器分配的地址，热点使用板子显示的地址。两种模式均以屏幕或 USB 报告的 UDP 端点为准。每次启动对象服务都会生成新的 32 字节 HMAC 密钥，可在 **Connection → Show credentials** 或 USB 的 `OBJECT_READY` 中取得。热点的 WPA2 口令在同一次开机内复用。HMAC 认证报文，传输保密依赖受信网络。[配网与切换操作](node-api.md)

报文从固定 48 字节头开始，随后依次为 key、payload、16 字节标签。所有整数大端。HMAC-SHA256 使用该会话密钥，标签是头、key 和 payload 的 HMAC 的前 16 字节。请求与应答共享布局，应答 op 为请求 op 加 128。拒绝认证失败报文时静默丢弃。客户端验证应答标签、op、请求 ID、事务 ID、key 与来源，重试原请求。请求 ID 为非零 u64。

| 偏移 | 内容 |
|---:|---|
| 0 | ASCII KOW1 |
| 4–7 | op、status、key 长度、保留零，各 u8 |
| 8 | request ID，u64 |
| 16 | tx，u64。写事务为客户端生成的随机非零值。 |
| 24 | generation，u64。新键初始期望代为 0。 |
| 32 | arg，u64。长度或偏移，按操作定义。 |
| 40 | crc，u32，IEEE CRC32。空对象 CRC 为 0。 |
| 44 | payload 长度，u16 |
| 46 | 保留零，u16 |

请求 status 必须为零，未使用的请求字段均置零。回复总是回显 key、request ID、tx。状态 0 成功，1 参数无效，2 不存在，3 忙，4 版本或事务失效，5 非连续分块请重试，6 完整性校验失败，7 I/O 失败，8 超出容量，9 空间不足。错误应答不带 payload。

| op | 请求 | 成功应答 |
|---|---|---|
| 1 STAT | key | 当前 generation、arg=对象长度、crc |
| 2 READ | key、generation、arg=偏移；crc 字段存请求读取长度 1–1024 | 同 generation、arg=偏移，payload 为指定长度的内容 |
| 3 BEGIN | key、tx、generation=期望旧代、arg=总长度、crc=预期整对象 CRC | 可发送分块 |
| 4 WRITE | key、tx、arg=偏移、payload 为 1–1024 B | arg 为本次请求末尾偏移 |
| 5 COMMIT | key、tx | 新 generation、arg=长度、crc |
| 6 ABORT | key、tx | 写入会话释放 |

客户端先 STAT，创建用旧代 0，替换用 STAT 返回的代。生成一次事务 ID，按偏移写入。收到全部数据后显式 COMMIT，节点核对整对象并同步后才确认。客户端可用 STAT + READ 整体验证。READ 携带代号防止跨版本拼接，持有旧代的其他写客户端无法覆盖新版本。请求和确认丢失可重试，设备重启或服务重开后，沿用已保存的对象密钥并重新查询对象状态。模块目录可作为应用定义的索引对象保存。

事务在 60 秒没有活动后释放。客户端应为需要读取介质验证版本的操作预留时间，尤其是提交及冷启动首次查找。该服务对可见版本执行比较后提交。双槽共用同一个 FAT32/exFAT 卷，目录与卷本身损坏时仍需从备份恢复。没有有效所有权标记的文件不会被覆盖。节点不会自动接管已有的同名用户目录。
## SD 卡目录

USB 串口命令 `objects-info` 返回正在运行的对象服务的 `OBJECT_READY` 记录。热点模式会一并返回 Kura-CYD 本次热点口令，局域网模式返回 `FM1_SSID_HEX`（网络名称的原始字节）。查询沿用现有会话，不会切换网络或重发密钥。页面可据此生成 FM-1 配置；重新启动对象服务后需要重新配对。

FM‑1 继续通过 UDP 9042 收发 KOW1 包。支持 HTTP 的 CYD 节点在同一 IP 的 TCP 9042 上提供 `POST /kow1`。请求与成功应答的正文各是一份完整的 KOW1 包（`application/octet-stream`）。两种传输共用会话密钥、对象、版本和写事务。认证失败返回 HTTP 403，对象错误由已认证回复的 KOW1 状态表示。HTTP 监听启动失败时 UDP 仍然可用。

网页通过 `OPTIONS` 预检后可在局域网内直接访问节点。浏览器可能要求授予本地网络访问权限。KOW1 为消息提供认证，HTTP 上传输的文件内容为明文。

`/KURA/objects` 保存普通 KOW1 对象。FM‑1 的 `fm1i-<id>`、`fm1c-<id>`、`fm1p-<id>` 分别是镜像、封面和配置，对应 `/KURA/firmware/<id>/` 下的 `image`、`cover` 和 `profile` 两个事务槽位（`.a`、`.b`）。槽位包含 Kura 的代号、校验和与内容，经 `kura-object get` 导出得到原始文件。

无线安装可将配套 XIP 区存入 `fm1x-<id>`，对应同目录中的 `xip.a` 或 `xip.b`。取出原始 XIP 区可使用 `kura-object get`。将文件保存到 SD 卡和将 XIP 区写入 FM‑1 闪存是两个独立步骤。
