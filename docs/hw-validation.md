# 真机验证记录（Hardware Validation）

> 本文件只收录**无法在构建机上闭环**的验收项：SPP 建链、掉电保持、配对/换模块、真实磁盘满、8 小时长跑。
> 每项给出前置条件、步骤、判据和记录栏；完成后把日期/UID/结论填进表格，并同步 `docs/open-issues.md` 对应条目。
> 协议依据：`docs/appendix-a-draft.md` v1.2；命令均为构建产物 `bt-debugd`（`cargo build --release -p bt-debugd`）。
> 未确认的固件行为一律以 `TODO(固件确认)` 标记，**不要用模拟结果代替真机结论**。

## 通用准备

| 项 | 要求 |
|---|---|
| 蓝牙模组 | HC-05（SPP），或 JDY-31 / HC-04；固件已烧录，UTX/RX 与 MCU 交叉连接 |
| 串口参数 | 115200 / 8 / 1 / None / 无流控（T2）；模组侧用 `AT+UART?` 核对 |
| 主机 | Windows 11；蓝牙已打开；设备出现在「设置 → 蓝牙和其他设备 → 更多蓝牙设置 → COM 端口」 |
| 后端 | `bt-debugd serve --com COMx --model HC-05 --business car`；启动日志给出 `http://127.0.0.1:<port>/?t=...` |
| 记录 | 每次测试记录：日期、后端版本（`/api/health`）、模组型号、COM 口、设备 UID（HELLO 24 位十六进制）、结论 |

---

## HV-05 SPP 建链与 30 分钟稳定性（OI-05 / V21 / AC-22）

**前置条件**

- HC-05 已配对；`AT+UART?` 返回 `115200,0,0`（若不符，执行 `AT+UART=115200,0,0` 后重新上电）。
- 关闭其他占用该 COM 口的程序（串口助手、厂商工具）。
- 设备处于可响应 HELLO 的状态（非故障锁定）。

**步骤**

1. `bt-debugd serve --com COM5 --model HC-05 --business car`，确认日志出现 `transport connected` 且界面显示「已连接」、设备状态由 HELLO 更新。
2. 在「诊断」页发一次 PING，记录往返时间；发一次 GET（任一只读参数）。
3. `soak` 是**进程内模拟固件**压测，不接 COM 口；真机 30 min 请保持界面在「电机 PID」页持续调参，并用脚本每 5 s 调用
   `bt-debugd read <参数>` / `bt-debugd write <参数> <值>`（后端 `read/write` 命令）或直接看 `/metrics`。
4. 每 30 s 记录一次 `/metrics` 的 `rss_bytes`、`frames_rx`、`frame_errors`、`crc_errors`，结束时与开始时对比。

**判据**

- 30 min 内 `linkDrops = 0`、`writes.failed = 0`、`reads.failed = 0`。
- CRC 错帧占比 < 0.1 %（`crc_errors / frames_rx`；HC-05 波特率不一致时此项会先恶化）。
- RSS 增长 ≤ min(基线的 10 %, 50 MB)。
- 期间任意一次断链：3 s 无数据 → 5006，随后 3 次 × 2 s 自动重连；重连后 HELLO 成功、参数版本一致。

**记录**

| 日期 | 模组 | COM | UID | 30 min 断连 | 写失败 | 读失败 | RSS 增长 | 结论 | 备注 |
|---|---|---|---|---|---|---|---|---|---|
|  |  |  |  |  |  |  |  |  |  |

---

## HV-06 标定参数掉电保持（OI-06 / AC-16 / AC-20）

**前置条件**

- 设备可执行零偏校准（0x30），`CALIB_DONE`（0x43）能够在 10 s 内返回。
- 参数表中至少一项 `persistence = "persistable"` 的标定参数（如 `GYRO_BIAS_*`，以实际参数表为准）。

**步骤**

1. 连接设备，记录目标标定参数的当前值（GET）。
2. 执行零偏校准：界面「校准」→ 确认；等待 `CALIB_DONE`，result 必须为 0。
3. 对每个标定参数执行 `SET` + `SAVE`（0x13）；确认界面显示「已持久化」，参数集版本号 +1。
4. 断开蓝牙 / 设备断电 ≥10 s 后重新上电。
5. 重新连接，重新 HELLO，GET 同一组参数，与步骤 3 后的值比对。
6. 再对一项 **RAM-only** 参数做 `SET`（不 SAVE），重复断电，确认其恢复默认值（证明只有 SAVE 的参数进 Flash）。

**判据**

- SAVE 过的参数断电后与写入值一致（float32 允许 1 LSB 误差）。
- RAM-only 参数断电后回到参数表默认值。
- 参数集版本号断电后保持 SAVE 后的值。
- 对 `persistence = "ram"` 的参数执行 SAVE → 设备返回 `3 不支持持久化`，界面不重试。

**记录**

| 日期 | UID | 参数 | 写入值 | 断电后回读 | RAM-only 回默认 | pset_ver 保持 | 结论 |
|---|---|---|---|---|---|---|---|
|  |  |  |  |  |  |  |  |

---

## HV-08 同名设备 / 更换蓝牙模块（OI-08 / AC-17）

**前置条件**

- 两台同型号设备（或同一台设备更换 SPP 模组，MAC 改变）。
- 设备 UID 可从 HELLO 读出，且两次不同。

**步骤**

1. 连接设备 A，HELLO 记录 UID，归档为「设备 A」。
2. 断开，连接设备 B（同名），HELLO 记录 UID；确认界面提示「同名不同 UID」，生成独立归档目录（后缀 `_UID`）。
3. 分别修改 A、B 的参数并保存，确认互不影响。
4. 更换设备 A 的蓝牙模组（MAC 变、UID 不变），重新配对连接；确认仍归入设备 A 的归档。
5. 若 UID 为全 `0x00` / 全 `0xFF`：确认界面提示「UID 无效」，允许调试但拒绝归档为新设备。

**判据**

- 设备键 = 名称 + UID；同名不同 UID 不覆盖。
- 换模块（仅 MAC 变）不产生新归档。
- 无效 UID 不写入设备列表。

**记录**

| 日期 | 设备 A UID | 设备 B UID | 同名提示 | 换模块后归档 | 无效 UID 处理 | 结论 |
|---|---|---|---|---|---|---|
|  |  |  |  |  |  |  |

---

## HV-09 配置目录满 / 参数集损坏（OI-09 / AC-08 相关）

自动化已覆盖：`store::disk_full_is_4001_and_keeps_both_slots`（ENOSPC 注入，4001，双槽不变）、
`config_seal::tampered_display_table_falls_back_to_generic_names`、pdef 未封存拒绝加载。
本节只验证**真实文件系统**下的界面提示。

**前置条件**

- 一块可写满的小容量卷（推荐 50 MB VHD）：
  `diskpart` → `create vdisk file=C:\tmp\small.vhd maximum=50 type=fixed` → `attach vdisk` → `create partition primary` → `format fs=ntfs quick` → `assign letter=V`。
- 配置目录放在该卷：`bt-debugd serve --sim --config-dir V:\btdv-config`。

**步骤**

1. 正常启动，修改若干参数并保存，确认 `V:\btdv-config` 下 `_primary` / `_backup` 两个槽存在。
2. 用无关大文件把 V: 填到剩余空间 < 1 MB（例如 `fsutil file createnew V:\fill.bin 50000000`，按实际剩余量调整）。
3. 再次保存参数集 / 写入设备归档，观察界面提示与后端日志。
4. 删除填充文件，重新保存，确认恢复。
5. 用文本编辑器破坏 `V:\btdv-config\...\set_primary.json`（截断一半），重启后端并重新 HELLO。

**判据**

- 磁盘满：界面弹 4001「配置目录写入失败」，**旧的主/备槽内容不变**，后端不崩溃；日志含错误码与路径。
- 恢复空间后可正常保存。
- 主槽损坏：自动从备份槽回拷并给出 4002 提示；两槽都损坏时提示人工处理，不以空配置覆盖。

**记录**

| 日期 | 卷/剩余空间 | 磁盘满提示 | 旧槽是否保持 | 恢复后保存 | 主槽损坏提示 | 结论 |
|---|---|---|---|---|---|---|
|  |  |  |  |  |  |  |

---

## HV-10 8 小时稳定性（OI-10 / AC-23 / V13）

**前置条件**

- 已完成 HV-05（30 min 无异常）。
- 机器不休眠、不锁屏断电；关闭自动更新重启。
- 建议使用真机；没有真机时用 `--sim` 只作为**回归参考**，不能作为 AC-23 的最终证据。

**步骤**

1. 启动 `bt-debugd serve --com COM5 --model HC-05 --business car`（真机）或 `--sim`（参考）。
2. 真机 8 h：保持后端 `serve` 与界面运行，用外部脚本按固定间隔调用 `bt-debugd read/write`（或界面自动调参），
   同时每小时记录 `/metrics`。
3. 无真机时的回归参考：`bt-debugd soak --model HC-05 --business car --seconds 28800 --interval-ms 500 --report soak-8h.csv --output soak-8h.json`
   （进程内模拟固件；CSV 末行 `# RESULT PASS/FAIL`，JSON 含 `rss.samples`）。
4. 结束后汇总 8 h 内的断连/读写失败/CRC 错误与 RSS 基线、最终值。

**判据**

- 8 h 内 `linkDrops = 0`、`writes.failed = 0`、`reads.failed = 0`。
- 以第 10 分钟 RSS 为基线，最终增长 ≤ min(10 %, 50 MB)。
- 无未捕获异常、无后端退出；前端页面持续可用（每小时刷新一次不报错）。
- 遥测帧率与设定值偏差 ≤ ±10 %（`telemetry.frames / seconds` 对照 REPORT_RATE）。

**记录**

| 日期 | 真机/模拟 | 时长 | 断连 | 写/读失败 | CRC 错误 | 基线 RSS | 最终 RSS | 增长 | RESULT |
|---|---|---|---|---|---|---|---|---|---|
|  |  |  |  |  |  |  |  |  |  |

---

## 附：构建机已完成的替代验证

| 项 | 测试 | 结果 |
|---|---|---|
| 30 min 压测（模拟固件） | `bt-debugd soak --sim --seconds 1800` | 见阶段报告与 `soak30.csv` 末行 `# RESULT` |
| 磁盘满 4001 | `store::disk_full_is_4001_and_keeps_both_slots` | 通过 |
| 主槽损坏回拷 4002 | 阶段四端到端测试 | 通过 |
| 表格篡改回退 | `config_seal::tampered_display_table_falls_back_to_generic_names` | 通过 |
