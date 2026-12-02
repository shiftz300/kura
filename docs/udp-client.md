# 下载节点已发布的文件

`kura-fetch` 是 macOS、Linux 和 Windows 共用的 Rust 客户端。节点每次发布一个只读资源。通过 USB 在 CYD 上输入 `serve /path` 后，使用串口返回的网络信息连接节点，把地址、端口和新的目标文件名交给客户端。在同网段的 STA 测试中使用节点取得的 LAN 地址。

```sh
cargo build --locked --release -p kura-client
target/release/kura-fetch 192.168.4.1:9042 recording.wav
```

Windows 使用 `kura-fetch.exe`。要核对发布者提供的 SHA-256，在地址前加上 `--sha256` 和 64 个十六进制字符。成功后会输出字节数、从开始连接到本地发布的秒数、重试总数和 SHA-256。与已有 C 基准对照时需要留意，Rust 工具的计时包括握手、同步和本地回读。

## 文件与传输语义

- 每个会话使用已连接的 UDP socket，通过 KUD1 握手取得发布代和 64 位长度。客户端保持最多六个 1 KiB 请求在途，按偏移、请求号、发布代和长度接受回复。每个请求最多发送六次，重传时间随近期往返耗时调整。
- 客户端在目标目录创建临时文件，按偏移顺序写入并计算 SHA-256。收到完整文件后会执行文件同步，回读并校验相同摘要，再以拒绝覆盖的方式发布。超时、节点错误、摘要不符或目标被其他进程抢先创建都以非零状态退出。
- KUD1 的 INFO 报文只提供发布代、对象长度和块大小。独立的内容验证需要从可信渠道取得预期 SHA-256。本地回读能验证文件与收到的内容一致。
- `kura_client::download(peer, destination, expected_sha256)` 为桌面应用提供相同语义的阻塞 API。调用方可以把它放入自己的 I/O 任务。

## 鉴权对象的双向访问

节点经 USB 启动对象服务后，用它给出的地址和 32 字节会话密钥连接。将密钥的 64 个十六进制字符放进当前进程环境的 `KURA_OBJECT_KEY`。例如在 Bash 中用隐藏输入读取，口令本身不出现在命令行历史中。

```bash
read -rsp 'Object session key: ' KURA_OBJECT_KEY
echo
export KURA_OBJECT_KEY
kura-object 192.168.4.1:9042 stat preset_1
kura-object 192.168.4.1:9042 put preset_1 source.bin
kura-object 192.168.4.1:9042 get preset_1 downloaded.bin
unset KURA_OBJECT_KEY
```

Windows 使用 `kura-object.exe` 和同名进程环境变量。对象键支持 1–32 个小写 ASCII 字母、数字、下划线或连字符，单对象上限 16 MiB。STAT 对缺失键返回 `exists=false`。SDK 入口为 `kura_client::object::ObjectClient::{connect,stat,get,put}`。PUT 先计算源文件 CRC32 和 SHA-256，读取旧代，按旧代条件写入并提交，最后按新代从节点回读，与源 SHA-256 比对。GET 从同一代读取，检查节点报告的整对象 CRC32，同步并回读校验本机临时文件后发布到新路径。

KOW1 每个请求及应答都带截断 HMAC-SHA256。链路载荷为明文，应在受信网络中使用。读写分块为 1 KiB。单个写事务按顺序推进偏移，超时会重传同一请求。STAT、COMMIT、BEGIN 和每次 READ 各有 60 秒总等待预算，以涵盖慢卡对 16 MiB 对象的扫描。STAT/COMMIT 最多发四次。BEGIN/READ 先在 150 ms 后快速重发，整个操作最多发五次。这样提交后首次读回，以及多个客户端交替访问键时出现的冷读取，都能等待后端恢复读句柄。若提交结果无法确认，先查对象状态再决定重试。两种命令成功时会返回代号、长度、CRC32、SHA-256 及重试数。协议细节见 [KOW1](object-protocol.md)。
