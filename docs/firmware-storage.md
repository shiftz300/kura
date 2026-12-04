# 固件虚拟外存

固件把工程、音色或资源存为 CYD 上的 Kura 对象。读取以字节为单位，打开时取得长度和版本，之后每次范围读都绑定该版本。保存以对象为单位原子替换，节点确认提交后才算保存成功。固件可以使用不同的对象名分别管理工程、音色和样本。

## FM‑1 接入

把 `core/object_client.c` 和 `ports/fm1/object_io.c` 链接到需要外存的固件。编译时添加 Kura 的 `include`、`ports/fm1` 和 fm1-dock 的 `modules/kura` 头文件路径。板级网络使用 fm1-dock 的 `net.c`、Wi‑Fi、认证实现及其板级依赖。固件拥有 Wi‑Fi DMA 区、连接设置和会话密钥，启动管理器可以独立编译。

连接成功后调用 `kura_fm1_object_open(&storage, session_key)`。在主循环依次调用 `kn_poll()` 和 `kura_object_poll(&storage, now_ms)`。在现有 `kura_packet` 回调中转发 KOW1 数据报给 `kura_object_receive(&storage, packet, length)`。这个回调在网络层核对源 IP 和端口之后调用。若固件同时使用 KUD1，按报文头分发。

```c
static kura_object_client storage;

// 已连接到 Kura 后启动查询
kura_object_stat(&storage, "sloop-project");

// 之后由主循环驱动。查询成功后保存这一份元数据。
kura_object_info opened = storage.info;
kura_object_read(&storage, "sloop-project", opened, offset, buffer, bytes);

// 显式保存。首次创建时传 0；替换用查询得到的 generation。
kura_object_replace(&storage, "sloop-project", opened.generation, project, project_bytes);
```

每次只启动一个操作，等待 `storage.result` 离开 `KURA_OBJECT_PENDING` 后才能发起下一次。查询一个尚未创建的对象会返回 `KURA_OBJECT_MISSING`。范围读使用固件提供的缓冲，允许六个 1 KiB 请求同时在途。FM‑1 每轮主循环最多提交一个发送请求，以限制等待无线 DMA 的时间。音频代码可在主循环预读，按已确认长度消费。写入缓冲在提交完成前保持有效和只读。写入进度表示节点已接收的字节，提交成功后再更新界面的保存状态。

收到 `KURA_OBJECT_UNCERTAIN` 时重新查询元数据，必要时逐字节验证，再决定是否重试。节点重开对象服务后，沿用已保存的对象密钥并查询实际地址。原始 NOR 地址、擦除扇区、厂商启动信息和实时取指继续由本机固件管理。SLOOP 可以在工程序列化和加载入口调用本接口。
