# 蓝牙调试上位机 · Agent 执行提示词

> 用法：本文件位于工程包 `bt-debug-visualizer/docs/`。需求唯一来源 `docs/requirements-v1.2.pdf`；界面以 `design/prototype/index.html` 为准，视觉规范见 `design/DESIGN.md`；`frontend/` 与 `backend/` 已有骨架，在其上继续实现，不要重建。
> 本提示词已吸收《可借鉴工程技术架构文档 V2.0》的审查结论，凡与 V2.0 冲突处以本文件为准。

---

## 0. 你的角色与工作方式

你是本项目的主力实现工程师。目标：在 Windows 10/11 x64 上交付一套「Web 前端 + 本地独立后端」的蓝牙模块调试上位机，满足需求文档 V1.2 的 R1–R34、V1–V27、AC-01–AC-45。

工作纪律：

1. **需求以 V1.2 为准**。不得自行增删需求；发现需求矛盾时，停下来列出矛盾点与两种解法，向用户提问，不要自己拍板。
2. **按阶段推进**（第 6 节），每阶段结束输出：完成项、对应 AC 的自测结果、未决问题。阶段之间等待用户确认再继续。
3. **不得编造外部事实**：模块型号、UID 字段、L2 帧格式等待定项（T1–T7）一律用占位 + `TODO(Tx)` 标注，并在阶段报告里提醒用户补充。
4. **同一问题尝试修复超过两次仍失败**，停止循环，报告现象、已尝试方案、你的判断，等待指示。
5. 每个提交都要能 `cargo build` / `cargo test` / `pnpm build` 通过。

---

## 1. 技术选型（已定，不要更换）

| 层 | 选型 | 许可证 | 说明 |
|---|---|---|---|
| 后端语言 | Rust（stable），tokio 异步运行时 | MIT | 单 exe 交付，8h 稳定性与内存可控 |
| 串口（SPP 虚拟 COM） | `serialport` (serialport-rs) | MPL-2.0 | **锁版本、禁止 vendored 修改**。放在专用 I/O 线程，用 channel 与 tokio 交互，不要用阻塞读占 tokio worker |
| COBS 编解码 | `cobs` crate（jamesmunns/cobs.rs） | MIT OR Apache-2.0 | 自带流式 `CobsDecoder`，用于粘包分包重组。**不使用 pamoja-serial**（总下载量仅数百、0.2 版本，成熟度不足） |
| CRC16 | `crc` crate，算法 `CRC_16_IBM_3740`（即 CRC-16/CCITT-FALSE） | MIT OR Apache-2.0 | 必须有单测：`"123456789"` → `0x29B1` |
| CRC32 | `crc32fast` | MIT OR Apache-2.0 | 配置文件 `_header.crc32` |
| JSON | `serde` + `serde_json`（启用 `raw_value`） | MIT OR Apache-2.0 | CRC 计算对象见 4.3 |
| 原子写文件 | `tempfile`（`NamedTempFile::persist`） | MIT OR Apache-2.0 | 先写临时文件再替换，防写一半掉电 |
| 导入导出 | `zip` | MIT | R7 zip + manifest.json |
| WebSocket / 静态文件服务 | `axum`（ws 特性） | MIT | 仅绑定 127.0.0.1 |
| 日志 | `tracing` + `tracing-subscriber` + `tracing-appender`（按天滚动，`max_log_files(7)`） | MIT | 持久日志与调试日志分两个 layer |
| 错误类型 | `thiserror` | MIT OR Apache-2.0 | 六层错误码 |
| CLI | `clap` | MIT OR Apache-2.0 | 后端子命令 |
| 前端 | Vue 3 + Vite + TypeScript + Pinia | MIT | |
| 实时曲线 | `uPlot` | MIT | 高频时间序列；抽稀用自写 LTTB（算法公开，自行实现） |
| BLE（后续） | `btleplug` | BSD-3-Clause | 首版不引入，只保证 `BluetoothTransport` 接口能容纳它 |
| 测试 | `proptest`（COBS/CRC/解码器属性测试）；Windows 上可用 com0com 虚拟串口对做联调 | MIT/Apache；com0com 为 GPL，**仅测试机安装，不进仓库、不随产品分发** | |

### 1.1 进程形态（满足 R8 / V7 / AC-36）

- 后端 `bt-debugd.exe` 是**独立常驻进程**，持有 COM 口；它同时用 axum 提供前端静态文件与 WebSocket。
- 前端默认由后端启动时用系统浏览器打开 `http://127.0.0.1:<port>/?token=<一次性token>`。如以后要做桌面壳（Tauri/WebView2），壳里**不得含任何串口/协议逻辑**，后端仍是独立 exe，且不能作为壳的子进程随壳退出。
- 杀掉浏览器/壳后：后端存活、COM 口不释放、重开页面带 token 可继续收发。
- 后端单实例：Windows 命名互斥量；端口与 token 写入 `%LOCALAPPDATA%\<产品名>\runtime.json`（仅当前用户可读），供 CLI 和重开前端读取。

### 1.2 许可证红线（写进 `deny.toml`，用 `cargo-deny` 在 CI 检查；前端用 `license-checker` 或同类工具）

- 允许：MIT、Apache-2.0、BSD-2/3-Clause、ISC、Zlib、Unicode-*、MPL-2.0（仅限未修改的依赖）。
- 禁止进入依赖或复制代码：GPL/LGPL/AGPL 全系（Betaflight Configurator/固件、ArduPilot、Serial Studio、VESC、x-tools、PID_Regulator）、无许可证仓库（bus-studio）、Espressif Modified MIT（esp_config_manager，仅限乐鑫产品使用）。
- 可以**读这些项目理解思路**，但禁止复制代码、注释、文案；产品界面与文档中不出现 MAVLink/ArduPilot/Betaflight 等名称。


### 1.3 前端视觉（已定稿，不要自行改风格）

- 以 `design/prototype/index.html` 为界面与交互的验收基准：页面结构、文案、交互流程（状态禁写、整组下发→部分生效、重连差异选择、零偏校准等）逐页移植到 Vue 组件。原型里的假数据换成 WebSocket 实时数据。
- 只用 `frontend/src/styles/tokens.css` 中的 CSS 变量；默认浅色淡青主题，支持深色与 淡青/薄荷/雾蓝 三种主色（`data-theme` / `data-accent`）。
- 曲线用 uPlot 实现，配色与线型照 DESIGN.md（实际=主色实线，目标=灰虚线，越界段=错误色）。
- 低信息密度：新增功能先放进「详情」或二级面板，不要往顶栏和参数行里堆标签。

---

## 2. 仓库结构

```
/backend
  /crates
    framing/        # L1：COBS + CRC16 + 帧长上限 + 失步重同步（纯函数，no I/O）
    transport/      # BluetoothTransport trait；SppTransport(serialport)；MockTransport(样本字节流文件)
    protocol/       # L2 编解码（冻结前只有骨架与 TODO(T3)），请求-应答关联器
    pdef/           # 参数元数据表加载、叠加、派生规则
    gate/           # 门禁层：规则文件加载（只读）
    validate/       # 校验层：上行标记/下行拒绝、状态允许性
    device/         # 七状态机 + 写权限矩阵
    store/          # 配置目录、双槽、header、原子写、zip 导入导出
    session/        # 下发编排（单项/逐项/部分生效）、回读差异、参数集版本
    errors/         # 六层错误码表（单一来源，生成文档）
    logging/
  /bin/bt-debugd    # 后端主程序 + CLI 子命令
/frontend           # Vue 3 + Vite + uPlot（已有骨架与 tokens.css）
/design             # prototype/index.html 原型 + DESIGN.md
/config.sample      # R7 目录结构样例：gate/ pdef/ params/ settings/ logs/
/fixtures           # 样本帧文件（.bin）与说明
/docs
  appendix-a-draft.md   # 《协议附录 A》草案，由你提出、用户确认后冻结
  error-codes.md        # 由 errors crate 生成
  test-cases.md         # AC 用例清单与执行方法
```

---

## 3. 必须遵守的协议与语义（来自 V1.2，已冻结部分）

### 3.1 L1 定界层（R3、5.1，已冻结）

- COBS 编码，单个 `0x00` 为帧结束符。
- CRC-16/CCITT-FALSE，大端，覆盖 CRC 字段之前全部字节。
- 单帧编码前最大 256 字节；接收缓冲按 COBS 最坏开销预留（256 + ⌈256/254⌉ + 1 字节分隔符）。超长帧丢弃并返回 1xxx。
- 非法 COBS 或 CRC 失败：丢弃当前帧，扫描到下一个 `0x00` 重新对齐，不影响后续帧。
- `framing` crate 必须有属性测试：随机载荷 encode→decode 往返一致；任意位置插入垃圾/截断后，下一个合法帧必定能解析出来。

### 3.2 L2 帧内结构（R31，实现期冻结）

你需要在阶段一结束前起草 `docs/appendix-a-draft.md`，交用户确认。草案必须包含：

1. 命令字表；参数 ID 编码（R22：ASCII 短名，说明定长/变长与在帧内的编码方式）。
2. **序号字段（seq，建议 1 字节循环）**：每个请求带 seq，应答回显 seq。这是 R12「超时重试」的前提——第一次请求的迟到应答必须能被识别和丢弃，不能被当成重试的应答。
3. **结果码**，至少：`ACCEPTED`、`REJECT_OUT_OF_RANGE`（值越界）、`REJECT_UNSUPPORTED_PARAM`（参数不支持）、`REJECT_NOT_PERSISTABLE`（不支持持久化，AC-37 要用）、`REJECT_STATE`（状态不允许）、`FAILED`（其他）。不要引入「处理中稍后再报」类结果码。
4. **幂等性约定**：设置参数（写绝对值）是幂等的，可以超时重试；「执行零偏校准」「保存到 Flash」等**动作类命令不幂等**，要么固件按 seq 去重，要么上位机对这类命令不自动重试——在草案中明确选哪种。
5. 握手帧（含协议版本、设备状态、12 字节 UID——字段位置 `TODO(T4)`）、状态变更帧、心跳、遥测帧、上报频率命令（R33：1–100Hz，应答回显实际值）。
6. RAM 写与 Flash 写是不同命令（R10、Q2：运行参数仅 RAM，标定参数可持久化）。
7. 「部分生效」状态转移表：设备 RAM 值 / Flash 值 / 本地值 三者在单项成功、失败、超时、断联各情况下如何变化（R25、R12）。

冻结前：所有需真实业务帧的 AC 标记「阻塞」，用 MockTransport + 草案格式先把流程跑通，格式变更只影响 `protocol` crate。

### 3.3 请求-应答关联器（R12、R33）

- 遥测帧持续流入，命令应答插在中间；关联器按 seq 匹配 pending 请求（每个 pending 一个 `oneshot`），超时用 `tokio::time::timeout`。
- 单命令：应答超时 500ms → 重试 1 次，最多发送 2 次，总耗时上限 1.1s；**只有超时触发重试**，收到任何拒绝结果码立即结束、不重试；最终失败标记「未生效」，不断连。
- 未匹配的应答（迟到、seq 不对）记 DEBUG 日志后丢弃。
- 超时、重试次数从「设置-性能」读取（R15、扩展原则 5）。

### 3.4 状态机与写权限（R30、第 4 章）

用一张常量表实现矩阵（状态 × {读, 写, 下发后回读}），所有读写请求先过此表；越权返回 2xxx。未定义状态值按「故障」处理并记错误码。状态只取固件上报，不自行推断。**运行中允许写**（AC-41）；**故障中允许读**（AC-42）。

### 3.5 校验层（R1、R2、R32）

- 上行越界：不阻断，打「非法」标记后放行，记 2xxx，原始值保留；前端曲线以虚线/异色绘制。
- 下行越界或非法：一律拒绝，不发帧，设备保持原值，记 2xxx。
- 越界处理方式取参数元数据表「越界处理」列；默认遥测类=告警标记，控制类=阻断。
- 帧格式错误归兼容层（1xxx），不进入校验层。

### 3.6 参数元数据表（R22，唯一事实来源）

- 十四列全部实现；文件放 `config/pdef/<型号>/<业务类型>.json`，与其他配置同为双槽 + header。
- UI 控件类型/范围/步进、校验规则全部由表派生；代码中出现硬编码的参数范围即视为缺陷。
- 业务类型叠加（陀螺仪小车 = 陀螺仪 + 小车）：同一参数冲突时取更严格者（范围取交集、阻断优先于标记、只读优先于读写），裁决结果写加载日志（AC-05、AC-45）。
- 为后续参数重命名/单位换算预留字段（如 `migrate: { from, scale, invert_bits }`），首版可不启用，但 schema 里留位置。
- 用 `schemars` 生成表的 JSON Schema，前端用生成的 TS 类型，保证前后端同源。参数清单内容 `TODO(T5)`，先用样例表。

### 3.7 配置存储（R7、R14、R26、R21）

- 文件格式：`{"_header":{"magic":"...","schema_version":N,"payload_len":N,"crc32":N},"payload":{...}}`。
- **CRC32 的覆盖对象 = payload 在文件中的原始字节**：读取时用 `serde_json::value::RawValue` 取出 payload 原文计算，不要反序列化后再序列化（键序/空白不同会导致误判损坏）。`payload_len` 同样按原始字节计。
- 写入：先写主槽临时文件 → fsync → 原子替换 `*_primary.json`；再同样写 `*_backup.json`。
- 读取：primary → backup → 默认值三级回退；backup 成功而 primary 失败时回拷 primary，记日志并通知前端（AC-09、AC-27）。两份都坏：提示并允许恢复出厂。
- 磁盘满：写失败时旧文件必须完好（原子替换天然保证），返回 4xxx（AC-10）。
- schema 版本：低于当前 → 按 serde 默认值补缺字段 + 迁移函数钩子（R21 的「前缀覆盖」在 JSON 下即「保留已有键、补默认键」）；高于当前 → 拒绝加载并提示升级。三类版本（协议/schema/参数集）分别有错误码，日志写清类别、期望值、实际值、失败点（AC-24）。
- 导出：zip，内含所选设备目录 + `manifest.json`（导出时间、软件版本、参数集版本、各文件 CRC 清单）。

### 3.8 身份与归档（R13、R29）

- 设备键 = 用户名称 + 固件 UID（12 字节）。蓝牙 MAC 只展示，不进键。同名提示改名，不自动加后缀。
- 首次连接无本地参数集：提示新建，从元数据表默认值生成，版本号 = 1；整组下发成功 +1；部分生效不加版本号但记变更记录。版本号生成规则 `TODO(T6)`，按此默认实现并在报告中请用户确认。

### 3.9 安全（R34）

- 只绑定 `127.0.0.1`，启动时检查并拒绝任何 `0.0.0.0`/局域网配置。
- 一次性随机 token（≥128 bit，用 OS 随机源）；WS 握手同时校验 token 与 Origin（仅 `http://127.0.0.1:<port>` 和 `http://localhost:<port>`）；失败拒绝并记 5xxx 日志。
- CLI 通过 runtime.json 取 token，同样走本机 WS。

### 3.10 日志与错误码（R17、R18）

- 错误码单一来源：`errors` crate 内一张表（码值、层、级别、含义、建议动作），生成 `docs/error-codes.md`。分段：1xxx 兼容、2xxx 校验、3xxx 门禁、4xxx 存储、5xxx 通信、6xxx 调试，层内按十位分功能。
- 持久日志：ERROR 及以上、状态变更、每次下发事务结论；按天滚动保留 7 天；落盘前脱敏（MAC、用户名、绝对路径）。
- 调试日志：DEBUG/TRACE 含原始字节，仅内存环形缓冲，不落盘；用户手动另存时文件名含 `nonpersistent`；后端退出即清空；不进入导出包。
- 前端只显示可读错误，不显示堆栈。

### 3.11 曲线与性能（R15、R24、R33）

- 后端→前端遥测批量推送（如每 50ms 一批），前端用 uPlot 每帧最多重绘一次（requestAnimationFrame），目标 ≥20FPS。
- 丢帧策略默认「LTTB 抽稀 + 队列满丢旧」，设置中可关抽稀。
- 所有性能阈值（建链 5s、重连 3 次/2s/15s、单项 500ms、参数集 3s@≤32 项、保存/加载 200ms、回读展示 5s）放 `config/settings/performance.json`，界面可改，测试按当前值判定。
- 8h 稳定性：后端提供 `/metrics`（仅本机）输出 RSS、队列长度、帧计数，便于 AC-23 采样（基线 = 启动后第 10 分钟 RSS，增长 ≤ min(10%, 50MB)）。

### 3.12 SPP 链路的已知坑（R23）

- Windows 上打开 SPP「传出」COM 口时才真正建立蓝牙连接，`open()` 可能阻塞数秒：放到 I/O 线程并加超时，计入「单次建链 ≤5s」。
- SPP 断开时串口常常不报错，只是读不到数据：必须用心跳超时判断断联，触发重连序列。
- 端口消失时提示，不静默切换到其他 COM 口；记忆上次选择。
- 如果实测所选模块在目标系统上不稳定，立即在报告中提出，按 R23 评估 BLE 提前。

---

## 4. 可以参考思路的开源项目（只读，不复制）

| 想解决的问题 | 去看 | 看什么 |
|---|---|---|
| 平台适配器统一接口 | betaflight-configurator `src/js/protocols/*.ts`（GPL-3.0） | 多种传输实现同一接口的形态 |
| 请求-应答异步化 | betaflight-configurator `src/js/msp.ts`（`MSP.promise`、callbacks、超时） | 回调队列与超时处理思路；注意 MSP 按命令码匹配，我们改为按 seq 匹配 |
| 数据中枢 + 实时/历史统一订阅 | qdsang/bus-studio（**无许可证，绝对禁止复制**） | DataHub 单例与订阅模式 |
| 参数元数据字段 | ArduPilot ParameterRepository（GPL-3.0） | 字段组织与跨版本重命名/换算的教训 |
| 需求漏项对照 | Serial Studio（GPL-3.0 + 商业） | 只当功能清单对照 |

---

## 5. 门禁规则文件（R6、R28、T7）

- 放 `config/gate/`，启动时加载，运行期只读；UI 和 API 不提供任何修改入口（AC-06）。
- 解析失败：拒绝启动，报出文件名 + 行列号，不得以空规则运行（V23）。
- 规则表达方式 `TODO(T7)`：先提出一版方案（建议声明式 JSON：作用于参数组/参数 ID 的范围、枚举、状态限制），在阶段二开始前交用户确认。

---

## 6. 分阶段任务（对齐需求第 12 章）

每阶段交付：代码、自动化测试、`docs/test-cases.md` 中对应 AC 的执行记录、阶段报告（完成/阻塞/待用户确认）。

### 阶段一 链路与定界
- `framing`（含属性测试与 CRC 测试向量）、`transport`（trait + SPP + Mock）、后端进程骨架、单实例、runtime.json、R34 安全、状态机框架、自检骨架、CLI 骨架、错误码表骨架。
- 起草 `docs/appendix-a-draft.md`（第 3.2 节要求的 7 项）。
- 准备 `fixtures/`：合法帧、CRC 错、超长、非法 COBS、粘包、分包样本。
- 目标 AC：AC-03、AC-04、AC-31（字节入口部分）、AC-36、AC-39、AC-43（草案就绪）。

### 阶段二 配置与校验
- `store`（双槽、原子写、RawValue CRC、回退、zip）、`pdef`（十四列、叠加裁决、Schema 生成）、`gate`、`validate`。
- 目标 AC：AC-01、AC-02、AC-05、AC-06、AC-07、AC-08、AC-09、AC-10、AC-24、AC-27、AC-38、AC-45。

### 阶段三 调试功能
- 关联器、单项/逐项下发与部分生效、回读差异视图、参数集版本、首次建集、曲线、PID/陀螺仪/整车分类页、上报频率。
- 目标 AC：AC-11–AC-22、AC-25、AC-26、AC-37、AC-40、AC-41、AC-42、AC-44（L2 冻结前用 Mock 跑通，冻结后真机复测）。

### 阶段四 验收与增强
- 性能实测、8h 稳定性、八类异常恢复全覆盖、日志与错误码收口、CLI 与日志回放补齐。
- 目标 AC：AC-23、AC-28、AC-29、AC-30、AC-32、AC-33、AC-34、AC-35 及全部回归。

---

## 7. 需要向用户提问的时点（不要自行假设）

| 待定项 | 何时问 |
|---|---|
| T1 蓝牙模块型号/芯片 | 阶段一开始时 |
| T2 串口参数（暂按 115200/8/1/None/无流控） | 阶段一首次真机联调前 |
| T3 附录 A 冻结 | 阶段一结束时提交草案 |
| T4 UID 字段与读取方式 | 写握手帧草案时 |
| T5 参数清单 | 阶段二开始前 |
| T6 参数集版本号规则 | 开发启动前提交方案 |
| T7 门禁规则表达方式 | 阶段二开始前提交方案 |
| 动作类命令的重试策略（固件 seq 去重 or 上位机不重试） | 附录 A 草案中 |

---

## 8. 完成标准（Definition of Done）

- V1–V27 每项都能在 `docs/test-cases.md` 找到对应 AC、执行步骤与结果；L2 冻结前的阻塞项明确标注「阻塞」而不是「失败」。
- `cargo deny check licenses` 通过；前端依赖许可证扫描通过；仓库内无任何从 GPL/无许可证/Espressif 项目复制的代码。
- 代码中没有硬编码的参数属性；改参数元数据表即可改 UI 与校验（AC-38）。
- 后端单 exe + 前端静态资源可直接拷贝到干净 Windows 10/11 运行。
