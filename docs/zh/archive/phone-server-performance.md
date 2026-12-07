# pi-phone 服务器性能

`pir-phone-server` 是一个元数据/中继服务。它不持久化也不缓存
transcript、快照、工具输出或图片。唯一的内存状态缓存是
每个活动 session 最新的小型 `server/status` 元数据帧。

## 环境

- WSL2 Debian、Linux x86_64、Rust 1.99.1
- `--release` 构建
- 服务器和负载 harness 位于同一进程；回环 TCP，无 TLS/代理
- 扇出测试使用 10,000 个 session / 100 个手机客户端 / 500 个活动事件
- 目录/内存测试使用 1,000,000 个 session
- RSS 来自 `/proc/self/status`（`VmRSS`/`VmHWM`）；由于 harness 共享
  该进程，数值包含负载生成器，属上界

运行：

```bash
bash scripts/phone_server_load.sh \
  --sessions 10000 --clients 100 --events 500 --iterations 20

bash scripts/phone_server_load.sh \
  --sessions 1000000 --clients 10 --events 50 --iterations 20
```

## 10,000 个 session / 100 个客户端

| 指标 | 结果 |
|---|---:|
| 目录 p50 / p95 / p99 | **0.40 / 0.64 / 0.85 ms** |
| 扇出，100 个客户端 × 500 个事件 | **56.2 ms 内 50,000 条消息** |
| 扇出吞吐 | **~889k 消息/s** |
| 重连 + agent 重新同步 p50 / p95 / p99 | **2.52 / 3.28 / 3.28 ms** |
| RSS 启动 / 播种后 / 扇出 | **3.3 / 27.7 / 53.3 MiB** |
| 峰值 RSS | **53.3 MiB** |
| 状态缓存 / transcript 缓存 | **0 B / 0 B** |
| 完整运行进程 CPU | **0.41 s** |

## 1,000,000 个 session

| 指标 | 结果 |
|---|---:|
| 目录 p50 / p95 / p99 | **0.42 / 0.45 / 0.47 ms** |
| RSS 启动 / 播种后 / 扇出 | **3.3 / 608.8 / 617.1 MiB** |
| 峰值 RSS | **617.1 MiB** |
| 播种 + 测试的进程 CPU | **11.2 s** |
| 每 session RSS（播种后） | **~0.61 MiB / 1k 个 session** |

1M 运行保持在 1 GiB 以下。它以 10k 行的块播种元数据；不涉及
transcript。1M 活动 session 的工作负载是另一个问题：
此结果覆盖 1M 行元数据目录加上一个活动中继子集。

旧版场景 harness（`scripts/phone_server_bench.sh --iterations 5`）：

| 场景 | p50 | p95 |
|---|---:|---:|
| 10k 个 session，首个 50 行目录页 | 0.04 ms | 2.61 ms |
| 50 个手机 × 100 个活动事件 | 47.6 ms | 48.0 ms |
| 400 KiB 快照投递 | 1.52 ms | 2.15 ms |
| 客户端重连 + agent 重新同步 | 3.45 ms | 4.05 ms |

## 优化了什么

- 紧凑的 `bincode` 元数据行让 1M 个 session 的 RSS 保持约 0.6 GiB，而非
  JSON 行基线接近 1 GiB。
- 广播序列化一行 `Arc<str>` 并按订阅者克隆 `Arc`；
  不做按接收者的 `String` 拷贝。
- 只缓存最新的状态元数据行。快照/transcript 帧
  被转发后丢弃，随后重连的客户端会触发 agent
  `resync`。
- 状态帧会与实时描述符做 diff。未变化的帧不会
  写 redb，也不会扇出目录。
- 未过滤的目录以反向遍历 redb 的 updated-at B 树，并带
  活动行偏移，因此软删除的行不会造成分页空洞。
- `/api/health` 只返回常量大小的存活性和 PWA 兼容性字段；详细中继计数器需要认证。
- 静态资源使用 `Bytes::from_static`；HTTP 响应启用 gzip。
- `/api/metrics` 只向已认证用户暴露 RSS/VmHWM、中继计数器、缓存字节和 registry
  计数。

## 解读

有用的回归信号是目录 p95/p99、扇出吞吐、
重连 p95、播种后的 RSS，以及扇出期间的 RSS 增量。1M 目录
结果仅涉及元数据；活动 session 及其订阅映射有
独立的内存成本。扇出数字是进程内回环数字，并非
蜂窝网络估计。
