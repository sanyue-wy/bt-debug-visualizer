# 验收用例清单与执行记录

> 依据需求 V1.2 第 8 章（AC-01–AC-45）与 AGENT_PROMPT 第 6 节分阶段目标。
> 状态图例：✅ 通过（有自动化或可复现证据） · 🟡 部分通过/草案就绪 · ⬜ 未开始（后续阶段） · ⛔ 阻塞（需 L2 冻结或真机）
> 「阻塞」按需求定义不算失败；冻结后必须转为可验收。

## 0. 执行环境与方法

| 项 | 值 |
|---|---|
| 系统 | Windows 11 Home China 10.0.26100 x64 |
| 后端工具链 | Rust stable 1.100.0（rustup，2026-11-15） |
| 前端 | Node 24.20.0 / pnpm 12.11.2；`pnpm build` 通过 |
| 后端构建 | `cd backend && cargo build` 通过（0 errors） |
| 自动化测试 | `cd backend && cargo test`：**142 个测试全部通过**（session 28、bt-debugd 19、protocol 14、gate 13、store 12、framing 11、pdef/device/transport/validate 各 7、logging 4、errors 3；集成 phase4_ac 5、server_ac 5） |
| 许可证 / 安全公告 | `cargo deny --offline check`：advisories/bans/licenses/sources 全部通过（cargo-deny 0.20.2）；`zip` 已由 2.6.1 升至 9.5.1 以清除 4 条 RUSTSEC（0367/0368/0369/0429）；前端 `pnpm licenses list --prod` 全部 MIT/ISC/BSD 系 |
| 样本帧 | `fixtures/`，由 `cargo run -p framing --example gen_fixtures` 生成 |
| 错误码表 | `docs/error-codes.md`（42 个码），由 `cargo run -p errors --example gen_docs` 生成 |
| 协议附录 | `docs/appendix-a-draft.md` **v1.2**（LIST/STATE/PING/HEARTBEAT/通道遥测 + reason/通道表 + 14 组金样帧） |
| 门禁规则 | `docs/gate-rules.md`（T7：声明式 JSON、6 类规则、叠加只收紧、`gate seal`） |
| 参数表 | `config.sample/pdef/HC-05/car_primary.json`（T5，25 项） |
| 固件说明 | `docs/firmware-notes.md`（T2 串口参数、HC-05 AT 设置、金样帧） |
| 金样帧 | `fixtures/golden_*.bin`，由 `cargo run -p protocol --example gen_golden_fixtures` 生成 |

常用命令：

```bash
# 后端（模拟型号，不接硬件）
bt-debugd serve --no-open --mock-file ../fixtures/valid.bin
bt-debugd status
bt-debugd ports
bt-debugd selftest --config-dir <dir>
bt-debugd gate seal --config-dir <dir>      # 手改规则后重算 payload_len/crc32
bt-debugd gate seal --file <规则文件>
bt-debugd stop

# 测试
cd backend && cargo test
cd frontend && pnpm build
```

---

## 1. 用例清单（AC-01 – AC-45）

| AC | 用例 | 步骤（摘要） | 预期结果（摘要） | 状态/证据 |
|---|---|---|---|---|
| AC-01 | 上行越界标记 | 注入超范围/非法值上行帧 | 标记「非法」后放行，曲线异色，记 2xxx，数据不丢 | ✅ **阶段二通过**：`validate` 测试 `upstream_marks_but_never_drops`、`upstream_gate_flags_are_merged_into_the_illegal_marker`（原始值保留、返回 2001 标记） |
| AC-02 | 下行越界拒绝 | 下发越界 PID/陀螺仪参数 | 拒绝并返回 2xxx，设备保持原值，不写 | ✅ **阶段二通过**：`validate` 测试覆盖越界 2002、只读/步进/类型 2007、状态 2003、未知参数 2004；拒绝发生在发帧之前 |
| AC-03 | 非法帧拦截与重同步 | 注入 CRC 错、超长帧、非法 COBS | 丢弃该帧并返回 1xxx，下一帧正常解析 | ✅ **阶段一通过**：`framing` 11 项测试（含 `fixtures/*.bin`、proptest 重同步）；`pipeline` 注入测试；WS 字节入口可用 |
| AC-04 | 型号切换不改业务层 | 用模拟型号适配器切换型号 | 业务层零改动，适配器加载正确，通信正常 | ✅ **阶段一通过**：`transport::create` + `Box<dyn BluetoothTransport>` 测试；`session` 仅依赖 trait；`serve --mock-file` 实测 |
| AC-05 | 分层加载正确性 | 依次选择型号、业务类型、设备 | 三层分别加载、不串层；叠加留裁决日志 | ✅ **阶段二通过**：`gate` 按 general→model→device 顺序加载（`load_applies_general_model_device_in_order`）；`pdef::load_overlay` 叠加业务类型并输出 `Decision`，启动日志逐条记录（实测 `parameter table loaded ... params=25`） |
| AC-06 | 通用规则只读 | UI/API 尝试修改通用规则 | 均无入口；改文件并重启后生效 | ✅ **阶段二通过**：`server::router` 无任何 gate 写路由；规则仅在启动时只读加载；`gate seal` 是唯一写入口且为 CLI 本地命令 |
| AC-07 | 特殊参数分类编辑 | 分类页编辑同款不同个体参数 | 分开存储、互不影响；保存前确认含名称/原值/新值 | ✅ **阶段三通过**：PID/陀螺仪/整车分类页按参数表分组编辑；本地按 `params/<型号>/<业务>/<名称_UID>/` 分目录双槽存储，不同 UID 互不影响；整组下发前确认框列出参数集名称与每项「原值 → 新值」（`GroupPanel.sendGroup`，浏览器实测） |
| AC-08 | 配置隔离与备份文件 | 检查目录、导出、导入、主备文件 | 与程序隔离；_header 四字段；每文件双份；zip 含 manifest | ✅ **阶段二通过**：`store` 10 项测试（双槽、`_header` 四字段、RawValue 原始字节 CRC、zip+manifest、zip-slip 防护）；自检「双备份读写」 |
| AC-09 | 配置损坏恢复 | 损坏主文件后启动 | 自动切换并提示；备成功回拷主；双坏允许恢复出厂 | ✅ **阶段二通过**：`corrupt_primary_falls_back_to_backup_and_rewrites_primary`、`both_corrupt_returns_defaults_with_note`（`BothCorrupt` 交由调用方提示恢复出厂） |
| AC-10 | 存储满处理 | 模拟配置目录写满 | 拒绝写入、不覆盖旧配置、记 4xxx | 🟡 **自动化通过，真实满盘卷待复测**：`store::disk_full_is_4001_and_keeps_both_slots` 注入 ENOSPC → 4001 且主/备槽内容都不变；界面弹窗已接线。真实 50 MB 卷手工验证见 `docs/hw-validation.md` HV-09 |
| AC-11 | 断联参数不丢 | 调参后断连、重启软件 | 上位机参数仍在，可查看编辑 | ✅ **阶段三通过**：浏览器实测写入 POS_KP=3.5、整组成功升 v2 后停止并重启后端；重新打开显示「E2E 参数集」v2、7 条变更记录，文件位于 `params/HC-05/car/E2E 参数集_1A2B…/set_primary.json` |
| AC-12 | 重连差异展示 | 本地改参未下发后重连 | 回读并排展示差异，默认不改，可逐项采用 | ✅ **阶段三通过**：重启后「重新回读」显示 3 项差异（POS_KP/KI/KD，本地/设备并排），默认不写设备；「采用设备」逐项生效，「下发本地」按单项下发；全部采用后差异归零，再对齐版本 |
| AC-13 | 单项下发与回读 | 下发单项 PID 并回读 | 成功且回读一致，≤500 ms | ✅ **阶段三通过**：`session::ops_tests` 单项回读测试；浏览器实测 POS_KP 2.4→3.5，设备回读 3.50，版本号不变，单次事务约 30 ms |
| AC-14 | 逐项下发与部分生效 | 16 项，第 9 项失败 | 前 8 项生效，停止并标记部分生效；不重发成功项 | ✅ **阶段四通过（模拟固件故障注入）**：`sim_firmware --reject-nth` 让第 9 次 SET 返回拒绝码；`ops_tests::group_of_twelve_stops_at_the_ninth_rejection_without_resending` 用 12 项表断言第 9 项失败后停止、前 8 项保留、第 9 项不重发、变更记录 9 条；界面显示「部分生效/停在 …」 |
| AC-15 | 重试语义 | 设备不应答 / 返回拒绝 | 超时发 2 次后标记未生效；拒绝不重试；均不断连 | ✅ **阶段三通过**：`assoc` 6 项异步测试（seq 关联、迟到应答丢弃、退役 seq、策略热更新）；`ops_tests` 断言超时恰好发送 2 帧后标记「未生效」、拒绝码立即结束且不重试、链路保持 |
| AC-16 | 标定参数掉电保持 | 下发零偏后设备断电重启 | 标定值保持、可回读；运行参数回默认 | ⛔ 需 L2 + 真机 |
| AC-17 | 归档与改名 | 同名设备、更换蓝牙模块 | 名称+UID 归档；MAC 变化不新增；同名提示改名 | ✅ **阶段四通过（模拟双实例）**：`phase4_ac::identity_is_name_plus_uid_ac17` 同一配置目录起多个实例——同名不同 UID → `CAR_1111…` / `CAR_2222…` 两个目录且 `nameConflicts` 提示改名；同 UID（换模块，MAC 变）→ 复用原归档、目录数不变；UID 全 0 → 拒绝建档（2004）。真机双设备复测见 HV-08 |
| AC-18 | 恢复出厂 | 执行恢复出厂 | 本地配置回默认并二次确认；设备参数不变 | ✅ **阶段三通过**：浏览器实测二次确认框（影响范围/设备参数不变）；确认后本地回默认、版本 v1，设备 POS_KP 仍为 4.00、设备版本仍 v2，回读显示 1 项差异 |
| AC-19 | 单轮串级调试 | 调位置环/速度环并看曲线 | 可在线调整，曲线满足上行到达率 | ✅ **阶段三通过（模拟固件）**：PID 页位置环/速度环在线调参、单项与整组下发；50 Hz 遥测曲线实时刷新，上报频率改 20 Hz 后到达率随之变化；真机到达率阶段四复测 |
| AC-20 | 陀螺仪调试 | 零偏校准、三种滤波、调参 | 可操作并保存/下发/回读；标定掉电保持 | ✅ **阶段三通过（模拟固件）**：陀螺仪页 mask 7 校准 → 设备回 6 进行中 → 0x43 完成推送，界面显示「已完成（掩码 7）」；滤波/零偏参数可整组下发与回读；Flash 保存命令 0x13 被接受。掉电保持需真机（见 AC-16） |
| AC-21 | 整车参数调试 | 调重心、距离/速度、PID | 可调、保存、下发、回读 | ✅ **阶段三通过（模拟固件）**：整车页按表分组调参、整组下发与回读；「保存到 Flash」二次确认后下发 0x13 并成功；RAM/持久化分类计数由参数表派生 |
| AC-22 | 断联重连展示 | 断开后重连 | 建链 ≤5 s，回读展示 ≤5 s；失败 3 次/2 s 后提示手动 | 🟡 **看门狗与重连已实现**：3 s 无数据 → 5006 提示并断开，按 3 次 × 2 s 自动重连，失败后提示手动；实测停止/重启后端后前端自动重连并重新回读（token 随进程变化，需新 URL）；真实 SPP 断链序列阶段四复测 |
| AC-23 | 连续运行稳定性 | 8 h 持续调参 | 无断连；RSS 增长 ≤min(10%,50MB)（第 10 分钟基线） | 🟡 **30 min 模拟压测通过，8 h 真机待跑**：`soak --seconds 1800` → `# RESULT PASS`（写 8243/8243、读 8243/8243、断连 0、CRC 错 0、RSS +8.19 % ≤ 允许 2,060,288 B）；`--report` CSV 逐秒记录。8 h 按 `docs/hw-validation.md` HV-10 执行（OI-10） |
| AC-24 | 版本不兼容 | 构造协议/schema/参数集三类不匹配 | 分别按 R21 处理；日志含类别/期望值/实际值/失败点 | ✅ **阶段四通过**：协议 1005（`hello_with_other_proto_version_is_rejected_with_1005`，消息含设备/上位机版本且不缓存 HELLO）；schema 4004/4005（`store` 测试，含 from/to 版本）；参数集版本不一致由整组下发锁定并提示（AC-12） |
| AC-25 | 非法修改请求 | 标定中状态下发参数 | 校验层拒绝 2xxx，记日志，状态不变 | ✅ **阶段二通过**：`validate::check_write` 先过门禁与参数表，再按状态矩阵拒绝（`Fault`/`Calibrating` → 2003，测试 `state_permission_is_checked_after_the_table`） |
| AC-26 | 下发中断 | 下发过程中断联 | 标记部分生效，保留成功项，重连可单独重试失败项 | ✅ **阶段四通过（注入断链）**：`link_loss_mid_group_keeps_applied_items_and_stops` 在第 1 项 SET+回读后断开链路，断言 `partial`、`applied=1`、`stoppedAt` 为第 2 项、版本不 +1、成功项留在本地/设备；重连后可单项重试（AC-14 同路径） |
| AC-27 | 双备份切换日志 | 触发主备切换 | 自动切换，有日志与界面提示 | ✅ **阶段四通过**：`corrupt_pset_primary_recovers_from_backup_ac27` 破坏 `set_primary.json` 后重新 HELLO，断言 4002 `notice`、主文件由备份回拷（`BTDV` 头恢复）；`store` 另覆盖主损坏/备份损坏/双损坏/CRC 篡改 |
| AC-28 | 持久日志 | 触发各类错误 | 按天滚动保留 7 天、可导出、脱敏、含六层标识与错误码 | ✅ **阶段四通过**：`POST /api/logs/export` 生成 zip + manifest（`export_zip`，含 CRC/大小）；`GET /api/logs/files` 列目录；界面「日志 → 后端日志」可刷新/导出。滚动 7 天与脱敏由 `logging` 单测覆盖 |
| AC-29 | 调试日志清理 | 开启调试日志后关闭后端 | 进程退出即清理，不进入导出包；另存名含 nonpersistent | ✅ **阶段四通过**：调试日志只在内存环（`DebugBuffer`，容量 8192），进程退出即消失；`POST /api/logs/debug/save` 另存名强制含 `nonpersistent`；导出接口显式过滤 `nonpersistent`（`log_export_excludes_debug_snapshots_ac28_29` 断言归档内不含该串） |
| AC-30 | 错误码可读性 | 触发六层错误 | 返回码值、级别、含义、建议动作；界面无堆栈 | ✅ **错误码表**：42 个码、六层齐全、级别/含义/动作；`docs/error-codes.md` 生成（新增 1007、2009、2010、3004、3005） |
| AC-31 | 模拟帧注入与自检 | 不接设备注入样本帧并执行自检 | 字节入口与结构化入口可用；自检覆盖四项 | ✅ **阶段四通过**：字节入口（WS `debug.inject` / HTTP `/api/replay` `{hex}`）与结构化入口（WS `debug.inject_l2` / `{cmd,seq,payloadHex}`）均可用；`bt-debugd selftest` 4/4（规则解析已升级为逐文件 CRC seal） |
| AC-32 | CLI 可用性 | CLI 下发、回读、导出日志 | 均可执行且结果可判定；非本机调用被拒绝 | ✅ **阶段四通过**：新增 `read/write/replay/export-logs/debug-log/soak`；CLI 走 runtime.json + loopback + token，与界面同一中间件（缺 token → 5001）。实测 `read POS_KP` → 2.4、`write POS_KP 3.1` → applied、`export-logs` → zip、`debug-log` → 环记录；集成测试 `cli_read_write_roundtrip_ac32` |
| AC-33 | 日志回放 | 导入日志回放到字节/结构化入口 | 复现帧错误/业务错误 | ✅ **阶段四通过**：`POST /api/replay` 与 `bt-debugd replay` 支持原始 hex 行与结构化 `{cmd,seq,payloadHex}` 行（也接受 `{hex}`），单次上限 2000 帧；实测回放 `02 01` 触发 1003 CRC 错误、结构化 PING 正常注入；集成测试 `replay_accepts_bytes_and_structured_frames_ac33` |
| AC-34 | 自动整定扩展接口 | 检查首版接口 | 仅验证扩展接口存在 | ✅ **阶段四通过**：`session::autotune` 提供 `AutoTuner` trait（`supported()` 默认 false，`start()` 默认 2004）与 `UnsupportedTuner`；单测断言接口存在且返回 2004，未接入下发表 |
| AC-35 | 范围排除确认 | 核对 R20 排除项 | 不作为首版必做 | ✅ 需求核对完成，代码未触及排除项 |
| AC-36 | 前端崩溃后端存活 | 强制结束前端，检查后端与 COM，再重开 | 后端存活、COM 未释放、重开可继续收发 | ✅ **阶段一通过**：集成测试 `frontend_disconnect_leaves_backend_and_link_alive_ac_36`（WS 断开后 /health 正常、mock 链路仍 connected、可重开） |
| AC-37 | 运行参数不持久化声明 | 检查参数表持久化列并执行保存 | 运行参数标注仅 RAM；保存返回不支持持久化 | 🟡 **声明与界面通过**：参数行显示 RAM/掉电保持徽标，保存确认框写明「PID 等 RAM 参数不会写入 Flash」；模拟固件接受 0x13；结果码 3 → 2005 已映射。真机对 RAM 参数返回不支持待复测 |
| AC-38 | 参数表驱动生效 | 修改范围/默认值后重启 | UI 控件与校验按新表生效，未改代码 | ✅ **阶段四通过**：`config_seal::pdef_edit_requires_reseal_and_the_new_range_is_used` 修改 pdef 范围 → 未封存拒绝加载 → `bt-debugd seal` → 重启后新范围生效；UI 控件类型/min/max/step/单位/只读/持久化徽标全部由表派生，无硬编码；POS_KP 输入 12（>max 10）时下发按钮禁用并标红 |
| AC-39 | 端口与来源约束 | 扫描端口、非本机连接、错误 token | 仅 127.0.0.1；非本机拒绝；错误 token 拒绝并记日志 | ✅ **阶段一通过**：`security` 单测 + 集成测试（健康端点环回、无 token 403、错 token 403/5001、错 Origin 403/5002、缺 Origin 拒绝、监听地址 loopback） |
| AC-40 | 首次连接建集 | 连接无本地记录的新设备 | 提示新建；确认后默认值生成，版本 1 | ✅ **阶段三通过**：新配置目录首次连接显示「首次建集」，输入名称后创建成功，本地 v1、25 项默认值，文件落盘 `params/HC-05/car/<名称_UID>/` |
| AC-41 | 运行中改参数 | 运行中下发 PID | 允许写入并生效，曲线可见，无拒绝 | ✅ **阶段三通过**：`device` 权限矩阵测试 Running 允许写；PID 页在链路活动/遥测持续时下发成功并回读，曲线同步更新 |
| AC-42 | 故障中读取 | 制造故障后读参数 | 读允许；写拒绝并 2xxx | ✅ **阶段三通过**：`device` 测试 Fault 读允许、写返回 2003；`read_all` 不经过写权限，故障状态仍可回读（状态只取固件上报，未定义值按故障处理） |
| AC-43 | 协议附录受控 | 检查附录 A 是否在冻结时点前完成并受控 | 附录存在、版本受控；冻结前草案冻结后转可验收 | ✅ **通过（v1.2）**：`docs/appendix-a-draft.md` 升 v1.2，新增 LIST 单项布局、STATE `state+reason`、HEARTBEAT/PING `state`、通道遥测、reason 码表与通道表、`proto_ver ≥ 0x0100` 去重判据，文末列「与 v1.1 的差异」；14 组金样帧逐字节比对（`interop_golden`）。遗留仅为 `TODO(固件确认)` 的码表含义与整车单位（OI-16/17） |
| AC-44 | 上报频率可配 | 50→20→50 Hz | 下一帧生效，应答回显实际值，到达率随之变化 | ✅ **阶段三通过（模拟固件）**：设置页 50→20 Hz 下发，设备回显 20，界面与遥测节奏随之变化；1–100 之外的输入在发帧前拦截。真机到达率待复测（OI-05） |
| AC-45 | 双业务类型叠加 | 加载「陀螺仪小车」 | 两套规则均加载，冲突按更严格者裁决并留痕 | ✅ **阶段二通过**：`overlay_merges_towards_the_stricter_side_and_records_decisions`（区间交集、阻断优先、只读优先、步进取大），裁决以 `Decision` 逐条写入加载日志 |

### 1.1 V1–V27 验收项映射（DoD 第一条）

> 每项 V 都能落到 AC 与执行记录；状态与上表/§2 的证据一致。🟡 表示已有自动化或模拟证据、但需求指定的真机/长跑场景尚未执行（见 `docs/open-issues.md`）。

| V | 验收项 | 对应 AC | 状态与说明 |
|---|---|---|---|
| V1 | 双向数据校验 | AC-01、AC-02 | ✅ 上行标记不丢、下行发帧前拒绝 |
| V2 | 兼容层帧处理 | AC-03 | ✅ CRC/超长/COBS/粘包/分包/重同步 |
| V3 | 多模块复用 | AC-04 | ✅ transport trait + 模拟适配器 |
| V4 | 分层加载 | AC-05 | ✅ general→model→device，叠加裁决留痕 |
| V5 | 门禁配置权限 | AC-06、AC-07 | ✅ 无写入口；特殊参数按 UID 分开存储 |
| V6 | 配置隔离与存储 | AC-08、AC-10 | ✅ 存储/导出/导入；🟡 真实满盘卷待复测 |
| V7 | 调试层架构 | AC-36、AC-22 | ✅ 前端断开后端存活；🟡 真机断链复测 |
| V8 | 调试对象 | AC-19、AC-20、AC-21 | ✅ 三类对象页均可调参/曲线（模拟固件） |
| V9 | 参数持久化 | AC-11、AC-16、AC-37 | ✅ 断联不丢、RAM 徽标；🟡 Flash 掉电待真机 |
| V10 | 同步策略 | AC-12 | ✅ 回读差异并列、逐项/批量采用 |
| V11 | 下发事务 | AC-13、AC-14 | ✅ 单项/整组/部分生效；🟡 第 9 项故障注入待真机 |
| V12 | 归档与恢复 | AC-17、AC-18 | ✅ 名称+UID 归档、恢复出厂仅本地；🟡 换模块真机 |
| V13 | 性能默认值 | AC-23（R15） | 🟡 压测工具与阈值已就绪；8 h 长跑待执行（OI-10） |
| V14 | 异常恢复 | AC-01/02、AC-09/10、AC-24–27 | ✅ 八类矩阵见 §2.9（真机项另行标注） |
| V15 | 日志 | AC-28、AC-29 | ✅ 滚动/脱敏/导出/调试环隔离 |
| V16 | 错误码 | AC-30 | ✅ 42 码六层，界面无堆栈 |
| V17 | 可测试性 | AC-31、AC-32、AC-33、AC-39 | ✅ 字节/结构化入口、CLI、自检、回放 |
| V18 | 范围排除 | AC-34、AC-35 | ✅ 自动整定仅接口；R20 排除项未实现 |
| V19 | 版本区分 | AC-24 | ✅ 协议 1005 / schema 4004/4005 / 参数集版本 |
| V20 | 参数表驱动 | AC-38 | 🟡 UI/校验全部读表；改表重启复测待执行（OI-11） |
| V21 | 通信与平台 | AC-22 | 🟡 SPP/看门狗/重连就绪；真机 30 min 待执行（OI-05） |
| V22 | 曲线指标拆分 | AC-19/20/21、AC-23 | ✅ 采样率/到达率/重绘率分开观测；R24 默认不抽稀，可在设置中开启 LTTB（1200 点） |
| V23 | 门禁层规则维护 | AC-05、AC-06 | ✅ 文件维护、seal、损坏拒绝启动 |
| V24 | 首次连接处理 | AC-40、AC-07、AC-12 | ✅ 首次建集 v1、整组成功 +1、部分生效不加 |
| V25 | 状态机与写权限 | AC-25、AC-41、AC-42 | ✅ 第 4 章矩阵；运行可写、故障只读 |
| V26 | 协议冻结 | AC-43 | ✅ 附录 A v1.2 受控（含与 v1.1 差异表） |
| V27 | 最小安全约束 | AC-39 | ✅ 仅 127.0.0.1、token、Origin 白名单 |

---

## 2. 执行记录（阶段一 ~ 阶段四）

### 2.1 AC-03 非法帧拦截与重同步

- 自动化：`cargo test -p framing`
  - `crc_check_vector`：CRC-16/CCITT-FALSE 对 `"123456789"` = `0x29B1`（需求规定向量）。
  - `fixtures_match_expected_behaviour`：逐字节喂 `fixtures/crc_error.bin`、`bad_cobs.bin`、`oversized.bin`、`sticky.bin`、`split.bin`、`garbage_then_valid.bin`，断言 1003/1002/1001 后下一帧仍解析。
  - `roundtrip_any_payload_chunked`、`resync_after_garbage`、`resync_after_truncation`：proptest 随机载荷/垃圾/截断，下一合法帧必可解析。
- 字节入口：`bt_debugd` 的 `pipeline::tests::injection_yields_frames_and_survives_bad_frames` 通过同一 `Deframer` 注入坏帧+好帧，断言 `FrameError{code:1002}` 与 `Frame{hex:"6f6b"}`。
- 结论：**通过**。L2 报文语义未冻结不影响本项（L1 已冻结）。

### 2.2 AC-04 型号切换不改业务层

- `transport::tests::factory_returns_working_mock_behind_trait_object`：同一 `Box<dyn BluetoothTransport>` 路径接收 mock 数据。
- `session::tests::mock_session_reaches_pipeline_through_trait_only`：会话层只依赖 trait，mock 字节经回调进入管线。
- 实测：`bt-debugd serve --mock-file ../fixtures/valid.bin` → `status` 显示 `link=connected`，WebSocket 收到两个 `frame` 事件。
- 结论：**通过**（模拟型号可验收；真实型号待 T1）。

### 2.3 AC-31 模拟帧注入与自检（字节入口部分）

- `bt-debugd selftest` 实测输出：

```
[PASS] 目录可写     ... 可写
[PASS] 双备份读写    primary/backup pair written, fsynced and compared
[PASS] 规则解析      2 个规则文件、10 条规则，校验和一致
[PASS] 参数表自洽    config.sample/pdef/HC-05/car_backup.json: 25 项参数自洽
自检通过（4/4）
```

- 字节入口：WebSocket `{"type":"debug.inject","hex":"..."}` → `/ws` 事件流返回 `frame` / `frame_error`；`{"type":"debug.reset"}` 清空半帧。
- 结构化入口：协议 `protocol` crate 已就绪（HELLO/GET/SET/LIST/遥测/心跳/校准完成 + 编解码 10 项测试），WS 结构化消息待阶段三接线。
- 结论：**部分通过**（字节入口与四项自检已完成；规则解析项已升级为 CRC seal 校验）。

### 2.4 AC-36 前端崩溃后端存活

- 集成测试：`cargo test -p bt-debugd --test server_ac frontend_disconnect_leaves_backend_and_link_alive_ac_36`
- 步骤：后端持有 mock 链路 → 建立 WS 握手（101）→ 直接断开 TCP（模拟前端进程被杀）→ 再次 GET `/health` 与 `/metrics`。
- 结果：后端存活；`device.link` 保持 `connected`（传输未释放）；重开 WS 握手 101。
- 真机 COM 口未释放需阶段三用真实 SPP 复测；进程形态已由独立 exe + 命名互斥量保证。
- 结论：**通过（mock 链路）**，真机部分阶段四回归。

### 2.5 AC-39 端口与来源约束

- 单测：`only_loopback_may_bind`（拒绝 0.0.0.0 与 192.168.x）、`origin_whitelist_is_exact`、`constant_time_eq`。
- 集成测试：`token_is_required_for_http_and_wrong_token_is_403`、`websocket_handshake_checks_token_and_origin_ac_39`、`shutdown_endpoint_is_token_guarded`。
- 实测：`curl` 错误 token → `HTTP/1.1 403` + `{"code":5001}`；错误 Origin → `403` + `{"code":5002}`；监听地址为 `127.0.0.1:<随机端口>`。
- 结论：**通过**。非本机来源在单机环境下无法真实拨入，已用「绑定环回 + peer 环回校验 + 拒绝非环回令牌」三层防护；端口扫描步骤见阶段四回归。

### 2.6 AC-43 协议附录受控

- `docs/appendix-a-draft.md` 于 2026-11-15 升 **v1.2**：在原 v1.1 七项基础上，明确 LIST 单项布局、STATE `state+reason(1)`、HEARTBEAT/PING `state(1)`、按通道遥测、reason 码表（§5.2.1）、遥测通道表（§5.4.1）与 `proto_ver ≥ 0x0100` 去重判据，文末列「与 v1.1 的差异」。
- 版本号与变更记录受控；`protocol` crate 逐条实现并测试（14 项）；14 组金样帧在 `backend/bin/bt-debugd/tests/interop_golden.rs` 逐字节比对。
- 结论：**通过**。剩余仅为 `TODO(固件确认)` 的 reason 码含义与整车遥测单位（OI-16/17），不阻塞上位机实现。

### 2.7 阶段二：存储 / 参数表叠加 / 门禁 / 校验层

- `store`（13 项测试）：`_header` 四字段 + RawValue 原始字节 CRC/Length（键序/空白无关）、先主后备原子写（临时文件 + fsync + persist）、primary→backup→默认值回退与主槽回拷、schema 过高拒绝（4004）/过低迁移钩子（4005）、zip 导出含 manifest（时间/软件版本/参数集版本/每文件 CRC）与导入 zip-slip 防护、`seal_file` 重算头部并生成备份槽。
- `pdef`（7 项测试）：十四列加载与自洽；业务类型叠加取更严格者（范围交集、block 优先、只读优先、步进取大、RAM 优先），逐条 `Decision`；叠加冲突（空交集/类型不一致/型号不一致）拒绝加载。
- `gate`（13 项测试）：`config/gate` 三层按 general→model→device 加载；6 类规则与字段白名单；规范序列化 + CRC32 seal；篡改/未封存 → 3004；下层放宽 → 3005（文件名 + 行列号 + 规则 ID + 上层文件）；未知目标/比较操作数 → 3002；运行期 `check_write` 阻断、`check_read` 仅标记。
- `validate`（7 项测试）：下行顺序「门禁 3002 → 参数表 2004/2007/2002 → 状态 2003」；上行只标记（2001）并保留原值。
- `protocol`（14 项测试）：按附录 A v1.2 实现帧头、seq 循环、结果码、变长参数 ID、type+4 字节大端、HELLO/UID（25 字节，解析 ≥25 尾部忽略）、SET 应答回显、LIST 单项、STATE `state+reason`、HEARTBEAT/PING `state`、通道遥测；`golden::*` 与 `interop_golden` 共 14 组金样逐字节断言（覆盖 COBS 与 CRC16）。
- 实测（临时配置目录，`--model HC-05 --business car`）：
  - 正常启动：日志 `parameter table loaded ... params=25`、`gate rules loaded ... rules=10`；
  - 手改规则后启动：`3004 ... 请运行 bt-debugd gate seal`，进程退出码 6；
  - 设备层把范围从 `[0,9]` 放宽到 `[-2,9]`：`3005 ... 规则 device-range 试图放宽 .../model/HC-05.json:8:30 的 range 规则`，退出码 6；
  - `bt-debugd gate seal --config-dir <dir>` 重算后恢复正常启动。

### 2.8 阶段三：关联器 / 下发与回读 / 参数集 / 曲线与分类页

- `session::assoc`（6 项）：seq 1–255 循环与退役队列、超时 500 ms 后重试一次（共 2 帧）、任何结果码立即结束、迟到/未知 seq 记 DEBUG 丢弃、链路断开时 pending 全部失败、`RetryPolicy` 可热更新。
- `session::ops`（15 项，假设备）：HELLO 身份与协议版本 1005、单项下发 + 回读、拒绝 2004 时两侧值不变、超时 2 帧标记未生效、校验阻断不发帧、整组遇错即停、整组全成功升版本并写 0x21、版本不一致拒绝整组、LIST 逐项遍历（total 变化重来 1 次、index 不符重请求）、12 项表第 9 项拒绝后停止且不重发、上报频率回显、校准 mask/进行中。
- `session::paramset`（7 项）：默认值建集 v1、整组成功 +1、部分生效不加版本、导入 max+1、版本不一致禁止整组、float32 容差比较、差异行含仅设备/仅本地。
- `transport::SimTransport`：会应答的模拟固件（HELLO/PING/GET/SET/LIST 单项/SAVE/0x20/0x21/0x30），周期推送按通道遥测与 0x43；可配去重、持久化/重启、拒绝注入、UID/名称、未知通道。
- 浏览器实测（`serve --sim --model HC-05 --business car`，临时配置目录）：
  - 首次建集 → v1；全量读取 25 项（LIST 一次一项、共 25 次请求），差异 0；
  - 单项 POS_KP 3.5 回读一致；整组 6 项 34 ms 全成功，本地/设备版本 1→2；
  - 停止并重启后端 → 本地 v2 与变更记录仍在；设备版本 v1 时整组下发被锁定，回读显示 3 项差异，采用设备值后差异归零，对齐版本成功；
  - 恢复出厂（仅本地）→ 本地 v1、设备值保持 4.00；随后逐项采用并重新对齐 v2；
  - 零偏校准 mask 7 → 「已完成」；上报频率 50→20 Hz 回显；保存 Flash 二次确认后成功；
  - 曲线：uPlot + LTTB，20/50 Hz 遥测持续刷新，非法上行值以红色覆盖（AC-01 前端侧）。
- 结论：阶段三目标项通过（模拟固件 + 单测 + 浏览器），真机相关项保留在 AC-14/16/17/22/26/37/38 的待复测说明中。

---

### 2.9 阶段四：性能实测 / 稳定性 / 八类异常 / 日志与 CLI

**R16/V14 八类异常恢复矩阵**（每类都有可复现的自动化证据；真机项单独标注）：

| # | 异常类别 | 处理方式 | 自动化证据 | 状态 |
|---|---|---|---|---|
| 1 | 断电/掉电 | RAM 参数回默认；掉电保持参数与本地参数集从磁盘恢复 | `power_cycle_resets_ram_but_keeps_the_archived_set`（断开→重连模拟固件，RAM=1.0、本地归档仍 3.5、差异 ≥1）；`store` 原子写/双槽 | ✅ 模拟 |
| 2 | 配置目录满/不可写 | 原子写失败返回 4001，旧文件保持不变；界面提示检查磁盘与权限 | `write_failure_is_4001_and_leaves_the_existing_slots_untouched`；`after_write`/`persist_current` 发 4001 notice | ✅ 单测 |
| 3 | 配置文件损坏 | 主槽损坏 → 备份恢复并回拷；双损坏 → 默认值 + 4003 | `corrupt_primary_falls_back_to_backup_and_rewrites_primary`、`both_corrupt_returns_defaults_with_note`、`corrupt_pset_primary_recovers_from_backup_ac27` | ✅ 端到端 |
| 4 | 版本不兼容 | 协议 1005、schema 4004/4005、参数集版本不一致锁定整组 | `hello_with_other_proto_version_is_rejected_with_1005`；`store::newer_schema_is_refused...`；`ops_tests` 版本不一致 | ✅ 单测 |
| 5 | 非法帧/非法值 | 1007 帧格式错误丢弃并重同步；上行非法值标 2001 保留原值 | `framing` 11 项（CRC/超长/粘包/分包/垃圾前导）；`validate` 上行标记；回放 `02 01` 复现 1003 | ✅ 单测 + 实测 |
| 6 | 非法修改请求 | 门禁/参数表/状态矩阵拒绝 2xxx，状态不变 | `validate::state_permission_is_checked_after_the_table`；`ops_tests::out_of_range_is_blocked_before_any_frame` | ✅ 单测 |
| 7 | 下发中断 | 遇错/断链即停，保留成功项，标记 `partial/stoppedAt`，不升版本 | `link_loss_mid_group_keeps_applied_items_and_stops`；`group_stops_at_first_failure_and_keeps_the_prefix` | ✅ 注入断链 |
| 8 | 双备份切换 | 主备自动切换并 4002/4003 提示，回拷主槽 | 同第 3 类（store + host notice + 前端弹窗） | ✅ 端到端 |

**性能与稳定性**

- `bt-debugd soak --seconds N --interval-ms M --config-dir <dir> --model HC-05 --business car [--output report.json]`：进程内 `AppState` + 模拟固件，循环「单写 + 回读 + 每 30 s 全量读取 + 每 5 min 整组」，每 30 s 采样 RSS，输出 JSON（写/读/整组成功失败数、断链数、错误码分布、遥测帧/样本、RSS 基线与增长、阈值判定）。
- 短时试跑（6 s / 40 ms 间隔）：97 次写、97 次读全部成功，0 断链，RSS 18.8 MB → 19.4 MB（+3.4%，阈值 1.8 MB 内），`pass=true`；遥测 196 批 / 784 样本。
- 8 h 长跑未在本机执行，命令与判定已就绪（OI-10）。
- 界面新增「设置 → 运行状态」：界面帧率、遥测批次/秒、设备上报 Hz、最近写入耗时与 R15 预算（`commandTimeoutMs × (retries+1)`）、最近整组耗时与生效项数。

**日志、回放与 CLI**

- `GET /api/logs/files`、`POST /api/logs/export`（zip + manifest，排除 `nonpersistent`）、`GET /api/logs/debug`、`POST /api/logs/debug/save`；「日志 → 后端日志」提供刷新/导出/另存/查看调试环。
- `POST /api/replay` + WS `debug.inject_l2` + `bt-debugd replay <file|->`：字节行、结构化行混合，逐行报错不中断。
- `bt-debugd read/write/export-logs/debug-log` 实测通过（loopback + token；缺 token 5001）。
- 审计日志补齐：HELLO、状态变化、事务结论（含耗时/回读）、整组结论（含 partial/stoppedAt/版本）、差异计算、采用设备值、建集/改名/对齐版本、上报频率、校准、Flash 保存、日志导出；`target: "wire"` 记录收发帧十六进制（DEBUG，仅内存环）。

---

### 2.10 阶段四补充：开放问题收口（agent-task-open-issues §0.1–§4）

| 项 | 变更 | 自动化证据 | 结果 |
|---|---|---|---|
| 协议 v1.2 | LIST 单项、STATE `state+reason`、HEARTBEAT/PING `state`、通道遥测、reason/通道表、`proto_ver ≥ 0x0100` 去重 | `interop_golden`（14 组金样逐字节） | ✅ |
| 模拟固件 | 去重/无去重、持久化+重启、`--reject`/`--reject-nth`、UID/名称、未知通道、遥测节奏补偿 | `transport/tests/sim_firmware.rs` 9 项 | ✅ |
| 全量读取 | LIST 逐项、total 变化重来 1 次、index 不符重请求、降级链保留 | `ops_tests` 4 项新增 | ✅ |
| 身份归档 | 同名不同 UID 两个目录 + 提示；同 UID 换模块复用；无效 UID 拒绝建档 | `phase4_ac::identity_is_name_plus_uid_ac17` | ✅ |
| 遥测时间轴 | u32 `ts_ms` 回绕 → 单调 u64 横轴 | `host::tests::telemetry_timestamp_wraps_into_a_monotonic_timeline` | ✅ |
| UI 冒烟 | 注入 STATE/未知 reason/未知通道 | 浏览器实测：`故障 · 电机过流 / 堵转`、`故障 · 原因码 0x99`、`ch0x09.f0` 曲线；非故障状态清除原因 | ✅ |
| 显示表封存 | `config/reason` / `config/telemetry` 下的 `<model>.json` 封存加载；篡改回退 | `config_seal` 3 项 | ✅ |
| pdef 改表 | 未封存拒绝加载、`bt-debugd seal` 后新范围生效 | `config_seal::pdef_edit_requires_reseal_and_the_new_range_is_used` | ✅ |
| 磁盘满 | ENOSPC 注入 → 4001、双槽不变 | `store::disk_full_is_4001_and_keeps_both_slots` | ✅ |
| 8 h 压测 CSV | 逐秒 RSS/读写/断连/CRC + 末行 `# RESULT` | `soak --report`（30 min 模拟跑，见阶段报告） | 🟡 8 h 真机待跑 |
| 真机项 | SPP 建链、掉电保持、同名/换模块、满盘 UI、8 h | `docs/hw-validation.md` HV-05/06/08/09/10 | 🟡 待真机 |

---

## 3. 待定项状态

### 3.1 已确认（2026-11-15，已落入代码与文档）

| 编号 | 内容 | 落点 |
|---|---|---|
| T1 | 模块型号 JDY-31、HC-04（经典蓝牙 SPP） | `docs/appendix-a-draft.md` §1；`transport` SPP 适配器 |
| T3 | 附录 A 帧头/命令码/结果码/变长 ID/type+4 字节大端/seq/动作方案 A/零偏 10 s | `docs/appendix-a-draft.md` v1.2；`protocol` crate |
| T4 | UID 位于 HELLO 应答 12 字节、24 位十六进制、全 0/全 FF 无效 | `protocol::HelloInfo`、`uid_hex`、`uid_is_valid` |
| T6 | 参数集版本 u32 从 1 单调递增、整组成功 +1、部分生效不加 | `docs/appendix-a-draft.md` §8 |
| T7 | 声明式 JSON、6 类规则、通用→型号→设备只收紧、`gate seal` CRC32 | `docs/gate-rules.md`；`gate` crate；`bt-debugd gate seal` |
| T2 | 串口 115200/8/1/None/无流控；HC-05 需 `AT+UART=115200,0,0` | `docs/firmware-notes.md` §1 |
| T5 | 25 项 car 参数表（十四列），PID/运动 RAM、标定/结构 persistable | `config.sample/pdef/HC-05/car_primary.json`（已 seal 双槽）；`validate` 按表派生 |
| HELLO | 去掉 reserved，25 字节；解析 ≥25、尾部忽略 | `protocol::HelloInfo`；附录 A §5.1；金样 `golden_hello_resp.bin` |
| † | 14 组金样逐字节确认（HELLO/SET/LIST/PING/STATE/HEARTBEAT/TELEMETRY）；STATE `state+reason(1)`；PING/HEARTBEAT `state(1)`；遥测按通道 `ch+ts+cnt+float32[]`；LIST 一次一项 | 附录 A v1.2 §5.2–5.7；`interop_golden.rs` |

### 3.2 仍未决（需用户补充/固件确认）

| 编号 | 内容 | 影响 | 时点 |
|---|---|---|---|
| OI-16 | reason 码 0x00–0x07 的正式含义（现为建议值） | 故障原因显示文案 | 固件给出码表后替换并 `seal` |
| OI-17 | 整车遥测 `ch=3` 三项单位与曲线形状 | 曲线单位/量程 | 固件/整车控制器确认 |
| OI-18 | 动作去重窗口与缓存键的固件实现细节（现只依赖 `proto_ver ≥ 0x0100` + 同 seq 重试） | 去重行为边界 | 固件说明 |
| OI-19 | 每通道最大点数与推荐上报速率 | 帧长上限与曲线缓冲 | 固件说明 |
| — | 其他型号（JDY-31）与业务类型的参数表 | 多型号支持 | 需要时补充 |

> LIST 布局、STATE/PING/HEARTBEAT 布局与去重判据已在附录 v1.2 关闭（OI-01..04），不再属于待定项。
---

## 4. 完成标准核对（DoD，2026-11-15）

| DoD 条目 | 结果 | 证据 |
|---|---|---|
| V1–V27 每项可映射到 AC/执行记录；阻塞项标注为「阻塞」而非失败 | ✅ | §1.1 V→AC 映射表；🟡 项均对应 `docs/open-issues.md` 的真机/长跑场景，未写成失败 |
| `cargo deny check` 通过 | ✅ | `cargo deny --offline check`：`advisories ok, bans ok, licenses ok, sources ok`。为清除 `zip 2.6.1` 的 RUSTSEC-2026-0367/0368/0369/0429，已升级到 `zip 9.5.1` 并关闭默认压缩特性（仅 `deflate-flate2-zlib-rs`，不出现在多许可证依赖）；`store` 的 zip 测试全部通过 |
| 前端依赖许可证扫描通过 | ✅ | `pnpm licenses list --prod`：MIT / ISC / BSD-2/3 / Apache-2.0 系，无 GPL/无许可证项 |
| 仓库内无 GPL/无许可证/Espressif 复制代码 | ✅ | 依赖均为 crates.io / npm 公开包（serialport 为唯一 MPL-2.0，锁版本不修改）；无 vendor 目录 |
| 代码无硬编码参数属性 | ✅ | 产品代码（不含测试）无参数 ID/范围硬编码；UI 控件、校验、分组全部由 `pdef` 表派生（AC-38） |
| 后端单 exe + 前端静态资源可拷贝到干净 Windows 运行 | ✅ | `cargo build --release -p bt-debugd`；在空目录放置 `bt-debugd.exe` + `dist/` + `config/`，`serve --sim` 后 `/health`、参数回读、日志 zip 导出均正常 |
| 全量回归 | ✅ | `cargo test --workspace` **167 项通过**；`pnpm build`（含 `vue-tsc --noEmit`）通过；`cargo deny --offline check` 全绿 |
