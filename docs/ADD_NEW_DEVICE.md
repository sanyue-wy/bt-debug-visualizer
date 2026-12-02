# 新增机型接入指南（v1.3 · 不改代码）

> 目标：**新增一台设备型号，只新增/修改配置 JSON，不改 Rust 或前端代码即可接入**。
> 本文的字段真相源是 `backend/crates/pdef/src/profile.rs`（`ActiveProfile`）与协议附录 A。
> 上位机把「机型」定义描述为一份 *device profile*，按 `device_model`（`HELLO` 尾部字符串）匹配；
> 找不到/未封存/损坏时**回退 `generic_v1_2`（caps = 0，不猜测任何动作）**，绝不拒连。

## 0. 三类文件各管什么

| 文件 | 位置 | 作用 | 缺省会怎样 |
| :--- | :--- | :--- | :--- |
| 设备 Profile | `config/profiles/<device_model>.json` | 机型能力：动作限幅、电机/舵机/底盘、遥测通道、共享 vs 本车参数、自整定 | 回退 `generic_v1_2`，仅保留 v1.2 功能 |
| 原因码表 | `config/reason/<模块型号>.json` | `CMD_STATE.reason` 的显示文案（含 `0x08/0x10/0x11/0x12`） | 显示「原因码 0xNN」，其余不受影响 |
| 遥测通道表 | `config/telemetry/<模块型号>.json` | v1.2 链路的 `ch → 名称/序列/单位`（**Profile 优先**） | 回退 `chNN.fK` |

> 注意 **蓝牙模块型号 ≠ 设备型号**：`BT24` / `HC-05` 描述的是**电台**（`telemetry/`、`reason/` 仍按它命名）；
> `device_model` 描述的是**车**（`profiles/`）。同一个电台可以接不同车。

## 1. Profile 文件键说明（`config.sample/profiles/<device_model>.json`）

`payload` 槽内的键（`_header` 由 `seal` 生成，勿手写；见 §3）：

```jsonc
{
  "profile_version": 1,                 // 结构版本，本文件为 1；更高版本会被拒绝而非猜测
  "device_model": "example_car_warman39", // 必须与 HELLO 尾部逐字节一致；可见 ASCII、≤32 字节、不含 / \ : 与 ..
  "display_name": "Example Car Warman39",
  "proto_ver": 259,                     // 0x0103
  "caps": 79,                           // 0x4F：设备“预期”上报的能力位（仅用于校验/展示，真正门禁取 HELLO 协商值）
  "business_types": ["car"],            // 复用既有 pdef 表（<模块>/car_primary.json 等）
  "action_timeout_ms": 250,             // 0x32..0x34 的 ACK 等待（ms）；缺省 250
  "telem_motion_threshold": 1.0,        // |measured| 超过此值视为“车动了”（第三段延迟）；缺省 1.0

  "telemetry_channels": [               // 空数组 = 继续用 telemetry/<模块>.json
    {
      "ch": 16,                         // 0x10；v1.3 固定 0x10=诊断、0x11=速度、0x12=10Hz
      "name": "diag",                   // 前端 store 用的稳定 slug（diag/motor/servo）
      "label": "链路与底盘总览",
      "rate_divisor": 2,                // 上报率 = max(1, rate / rate_divisor)
      "fixed_hz": null,                 // 固定频率（与 rate_divisor 二选一，如 0x12=10）
      "fields": [                       // 顺序即线上 f32 顺序，禁止重排
        { "key": "odom_x_mm", "label": "里程 X", "unit": "mm", "display_unit": "cm",
          "kind": "value", "decimals": 1 },
        { "key": "measured_v_mmps", "label": "实测速度", "unit": "mm/s",
          "kind": "measured", "decimals": 1 }   // kind 见下：value/setpoint/measured/counter/derived
      ],
      "notes": "yaw_deg 为编码器里程计推算"
    }
  ],

  "motors": [                           // 0x32 电机（按 motor_id 索引）
    { "id": 0, "name": "左轮", "kind": "wheel", "modes": [0, 1, 3], "unit": "mm/s",
      "limits": { "speed_mmps": { "min": -600, "max": 600 },
                  "position_mm": { "min": 0, "max": 0 },
                  "open_loop_pct": { "min": -100, "max": 100 } },
      "encoder_cpr": 1320, "inv_bit": 0 },

    { "id": 4, "name": "升降", "kind": "lift", "modes": [0, 2], "unit": "mm/s",
      // 升降只接受 停/位置；position 区间**写死到固件行程上限**，别留口子：
      // 越界下发不只是本次被拒，还会在固件里置位故障标志，影响后续动作。
      // 注意"位置"是**相对上电零点**的行程（固件 LIFT_ZERO_AT_POWERUP=1，上电即零点、
      // 回零状态位恒为 DONE），不是机械绝对高度 —— 标 UI 时别当绝对高度用。
      "limits": { "speed_mmps": { "min": -80, "max": 80 },
                  "position_mm": { "min": 0, "max": 253 },   // = LIFT_TRAVEL_MAX_MM（标定值）
                  "open_loop_pct": { "min": -30, "max": 30 } } }
  ],

  "servos": [                           // 0x33 舵机（按 servo_id 索引，0 = 铲斗）
    { "id": 0, "name": "铲斗", "unit": "deg",
      "request_deg":   { "min": 90, "max": 180 },  // 机械有效行程；超出由上位机与固件**钳位**（不是拒发）
      "soft_limit_deg":{ "min": 5, "max": 260 },   // 固件钳位，回包 clamped_deg 必须回写滑块
      "home_deg": 135, "max_duration_ms": 2000 }
  ],

  "chassis": {                          // 0x34 底盘
    "kind": "diff",                     // diff | mecanum（差速 mode=3 横移返回 1）
    "modes": [0, 1, 2],                 // 接受的动作；0=停 恒可用
    // 行程/角度上限是**上位机主动收紧的安全包络**：固件对底盘距离/角度不做静默钳位，
    // 只把 0 判为非法（回 1 Range，上位机已本地拒绝）。
    "max_distance_mm": 2000, "max_turn_deg": 360, "max_strafe_mm": 0,
    "speed_mmps": { "min": 30, "max": 300 },        // mode 1/3 的 speed，mm/s（min 是固件最小启动速度）
    "max_speed_mmps": 500,
    "rotate_speed_dps": { "min": 5, "max": 90 }     // mode 2 的 speed，deg/s —— 0x34 的 speed
                                                    // 一个字段两种量纲，故必须分模式声明；
                                                    // 声明了 mode 2 却不给这行会加载即判非法
  },

  "params": {                           // UID 档案跨机下发用
    "shared": ["LIFT_SPD_KP", "LIFT_SPD_KI"],           // 共享调参：可跨机广播，前端默认勾选
    "per_unit_calib": ["GYRO_BIAS_X", "BUCKET_ZERO"]    // 本车标定：默认跳过，避免带入他车零偏
  },

  "autotune": {                         // 自整定（面板与安全文案由此驱动）
    "enabled": true,
    "actuator": "lift",                 // chassis | lift → 确认框文案随之切换
    "motor_id": 4,
    "step_sizes": [30.0, 60.0], "step_hold_ms": 1500, "settle_ms": 800,
    "max_overshoot_pct": 50.0,          // 超过即 ESTOP 并回滚本轮（仅 RAM）
    "speed_loop":    { "kp": "LIFT_SPD_KP", "ki": "LIFT_SPD_KI", "kd": "LIFT_SPD_KD" },
    "position_loop": { "kp": "LIFT_POS_KP", "ki": "LIFT_POS_KI", "kd": "LIFT_POS_KD" },
    "soft_limit_mm": 150.0,             // 必须 ≤ 该轴 position_mm 上限（超出即加载判非法）；
                                        // 它是"发送前的门"，取值收益不高，重点是上面的零点前提
    "max_rounds": 4,
    "preconditions": { "wheels_off_ground": false, "homed": true,
                       "start_mid_travel": true, "soft_limit_guard": true }
  }
}
```

### `fields[].kind` 的取值与含义

| kind | 含义 | 前端用途 |
| :--- | :--- | :--- |
| `value` | 普通测量值 | 曲线/读数 |
| `setpoint` | 指令目标 | 与 `measured` 配对求误差（目标） |
| `measured` | 传感器反馈 | 与 `setpoint` 配对求误差（实际）；也是「是否运动」的判据 |
| `counter` | 自由计数器（模 `wrap_mod`，通常 `2^24`） | 计数值显示 |
| `derived` | 主机侧派生（如 `setpoint - measured`） | 直接展示 |

> **前端的闭环误差由前端计算**：同一通道内 `setpoint` 与 `measured` 成对时，前端绘制
> `error = setpoint − measured`（`<measured.key>.err`），**不占用线上通道**。

### 能力位 `caps`（`u32`）

| bit | 值 | 名称 | 门禁 |
| :--- | :--- | :--- | :--- |
| 0 | 0x0001 | `CAP_ESTOP` | `estop` (0x31) |
| 1 | 0x0002 | `CAP_MOTOR_CTRL` | `motor.ctrl` (0x32) |
| 2 | 0x0004 | `CAP_SERVO_CTRL` | `servo.ctrl` (0x33) |
| 3 | 0x0008 | `CAP_CHASSIS_DIFF` | `chassis.move` (0x34) |
| 4 | 0x0010 | `CAP_CHASSIS_MECANUM` | `chassis.move` (0x34)；与 bit3 至少一位置位 |
| 5 | 0x0020 | `CAP_IMU_GYRO` | 描述性：无则航向为编码器推算 |
| 6 | 0x0040 | `CAP_LIFT_AXIS` | 描述性：升降轴 |

> **能力位只来自 HELLO 协商结果**，Profile 里的 `caps` 仅用于期望值校验；真正是否放行动作由 HELLO 的
> 能力位决定（`caps = 0` 一律拒绝并回 `2004 REJECT_UNSUPPORTED_PARAM`）。Profile 与
> `gate/model/<模块>.json` 的限幅取**更严**的交集。

## 2. 新增机型的完整步骤

1. **确定 `device_model`**：运行固件后看 `HELLO` 尾部字符串（或上位机顶栏「详情」里的机型）。
   它必须满足：可见 ASCII、≤32 字节、不含 `/ \ :`、不是 `.` / `..`。
2. **写 `config/profiles/<device_model>.json`**：复制 `config.sample/profiles/example_car_warman39.json`
   作为模板，按其结构改 `payload` 槽（勿手写 `_header`）。
3. **（可选）原因码**：若新增了设备 `reason`，在 `config/reason/<模块型号>.json` 增补
   （v1.3 已登记 `0x08` 本地物理急停、`0x10` 编码器无反馈超时、`0x11` 升降堵转、`0x12` 升降超软限位）。
4. **（可选）遥测通道**：若 `profile.telemetry_channels` 为空（继续用 v1.2 电台表），
   在 `config/telemetry/<模块型号>.json` 维护 `ch → 序列/单位`。**Profile 的 `telemetry_channels` 优先**。
5. **封存**（必做，否则调用 `load_checked` 会回退 `generic_v1_2`）。
6. **重启 `bt-debugd` 并连接**：机型匹配成功即生效，无需重新编译或改前端。

## 3. 封存：`bt-debugd seal`

所有配置表（`pdef/`、`reason/`、`telemetry/`，v1.3 起**含 `profiles/`**）都必须由 `seal` 写入 `_header`
（`magic=BTDG`、`payload_len`、`crc32`）。手改后必须重新封存：

```bash
cd backend
# 处理整个配置目录（pdef/ + reason/ + telemetry/ + profiles/）
cargo run -p bt-debugd -- seal --config-dir ../config.sample

# 或只封存单个/多个文件
cargo run -p bt-debugd -- seal ../config.sample/profiles/<device_model>.json
```

- `*_primary.json` 会同时写出相同的 `*_backup.json`（双槽）。
- 篡改 / 未封存 / CRC 不符：`reason/`、`telemetry/` 回退显示（`原因码 0xNN` / `chNN.fK`）**不阻塞调试**；
  `profiles/` 则回退 `generic_v1_2`（caps = 0，动作全禁用）。
- 校验错误码：`3004`（校验和不匹配）/ `2008`（参数表不合法）。

## 4. 回退与容错（务必了解）

- **v1.2 固件 / HELLO 尾部畸形**（`proto_ver < 0x0103`、`model_len > 32`、尾部字节不足、
  含非可见 ASCII）：上位机按 `caps = 0`、`device_model = ""` 回退 `generic_v1_2`，**绝不拒连**；
  顶栏急停按钮可见但置灰，舵机页自动回退 `servo.set`。
- **未知机型但带能力位**：按保守默认限幅（开环 ≤ ±20%、速度 ≤ 200 mm/s），并与门禁取交集，同时提示条告警。
- **双闸门**：任何 `0x31..0x34` 的放行 = `HELLO 能力位` ∩ `Profile 限幅` ∩ `gate/model/<模块>.json`，
  三者取更严；无交集即拒绝。

## 5. 为什么“不新增代码即可接入”

- 机型的所有差异（能力、限幅、单位、通道、执行器、自整定参数、共享/本车参数）都表达在
  `profiles/<device_model>.json` 里；上位机启动或收到 `HELLO` 后按 `device_model` 查表。
- 前端不硬编码任何机型名：标签/单位/通道来自 `hello.profile` 与 `telemetry_meta`，
  误差由 `kind` 配对在浏览器计算，整车换算按 `display_unit`。
- 因此接入新机型的动作只有：**新增一个 JSON + `seal` + 重启**。只有当出现**新的字节级命令/字段**
  （超出附录 A）时才需要改代码——那要先改协议附录 A 与 WS 契约。
