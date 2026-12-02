> btdbg-proto: 0x0103; estop: 0x31; local_estop_reason: 0x08

# 协议 v1.3 增量规范（Appendix A · 唯一字节真相源）

> **前置落库路径（必须先提交，保留首行标记）**：
> * 固件仓库：[`Example_Car`](https://github.com/sanyue-wy/Example_Car)`/docs/protocol-v1.3.md`
> * 上位机仓库：[bt-debug-visualizer](https://www.google.com/search?q=https://github.com/sanyue-wy/bt-debug-visualizer)`/docs/appendix-a-draft.md`
>
> **跨仓库交接流程**：① 将本文件提交至固件 `docs/protocol-v1.3.md` → ② 执行固件 Agent Team，在最后代码提交 `<LAST_CODE_SHA>` 上重新运行导出器产出 `docs/v13_golden_frames.json`，单独提交该 JSON 并打标签 `btdbg-sdk-ready`（即 `source_sha == btdbg-sdk-ready^`）→ ③ 由人工或同步脚本将 `docs/protocol-v1.3.md`（同步写入 `docs/appendix-a-draft.md`）与 `docs/v13_golden_frames.json` 一并复制进 `bt-debug-visualizer` → ④ 执行上位机 Agent Team。**严禁手写金样帧。**

## 1. 版本协商、尾部兼容扩展与单位统一

* **L1 / L2 帧格式不变**：`COBS(payload || CRC16_BE) || 0x00`；L2 为 `cmd(1B) | seq(1B) | payload(0..252B)`（大端序 BE），响应 `cmd | 0x80`，`payload[0] = result(1B)`。
* **v1.2 金样兼容准则**：
  * 除 `HELLO` 响应外的全部 v1.2 金样帧在新库上必须**逐字节不变**；
  * `HELLO` 响应：前 22 字节中除 `proto_ver`（2 字节，`0x0100 -> 0x0103`）外逐字节一致，且按 v1.2 解码规则（忽略尾部）能解出完全相同的字段。
* **`CMD_HELLO (0x01)` 尾部兼容扩展**：
  * `proto_ver` 升为 **`0x0103`**；在既有 v1.2 响应字段（≥ 22 B）之后**尾部追加**：`caps(u32 BE) | model_len(u8, 0..32) | device_model_ascii(model_len B)`。
  * **畸形尾部精确判定与回退**：当 `proto_ver < 0x0103`、无尾部字节，或满足以下任一畸形条件——`model_len > 32`、尾部实际剩余字节 `< 5 + model_len`、`device_model` 含非可见 ASCII 字节（`< 0x20` 或 `> 0x7E`）——上位机一律按 `caps = 0`、`device_model = ""` 回退至 `generic_v1_2` 并记录告警，**绝不拒连**。
  * 上位机 `protocol::is_host_command()` 纳入 `0x31..0x34`。
* **能力位图 `caps (u32 BE)`**：
  * `bit 0 (0x0001)`：`CAP_ESTOP`（由 `on_estop != NULL` 推导）
  * `bit 1 (0x0002)`：`CAP_MOTOR_CTRL`（由 `on_motor_ctrl != NULL` 推导）
  * `bit 2 (0x0004)`：`CAP_SERVO_CTRL`（由 `on_servo_ctrl != NULL` 推导）
  * `bit 3 (0x0008)`：`CAP_CHASSIS_DIFF`（由 `caps_mask` 声明）
  * `bit 4 (0x0010)`：`CAP_CHASSIS_MECANUM`（由 `caps_mask` 声明；注册 `on_chassis_move` 时要求 `bit 3` 与 `bit 4` 至少置一位）
  * `bit 5 (0x0020)`：`CAP_IMU_GYRO`（描述性能力，由 `caps_mask` 声明）
  * `bit 6 (0x0040)`：`CAP_LIFT_AXIS`（描述性能力，由 `caps_mask` 声明）
  * `Example_Car` 参考值：`device_model = "example_car_warman39"`，`caps = 0x0000004F`（无陀螺仪）。
* **线单位统一**：线上协议一律 **`mm`、`mm/s`、`mm/s²`、`deg`、`deg/s`、`ms`、`%`**；仅前端 UI 按配置显示 `cm` 并做换算。

## 2. 完整结果码、设备状态、Reason 码与双向心跳契约

* **完整结果码表（严格复用 v1.2 全量定义，严禁新造冲突码）**：
  * `0 = OK`
  * `1 = OutOfRange`（命令已支持，但 `motor_id` / `mode` / 数值越界；含差速底盘收到 `mode=3` 横移、底盘轮收到 `mode=2` 位置环）
  * `2 = UnsupportedParam`（参数 ID 不存在）
  * `3 = NotPersistable`（参数不可持久化；`CMD_SAVE` 遇到仅诊断参数 `WHEEL_MAP_ID` 时应回 `3`）
  * `4 = StateNotAllowed`（当前设备状态不允许该操作，如非 IDLE 态写 `W_IDLE` 参数）
  * `5 = TypeMismatch`（参数值类型不匹配）
  * `6 = InProgress`（操作进行中）
  * `7 = BadFrame`（帧格式/载荷长度错误）
  * `8 = UnknownCmd`（未知命令，或项目未注册对应动作回调）
  * `9 = Busy`（设备忙；`>= 9` 均视作忙）
* **设备状态与 Reason 码（不新增 `ESTOP` 状态枚举；上位机 `config.sample/reason/` 须同步登记 `0x08`、`0x10`、`0x11`、`0x12`）**：
  * `reason=0x02`：上位机 `CMD_ESTOP (0x31)` 急停 → 推 `CMD_STATE(IDLE, 0x02)`；
  * `reason=0x07`：`1500 ms` 断链看门狗急停 → 推 `CMD_STATE(IDLE, 0x07)`；
  * `reason=0x08`：**本地物理急停**（调试态运行中按下 PB12）→ 推 `CMD_STATE(IDLE, 0x08)`；
  * `reason=0x10`：**无编码器反馈超时**（300 ms 帧数无增长）→ 推 `CMD_STATE(FAULT, 0x10)`；
  * `reason=0x11`：**升降电机堵转** → 推 `CMD_STATE(FAULT, 0x11)`；
  * `reason=0x12`：**升降超出软限位** → 推 `CMD_STATE(FAULT, 0x12)`。
* **双向心跳与看门狗**：
  * 下位机 → 上位机：保持 `1 Hz` `CMD_HEARTBEAT (0x42)`；
  * 上位机 → 下位机：**空闲态每 `2000 ms`、运动态每 `400 ms` 发 `CMD_PING (0x02)`**，同时用于喂狗和计算纯 `PING` RTT；
  * 固件看门狗状态机：仅当 `0x32..0x34` **成功且产生运动（`mode != 0`）** 时置位 `wdg_armed = true`；任意校验通过的入站帧均喂狗；收到 `CMD_ESTOP`、`mode == 0`（停止指令）或业务层调用 `BtDbg_NotifyMotionDone()` 均立即解除 `wdg_armed`；超时 `1500 ms` 自动调用 `on_estop()` 并推 `CMD_STATE(IDLE, 0x07)`。

## 3. 新增动作控制指令表（`0x31..0x34`，仅 `RUN_DEBUG` 固件编译）

> **`timeout_ms` 语义说明**：请求载荷中的 `timeout_ms` 指**设备端动作最长持续时间**，到时设备自动停机并调用 `BtDbg_NotifyMotionDone()`；`timeout_ms == 0` 表示一直执行直到收到停止指令或触发 1500 ms 看门狗。该字段与上位机 `active_profile.action_timeout_ms`（ACK 等待超时，默认 200 ms）完全独立。

| 命令码 | 名称 | 请求 Payload（大端序 BE） | 响应 Payload | 确定行为规范 |
| :--- | :--- | :--- | :--- | :--- |
| 0x31 | CMD_ESTOP | 空（0 B） | `result(1B)` | **幂等安全指令**（上位机立即插队，100 ms 未应答重发，最多 5 次）。固件非阻塞执行：`Chassis_Hold()` 并在适配层定时状态机中于 `100 ms / 200 ms` 由 `Chassis_Task` 补发 2 次 `$spd:0,0,0,0#`（严禁 `HAL_Delay`）；停升降；舵机 Hold；解除 `wdg_armed`；推 `STATE(IDLE, 0x02)`。 |
| 0x32 | CMD_MOTOR_CTRL | `motor_id(u8) \| mode(u8) \| target(f32) \| timeout_ms(u16)` | `result(1B) \| motor_id(u8) \| mode(u8)` | **非幂等 `Action`**（上位机 `max_attempts=1`）。`Example_Car` 中 `0..3`=逻辑轮（左前M4/左后M3/右前M1/右后M2），仅支持 `mode=0(停)/1(速度 mm/s)/3(开环 -100..100%)`，`mode=2` 回 `1`；`4`=升降，支持 `0/1/2(位置 mm)/3(开环硬限幅 ±30%，未回零仅许向下，受堵转 `0x11` 与软限位 `0x12` 保护)`。`mode==0` 解除 `wdg_armed`。 |
| 0x33 | CMD_SERVO_CTRL | `servo_id(u8) \| angle_deg(f32) \| duration_ms(u16)` | `result(1B) \| servo_id(u8) \| clamped_deg(f32)` | **非幂等 `Action`**（`max_attempts=1`）。`servo_id=0` 铲斗舵机，安全限位钳位后回传 `clamped_deg`；`duration_ms==0` 立即到位，否则平滑插值。 |
| 0x34 | CMD_CHASSIS_MOVE | `mode(u8) \| value(f32) \| speed(f32) \| timeout_ms(u16)` | `result(1B) \| mode(u8)` | **非幂等 `Action`**（`max_attempts=1`）。`mode`: `0=停（解除 wdg_armed）`、`1=前后 mm`、`2=原地转向 deg`、`3=横移`（差速底盘回 `1`）。新指令打断旧动作；`FB_GUARD_EN==1` 且 `300 ms` 无编码器帧增长则急停推 `CMD_STATE(FAULT, 0x10)`。 |

> **⚠️ 上位机对表备注（`car` 会话提供，非协议原文；上表为逐字同步，未改动）** —— 以下三处
> **固件 `Example_Car` 的实际行为与本节原文不一致**，上位机一律**以固件实际行为为准**（否则会把
> 固件不会接受的命令发上线缆），偏差属**固件侧**、待裁定（补固件 or 修订协议）：
>
> | # | 本节原文声明 | 固件实际（`port_example_car.c` 等） | 上位机取舍 |
> | :--- | :--- | :--- | :--- |
> | 1 | `0x32` 升降支持 `0/1/2/3` | 只实现 `0`(停) 与 `2`(位置 mm)；`1/3` → `2 Unsupported` | Profile 升降声明收敛为 **`[0,2]`**（`config.sample/profiles/example_car_warman39.json`） |
> | 2 | 升降"未回零仅许向下" | **无此门**：`Lift_SetHeight` 不查回零状态；且 `LIFT_ZERO_AT_POWERUP=1` 使**任何路径都不回零**（`App_BeginHoming` 被 `#if` 编译掉） | 上位机不依赖它；UI 要求"上电前把平台放到机械最低位置"（契约 `motor.ctrl` 行） |
> | 3 | 升降受堵转 `0x11` 与软限位 `0x12` 保护 | **运行期从不产生**：唯一上报路径 `DebugVision_SetFault()` 全仓无调用者，实际只会推 `0x10`（300 ms 无编码器反馈，见 `0x34` 行） | 上位机保留 `0x11/0x12` 的 reason 渲染（按本节要求登记），但真机上不可验证 |
>
> 另：本文件 `timeout_ms` 语义说明（"`0` 表示一直执行直到停止指令/1500 ms 看门狗"）与固件
> `CMotion_EstimateTimeout`（`(|target|/|speed|)*2 + 2 s`，上限 60 s，速度 ≤ 0 兜底 15 s）不符 ——
> 上位机按固件实际行为处理（见 `docs/ws_v13_contract.md` 的 `motor.ctrl` 行）。
>
> 详情与验证状态见 `docs/VISUALIZER_PLATFORM_REPORT.md` §5.5 / §5.7 / §6.4。

## 4. 新增遥测通道表（均通过 `CMD_TELEMETRY = 0x41` 发送）

* **频率换算规则**：上报基准频率 `rate` 统一由既有 **`CMD_REPORT_RATE (0x20)`** 控制（不再另设 `REPORT_HZ` 参数）。三通道频率为：`0x10 = max(1, rate / 2)`、`0x11 = rate`、`0x12 = 10 Hz` 固定。
* **大计数值防 f32 精度丢失**：`at8236_total_frames`、`at8236_cmd_busy`、`tx_drops`、`encoder_count` 统一发送**模 `2^24`（`val & 0x00FFFFFFU`）环绕值**，确保永不超过 `float32` 精确整数上限（16,777,216）。
* **航向数据源说明**：`Example_Car` 无陀螺仪，`yaw_deg` 明确为**编码器里程计推算航向**，非 IMU 角度。

| `CMD_TELEMETRY (0x41)` 通道号 `ch` | 含义 | 上报频率 | Float32 负载字段（固定顺序） |
| :--- | :--- | :--- | :--- |
| `0x10` | 链路与底盘总览诊断 | `max(1, rate / 2)` | `[odom_x_mm, odom_y_mm, yaw_deg(编码器推算), measured_v_mmps, at8236_total_frames_mod24, at8236_cmd_busy_mod24, tx_drops_mod24]` |
| `0x11` | 单电机闭环波形（误差由上位机计算） | `rate`（激活 `0x32` 时） | `[motor_id, target, measured, output_pct, encoder_count_mod24]` |
| `0x12` | 舵机与升降状态 | `10 Hz` 固定 | `[servo_cur_deg, servo_tgt_deg, lift_pos_mm, lift_tgt_mm]` |

## 5. 参数表（`Example_Car` 15 项全 `mm / mm/s / mm/s²`，支持 `AutoTuner`）

> 注：下表「归属（仅上位机 Profile 使用，固件不存储该字段）」用于上位机跨车下发模板时区分共享调参与单车标定；上报频率统一由 `CMD_REPORT_RATE (0x20)` 控制，不列入参数表。

| 参数 ID（≤16B） | 类型 | 单位 | 范围 | 可写时机 | 归属（仅上位机 Profile） | 说明 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `LIFT_POS_KP` | `Float32` | — | `0.0..50.0` | `W_ANY` | 共享调参 | 升降位置环 Kp（含 IDLE 可写，供 `AutoTuner` 使用） |
| `LIFT_POS_KI` | `Float32` | — | `0.0..10.0` | `W_ANY` | 共享调参 | 升降位置环 Ki（写入时自动清积分项） |
| `LIFT_POS_KD` | `Float32` | — | `0.0..10.0` | `W_ANY` | 共享调参 | 升降位置环 Kd |
| `LIFT_SPD_KP` | `Float32` | — | `0.0..50.0` | `W_ANY` | 共享调参 | 升降速度环 Kp（含 IDLE 可写，供 `AutoTuner` 使用） |
| `LIFT_SPD_KI` | `Float32` | — | `0.0..10.0` | `W_ANY` | 共享调参 | 升降速度环 Ki（写入时自动清积分项） |
| `LIFT_SPD_KD` | `Float32` | — | `0.0..10.0` | `W_ANY` | 共享调参 | 升降速度环 Kd |
| `HEADING_KP` | `Float32` | `dps/deg` | `0.0..20.0` | `W_ANY` | 共享调参 | 直行航向保持 Kp（基于编码器里程计推算航向） |
| `CHASSIS_V_MAX` | `Float32` | `mm/s` | `50.0..1000.0` | `W_IDLE` | 共享调参 | 底盘最大线速度（取代旧 `TGT_SPEED m/s`） |
| `CHASSIS_ACC` | `Float32` | `mm/s²` | `50.0..3000.0` | `W_IDLE` | 共享调参 | 底盘加减速斜率（取代旧 `ACC_LIMIT m/s²`） |
| `WHEEL_DIA_MM` | `Float32` | `mm` | `20.0..200.0` | `W_IDLE` | 共享调参 | 车轮直径 |
| `ENC_CPR` | `Uint32` | `cnt/rev` | `100..20000` | `W_IDLE` | 共享调参 | 编码器每圈计数 |
| `FB_GUARD_EN` | `Uint8` | `0/1` | `0..1` | `W_IDLE` | 共享调参 | `1`=启用无反馈 300 ms 自动急停 |
| `INV_MASK` | `Uint8` | bitmask | `0x00..0x0F` | **`W_IDLE`** | 本车标定 | 四轮极性掩码（运动中禁写） |
| `WHEEL_MAP_ID` | `Uint8` | enum | `0..1` | **`W_IDLE`** | 本车标定 | `0={3,2,0,1}`（实车）；`1={0,1,2,3}`（仅诊断，**不可持久化，`SAVE` 回 `3`**，切换后强制 `Chassis_Hold()`） |
| `BUCKET_ZERO` | `Float32` | `deg` | `60.0..210.0` | `W_IDLE` | 本车标定 | 铲斗舵机中位角（默认 `135.0`） |

## 6. 金样 Schema 与最低帧集要求（`docs/v13_golden_frames.json`）

* **最低必须包含的帧清单（每帧均须包含 `fields` 输入字段，与 v1.2 金样格式一致）**：
  1. `HELLO v1.3` 响应帧（含 `caps=0x0000004F` 与 `device_model="example_car_warman39"`）；
  2. `0x31`、`0x32`、`0x33`、`0x34` **各一对请求与成功响应帧**（共 8 帧）；
  3. 错误响应帧：`result = 1 (OutOfRange)` 至少 1 帧、`result = 8 (UnknownCmd)` 至少 1 帧；
  4. 状态推送帧：`CMD_STATE (0x40)` 的 `IDLE` `reason = 0x02 / 0x07 / 0x08` 各 1 帧，以及 `FAULT` `reason = 0x10 / 0x11 / 0x12` 各 1 帧；
  5. 遥测推送帧：`CMD_TELEMETRY (0x41)` 的 `ch = 0x10 / 0x11 / 0x12` 各 1 帧。
* **`source_sha` 规则**：必须在最后代码提交 `<LAST_CODE_SHA>` 上重新运行导出器生成本文件（严禁仅改 SHA），单独提交后打标签 `btdbg-sdk-ready`（即 `source_sha == btdbg-sdk-ready^`）。

```json
{
  "schema": "btdbg-golden-v1.3",
  "source_tag": "btdbg-sdk-ready",
  "source_sha": "<最后代码提交的40位十六进制_git_sha>",
  "frames": [
    {
      "name": "hello_resp_v13_example_car",
      "fields": { "proto_ver": 259, "caps": 79, "device_model": "example_car_warman39" },
      "l2_hex": "8101...",
      "wire_hex": "...00",
      "note": "HELLO v1.3 响应"
    }
  ]
}
```
