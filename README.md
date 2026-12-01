# BT Debug Visualizer（蓝牙调试可视化上位机）

Windows 10/11 上通过经典蓝牙 SPP（虚拟 COM 口）对小车 / 陀螺仪 / 陀螺仪小车做在线调参、曲线可视化与参数管理的上位机。
架构：**Web 前端（Vue 3 + Vite + uPlot）+ 本地独立后端 `bt-debugd`（Rust + tokio）**，二者通过 127.0.0.1 WebSocket 通信。

## 架构

### 总览

```
┌────────────────────────────── 浏览器：Vue 3 SPA ──────────────────────────────┐
│ views/ 七个页面   stores/device.ts（Pinia）   components/   utils/lttb.ts     │
│   uPlot 实时曲线 · LTTB 抽稀 · 非法点红色覆盖                                   │
│        │                                 │                                    │
│        │ WebSocket /ws                    │ HTTP /api/*（日志/回放/参数/停机）  │
│        │ 请求带 rid，响应按 rid 回填        │ 文件类操作走 HTTP，不占设备通道      │
└────────┼─────────────────────────────────┼────────────────────────────────────┘
         │   127.0.0.1:<随机端口>；HttpOnly Cookie `btdv_token`；Origin 白名单
┌────────▼─────────────────────────────────▼────────────────────────────────────┐
│ bt-debugd（单进程，tokio 多线程 runtime）                                       │
│                                                                               │
│  server.rs    HTTP/WS 路由、鉴权、静态资源、/health /metrics /api/shutdown      │
│  host.rs      命令面：状态、参数读写、参数集、校准、性能、链路连接               │
│  pipeline.rs  唯一 deframer + 广播总线（真机字节与 debug.inject 字节同一条路径） │
│  session      seq 关联、超时重试、整组下发、回读比对、参数集版本规则             │
│  validate     下行前校验链：pdef 类型/范围/步长 → device 状态写权限 → gate 规则  │
│  transport    SPP（真串口）/ Mock（只回放字节）/ Sim（会应答的模拟固件）         │
│  store        双槽参数集持久化（RawValue + CRC32，主槽坏则回退备槽）             │
│  logging      持久日志 + 内存调试环（调试日志不进归档）                          │
└────────┬──────────────────────────────────────────────────────────────────────┘
         │ COMx  115200 / 8 / 1 / None / 无流控（HC-05 需 AT+UART=115200,0,0）
┌────────▼───────────────────┐
│ 小车 / 陀螺仪 / 陀螺仪小车固件 │   帧格式：COBS(payload ‖ CRC16-CCITT-FALSE) ‖ 0x00
└────────────────────────────┘
```

### 分层职责

| 层 | 位置 | 职责 | 关键约束 |
|---|---|---|---|
| L1 帧层 | `crates/framing` | COBS 编解码、CRC16 校验、流式拆帧与重同步 | 纯函数、无 I/O；坏帧只丢当前帧，从下一个 `0x00` 重新扫描，不会把流带偏 |
| L2 协议层 | `crates/protocol` | 命令/应答/推送的字节布局（附录 A **v1.2**）、金样帧 | 逐字节冻结，由 14 组金样帧测试保护 |
| 会话层 | `crates/session` | `seq` 关联器、超时重试、单项/整组下发、回读比对、参数集版本规则 | 500 ms 超时、重试 1 次、整组 ≤16 项且 3 s 预算（见 `settings/performance.json`） |
| 设备层 | `crates/device` | 七状态机（disconnected/idle/self_test/running/calibrating/sleep/fault）+ 写权限矩阵 | 状态只采信固件上报；未知状态按 `Fault` 处理并报 2006 |
| 校验层 | `crates/validate` | 组合 pdef + device + gate 的下行校验 | 校验失败不下发，直接返回 2xxx/3xxx |
| 门禁层 | `crates/gate` | 声明式规则（6 类），只收紧不放松 | 规则文件 CRC32 seal，手改后必须 `gate seal`，否则启动 3004 |
| 参数定义 | `crates/pdef` | 33 项 car 参数表（含 8 路舵机角度槽）+ 业务类型叠加（gyro/car） | 表来自配置，代码不含型号知识（AC-04/AC-38） |
| 存储层 | `crates/store` | 双槽参数集：主/备槽、CRC 校验、zip 导出导入 | 写坏主槽自动回退备槽；归档不写调试日志 |
| 传输层 | `crates/transport` | SPP / Mock / Sim 三种链路，统一 `TransportEvent` | Sim 支持故障注入：去重开关、持久化重启、拒绝注入、未知通道 |
| 错误码 | `crates/errors` | 六段式错误码表（1xxx 兼容 … 6xxx 调试），`docs/error-codes.md` 由此生成 | 唯一真源，前后端共用同一套 code |
| 日志 | `crates/logging` | 持久日志、内存调试环、脱敏、审计 target | 调试日志永不进入导出 zip（AC-29） |
| 宿主 | `bin/bt-debugd` | 组装以上全部，提供 HTTP/WS/CLI/自检/压测 | 单实例互斥锁 + `runtime.json` 发现机制 |

### crate 依赖方向（自下而上，无环）

```
errors ──┬─ framing ──┬─ transport ─┐
         ├─ protocol ─┘             │
         ├─ device ─────────────────┤
         ├─ store ── pdef ── gate ──┤
         ├─ logging                 │
         └──────────── validate ────┤
                        session ────┤
                                    └── bt-debugd（axum / tokio / clap）
```

### 进程与任务模型

单个 `bt-debugd` 进程，没有额外的 sidecar：

- **transport 读任务**：串口/模拟链路按字节读入，转成 `TransportEvent` 送进 mpsc。
- **pipeline**：全进程**只有一个** `Deframer`，真机字节和 `debug.inject` 注入字节走同一条路径，因此重同步规则完全一致；解出的帧再广播到总线。
- **host actor**：独占 `Session`、参数集与设备状态，串行处理 WS 命令，保证同一时刻只有一条设备事务在飞。
- **watchdog**：3 s 收不到有效帧判定链路丢失，按 3×2 s 重连；重连后做回读差异展示。
- **server**：axum 提供静态资源 + WS + 少量文件型 HTTP 接口。

### 一次「写参数」的完整链路

1. 前端 `param.write { rid, id, value }` → WS。
2. `server.rs` 解析后转给 host actor，先查 `rid` 是否重复。
3. **validate**：pdef 类型/范围/步长 → device 写权限矩阵（如 `running` 下不可写）→ gate 规则（车型/设备级）。
4. **session** 组帧 → CRC16 → COBS → 串口；记录 `seq`，启动 500 ms 定时器，超时重试 1 次。
5. 设备回 ACK → framing 校验 → protocol 解析 → session 按 `seq` 关联。
6. **回读**：再发一次 GET 并比对，不一致则结果记为 `readback_mismatch`。
7. **store** 落盘：RawValue + CRC 写主槽，失败回退备槽；参数集版本递增。
8. 返回 `result`（按 `rid`），并广播 `transaction` / `batch` 事件；审计日志记一条。
9. 前端按 `result` 与 `readbackOk` 着色，差异在「参数集与版本」页高亮。

### 遥测链路

固件周期上报 → pipeline 解帧 → host 按 `telemetry_batch_ms`（默认 50 ms）聚合 → `telemetry` 事件 → Pinia → uPlot；前端用自写 LTTB 抽稀降采样，非法/越界点用红色覆盖，不参与插值。

### 前端结构

| 路径 | 作用 |
|---|---|
| `src/views/` | 总览 / **工作台（v1.3 能力驱动）** / 电机 PID / 陀螺仪 / 整车 / 舵机 / 参数集与版本 / 日志 / 设置 |
| `src/api/ws.ts` | WS 客户端：`rid` 关联、指数退避重连（1 s→10 s）、关闭时拒绝未决请求 |
| `src/api/http.ts` | 文件型接口：日志列表/导出、调试环 |
| `src/stores/device.ts` | 唯一的 Pinia store，聚合状态、参数、遥测、事件与 v1.3 动作（能力位门禁的唯一发送点） |
| `src/components/` | `LiveChart`（uPlot）、`GroupPanel`、`ParamRow`、`Toasts`、`ConfirmDialog` |
| `src/utils/` | `lttb.ts` 抽稀、`params.ts` 校验与格式化 |
| `src/types/protocol.ts` | 与 Rust 端 serde camelCase 对齐的线协议类型（含 `ProfileView`/`ActionView` 与能力位常量） |

### v1.3 平台能力（前端）

- **顶栏**：红色急停按钮绑定 `estop`（`capsFallback` / 无 `CAP_ESTOP` 时可见但置灰并提示「当前固件不支持」），
  支持 `Esc`（捕获阶段监听 + `preventDefault`）；动作按钮点击后强制 `blur()`；显示纯 PING RTT 与三段延迟
  （`sentToAckMs`/`ackToMotionMs`/`sentToMotionMs`）以及 `linkType`（如 `BLE (BT24)`/`串口`）。
- **姿态**：`ok:false` 走既有错误码表与提示组件；`ActionView.unconfirmed == true` 显示「未确认，可能已执行」而非失败。
- **能力门禁**：任何 `0x31..0x34` 的发出都经 `store.capsAllow(cmd)`（`caps = 0` 一律拒绝并回 `2008`/`3002`）——唯一发送点。
- **工作台**：标签/单位/通道/字段来自 `hello.profile` 与 `telemetry_meta`（零机型硬编码）；
  单电机闭环复用 `LiveChart`，误差 `setpoint − measured` 由前端按字段 `kind` 配对计算；整车面板按钮互斥、
  未应答前置灰、按 `display_unit` 自动 `mm↔cm`；无 `CAP_IMU_GYRO` 时提示「无陀螺仪/航向为编码器推算」；
  UID 档案跨机下发默认只勾选 `params.shared`、跳过 `perUnitCalib`。
- **自整定**：读 `profile.autotune`，确认框文案随执行器切换（底盘「车轮离地」/升降「已回零且位于行程中部、上下无障碍」），
  1 Hz 轮询进度，`autotune.commit` 提供「保存至 Flash」二次确认（不勾选只写 RAM）。

> 新增机型**不需要改代码**：见 [`docs/ADD_NEW_DEVICE.md`](docs/ADD_NEW_DEVICE.md)（Profile + reason + telemetry 的完整步骤与 `bt-debugd seal`）。

### 配置与运行时文件

```
<配置目录>（默认 %LOCALAPPDATA%\bt-debug-visualizer\config）
├─ gate/        门禁规则（general.json + model/<型号>.json），CRC32 seal
├─ pdef/        参数表 <型号>/<业务>.json（主槽 + 备槽），含 _header
├─ params/      参数集版本与变更日志
├─ settings/    performance.json（超时/重试/批次/预算等阈值）
├─ reason/      原因码表 <型号>.json（seal）
├─ telemetry/   遥测通道表 <型号>.json（seal）
├─ profiles/    设备机型 Profile <device_model>.json（seal；v1.3 起纳入一致性与 CRC32 校验）
└─ logs/        持久日志（导出 zip 的来源）

%LOCALAPPDATA%\bt-debug-visualizer\runtime.json
  { pid, port, token, version, started_at_ms, mock }  ← CLI/浏览器发现后端的唯一入口
```

- 端口默认随机（`--port 0`），只绑 `127.0.0.1`；`runtime.json` 原子写入并尽量收紧 ACL。
- 一次性 token 只用于**首屏 URL** 引导，随后通过 `Set-Cookie: btdv_token=…; HttpOnly; SameSite=Strict` 维持会话，之后不再出现在任何请求 URL 里。
- 单实例由 Windows 命名互斥锁保证；重复 `serve` 返回 4 号退出码。

### 安全模型（R34）

| 措施 | 说明 |
|---|---|
| 仅回环 | 监听地址固定 `127.0.0.1`，不提供任何对外网卡绑定选项 |
| 一次性 token | 启动生成，写入 `runtime.json`；仅用于首次导航换 Cookie |
| Cookie | `HttpOnly` + `SameSite=Strict`，前端 JS 读不到 |
| Origin 白名单 | WS 握手校验来源，阻止跨站页面连本地后端 |
| 文件权限 | `runtime.json` 尽量 ACL 收紧到当前用户（best effort，失败不致命） |
| 配置完整性 | pdef/reason/telemetry/profiles/gate 全部 CRC32 seal，篡改即拒绝启动 |

## 交给 AI 的入口
1. 先读 `docs/AGENT_PROMPT.md`（执行提示词：选型、协议语义、阶段任务、验收标准）。
2. 需求唯一来源：`docs/requirements-v1.2.pdf`（R1–R34 / V1–V27 / AC-01–AC-45）。
3. 界面以 `design/prototype/index.html` 为准（浏览器直接打开，可交互），视觉规范见 `design/DESIGN.md`。
4. `docs/tech-reference-v2.0.pdf` 是开源借鉴调研，已审查，冲突处以 AGENT_PROMPT 为准。

## 目录
```
app.cmd               一键启动 / 一键停止（双击可用；内部调用 app.ps1）
app.ps1               launcher：start / stop / restart / status / open / logs
docs/                 需求、借鉴调研、Agent 执行提示词
design/prototype/     已定稿的可交互界面原型（单文件 HTML，离线可开）
design/DESIGN.md      设计规范：色值、间距、组件、交互约定
frontend/             Vue 3 + Vite + TS 骨架（已能 pnpm build），tokens.css 已从原型提取
backend/              Rust workspace：L1 framing、L2 protocol、transport（SPP/BLE/Mock）、device 状态机、
                      errors 错误码表、logging、pdef（含业务类型叠加）、store（双槽配置）、
                      gate（门禁规则）、validate（校验层）、bt-debugd（HTTP/WS/CLI/自检）
config.sample/        配置目录结构样例（R7；gate/ 规则、pdef 33 项 car 表（含 8 路舵机槽；HC-05 与 BT24 各一套）、reason/ 原因码表、telemetry/ 通道表、v1.3 起 profiles/ 机型 Profile，均已 seal）
fixtures/             样本帧 .bin（合法/CRC 错/超长/非法 COBS/粘包/分包/垃圾前导 + 金样帧）
docs/appendix-a-draft.md  协议附录 A **v1.3**（caps 位图、0x31..0x34 动作、遥测通道 0x10/0x11/0x12、reason 0x08/0x10/0x11/0x12 + 金样帧）
docs/ws_v13_contract.md   v1.3 WS JSON 契约（Wave 1 冻结：信封、既有/新增请求与事件、十条铁律）
docs/ADD_NEW_DEVICE.md    新增机型接入指南：Profile + reason + telemetry 步骤与 `bt-debugd seal`
docs/v13_golden_frames.json v1.3 金样帧（由固件导出器产出，严禁手写）
docs/gate-rules.md    门禁规则文件规范（T7）
docs/firmware-notes.md    固件/装配说明（T2 串口与 HC-05 AT 设置、T5 表、金样帧）
docs/zs-040-device-side.md ZS-040（下位机/发送方）配置：AT 序列与判型、接线、发送调度、应答/去重、联调排障
docs/bt24-ble-link.md     DX-BT24 BLE 整条调试链：模块 AT 配置、上位机 BLE 链路、参数/遥测表、联调与排障
docs/error-codes.md   由 errors crate 生成的错误码表（42 个码）
docs/test-cases.md    AC 用例清单与阶段执行记录
docs/open-issues.md   未决问题：真机项 / 待固件确认 / 后续增强
docs/hw-validation.md 真机验证步骤、判据与记录栏（HV-05/06/08/09/10）
scripts/check.sh      构建机自检（build/test/pnpm build；firmware 缺失时显式跳过）
```

## 当前状态（阶段四完成）
| 部分 | 状态 |
|---|---|
| 界面原型 | 已定基调，各页面可交互演示（假数据） |
| frontend | 八个页面（总览 / 电机 PID / 陀螺仪 / 整车 / 舵机 / 参数集与版本 / 日志 / 设置）按原型实现；uPlot 实时曲线 + 自写 LTTB 抽稀、非法点红色覆盖；Pinia store 统一 WS 请求（`rid` 关联）与事件；阶段四新增「日志 → 后端日志」（文件列表 / 导出持久日志 / 另存调试日志 / 查看调试环）与「设置 → 运行状态」（帧率、遥测批次、最近写入/整组耗时与 R15 预算）；「舵机」页支持 1–8 路增减、角度滑杆/快捷值与逐路回读；`pnpm build` 通过 |
| backend | 阶段一：L1 framing（含属性测试）、SPP/Mock transport、七状态机与写权限矩阵、错误码表、日志与脱敏、单实例 + runtime.json、R34 安全、自检、CLI、WS/HTTP 服务、字节入口。阶段二：L2 `protocol`、双槽 `store`（RawValue CRC、主备回退、zip 导出/导入）、`pdef` 业务类型叠加、`gate` 声明式门禁（6 类规则 + CRC32 seal + 只收紧叠加）、`validate` 上下行校验。阶段三：`session`（seq 关联器 + 超时重试、单项/整组下发与回读、参数集版本规则、回读差异）、`transport` 会应答的模拟固件、`host` 参数集归档与遥测聚合、WS 命令面、看门狗重连、性能设置。阶段四：CLI `read/write/replay/export-logs/debug-log/soak/seal`、日志导出与调试环接口、回放（字节 + 结构化）、`session::autotune` 扩展接口、八类异常恢复自动化测试、审计日志收口。开放问题收口：协议升 v1.2、模拟固件故障注入（去重/无去重、持久化重启、拒绝注入、未知通道）、显示表封存、8 h 压测 CSV。`cargo build` / `cargo test --workspace` / `pnpm build` 通过 |
| 协议附录 A（L2） | **v1.2**（`docs/appendix-a-draft.md`）：LIST 单项、STATE `state+reason`、HEARTBEAT/PING `state`、通道遥测、reason/通道表、`proto_ver ≥ 0x0100` 去重；14 组金样帧逐字节比对 |
| 完成标准（DoD） | 见 `docs/test-cases.md` §1.1（V1–V27 映射）与 §4（许可证/安全公告/可移植包/回归）；`cargo deny` 全通过，release 单 exe + dist 已在空目录实测 |
| 验收 | 阶段一~三通过项保持；阶段四新增通过：AC-14（第 9 项拒绝注入）、AC-23（30 min 模拟压测；8 h 见 OI-10）、AC-24、AC-26、AC-27、AC-28、AC-29、AC-32、AC-33、AC-34、AC-38；仍部分通过/待真机：AC-10、AC-16、AC-17、AC-22、AC-37。详见 `docs/test-cases.md` §2.9–2.10 与 `docs/hw-validation.md` |

## 快速开始

### 一键启动 / 一键停止（推荐）

仓库根目录的 `app.cmd` 双击即用：**没运行就启动，正在运行就停止**。

```powershell
.\app.cmd                 # 双击或直接执行：切换 启动 / 停止
.\app.cmd start           # 启动（自动编译、自动准备配置目录、自动开浏览器）
.\app.cmd stop            # 停止
.\app.cmd restart         # 重启
.\app.cmd status          # 查看 PID / 端口 / URL
.\app.cmd open            # 只打开浏览器（不重启后端）
.\app.cmd logs            # 查看后端控制台日志尾部
```

`app.ps1` 接受更多参数：

```powershell
.\app.ps1 start -Com COM5 -Model HC-05 -Business car   # 连真实 SPP 串口
.\app.ps1 start -Ble 48:87:2D:C0:BE:E0                 # 连 BLE 模组（默认型号 BT24）
.\app.ps1 start -Real                                  # 不自动连链路，进 UI 后手动连接
.\app.ps1 start -NoBuild -NoBrowser -Port 8791         # 跳过编译 / 不开浏览器 / 固定端口
.\app.ps1 start -ConfigDir D:\btcfg                    # 指定配置目录
```

### 设备快捷启动（设置页）

打开「设置 → 设备快捷启动」，把常用设备存成启动项（名称 + 型号 + 链路 + 目标）。点「启动」会按所选型号
**重启本地后端**并自动跳到新地址：型号决定参数表（pdef / 门禁 / 遥测表），只能在启动时切换，所以这里是
一次进程内重启而不是热切换；当前链路会断开约 3–10 秒（BLE 还要等旧 GATT 连接释放）。

启动项保存在配置目录的 `devices.json`（不是浏览器 localStorage）：每次重启端口都会变，而 localStorage
按「协议+主机+端口」隔离，存浏览器里会丢。换浏览器、换端口都仍能看到同一份列表。

启动脚本做四件事：`cargo build -p bt-debugd` → `pnpm build` → 首次运行把 `config.sample/` 复制到
`%LOCALAPPDATA%\bt-debug-visualizer\config` → 后台启动 `bt-debugd serve` 并等待 `runtime.json` 就绪后打印 URL。
控制台输出重定向到 `%LOCALAPPDATA%\bt-debug-visualizer\logs\daemon.out.log` / `daemon.err.log`。

> - 后端已在运行时，`start` 不会重新编译（exe 被 Windows 锁定），只打印并打开现有 URL；改完代码请用 `restart`。
> - 前端只在 `frontend/src`、`package.json`、`vite.config.ts` 比 `frontend/dist` 新时才重建，强制重建加 `-Force`。
> - 后端跑在独立的隐藏控制台里，关闭启动器窗口不会中断采集；停止请用 `app.cmd stop`。

### 舵机调试（舵机页 · v1.3 双模）

同一个舵机页按能力自动切换，**不新建第二个舵机页**：

- **v1.3 模式（`servo.ctrl` 0x33）**：协商到 `CAP_SERVO_CTRL` 且为 v1.3 时启用。滑杆按 30–50 ms
  Latest-Wins 节流（只发最新值）、带过渡时间输入与预设按钮；返回值里的 `clampedDeg`（固件安全钳位）
  会回写滑块。非幂等命令超时只报「未确认，可能已执行」，不自动重发。舵机槽来自 `profile.servos`
  （`requestDeg` 为允许范围，`softLimitDeg` 为固件钳位）。
- **v1.2 回退（`servo.set`）**：未协商到能力位或 HELLO 尾部畸形时自动回退，行为与下文一致。

- 路数 1–8，可随时增减；每路对应 pdef 里的一个 RAM 参数 `SERVO1_ANGLE` … `SERVO8_ANGLE`
  （0–270°、步进 1°、默认 90°）。路数存在 Cookie 里，换端口不丢。
- 拖动滑杆或点 0/45/90/135/180/270 快捷键设角度，点「确定并发送」按 1→N 逐路 `SET` 并回读；
  某一路被拒绝不会中断其余路。该批量**不**改参数集版本。
- 「读取当前角度」逐路 `GET` 刷新显示；每路下方显示最近一次结果（生效/回读不一致/拒绝码/超时）。
- 这是纯参数通道，没有新增命令码。固件需实现对应参数槽，未实现的槽返回 `2004`；
  idle/未 Arm 时固件只记录目标角度、不输出 PWM，Arm 后才按门控生效。详见 `docs/firmware-notes.md` §2.1。
- 本板当前只确认 `SERVO1`（铲斗 `TIM3_CH1/PA6`）；`SERVO2`（PA7）待接线确认，`SERVO3–8` 未接线。

### 手动分步

```bash
# 前端
cd frontend && pnpm install && pnpm approve-builds && pnpm dev
cd frontend && pnpm build                    # 产物 frontend/dist，后端默认读取

# 后端（Windows；Rust stable）
cd backend && cargo build && cargo test
cargo run -p bt-debugd -- serve --sim --model HC-05 --business car --config-dir <配置目录> --no-open
#   启动日志会打印带一次性 token 的 URL；--mock-file 仅回放字节，不响应请求
cargo run -p bt-debugd -- ble-scan                      # 扫描 BLE 模组（DX-BT24 等），列出名称/MAC/RSSI
cargo run -p bt-debugd -- serve --ble BT24 --model BT24 --business car --no-open
#   BLE 链路：--ble 接受设备名或 MAC；非 BT24 UUID 用 --ble-service/--ble-notify/--ble-write 覆盖
cargo run -p bt-debugd -- status
cargo run -p bt-debugd -- read POS_KP                # 经运行中的后端回读（AC-32）
cargo run -p bt-debugd -- write POS_KP 3.2           # 下发并回读校验
cargo run -p bt-debugd -- replay capture.txt         # 原始 hex 行或 {cmd,seq,payloadHex} 行
cargo run -p bt-debugd -- export-logs                # 持久日志 zip（调试日志不会进入）
cargo run -p bt-debugd -- debug-log --limit 200      # 查看内存调试环；--save 另存 nonpersistent 快照
cargo run -p bt-debugd -- soak --seconds 28800 --model HC-05 --business car \
  --report soak-8h.csv --output soak.json    # 8 h 稳定性（CSV 末行 # RESULT PASS/FAIL）
cargo run -p bt-debugd -- serve --sim --persist flash.json --reboot --reject-nth 9:1  # 模拟固件故障注入
cargo run -p bt-debugd -- seal --config-dir <配置目录>   # 密封 pdef/ reason/ telemetry/
cargo run -p bt-debugd -- seal <文件> [<文件>…]
bash scripts/check.sh                        # build + test + pnpm build（无 firmware/ 时跳过并说明）
cargo run -p bt-debugd -- selftest
cargo run -p bt-debugd -- gate seal --config-dir <配置目录>   # 手改门禁规则后必须执行
cargo run -p bt-debugd -- gate seal --file <规则文件>
cargo run -p store --example seal_config -- <pdef或参数集文件>   # 重算 _header 并写出备份槽
cargo run -p protocol --example gen_golden_fixtures               # 重新生成金样帧（先逐字节比对）
cargo run -p bt-debugd -- stop

# 错误码文档 / 样本帧重新生成
cargo run -p errors --example gen_docs
cargo run -p framing --example gen_fixtures
```

## 原型说明（design/prototype/index.html）
- 纯离线单文件，双击即可在浏览器打开；字体用系统字体（Segoe UI / 微软雅黑）。
- 原型画了应用外壳、电机 PID、陀螺仪（含零偏校准流程）、整车；参数集与版本、日志、设置、总览按 `design/DESIGN.md` 末节规格实现。
- 原型数据全是假数据，交互仅演示；正式实现以 `frontend/` 为准（已全部落地）。

## 首次上手注意
- 前端：`pnpm install` 后如提示 ignored build scripts，执行 `pnpm approve-builds` 放行 esbuild / vue-demi。
- 后端默认只绑定 `127.0.0.1`，端口与一次性 token 写入 `%LOCALAPPDATA%/bt-debug-visualizer/runtime.json`；
  浏览器打开启动日志里的 URL；杀掉前端不影响后端与串口链路（AC-36）。
- T1–T7 已全部确认：T2 串口 115200/8/1/None/无流控（HC-05 需 `AT+UART=115200,0,0`，见 `docs/firmware-notes.md`），T5 为 33 项 car 参数表（原 25 项 + 8 路舵机角度槽）。附录 A 升 **v1.2**，`protocol` 与 `interop_golden` 按 14 组金样帧逐字节测试；LIST/STATE/PING/HEARTBEAT/遥测布局与去重判据已关闭（OI-01..04），剩余 `TODO(固件确认)`：reason 码含义、整车遥测单位（OI-16/17）。
- 门禁规则文件由维护者直接编辑，UI/API 无修改入口；**手改后必须执行 `bt-debugd gate seal`**，否则启动时以 3004 拒绝。
- 重新 `pnpm build` 后浏览器可能仍缓存旧 `index.html`：强刷或给 URL 加查询串（如 `&cb=2`）。
- 后端重启会更换一次性 token，旧页面 URL 失效；从启动日志或 `runtime.json` 取新 URL。
- `soak` 不占用 COM 口、不监听端口，用进程内模拟固件；建议使用独立配置目录，避免与正在运行的 `serve` 争用参数集文件。
