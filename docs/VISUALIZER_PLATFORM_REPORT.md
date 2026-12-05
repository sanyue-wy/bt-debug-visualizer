# 上位机平台化改造交付报告（v1.3 / `feat/platform-v13`）

> 交付标签：**`visualizer-platform-ready`**
> 基线：`feat/bt24-ble-link@b072cef` → 分支 `feat/platform-v13`
> 固件侧金样出处（**逐字记录，勿改写**）：`source_tag = btdbg-sdk-ready`，
> `source_sha = e15ab975c0c23856c386636ba815d5b37a028fae`（20 帧，见 `docs/v13_golden_frames.json`）
> 字节层真相源：`docs/appendix-a-draft.md`（首行 marker
> `> btdbg-proto: 0x0103; estop: 0x31; local_estop_reason: 0x08`）
> WS 层真相源：`docs/ws_v13_contract.md`（Wave 1 冻结，Wave 3 经本报告记录的两次修正）

---

## 1. 结论

平台化改造**已完成并通过全量门禁**：协议层 `0x31..0x34` 动作、HELLO 尾部能力位协商、
配置驱动的 `ActiveProfile`、遥测通道优先级、双传输急停优先、AutoTuner 纯状态机，
以及前端顶栏急停 / 三段延迟 / 舵机双模 / 能力驱动工作台，全部落地并接线。

- 26 个提交（Wave 1 串行 7 + Wave 2 四路并行 11 + Wave 3 集成与修正 8），全部经 `--no-ff` 合入。
- 交付后另有 **2 个固件对表修正**提交（升降模式声明与整定识别模式前置拒绝、底盘速度上限对齐
  固件常量，详见 §5.5），标签 `visualizer-platform-ready` 已指向含这两项的最终提交。
- 全量门禁：`cargo test --workspace` 31 个测试目标全绿；`cargo test -p bt-debugd --test interop_golden`
  12/12；`cargo clippy --workspace -- -D warnings` **0 warning**；`cd frontend && npm run build`
  （含 `vue-tsc`）**0 error**。
- **未验证项（必须人工完成，见 §7）**：真机 BLE 延迟实测、8 小时长稳、真机 v1.3 正向路径
  （`caps > 0` 的实机动作）、硬件上的整定收敛。

---

## 2. 交付物一览

### 2.1 后端

| 位置 | 内容 |
| :--- | :--- |
| `backend/crates/protocol/src/lib.rs` | `0x31..0x34` 编解码、HELLO 尾部（caps/机型）解析与畸形尾部回退、caps 位图与 `caps_allow`/`required_caps`、动作类别谓词、遥测通道常量、reason 码、计数器 mod 2²⁴ |
| `backend/crates/pdef/src/profile.rs` | `ActiveProfile` 全量结构 + `load_for`（缺文件/未封存/被篡改/机型名不安全 → 一律 `generic_v1_2`）、`validate`、`effective_limits` |
| `config.sample/profiles/*.json` | `example_car_warman39.json`、`generic_v1_2.json`（均由 `bt-debugd seal` 以 BTDV 信封封存，见 §5.4） |
| `config.sample/reason/generic.json` | 新增 reason 表回退（含 `0x08/0x10/0x11/0x12`） |
| `backend/crates/gate/src/motion.rs` | `0x32..0x34` 限幅：Profile ∩ gate 取更严，未声明执行器/未接受 mode/无交集一律拒绝 |
| `backend/crates/session/src/ops.rs` | 五个动作方法 + `telemetry_window` + 双速 PING 保活 + 三段延迟；限幅统一走 `gate::motion`（fail-closed） |
| `backend/crates/session/src/autotune.rs` | `MotionTuner` 配置驱动状态机（FOPDT 拟合 + SIMC 整定、超调/反馈/软限位中止与回滚） |
| `backend/crates/transport/src/{lib,ble}.rs` | SPP 读写线程拆分；SPP/BLE 急停最高优先级通道（插队 + 清空排队运动帧） |
| `backend/bin/bt-debugd/src/{host,server,pipeline,session,configmap,v13}.rs` | Wave 3 集成：Profile 加载、动作路由、事件、保活、AutoTuner 运行、`v13.rs` 唯一视图构造点 |

### 2.2 前端

| 位置 | 内容 |
| :--- | :--- |
| `frontend/src/types/protocol.ts` | `ProfileView`/`ActionView`/`LatencyView`/`TelemetryMetaChannel` 等 v1.3 类型（camelCase，镜像 `ActiveProfile`） |
| `frontend/src/stores/device.ts` | v1.3 状态与动作封装；`capsAllow(cmd)` 作为前端 `0x31..0x34` 唯一发送点 |
| `frontend/src/App.vue` | 顶栏急停（不可用时可见但置灰）、纯 PING RTT + 三段延迟、`linkType`/`linkName`、未知机型保守限幅提示、急停红条 |
| `frontend/src/views/ServoView.vue` | **单一舵机页双模**：有 `CAP_SERVO_CTRL` 走 `servo.ctrl`（30–50 ms Latest-Wins、`clampedDeg` 回写），否则回退 `servo.set`（`SERVO1..8_ANGLE`） |
| `frontend/src/views/WorkbenchView.vue`（新） | 能力驱动工作台：Profile/遥测通道/单电机闭环（复用 `LiveChart.vue`）/整车/**升降手控**/UID 档案/AutoTuner 面板；零机型硬编码 |
| `frontend/src/utils/ids.ts`（新） | 操作号（1 起：底盘 1–4、升降 5、舵机 1）→ 线缆号（0 起）的 UI 层换算；协议/金样/后端一个字节不动 |
| `docs/ADD_NEW_DEVICE.md`（新） | 新增机型「只加配置不改代码」的完整步骤 |

---

## 3. 关键设计决定（承接提示词与契约）

1. **能力位门禁只有一个发送点**：`protocol::caps_allow` / `Session::supports()`；能力位**只来自 HELLO 协商**，
   不来自 Profile、不来自 UI。`caps = 0`（v1.2 或畸形尾部）时 `0x31..0x34` 一律拒绝。
2. **非幂等控制**：`0x32..0x34` 走 `RequestClass::Action` + `max_attempts = 1`，ACK 超时取
   `profile.action_timeout_ms`；超时**只报不确定**（"可能已执行"），绝不自动重发。
3. **ESTOP 幂等**：`0x31` 走最高优先级通道（传输层插队并清空排队运动帧），100 ms × 5 重发，
   主机 actor 还会把**已排队但未开始**的命令后移，使急停不被它们挡住。
4. **PING 双速保活**：空闲 2000 ms / 运动 400 ms，与动作 ACK 计时完全独立；纯 RTT 只用 PING。
5. **限幅 fail-closed**：`Profile ∩ gate` 取更严；未知机型按保守上限（开环 ±20%、速度 ±200 mm/s）
   **并仍与门禁取交集**；未声明执行器 / 未接受 mode / 无交集 → 拒绝（2002 / 3002），绝不原值放行。
6. **v1.2 回退**：畸形/缺失 HELLO 尾部 → `caps = 0` + 告警，**绝不拒连**；
   顶栏急停按钮保持可见但置灰（运行截图见 §6.3）。
7. **遥测通道优先级**：`profile.telemetry_channels` > `config/telemetry/<蓝牙型号>.json`。
8. **执行器安全前置条件**：底盘整定须确认"车轮离地"；升降整定须"已回零 + 行程中部 + 正反交替 + 软限位即停"；
   任一超调 > `max_overshoot_pct` 或反馈中断即 ESTOP 并回滚；**中止轮的参数不可提交**（见 §5.3）。
9. **单位**：线上统一 `mm / mm/s / mm/s² / deg / ms / %`；`cm` 只在 UI（`displayUnit`）。
10. **封存与审计**：所有配置表（含 `profiles/*.json`）由 `bt-debugd seal` 写 `_header`；
    篡改/未封存 → 拒载并回退 `generic_v1_2`；所有变更类请求写 `target: "audit"` 日志。

---

## 4. 契约修正（Lead 决定，已进 `docs/ws_v13_contract.md`）

Wave 2 的证据推翻了 Wave 1 冻结文本里的三处，已按流程修正：

1. **能力位拒绝码：`2008`/`3002` → `2004`**。`errors` 表里 `2008` 是「参数元数据表不合法」、
   `3002` 是「违背门禁规则」，都不表示缺能力位；既有码中唯一语义贴近的是
   `2004 REJECT_UNSUPPORTED_PARAM`（T2 按此实现，Lead 复核后改契约而非改实现）。
   未新造任何错误码。
2. **`estop` 的 `ok`**：契约承诺"已发出即 `ok: true`"。`session` 层对无应答返回
   `ok = false` + `unconfirmed = true`（"可能已执行"），**由宿主/WS 层对 ESTOP 特判**渲染为
   `ok = true` 并附 `source`。宿主侧写成"提升已发出状态"（`ok || unconfirmed`），不是无条件置真。
3. **`autotune.status` 形状**：以实际冻结的 `session::TuneStatus` 为准
   （`fitted` 是数组、`phase` snake_case、另有 `stepIndex/abort/message`），不是契约摘要里的
   `fitted?: {kp,ki,kd}`。T4 前端两种都兼容，Lead 更新契约。

---

## 5. Wave 3 集成与自查

### 5.1 已接通的路由

新增请求：`estop` / `motor.ctrl` / `servo.ctrl` / `chassis.move` / `telemetry.subscribe` /
`profile.get` / `autotune.{start,status,cancel,commit}`，全部经主机 actor 单线程串行化（同一时刻只有一个
设备请求在飞）。既有 `link.*` / `device.presets.*` / `device.relaunch` / `servo.set` / `param.*` /
`pset.*` / `flash.save` / `calib.zero` / `perf.*` / `debug.*` / `config.table` 逐字段保持兼容
（`config.table` 只**追加** `telemetryMeta`/`profile`）。

新增/追加事件：`action`、`latency`、`estop`（`host` / `device` 两种来源，后者由 `CMD_STATE` 的
`0x02/0x07/0x08/0x10/0x11/0x12` 派生）、`profile`、`telemetry_meta`；`hello` 追加
`caps/deviceModel/capsFallback/capsWarning/profile/telemetryMeta/linkType/linkName`；
`link` 追加 `linkType`/`linkName`（由 `LinkSpec` 判定，不让前端猜）。

鉴权沿用既有 HttpOnly Cookie（`btdv_token`）+ Origin 白名单，未因 v1.3 放宽。

### 5.2 新增 `backend/bin/bt-debugd/src/v13.rs`

WS JSON 视图的**唯一构造点**（`ActionView`/`ProfileView`/`telemetry_meta`/`estop`/`autotune.status`）。
其中包含 `snake_case → camelCase` 转换：`ActiveProfile` 是**文件**格式（保持 snake_case，
由 `bt-debugd seal` 写、`load_checked` 读），WS 层按契约输出 camelCase——两套命名不再互相渗透。

### 5.3 后台安全审查的 6 条发现：处理结果

自动安全审查针对本次新增代码提出 6 条，**5 条已修、1 条部分修并记录残余**（提交 `536c162`）：

| # | 发现 | 处理 |
| :--- | :--- | :--- |
| 1 | 动作参数 `unwrap_or(0.0)` 静默补零、未拒非有限值 | 已修：`target`/`value`/`speed` 必须存在且有限（`1e400` 会被解析成 `inf`，故先判 `is_finite`），缺失即 `bad(..)` |
| 2 | 未声明 `servoId` 走 `_ => Ok(angle)`（放行） | 已修：统一走 `gate::motion::effective_servo_limit`，未声明即拒绝 2002 |
| 3 | 未声明 `mode` 走 `_ => target`（绕开限幅） | 已修：统一走 `gate::motion::effective_motor_limit`，未接受即拒绝 2002；未知机型改保守上限 |
| 4 | ESTOP 的 `ok` 被无条件置真 | 已修：改为"已发出"判定（`ok \|\| unconfirmed`），`unconfirmed` 照常随包下发 |
| 5 | 允许把**已中止**整定的参数提交（含写 Flash） | 已修：只有 `TunePhase::Done` 可提交；`Aborted`（超调/反馈中断/软限位/取消）拒绝提交 |
| 6 | 急停可能排在已排队命令之后 | 部分修：actor 收到 `Estop` 时把**已排队未开始**的命令移至队尾、急停先发；**残余**：正在飞的那一条无法抢占，其等待上限为 `profile.action_timeout_ms`（默认 250 ms）。彻底抢占需要可取消的 in-flight 请求，属后续工作 |

> 附带修正：`session` 内三处自实现 clamp 已删除，全部收敛到 T1 的 `gate::motion`（这也是铁律 5
> "Profile ∩ gate" 的**唯一**实现处）。此前 generic / 未知机型与未声明执行器会**原值下发**，
> 属真实安全缺口，非仅风格问题。

### 5.4 封存验证

`profiles/` 已纳入 `bt-debugd seal`。验证方式：把 `config.sample` 复制到临时目录后重新封存，
`diff -rq` **无任何差异** ⇒ 仓库内 `profiles/*.json` 与 `reason/generic.json` 的 BTDV 头与 crc32 正确，
真机上报 `example_car_warman39` 时能真正加载（不会静默回退 generic）。

同时修正 `pdef/src/profile.rs` 中把 magic 写成 `BTDG` 的注释与一处测试（实为 `store::MAGIC = "BTDV"`）。

### 5.5 固件钳位真相表对齐（来源：固件会话 `car`，`port_example_car.c` 为准）

交付后与固件侧逐条对表（真机钳位规则），**动作路由、`mode` 语义、舵机钳位、错误码分层一致**；
另有三处需要修正/记录的差异：

1. **升降 `motor 4` 只接受 `mode ∈ {0(停), 2(位置)}`**，`1/3` 一律回 `2 (Unsupported)`；而样例
   `config.sample/profiles/example_car_warman39.json` 原先声明 `[0,1,2,3]` —— 声明了固件不会
   接受的模式。**注意这不是"两边都符合协议"**：`docs/appendix-a-draft.md`（= 冻结协议
   `protocol-v1.3.md` 的逐字同步）§3 原文声明升降支持 `0/1/2/3`，**偏差在固件侧**，待裁定
   （补固件 or 修订协议）—— 上位机按**固件实际行为**收敛，把固件不会接受的模式发上线缆才是错的。
   协议原文另有两处同样未被固件实现（升降"未回零仅许向下"的门、`0x11`/`0x12` 运行期保护），
   已在附录增加"上位机对表备注"逐条对照，见 §6.4 与附录。
   已改为 `[0,2]` 并同步 `pdef` 的规范样例（同一 payload 的另一份拷贝），重新封存
   ——连同本节的底盘速度/最小速度修正与 §5.6 的转向包络，**最终**为
   `payload_len=4224 / crc32=0x9c2c30ff`，`ActiveProfile::load` 正常加载（`gate` 与 `pdef` 的
   测试直接加载/校验该文件，已复跑）。连带效果正确：`gate::motion` 与能力驱动的工作台据此
   只放行 停/位置。
2. **升降整定的识别模式 fail-closed 前置拒绝**。`MotionTuner` 的辨识阶跃恒定用 `0x32 mode = 1`
   （速度），升降不接受该模式 ⇒ 真机上第一帧即被拒，run 会在**已经下过指令之后**中止。现改为在
   `MotionTuner::new` 就拒绝（`2007`，理由点名 `mode = 1`），且识别模式收敛为单一来源
   `identification_mode()`（`emit_step` 发射与前置检查同源，不会各自漂移）。新增两条测试：
   `autotune::tests::preconditions_refuse_with_2007` 的执行器用例，以及
   `v13_actions::shipped_profile_lift_is_position_only_and_its_tune_is_refused_up_front`
   （直接读**已封存的**样例 Profile，断言升降 `modes == [0,2]` 且 `new` 前置拒绝）。
   **位置模式（`mode 2`）辨识尚未实现**，见 §7。
3. **舵机越界是"钳位"而非"拒绝"**：固件把请求角钳到机械有效行程（**标定后 `[90,180]`**，原为 `[0,270]`）并以 `clamped_deg` 回读；
   上位机 `servo_request_angle` 同样钳位为上限、UI 采用回读值，与 `pdef` 注释
   「Firmware clamp; the device answers with `clamped_deg`」一致 —— **双方同向，无需改动**。

`car` 的两条口径确认，均已在实现中成立：

- **`2002 / 3002` 只留在上位机本地、不上线缆**：二者是宿主侧拒绝码（限幅/门禁拒绝），
  `v13_actions::caps_zero_rejects_all_four_actions_without_sending_bytes` 断言 `h.sent() == 0`，
  §5.3 #2/#3 的 fail-closed 拒绝同样在发送点之前返回。
- **`action_timeout_ms`（默认 250 ms）与固件 1500 ms 看门狗不是一层**：前者是主机侧非幂等动作的
  **ACK 等待**上限（超时只报"可能已执行"，绝不重发）；后者是固件对**指令间隔**的看门狗。两者
  不可互相替代，报告中不再混称。

**轮速：两个 1000 不是同一个量**（`car` 给出了常量出处，所以这不是偏好取舍，是事实修正）：

- `AT8236_SPEED_LIMIT = 1000`（`at8236.h:24`）是**驱动板硬件上限**，只在 **0x32 单轮**路径做门
  （越界回 `1 Range`），不经过底盘层。
- `CHASSIS_V_MAX_MMS = 400.0f`（`app_config.h:247`）是**底盘设计上限**：`chassis_motion.c:225`
  对 `0x34` 直接 **clamp 到 400 并返回 `0`（接受）** —— 即 **0x34 的速度是静默钳位，不是拒绝**。

据此把样例 Profile 的**底盘** `speed_mmps.max` / `max_speed_mmps` 由 `1000` 改为 **`400`**
（原先既不符合固件设计常量，也与同一文件里的单轮 400 不自洽；改后 UI 滑杆上限即等于实际生效
上限，不会出现"设定 1000、真机按 400 跑"的错配）。**单轮 ±400 保留不动**：固件在 `0x32` 上
并不存在 400 这个约束（板级上限才是 1000），±400 是上位机主动收紧的安全侧包络，属有意为之，
不是机型能力上限。

**底盘最小速度：`50 → 30`**（同为固件常量）。固件有最小速度下限且**同样是静默钳位**
（回 `result=0`）：`CMOTION_MIN_V = 30.0f` mm/s（`chassis_motion.c:17`，注释"低于此速度不启动,
防死区里打转"，用于 `ChassisMotion_MoveStraight` 入口与速度规划）。profile 的 `min: 50`
方向对、数值不对；**改成 0 反而更糟** —— 固件仍会把 <30 抬到 30 并回 `result=0`，于是
"UI 显示 0、真机跑 30"，正是要消掉的错配。已设 **30** 对齐常量。

**同一字段的另一处量纲问题**（`0x34` 的 `speed` 随 `mode` 变）见下一节 §5.6。

### 5.6 `0x34` 一个字段两种量纲：按模式拆分包络（已修）

`car` 指出：`port_on_chassis_move` 把 `speed` 原样传给固件，而两个运动族拿它当不同的量 ——

| mode | 固件入口 | `speed` 量纲 | 固件下限 / 上限 |
| :--- | :--- | :--- | :--- |
| 1 前后 | `ChassisMotion_MoveStraight` | **mm/s** | 30 (`CMOTION_MIN_V`) / 400 (`CHASSIS_V_MAX_MMS`) |
| 2 原地转 | `ChassisMotion_Turn` | **deg/s** | 5 (`CMOTION_MIN_W`) / 90 (`CHASSIS_W_MAX_DPS`) |

修法（profile 驱动，不硬编码机型）：

1. **`ChassisProfile` 新增 `rotate_speed_dps`**（deg/s，`Option`）：一个 `Option` 表达"该机型
   是否声明了转向速度包络"。声明了 mode 2 却不给这一行 → **加载即判非法**（回退 `generic_v1_2`
   并告警），而不是把 mm/s 的包络套到 deg/s 字段上。
2. **限幅仍只有一处实现**：新增 `gate::motion::effective_chassis_speed_limit(profile, mode, gate)`
   ——按 mode 选族别（1/3 → `speed_mmps`，2 → `rotate_speed_dps`），再与门禁取交集；未声明的
   模式/区间一律**拒绝**（新变体 `MotionDenied::SpeedNotDeclared` → `2002`，`Display` 里点明
   两种量纲）。`session::clamp_chassis_speed` 随之从"无 mode 参数、缺声明时原值放行"
   （fail-open）改为经该函数**统一收紧**。
3. **未知机型**取对称保守上限 `UNKNOWN_MODEL_MAX_TURN_DPS = 45.0` deg/s（对称 ⇒ 绝不会把
   未知机型的转向"加速"上去），与既有的 ±200 mm/s 同源。
4. **前端**`WorkbenchView` 的整车面板拆成「直行距离/直行速度」与「转向角度/转向速度」两组
   （`value` 也一样随 mode 变），单位分别标注 mm(mm/s) 与 deg(deg/s)；某模式未声明包络时
   该按钮**置灰**（UI 与门禁同向 fail-closed）。
5. `docs/ws_v13_contract.md` 的 `chassis.move` 行写明该口径；`docs/ADD_NEW_DEVICE.md` 的
   chassis 样例补上 `rotate_speed_dps`（并修正该文里两处旧错：`speed_mmps.min` 负值不合
   `validate`、能力位拒绝码应为 `2004` 而非 `2008`）。

测试：`gate::chassis_speed_envelope_follows_the_mode_not_one_shared_range`、
`chassis_speed_intersects_the_gate_and_refuses_an_empty_overlap`、
`undeclared_rotation_speed_is_refused_not_guessed`、
`unknown_chassis_rotation_speed_is_symmetric_and_conservative`；
`session::v13_actions::chassis_speed_is_bounded_per_mode_by_its_own_unit_envelope`
（在**线缆字节**上断言 mode 2 的 400 被钳到 90、mode 1 的 400 原样保留）。

### 5.7 第三轮对表：`value` 量纲、升降行程与两个"看起来像 bug"的行为

`car` 按固件逐条确认后，本轮又收敛了三处：

1. **`0x34` 的 `value` 量纲**：`mode 1` = **距离 mm 带符号**（负 = 后退），`mode 2` = **角度 deg
   带符号**；`mode 3` 差速底盘直接回 `1 Range`。与 §5.6 对 `speed` 的结论一致 —— 上位机按
   同一口径处理（前端已拆成 直行距离 / 转向角度 两组）。
2. **运动模式的 `value = 0` 是非法目标**：固件对 `MoveStraight`/`Turn` 只把 `== 0.0f` 判为非法
   （回 `1 Range`），其余原样进 `CMotion_Begin`。已本地拒绝（新变体
   `MotionDenied::ZeroMovingValue` → `2002`，理由提示改用 `mode 0`），前端对应按钮置灰；
   `mode 0`（停）的 0 目标照常放行。
3. **升降行程写死到固件上限**：`0x32 motor_id=4 mode=2` 走 `Lift_SetHeight`，超出 `[0, 253]`
   回 `1 (Range)` **并且会置位 `LIFT_FAULT_RANGE` 故障标志**（`lift.c:211`）—— 越界下发不只是
   本次被拒，还会留下故障状态影响后续动作。样例 Profile 的升降 `position_mm` 由 `{0,300}`
   收到 **`{0,253}`**（= `LIFT_TRAVEL_MAX_MM`，2026-12-02 标定值），与其配套的 `autotune.soft_limit_mm` 原为 `300`
   （**高于行程上限 ⇒ 保护永不触发**）一并收到 `200`；并新增 `validate` 规则：
   `autotune.soft_limit_mm` 超出目标轴行程上限即**加载判非法**，避免复发。

**底盘行程是上位机包络，不是固件约束**：固件对底盘距离/角度**不做任何静默钳位**（全仓无作用于
底盘的行程上限常量）。`chassis.max_distance_mm / max_turn_deg` 属上位机主动收紧的安全包络，
与单轮 ±400 同类，报告与 `ADD_NEW_DEVICE.md` 均已按此标注，不写成"真机能力上限"。

**升降位置的零点语义（`car` 补正，务必与真机验证一起看）**：固件 `LIFT_ZERO_AT_POWERUP = 1`
（`app_config.h:220`）⇒ **上电位置即零点**，并且**该配置下固件在任何路径都不回零**：
`App_BeginHoming` 整个函数被 `#if` 编译掉，比赛起跑分支直接打
`"[app] START | zero at powerup, skip homing"` 后进入 `APP_RUN`，`debug.c` 自检层同样跳过。
设计意图是"**设置阶段由队员把平台放到最低再上电**"。
（更正：此前记录的"回零机制在起跑/自检时会真回零"是错的，`car` 已撤回。）
因此 `0x32 motor_id=4 mode=2` 直接调 `Lift_SetHeight`、不经过回零、也不检查
`Lift_GetHomingState()`；而该状态位在当前配置下 `lift.c:99` 就把状态置为 `LIFT_HOMING_DONE`
——**不是"检查通过"，是这个检查没有分辨力**。因此：

- `[0,253]` 是**相对任意原点**的区间，"100 mm"相对的是上电那一刻（除非此前刚跑过起跑/自检回零）；
- 上位机侧对应的动作是：**UI 把升降位置标为"相对上电零点的行程"而非绝对高度**，并要求
  **上电前把平台放到机械最低位置**（已写进升降手控面板、整定确认框与契约行）；真机验证位置
  指令时，零点就是那次上电的位置 —— 本配置**没有"先跑一次回零"这条路径**（旧记录有误，已更正）；
- 200 是**含端点**合法（`>200` 才置 `LIFT_FAULT_RANGE`），故软限位留 200 本身安全；`car` 明确
  "软限位取多少不是主要矛盾"（它只是发送前的门），真正要紧的是上面的零点前提；
- 另有一处**运行期**越界检查（`elevating.c:251`，超过 200 + `ELEVATING_LIMIT_MARGIN_MM` 也置
  故障），闭环过冲可能触发，与发送侧的门是两回事 —— 列为待整定设计确定。

**这些偏差与 v1.3 动作通道的适用范围**（`car` 核实，供裁定优先级）：**整条 btdbg 通道只在
`DEBUG_VISION_ENABLE == 1` 时编译**，而 `RUN_MATCH` 下该宏被 `#error` 强制为 `0`（`Match` preset
里 `nm | grep -i btdbg` 为空）。即上文三处协议/固件偏差、以及 `0x31..0x34` 这套动作通道，都属于
**台架/调试面**，**进不了比赛固件**。两点推论：① 裁定的紧迫性远低于业务逻辑缺陷；
② §6.4 的"真机 v1.3 正向路径"验证**必须在调试构建上做**（比赛固件不含该通道，刷上去也测不到）。

**两个会被误当成 bug 的行为**（测试与现场须知）：

- **`timeout_ms = 0` 不是"不限时"，是自动估算**：`CMotion_EstimateTimeout` =
  `(|target| / |speed|) * 2 + 2 s`，上限 **60 s**，速度 ≤ 0 时兜底 15 s。已修正
  `docs/ws_v13_contract.md` 里原先写成"一直执行到停止指令/看门狗"的那一行（**那行是错的**），
  UI 的超时输入加 `min=1` 并在填 0 时提示。
- **`FB_GUARD_EN == 1` 且 300 ms 无编码器帧增长 → 急停 + 推 `CMD_STATE(FAULT, 0x10)`**：
  慢速、被挡、顶死时会"走一半自己停了并报 `0x10`"，**是设计行为不是故障**（reason 码上位机
  已按 §2.1 的 reason 表渲染）。现场测试不要当成 flaky。

---

### 5.8 实机联调（2026-12-02，Example_Car + DX-BT24）

第一次接真机跑通全链路，**主机侧全部就绪，固件侧发现并修了多处问题**（固件修复由 `car`
会话完成，此处只记录主机侧结论与联调事实）。

**主机侧在这轮联调中修掉的问题**

| # | 问题 | 处理 |
| :--- | :--- | :--- |
| 1 | 参数表与固件完全不重合（旧表 `POS_KP/SPD_KP/SERVO1..8_ANGLE` vs 固件 `LIFT_POS_*/LIFT_SPD_*/CHASSIS_*/SERVO_MIN/MAX_DEG` 等） | 按固件定义重建 `pdef/BT24`，现 **26 项**（含 `LIFT_ZERO`、`MOTION_STATE`、`MOTION_TARGET` 三个联调新增项）；门禁规则同步重写为 **16 条** |
| 2 | 空闲保活 2000 ms 长于固件 1500 ms 指令间隔看门狗 | 改为 **1000 ms**（`3de8cb6`）；契约原值 2000 ms 记为已知偏差。2026-12-05 联调发现单次 PING 丢失仍会凑出 2000 ms 空档并误触发 `0x07`，再收紧到 **700 ms**（一次丢失 1400 ms < 1500 ms）；固件门限保持 1500 ms 不变 |
| 3 | 急停后**重放**排队中的运动指令（会重新驱动车），且请求悬挂让 UI 看起来卡死 | 急停时**丢弃**排队运动指令并立即给调用方返回错误，只保留只读请求 |
| 4 | 整定器时钟混用（节拍用主机 epoch、样本用设备 uptime）导致所有样本被判过期 | 统一用设备时钟（`telemetry_tick`） |
| 5 | 进入运动态时保活未重新定时，首个 PING 晚于固件看门狗 | `Keepalive::set_motion_at`，进入运动态立即按 400 ms 武装 |
| 6 | 链路被占死：换链路时未 `disconnect()` 旧 transport（单连接模块停止广播）+ 并发连接各起一次扫描 | 换链路先断开旧链路；连接请求串行化（重复返回 2010） |
| 7 | PID 页无数据源（未订阅 `0x11/0x12`）、读数 chip 杂乱 | 页面自动订阅；重排为「左侧可折叠参数 / 右侧目标+实测两条曲线」 |
| 8 | 升降缺少手动速度与对零入口 | 升降手控增加「目标速度（`mode 1`）」与「设当前为零点（写 `LIFT_ZERO=1`，回读确认归 0）」 |

**固件侧在这轮暴露、由 `car` 修复的问题**（供交接追溯）：`BtDbg_Init` 的 use-after-return
导致开机 HardFault；`0x11` 固定报 motor 0（改为跟随最近一次 `0x32`）；`FB_GUARD` 300 ms
窗口过紧（放宽到 800 ms）；执行器默认禁用导致 `0x34` 被接受却不动作；`$spd` 与 `$pwm`
符号相反且反馈符号被重复取反；`$wdiameter/$mline` 被驱动板持久化导致后续不动作（需
`$flash_reset` 恢复出厂）；单轮测试期间停掉底盘节拍导致**停车指令永远发不出去**。

**联调结论（截至 2026-12-02 22:20）**

- **可用**：BLE 连接/HELLO（`caps=0x4F`）、Profile 加载、26 项参数读写、遥测订阅与曲线、
  舵机（`0x33`，`clampedDeg` 回读）、升降速度模式（`0x32 mode=1`）、升降对零（`LIFT_ZERO`）。
- **未通过（固件侧未解决）**：整车 `0x34` 的**停车**（状态机回 IDLE、`mode=0` 均无法让驱动板
  停下，实测 odom 一路涨到 3.2 m）、定长到位判定、端口级超时落地、速度幅值标定（实测约 5.9×）。
- 因此**“整车定长运动”与“按里程回放”尚不可用**；运动录制/回放面板已就绪，等固件修复后即可验证。

**结论性风险提示**：在固件确认“能停”之前，禁止在车上做整车运动测试 —— 当前版本
停止指令不生效，属失控风险。

### 5.9 车端边界修复后的上位机闭环适配（2026-12-03）

车端（`Example_Car`，基线 `2482b53`，修复尚未提交）修了 `0x34 timeout_ms=0` 与
`CMOTION_FAULT` 两处边界；本轮只做上位机最小适配与浏览器闭环验证，**协议格式与原因码未改**。

**主机侧改动**

| # | 问题 | 处理 |
| :--- | :--- | :--- |
| 1 | UI 把 `0x34 timeoutMs=0` 标注为"固件自动估算"，输入框 `min=1` | 输入框允许 0；文案改为"不设端口 deadline，运动层默认 15 s；不是不限时"。后端本就原样下发 0，`v13_actions` 已有 `timeout=0` 用例 |
| 2 | `0x07`（链路看门狗 / 软超时）被当作派生急停弹红条 | `is_estop_reason` 移除 `0x07`：软停只回 `IDLE`、不锁存；红条只留给 `0x02/0x08/0x10..0x12` |
| 3 | `0x10..0x12` 故障锁存时 `ESTOP_RESET` 被门禁和状态权限挡住（2003），复位按钮实际不可用 | 门禁：通用 `write-states` 增加 `fault`；BT24 增加 4 条"非 fault"组基线（位置环/速度环/升降/底盘），其余参数包络不变；`ESTOP_RESET` 规则允许 `idle+fault`。校验层：`fault` 只对 `ESTOP_RESET` 开窄例外，`self_test/calibrating/disconnected` 仍全禁 |
| 4 | 复位成功后顶栏红条不消失 | `clearEstopLatch` 在写成功后 `dismissEstop()` |
| 5 | 红条文案不区分故障与急停 | `reason >= 0x10` 显示「故障锁存」、「设备上报」，并提示需在「整车」复位 |

**浏览器验证（ego-browser，模拟固件 + `debug.inject_l2` 注入 `CMD_STATE`）**

| 场景 | 结果 |
| :--- | :--- |
| `CMD_STATE(IDLE, 0x07)` | 顶栏显示 `已连接空闲 · 通信超时保护停车`，**不弹**红条 |
| `CMD_STATE(FAULT, 0x10)` | 红条「故障锁存」+ `设备上报` + `运动已锁存，需在「整车」点「复位急停」` |
| 故障态点「复位急停」 | `ESTOP_RESET 已下发，回读 1`，红条消失 |
| 再接 `CMD_STATE(IDLE, 0x00)` | 顶栏回到 `已连接空闲`，无红条 |
| `0x34` 超时输入 0 | 输入框保持 0，文案显示新的 timeout=0 语义 |

**阻塞项**

- 模拟固件只实现 v1.2，不响应 `0x31..0x34`（HELLO `proto_ver=0x0100`、无 caps 尾），因此
  浏览器无法点发 `0x34` 做真实动作闭环；`timeout=0` 的下发字节由 `v13_actions` 集成测试覆盖。
- 实机仍需按车端说明重烧开启 DebugVision 的 Debug 固件（`-DBTDBG_FORCE_VISION=TRUE`），
  并在车辆架空、急停就绪、用户现场许可下验证：运动中 1500 ms 喂狗、DONE→IDLE、
  `0x10` 锁存与显式复位。**本轮未做任何硬件验证。**
- 已知未修（按车端兼容性红线）：`0x32` 单轮 `mode 1/3` 传 `timeout_ms=0` 仍会关闭
  `port_fb_guard`，不属本次修复范围。
- 主机在动作 ACK 后保持 400 ms 运动节拍，直到下一次停止/急停，**不随 DONE 自动退回**。
  固件在 `NotifyMotionDone()` 时解除看门狗，之后 PING 不会重新武装它，因此不影响
  DONE→IDLE；本轮未加“按状态回退”逻辑，避免在拿不到可靠 `Running` 状态时降低喂狗余量。

### 5.10 上位机与 Example_Car 新固件语义对齐（2026-12-04）

本节为后续修订，不覆盖前节的历史测试记录；当语义冲突时，以本节及
[联调契约](firmware-alignment.md) 的 2026-12-04 定义为准。保持既有 JSON 字段与字节帧结构不变。

- 运动 ACK 表示接受，不是物理完成；`STATE(4)` / `BUSY(9)` 不自动重发，结果未知不显示为“未执行”。
- `0x34 timeout=0` 按距离 / 速度自动估时；`reason09` 为 IDLE 软超时、不锁存，区别于通信保护 `reason07` 与锁存故障 `0x10..0x12`。无反馈窗口确认 800 ms；BT24 原因码表已更新封存。
- PID SET / GET 只证明 RAM 期望值接收；不通过放宽容差把它冒充板端应用或 Flash 确证。
- BT24 元数据扩至 32 项，新增 `BD_READY` / `PID_PENDING` U8 / RO / 0..1 / default0，双槽已封存；只读快照不会自动发运动，启动时 pending0 不单独代表 ready。
- UI 对复位 / 对零要求显式确认，并从参数组 / 差异下载中排除；复位拒绝或未确认时不隐藏警示。
- 运动回放不再依据里程静止或等待到期继续：要求新 Running → 正常 IDLE 终态；软超时、急停、故障、断链、页面退出或停止会取消剩余步骤。缺失 Running / 终态时宁可取消，不猜测成功。该协议终态无请求 seq，不能声称跨多操作者的严格动作归属。
- 先前一轮本地离线门禁曾通过后端工作区 284 项、默认目标 `clippy -D warnings`、前端 6 项安全测试及生产构建；随后独立复核又发现并修补了队列顺序与页面卸载确认竞态，**这些新增后端修补的完整门禁待共享 bounded-queue 改动稳定后重跑**。固件会话另报告 chassis host、AT8236（15 组）、Debug20cm preset 构建和 Debug / Match 构建均通过；这些是对方分支结果，本轮未独立重跑固件仓库。物理车上联调仍未执行。

本轮不连接串口 / BLE、不烧录、不操作实机，也不把独立 ASCII Debug20cm 镜像当 btdbg 协议设备。

## 6. 验收证据

### 6.1 全量门禁（均为实测）

| 命令 | 结果 |
| :--- | :--- |
| `cargo test -p bt-debugd --test interop_golden` | 12 passed / 0 failed（直接读 `docs/v13_golden_frames.json` 的 20 帧固件字节） |
| `cargo test --workspace` | 31 个测试目标全部 `ok`，0 failed |
| `cargo clippy --workspace -- -D warnings` | `Finished`，**0 warning** |
| `cd frontend && npm run build` | `vue-tsc` 0 error + `vite build` 成功（含新 `WorkbenchView`） |

测试分布（节选）：protocol 28、pdef 22、gate 22、store 13、session 44 + `v13_actions` 9、
transport 14 + `sim_firmware` 9、bt-debugd（含 golden/AC）若干。

### 6.2 金样与协议一致性

`interop_golden` 覆盖：HELLO 尾部解码后再编码与固件字节一致、四条动作指令、
错误码（result）、新 reason 码的状态推送、三条遥测通道、畸形尾部回退不拒连。

### 6.3 运行期冒烟（模拟固件 + 真实前端）

以 `bt-debugd serve --sim --config-dir config.sample --dist frontend/dist --model BT24` 起动，
用浏览器打开真实 UI 联调，实测到：

- HELLO 无 v1.3 尾部（模拟固件 `proto_ver = 0x0100`）→ 日志
  `HELLO 尾部不可用…按 caps=0 回退 generic_v1_2，连接继续`，**未拒连**；
- 工作台正确渲染 `profile.get`：显示名「通用 v1.2（保守回退）」、机型 `—`、动作超时 250 ms、
  `caps = 0x00000000`，并显示黄条「当前为 v1.2 兼容模式…动作工作台不可用。急停按钮保持可见但置灰。」；
- 顶部 **急停按钮确实可见但 `disabled`**，tooltip 为「当前固件不支持（v1.2 兼容模式）」；
- 遥测通道落到模块表回退（`ch 0x01 电机 / 0x02 陀螺仪 / 0x03 整车`），实时曲线持续刷新
  （证明 `telemetry_meta` 优先级与 WS 推送链路正确）。

即：**WS 契约 → 后端路由/事件 → 前端消费**这条链在真实浏览器里跑通了 v1.2 回退分支。

### 6.4 未验证项（务必人工完成）

1. **真机 v1.3 正向路径**：需要一台上报 v1.3 尾部（`caps ≠ 0`）的设备，验证
   `estop`/`motor.ctrl`/`servo.ctrl`/`chassis.move` 的实机动作、`clampedDeg` 回写与三段延迟真实数值。
   **注意必须用调试构建**（`DEBUG_VISION_ENABLE=1`）：btdbg 通道在 `RUN_MATCH` 下被 `#error`
   强制关闭，比赛固件里不存在，刷上去测不到（`car` 核实，见 §5.7 末）。
2. **BLE 延迟实测**：`sentToAckMs`/`ackToMotionMs`/`sentToMotionMs` 与 PING RTT 的现场数值
   （BT24 的 6 ms 分片与连接间隔抖动是 `action_timeout_ms = 250 ms` 默认值的由来，需现场复核）。
3. **8 小时长稳**：既有 soak 流程照跑（本报告未包含）。
4. **整定收敛性**：硬件上的 `autotune.*` 全流程（含中止与回滚的真实表现）。
4b. **协议声明而固件未实现的三处**（§5.5，`car` 提供）：① 升降 `0x32` 的 `1/3` 模式；
   ② 升降"未回零仅许向下"的门；③ 堵转 `0x11` / 软限位 `0x12` 的**运行期**上报
   （唯一上报路径 `DebugVision_SetFault()` 全仓无调用者，真机实际只会推 `0x10`）。
   后两件在真机上**不可验证**，且属**固件侧偏差、待裁定**；上位机保留按协议登记的渲染路径，
   但不依赖它们（`0x11/0x12` 的 reason 表项因此只能靠单测覆盖）。
5. 仓库内 `scripts/e2e/bt_workbench_e2e.mjs` 是**纯步骤清单**，未进自动门禁，需在有活 app/设备时人工执行。

---

## 7. 已知残余与后续建议

1. **gate 运动包络未接线**：`gate::motion` 已接受 `gate: LimitRange` 参数，但当前
   `config/gate/*` 规则文件尚不含运动幅度，故 `Session` 传入中性（无界）包络，
   实际生效的是"Profile 上下限 + 保守回退"。日后在 gate 文件里加运动幅度即可**无需改代码**生效。
2. **急停残余延迟**：见 §5.3 #6（in-flight 请求不可抢占，上限 `action_timeout_ms`）。
3. ~~**前端本地拒绝码**：T4 的 `capsAllow` 在本地拒绝时提示文案取 `2008/3002`~~ —— **已统一为
   `2004`**（实机联调前修）：与后端对同一请求返回的拒绝码一致，操作员不会为同一个拒绝看到两个
   不同的码；文案仍区分"v1.2 兼容模式"与"未协商到能力位"。
4. **`--all-targets` 下的历史 warning**：`crates/framing/examples/gen_fixtures.rs`（`ptr_arg`）与
   `bin/bt-debugd/tests/phase4_ac.rs`（4 处 `field_reassign_with_default`）在
   `cargo clippy --workspace **--all-targets**` 下仍报 warning。**门禁命令**
   `cargo clippy --workspace -- -D warnings` **为 0 warning**；这 5 处是 v1.3 之前的既有技术债，
   未纳入本次门禁口径。
5. **`1bb9906…d92b3ad` 前端 4 个提交**由 T4 在 worktree 内验证（`vue-tsc` + `build` 0 error），
   Lead 在合并后重跑了 `npm run build` 并做了 §6.3 的真实浏览器联调。
6. **升降（及任何不接受 `mode 1` 的执行器）的位置模式整定未实现**：当前识别阶跃只有速度模式，
   升降因此按 §5.5 #2 在 `autotune.start` 阶段被前置拒绝（行为正确、可解释，但**该机型升降整定
   暂不可用**）。补做需要：以 `mode = 2` 发射位置阶跃（`autotune.step_sizes` 本就是 mm 量级、
   软限位以 mm 计），并复核 FOPDT 拟合对位置阶跃响应的适用性与回零/行程中部保护的语义。
   注意升降 `mode 2` 的返回是**三态**（`car`）：`Lift_SetHeight` = `0` 接受 / `1` 越软限位 /
   其它 → **`4 (State)`**，即越软限位是 `1` 而非 `1 Range`。
7. **单轮 ±400 是上位机主动收紧的包络**（§5.5 末条）：固件 `0x32` 只受板级 ±1000 约束，±400 为
   有意的安全侧设计，不是机型能力上限；底盘侧已按固件常量收到 400。
8. **限值应由设备上报，而不是第二次硬编码 —— 下一步工作**（`car` 建议，本轮未做）：升降行程与
   舵机有效行程都是固件参数（`CMD_PARAM`：`LIFT max`、`SERVO_MIN_DEG`、`SERVO_MAX_DEG`）。本轮
   按 2026-12-02 的标定值把 Profile 更新为 **253 mm / [90,180]°**，但**同一类"快照会漂"的问题已经
   发生过一次**（此前的 200 是上一轮口头值，标定后即失效）。正确做法：**连接后读一次参数**并
   覆盖 Profile 的对应限幅，读不到再回退 Profile 值并告警 —— 这样标定变更不再需要改仓库文件。
   实机联调在即，本轮不动连接流程（改动不可在无设备情况下验证），列为下一项。
8b. **`0x34` 的 `speed` 量纲随 `mode` 变 —— 已修**（`car` 发现，见 §5.6）。原先 Profile 只有一组
   `speed_mmps` 被所有模式共用，mode 2（deg/s）会被套上 mm/s 的包络。
   **协议侧仍留一项修订建议**：`docs/protocol-v1.3.md` 的 `0x34` 行只写了字段序与 mode 语义，
   **未规定 `speed`（与 `value`）的单位**，故固件的"随 mode 变"不违反协议 —— 这属**将来的
   协议修订项**（协议是冻结文档，本次未改，只在 `docs/ws_v13_contract.md` 里写明上位机口径）。
9. **`mode` 编号是"每条命令各自定义"的**（`car` 指出，建议一并列入协议修订项）：`0x32` 的
   `mode 2` 是**电机位置**（单位随轴：升降 mm、轮式为 `1 Range`），`0x34` 的 `mode 2` 是
   **底盘原地转向**（deg）—— 同一个数字跨命令**不通用**。协议目前对两条命令的 mode 表是分开列的，
   但没有一句点明"跨命令不可移植"，容易被读成全局枚举；报告与契约均已按"按命令各自定义"表述。

---

## 8. 固件侧交接备注（来自 `car` 会话，记录备查）

- `btdbg-sdk-ready` 标签**最终停在 `fbfd820`**，且 `btdbg-sdk-ready^ == e15ab975…`（等于金样里的
  `source_sha`）；该约束写在 `docs/protocol-v1.3.md` 明文里。期间标签曾被前移又复原，
  **两个交付文件的 blob 自始至终未变**：
  protocol `c8174d335c8ebd454dd31f0540f5975412bda59c`、金样 `16d26ca480bd0e6d310097d1fe49950414aa71c3`。
- 标签之后另有安全加固提交（`DEBUG_VISION_ENABLE` 由 fail-open 改为显式 opt-in），只动构建配置，
  不触协议与金样。
- 校验金样新旧请以 JSON 的 `source_sha` 字段为准。
- 交付后 `car` 提供的**固件钳位真相表**（`port_example_car.c` 为准）已逐条对表，差异与修正见 §5.5；
  其中升降 `modes` 收敛与升降整定前置拒绝是**上位机侧**改动，未动固件与金样。
- 固件侧 `docs/BTDBG_SDK_PORTING_REPORT.md` 记录了 7 项已知偏差，其中与上位机相关者已在上文
  §5/§7 覆盖（畸形尾部回退、能力位语义、限幅保守值）。

---

## 9. 复核入口

```bash
# 门禁（cargo 不在 PATH 时用 $USERPROFILE/.cargo/bin/cargo）
cargo test -p bt-debugd --test interop_golden
cargo test --workspace
cargo clippy --workspace -- -D warnings
cd frontend && npm run build

# 协议/金样溯源
git show btdbg-sdk-ready:docs/protocol-v1.3.md | head -1     # 首行 marker
python -c "import json;d=json.load(open('docs/v13_golden_frames.json'));print(d['source_tag'],d['source_sha'])"

# 模拟固件联调
bt-debugd serve --sim --config-dir config.sample --dist frontend/dist --model BT24
```
