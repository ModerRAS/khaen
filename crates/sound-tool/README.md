# khaen-sound —— 设备出声的唯一入口

> 定位：**研发阶段的测量工具**，不属于生产链路，不随设备发布。
> 算法在 lib 目标里（`gate` / `wav`），以后 rt-host 或校准流程可以直接引用，
> 不必把命令行外壳一起拖进去。

## 存在理由

2026-12-09 13:32，一次本想"不出声"的自检把 39 s 文件（其中扫频 21 s）推给了功放。
根因不是判断失误，而是**守卫放在脚本里**：

- 设备上跑的是旧版 `plant_cap.py`，没有 `if __name__ == '__main__'` 守卫，
  模块级直接 `sys.exit(main())`；
- 调用方用字符串替换把 `if __name__ ==` 改成 `if False and ...` 来"禁用入口"，
  替换没命中，等于原样执行。

脚本层的守卫依赖调用方自觉，靠不住。把判定做进二进制以后，这个失败模式就不存在了：
替换不了、绕不过、没有 `--force`。

审计还查出了更大的问题：设备上 2026-11-21 起累计有 343 个窗口外/周末的发声记录，
其中 **12-05（周六）08:33–14:33 断了又响 108 次、累计 4 分 36 秒**，
12-06（周日）另有 6 段。这两天紧挨着，正是邻居投诉的时段。

## 规则（编译进二进制，无法用环境变量放宽）

| 项目 | 规则 | 常量 |
| --- | --- | --- |
| 时段 | 工作日 09:00–11:00、15:00–17:00（UTC+8）；周末全天禁止 | `WINDOWS` |
| 连续发声 | 单次最长 10 s，按 **20 ms RMS 包络**判，不是按文件时长 | `MAX_CONTINUOUS_S` |
| 日配额 | 每天累计 600 s（10 分钟），防止再出现连做 6 小时的场面 | `DAILY_BUDGET_S` |
| 审计 | 每次尝试（允许或拒绝）都追加一行 JSONL | `$KHAEN_SOUND_AUDIT` |

### 为什么按 RMS 包络而不是文件时长

`play_plant3.wav` 时长 39 s，但它是 7 段 3 s 扫频、段间 2 s 静音——合规。
一个 15 s 不间断扫频才是违规。只看文件时长会把两者判成一样。

### 为什么按块 RMS 而不是瞬时采样

第一版用瞬时采样判门限，结果 39 s 文件被量成"最长连续 0.01 s"：扫频是正弦波，
每个过零点都会掉到门限以下，量到的是最低频率的半个周期（41 Hz ≈ 12 ms）。
那样的话 60 s 连续单音也会被判成 0.01 s，上限形同虚设。
改成 20 ms 块 RMS（50 Hz 正好一个周期，包络平稳）之后，
真实连续时长才测得准。这条由 `sine_is_not_chopped_into_half_periods` 测试守住。

## 用法

```
khaen-sound gate                             检查现在能不能出声（不出声，退出码 0/3）
khaen-sound inspect <WAV>                    看文件响多久、最长连续几秒（不播放）
khaen-sound status                           看今日已用配额
khaen-sound play <WAV> [--device DEV] [--dry-run] [--allow-loud]
khaen-sound measure --wav <WAV> --out <DIR> --tag <NAME> [--lead 2.5] [--tail 3.5] [--dry-run] [--allow-loud]
khaen-sound log [--since YYYY-MM-DD] [--last N]
```

退出码：`0` 成功/允许，`2` 用法错误，`3` 被策略闸门拒绝（时段/连续时长/日配额），
`6` 被**声压上限**拒绝（`measure` / `play` 预测峰值 > 80 dB SPL；见 `SPL_CEILING_DB`）。
4 是「未实现」、5 是 sound-lab 的预算/削顶违规，本工具都不用。
`--allow-loud` 是声压闸门唯一的显式越权开关，输出与审计都会写明「用户显式越权」。

`measure` 的录音后 QC（2026-12-18 修订）：实测峰值比 nominal 预测低超过 15 dB 时，不再直接判「没出声」，
而是再看整段峰值相对录音前导噪声峰值有没有高 ≥ 6 dB：
- 高 ≥ 6 dB：确认确实录到激励，只打 WARN「链路增益偏离标定（不是没出声）」并留 `ok=true`（2026-12-18 L/R 96 dB
  实测就是这种情况：固定 nominal 131.9 dB 链路口径比真实链路高 15–17 dB，旧判据把 95.9 dB SPL 的有效录音判成 `failed`）；
- 高 < 6 dB：仍判「没出声」失败（fail-closed；2026-12-12 只录到底噪那次仍会失败）。
JSON 新增 `mic_noise_peak_spl`、`signal_over_noise_peak_db`；`stimulus_snr_db` 仍是「nominal 预测 − 前导 RMS 底噪」的既有口径，
`mic_minus_pred_db` 仍报告相对 nominal 的偏差。

`inspect` 不播放、不录音，因此不受闸门限制，可随时用来做事前检查。

## 构建与部署

零依赖，交叉编译只需要 `rust-lld`，不需要 zig / cross / C 工具链：

```powershell
$env:RUSTFLAGS='-C linker=rust-lld'
$env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER='rust-lld'
cargo build -p khaen-sound --release --target x86_64-unknown-linux-musl
```

产物是静态链接 ELF（约 710 KB），直接 scp 到设备即可运行，不依赖目标机 glibc。

## 边界

- **不做**音频算法（FIR 设计、MIMO、模态均衡都在别的 crate）。
- **不做**设备发现与路由管理，只负责"能不能出声"和"出了多久"。
- 默认审计路径 `/var/lib/khaen-sound/audit.jsonl`，可用 `KHAEN_SOUND_AUDIT` 改写
  （改路径不影响闸门判定，只影响记录位置）。

## 已知缺口

- 设备上仍有 26 个旧 python/shell 播放脚本被改名 `*.DISABLED-20261209` 留着，
  没有删除；两个保留的（`plant_cap.py` / `play_rec_qc2.py`）各自带了一层 Python 闸门。
  长期应当把它们全部改为调用 `khaen-sound`，删掉重复实现。
- `measure` 的 QC 现有峰值/削顶、nominal 偏离与“是否真的有激励”判定（2026-12-18），还没有并进扫频完整性与起振位置检查
  （目前仍在 `play_rec_qc2.py` 里）。