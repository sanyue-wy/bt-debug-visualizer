# WS JSON 契约 v1.3（冻结于 Wave 1，`feat/platform-v13`）

> 本文是 Wave 2 四位 Teammate 与 Wave 3 集成的**唯一接口真相源**。字节层真相源是
> `docs/appendix-a-draft.md`（协议 v1.3 附录 A）与 `docs/v13_golden_frames.json`（金样）。
> 两者冲突时以附录 A 为准；本文只描述 **WS 层**（上位机内部接口），不新增任何字节格式。
>
> **冻结范围**：信封、既有请求/事件（必须逐字段向后兼容）、v1.3 新增请求/事件、十条铁律。
> 需要改契约时由 Lead 更新本文并记录在 `docs/VISUALIZER_PLATFORM_REPORT.md`。

## 2026-12-04 固件语义澄清（不改 JSON / wire 帧）

- `action.ok = true` 只表示设备 ACK 接受，不表示动作已完成；外层 RPC `ok = true` 也不能替代内层 `data.ok`。
- `0x32/0x34` 返回 `STATE(4)` / `BUSY(9)` 时不自动重发；ACK 超时是结果未确认、可能已执行。
- PING 实现为 idle **700 ms** / motion 400 ms，低于固件 1500 ms 通信看门狗；本文后面的旧版 2000 ms 描述不得用于当前 Example_Car。2026-12-05 起空闲周期由 1000 → 700 ms：固件只按“任意校验通过的上行帧”喂狗，一次 PING 丢失会在 1000 ms 周期下留下 2000 ms 空档并触发 `0x07`；700 ms 下单次丢失仅 1400 ms，仍在 1500 ms 门限内。停车时限未放宽。
- `0x34 timeoutMs = 0` 由固件按距离 / 速度自动估时，不是无限运行。`reason = 0x09` 为进入 IDLE 的动作软超时、不锁存；`0x07` 为通信保护停车、不锁存。`0x02/0x08/0x10..0x12` 仍需显式复位。
- PID 回读一致只证明固件 RAM 期望值；`applied` 为沿用的参数事务字段名，不构成电机板应用或 Flash 回读确证。脉冲触发器的 `applied` 只表示 ACK 接受，不表示机械动作完成。
- `ESTOP_RESET` / `LIFT_ZERO` 仅显式单写，不进入参数组、差异下载或可重放参数值，不自动重试触发器。
- 32 项 BT24 元数据新增 `BD_READY` / `PID_PENDING` 只读诊断；旧固件不支持时保持未知，不作为自动启动或复位的信号。

详细语义、诊断范围、独立 ASCII 镜像与验收限制见 [firmware-alignment.md](firmware-alignment.md)。

## 0. 信封（不变）

```text
客户端 → 服务端   {"type": "<name>", "rid": <n>, ...args}
服务端（应答）    {"type": "result", "request": "<name>", "rid": <n>, "ok": true,  "data": {...}}
                  {"type": "result", "request": "<name>", "rid": <n>, "ok": false, "error": {"code","message","action","meaning"?}}
服务端（事件）    {"type": "<event>", ...}         // 无 rid，广播给所有已鉴权连接
```

* 鉴权沿用既有 **HttpOnly Cookie**（`btdv_token`）；未鉴权连接在握手阶段被拒（不得因为 v1.3 新增消息而放行）。
* 所有**会改变设备状态**的请求都必须写入 `logging` 审计日志（`target: "audit"`）。
* 错误码只能取 `docs/error-codes.md` / `errors` crate 中的既有码；**严禁新造码**（前端按码查表）。
* 字段命名：JSON 一律 `camelCase`（与既有 `helloSample`/`transaction` 事件一致）；请求参数名以本文为准。

## 1. 必须保持兼容的既有请求（逐字段不变）

| 请求 | 说明 |
| :--- | :--- |
| `link.list_ports` / `link.scan_ble` / `link.connect` / `link.disconnect` | BLE 扫描（`ble-scan` 能力）、按设备快捷启动的底层接口，参数与返回结构不变 |
| `device.presets.get` / `device.presets.set` / `device.relaunch` | 按设备快捷启动，不变 |
| `param.read` / `param.read_all` / `param.write` / `param.write_group` / `param.diff` / `param.apply_diff` / `param.adopt_device` | 参数下载链路，不变 |
| `pset.create` / `pset.rename` / `pset.reconcile` / `pset.reset_local` | 参数集，不变 |
| `config.table` / `perf.get` / `perf.set` / `flash.save` / `calib.zero` | 不变 |
| `servo.set` | **v1.2 舵机路径**（`SERVO1..8_ANGLE`）。v1.3 设备可继续使用（自动回退），但同时提供 `servo.ctrl` |
| `debug.inject` / `debug.reset` | 不变 |
| 事件 `hello`/`pong`/`frame`/`frame_error`/`link`/`device_state`/`state_reason`/`notice`/`reset`/`telemetry`/`transaction`/`batch`/`calib` | 只允许**追加字段**，不得删改既有字段语义 |

新增字段（追加，非破坏）：

* 事件 `hello` 追加 `caps: number`、`deviceModel: string`、`capsFallback: boolean`、`capsWarning: string | null`、`profile: ProfileView | null`。
  `capsFallback = true` 时前端必须按 v1.2 模式渲染（急停按钮可见但置灰），并提示不支持。
* 事件 `link` 追加 `linkType: "serial" | "ble" | "mock"` 与 `linkName`（如 `BLE (BT24)`、`串口`），前端直接显示，不得自行猜测。
* 事件 `telemetry` 追加 `ch: number`（v1.3 通道 `16/17/18`）；`samples[].id` 取值来自 `ProfileView.telemetryChannels[].fields[].key`。

## 2. v1.3 新增请求

| 请求 | 参数 | 返回 `data` | 语义 / 归属 |
| :--- | :--- | :--- | :--- |
| `estop` | `{}` | `ActionView`（`cmd = 49`） | **幂等安全指令**：插队发送、清空排队中的运动帧、`100 ms` 未应答重发，最多 5 次；即使全程无应答也返回 `ok: true`、`unconfirmed: true`（`session` 层对无应答返回 `ok = false` + `unconfirmed = true`，**由宿主/WS 层对 ESTOP 特判渲染**——UI 语义是「已发出」，不是「已确认」）。T2 |
| `motor.ctrl` | `{motorId, mode, target, timeoutMs}` | `ActionView` | `0x32`；`mode` 0 停 / 1 速度(**mm/s**) / 2 位置(**mm**) / 3 开环(**%**) —— `target` 的量纲随 mode 变，限幅取该电机 `limits` 的对应行，未声明的模式即拒绝（`2002`）；**升降（motor 4）只接受 `0/2`**（`1/3` 固件回 `2 Unsupported`；注意冻结协议 §3 原文声明 `0/1/2/3`，本行按**固件实际行为**，偏差在固件侧、待裁定，见附录「上位机对表备注」）；**升降位置是"相对上电零点的行程"**（固件 `LIFT_ZERO_AT_POWERUP=1`：上电即零点，且**该配置下任何路径都不回零** —— `App_BeginHoming` 被 `#if` 编译掉；`Lift_GetHomingState()` 恒为 DONE、无分辨力）。故 UI 必须要求"**上电前把平台放到机械最低位置**"，位置值不可当机械绝对高度。**`timeoutMs = 0` 不是"不限时"**，固件按 `(|target|/|speed|)*2 + 2 s` **自动估算**（上限 60 s；速度 ≤ 0 时兜底 15 s）。UI 不得把"不限时"映射成 0。非幂等。T2 |
| `servo.ctrl` | `{servoId, angleDeg, durationMs}` | `ActionView`（含 `clampedDeg`） | `0x33`；前端必须采用 `clampedDeg`（固件安全钳位后的值），滑块用 30–50 ms Latest-Wins。非幂等。T2 |
| `chassis.move` | `{mode, value, speed, timeoutMs}` | `ActionView` | `0x34`；`mode` 0 停 / 1 前后(mm) / 2 原地转(deg) / 3 横移（差速底盘回 `1`）。**`value` 与 `speed` 的量纲随 mode 变**：mode 1/3 是 mm 与 mm/s，mode 2 是 deg 与 deg/s —— 两者分别由 `chassis.speed_mmps` 与 `chassis.rotate_speed_dps` 限幅，未声明该模式的区间即拒绝（`2002`），绝不把 mm/s 的包络套到 deg/s 字段上。**运动模式的 `value = 0` 亦本地拒绝**（固件对 `MoveStraight`/`Turn` 的 0 目标回 `1 Range`；"不动"请用 `mode 0`）。**`timeoutMs = 0` 是合法值**：表示不设端口 deadline（由运动层默认 `15 s` 兜底），不是"无动作"，也不是"不限时"；主机不得据此拒绝或跳过该动作。非幂等。T2 |
| `telemetry.subscribe` | `{channels: number[], reportHz?: number}` | `{channels, reportHz, epoch}` | 订阅 `0x41` 通道；`reportHz` 走既有 `CMD_REPORT_RATE (0x20)`，不新增参数。T2 |
| `profile.get` | `{}` | `ProfileView` | 当前生效 Profile（未匹配到文件时为 `generic_v1_2`）。T1 产出数据，Wave 3 路由 |
| `autotune.start` | `{actuator, motorId, confirm: {wheelsOffGround?, homed?, startMidTravel?}}` | `{runId}` | 执行器安全前置条件不满足时**拒绝**（`2007`）。T3 |
| `autotune.status` | `{runId}` | `{runId, phase, round, maxRounds, fitted?, lastOvershootPct?}` | 轮询进度（前端 1 Hz）。T3 |
| `autotune.cancel` | `{runId}` | `{runId, stopped: true}` | 立即 `estop` 并回滚本轮参数（仅 RAM）。T3 |
| `autotune.commit` | `{runId, saveToFlash: boolean}` | `{applied: [{kp,ki,kd}], saved: boolean}` | `saveToFlash = false` 只写 RAM；`true` 才 `CMD_SAVE`（前端二次确认）。T3 + Wave 3 |

`ActionView`（`action` 事件与上述 `data` 共用同一形状）：

```json
{
  "cmd": 50, "seq": 12, "result": 0, "ok": true, "attempts": 1, "unconfirmed": false,
  "motorId": 0, "mode": 1, "clampedDeg": null, "message": null,
  "latency": { "sentToAckMs": 8, "ackToMotionMs": 96, "sentToMotionMs": 104, "pingRttMs": 7 }
}
```

* `result` 为原始 result 码（`0 = OK`）；无应答时为 `255`（`NO_RESULT_BYTE`），且 `unconfirmed: true`。
* `latency` 三段独立计时：`t_sent → t_ack → t_telem`；第三段取首帧 `measured` 绝对值超过
  `profile.telemMotionThreshold` 的时刻；无测量通道时该段为 `null`。
* 非幂等命令超时**只报不确定**（"可能已执行"），**绝不自动重发**。

## 3. v1.3 新增事件

| 事件 | 载荷 | 语义 |
| :--- | :--- | :--- |
| `action` | `ActionView` | 任何 `0x31..0x34` 的最终结果（含前端未直接发起的 ESTOP） |
| `latency` | `{cmd, pingRttMs, sentToAckMs, ackToMotionMs, sentToMotionMs}` | 顶栏三段延迟 + 纯 PING RTT 的实时刷新 |
| `estop` | `{source: "host" \| "device", reason: number, reasonLabel: string}` | `source = "device"` 时由 `CMD_STATE` 的**锁存类** `reason 0x02/0x08/0x10/0x11/0x12` 推送派生；前端必须弹红条并高亮急停。`0x07`（链路看门狗 / 软超时）只使设备回到 `IDLE`、**不锁存**，不得派生急停红条，也不需要 `ESTOP_RESET` |
| `profile` | `ProfileView` | Profile 变化（重连后机型改变）时广播 |
| `telemetry_meta` | `{channels: [{ch, name, series: [{id, name, unit, displayUnit?, kind, wrapMod?, decimals?}]}]}` | Profile 内 `telemetryChannels` 的展示元数据；**Profile 优先于** `config.sample/telemetry/<蓝牙型号>.json` |
| `notice`（既有） | `{code, message, action}` | 能力位拒绝（`2008`/`3002`）、未知机型保守限幅提示、`WHEEL_MAP_ID` 不可持久化（`2005`）等均走此事件 |

`ProfileView`（`profile.get` / `profile` 事件的载荷，字段与 `pdef::ActiveProfile` 一一对应，camelCase）：

```text
{ profileVersion, deviceModel, displayName, protoVer, caps, businessTypes,
  actionTimeoutMs, telemMotionThreshold, telemetryChannels[], motors[], servos[],
  chassis{}, params{shared[], perUnitCalib[]}, autotune{...} }
```

`telemetryChannels[].fields[]` 的 `key` 顺序即线上 `f32` 顺序（附录 A §4），前端按位置解析，不得重排。

## 4. 十条铁律（Wave 2/3 必须逐条满足）

1. **能力位门禁在唯一发送点**：任何 `0x31..0x34` 发出前必须通过 `protocol::caps_allow(hello_caps, cmd)`
   （`session::Session::supports()`）；`caps = 0`（v1.2 或畸形尾部）时一律拒绝并回 **`2004`**
   （`REJECT_UNSUPPORTED_PARAM`）。`2004` 是既有码中唯一语义贴近「固件未声明该能力」者；
   `2008` 是「参数元数据表不合法」、`3002` 是「违背门禁规则」，两者均**不**表示缺能力位。
   本条于 Wave 3 修正（Wave 2 T2 按 `2004` 实现，已在 `docs/VISUALIZER_PLATFORM_REPORT.md` 记录）。
   能力位**只来自 HELLO 协商结果**，不得来自 Profile 文件、不得来自 UI 勾选。
2. **非幂等控制**：`0x32..0x34` 走 `RequestClass::Action` + `max_attempts = 1`，
   ACK 超时取 `profile.action_timeout_ms`（默认 `250 ms`，不写死常量）；
   `protocol::is_v13_nonidempotent()` 是唯一判定来源。
3. **ESTOP 幂等**：`0x31` 走最高优先级通道，`100 ms` 未应答重发，最多 5 次；同时清空排队的旧运动帧；
   它**不属于** `is_action_command`（不适用 `max_attempts = 1`）。
4. **PING 双速保活**：空闲 `2000 ms`、运动态 `400 ms` 发 `CMD_PING`；**与动作 ACK 计时完全独立**，
   纯 RTT 只由 PING 计算；喂狗与 RTT 复用同一 PING。
5. **限幅取交集**：`0x32..0x34` 的允许范围 = `Profile ∩ gate`（含 `gate/model/<蓝牙型号>.json`），取**更严**；
   无交集即拒绝。未知 `device_model` 但持有能力位时，按保守默认（开环 ≤ `20%`、速度 ≤ `200 mm/s`）并仍与门禁取交集。
6. **v1.2 回退**：畸形/缺失 HELLO 尾部 → `caps = 0` + 告警，**绝不拒连**；顶栏急停按钮保持可见但置灰；
   `ServoView.vue` 自动回退 `servo.set`（`SERVO1..8_ANGLE`），**不得新建第二个舵机页**。
7. **遥测通道优先级**：`profile.telemetry_channels` > `config.sample/telemetry/<蓝牙型号>.json`；
   `ch = 0x12` 固定 `10 Hz`，`0x11 = rate`，`0x10 = max(1, rate/2)`；计数值模 `2^24`。
8. **执行器安全前置条件**：底盘整定必须确认"车轮离地"；升降整定必须"已回零 + 从行程中部出发 +
   阶跃正反交替 + 累计位移超软限位立即 ESTOP"；任一超调 > `max_overshoot_pct`（默认 50%）或反馈中断立即 ESTOP 并回滚。
9. **单位与显示**：线上统一 `mm / mm/s / mm/s² / deg / ms / %`；`cm` 换算只在 UI（`displayUnit`）。
10. **封存与审计**：任何配置表（含 `profiles/*.json`）必须由 `bt-debugd seal` 写入 `_header`；
    篡改/未封存 → 拒载并回退 `generic_v1_2`；所有变更类请求写审计日志。

## 5. 实现归属（与提示词 §3 互斥矩阵一致）

| 契约条目 | 归属 |
| :--- | :--- |
| 信封、`hello`/`link`/`action`/`estop`/`latency`/`profile`/`telemetry_meta` 路由、鉴权、审计 | Lead（Wave 3，`backend/bin/bt-debugd/`） |
| `profile.get` 数据、`profiles/*.json`、`reason/*` 的 `0x08/0x10/0x11/0x12`、限幅交集 | T1 `profile-gate` |
| `estop`/`motor.ctrl`/`servo.ctrl`/`chassis.move`/`telemetry.subscribe` 与双传输优先级 | T2 `transport-session` |
| `autotune.start/status/cancel/commit` 与安全前置条件 | T3 `autotune-sim` |
| 前端消费（顶栏、ServoView 双模、单电机波形、整车、AutoTuner 面板） | T4 `frontend-ego` |

> 契约变更流程：本文归 Lead 独占（Wave 2 期间任何 Teammate **不得**修改本文件）。Teammate 发现必须偏离本文时，
> 用跨会话消息把「原文 / 期望 / 原因」发给 Lead，由 Lead 决定是否修改本文并在
> `docs/VISUALIZER_PLATFORM_REPORT.md` 中记录；未经确认的偏离视为越界。
