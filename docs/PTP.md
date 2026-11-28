# PTP（linuxptp）接收端支持（v0.1.36+）

本文说明 khaen 接收端如何读取本机 PTP 状态，以及如何在 N150 上把 linuxptp 作为从钟挂起来。
**本版是标准 PTP slave**：linuxptp 接管 `CLOCK_REALTIME`（`clock_servo pi`），
daemon 的 `/api/status.ptp` 如实上报锁状态与 offset；音频路径（rt-host / ASRC / ALSA）
**不消费 PTP**，行为与之前一致。

## 为什么这样做

- AES67 的标准前提是媒体时钟由 PTP 锁定；khaen 之前没有 PTP，靠输入 ASRC 吸收收发时钟差。
- 先把 PTP **从钟**挂起来并让锁状态可见，是以后任何“PTP 时间轴 / 多接收端确定延迟”方案的前提；
  但 PTP 只对齐“发送端媒体时钟 ↔ 接收端主机时钟”，**不改变声卡 DAC 自己的时钟**，所以 ASRC 仍然保留。
- 不在 khaen 里自己实现 PTP 协议栈：用 linuxptp（ptp4l/pmc）做 servo/BMCA/时戳，khaen 只读状态。

## 状态形状

`GET /api/status`（daemon）新增加法字段：

```json
"ptp": {
  "schema": "khaen-ptp/v1",
  "available": true,
  "source": "linuxptp-pmc",
  "locked": true,
  "mode": "software",
  "interface": "enp2s0",
  "gm_present": true,
  "gm_identity": "ae6f0d.fffe.8e86fc",
  "domain": 0,
  "clock_class": 248,
  "offset_ns": 14546.0,
  "mean_path_delay_ns": 36268.0,
  "steps_removed": 1,
  "time_source": "0xa0",
  "current_utc_offset": 37,
  "age_ms": 1200
}
```

- `available:false` 时所有数值为 `null`，`reasons.ptp` 给稳定原因（pmc 未安装 / ptp4l 未运行 /
  没有 GM / 只在 Linux 可用），**不编造**。
- 后台探针每 2 s 刷新（`pmc -u -b 0` 只读查询），`/api/status` 只读缓存，不阻塞 HTTP。
- `locked` = `gm_present` 为 true 且读到了 `offsetFromMaster`。
- `mode`/`interface` 从 `/proc/<pid>/cmdline`（`-S`/`-H`/`-i`）或 `-f` 配置的
  `time_stamping` 推断；拿不到就是 `null`，不影响锁状态。

## N150 部署（软件时间戳，标准 slave）

N150 的 `enp2s0` 是 Realtek r8169，**没有 PHC**（`/dev/ptp*` 不存在），只能软件时间戳。
标准 slave 由 PTP 接管 `CLOCK_REALTIME`，所以必须先停用 NTP：

```bash
sudo install -m 0644 /opt/khaen/current/deploy/linuxptp/ptp4l-slave.conf /etc/khaen/ptp4l-slave.conf
sudo install -m 0644 /opt/khaen/current/deploy/khaen-ptp-slave@.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl disable --now systemd-timesyncd      # 二者不能同时驯服同一个时钟
sudo systemctl enable --now khaen-ptp-slave@enp2s0.service
```

首次锁定 offset 较大时 linuxptp 会 step 系统时钟（实测约 60 ms），之后只 slew。

验证：

```bash
pmc -u -b 0 'GET TIME_STATUS_NP' 'GET PARENT_DATA_SET' 'GET CURRENT_DATA_SET'
# /api/status 需要登录会话；登录后：
curl -s -b session=... http://127.0.0.1:80/api/status | jq .ptp
```

## NTP 归属（2026-11-28 裁定：标准 slave）

PTP 接管 `CLOCK_REALTIME`，`systemd-timesyncd` 停用/禁用；unit 里加了
`Conflicts=systemd-timesyncd.service` 防止两者同时驯服时钟。wall clock 从此跟泰山派板端
GM（free-running）走，**不再跟互联网 UTC**——这是明确接受的代价，换来的是标准从钟语义。

只做诊断、不写系统时钟时：把 `clock_servo` 改成 `nullf`，并让 `systemd-timesyncd` 保持运行；
不要一边 `pi` 一边开 NTP。回退：

```bash
sudo systemctl disable --now khaen-ptp-slave@enp2s0.service
sudo systemctl enable --now systemd-timesyncd
```

## 边界与未实现

- **不消费 PTP 做播放**：rt-host 仍按 ALSA 设备节奏拉块，ASRC 仍在输入侧吸收 DAC 时钟差。
- **不做多接收端延迟确定性**：那需要“按 PTP 时间轴排播放 + 输出侧 SRC（或 PTP 从钟 DAC）”，
  是后续独立决策；本版只提供锁状态/offset 这个前提。
- **硬件时间戳模式**：本机无 PHC，NOT_RUN；同一接口留给未来的 i226/i210 等网卡。
- **绝对时间语义**：当前实验室 GM 是 class 248 / free-running，`currentUtcOffsetValid=0`，
  只适合作频率参考，不要拿它的绝对时间做多设备排播。
- 真实 N150 长稳（小时级锁保持、与发送端并发对齐）属于部署验证项，见交接报告。
