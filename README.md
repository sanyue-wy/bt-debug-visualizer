# BT Debug Visualizer（蓝牙调试可视化上位机）

Windows 10/11 上通过经典蓝牙 SPP（虚拟 COM 口）对小车 / 陀螺仪 / 陀螺仪小车做在线调参、曲线可视化与参数管理的上位机。
架构：**Web 前端（Vue 3 + Vite + uPlot）+ 本地独立后端 `bt-debugd`（Rust + tokio）**，二者通过 127.0.0.1 WebSocket 通信。

## 交给 AI 的入口
1. 先读 `docs/AGENT_PROMPT.md`（执行提示词：选型、协议语义、阶段任务、验收标准）。
2. 需求唯一来源：`docs/requirements-v1.2.pdf`（R1–R34 / V1–V27 / AC-01–AC-45）。
3. 界面以 `design/prototype/index.html` 为准（浏览器直接打开，可交互），视觉规范见 `design/DESIGN.md`。
4. `docs/tech-reference-v2.0.pdf` 是开源借鉴调研，已审查，冲突处以 AGENT_PROMPT 为准。

## 目录
```
docs/                 需求、借鉴调研、Agent 执行提示词
design/prototype/     已定稿的可交互界面原型（单文件 HTML，离线可开）
design/DESIGN.md      设计规范：色值、间距、组件、交互约定
frontend/             Vue 3 + Vite + TS 骨架（已能 pnpm build），tokens.css 已从原型提取
backend/              Rust workspace：L1 framing、L2 protocol、transport（SPP/Mock）、device 状态机、
                      errors 错误码表、logging、pdef（含业务类型叠加）、store（双槽配置）、
                      gate（门禁规则）、validate（校验层）、bt-debugd（HTTP/WS/CLI/自检）
config.sample/        配置目录结构样例（R7；gate/ 规则、pdef 25 项 car 表、reason/ 原因码表、telemetry/ 通道表均已 seal）
fixtures/             样本帧 .bin（合法/CRC 错/超长/非法 COBS/粘包/分包/垃圾前导 + 金样帧）
docs/appendix-a-draft.md  协议附录 A **v1.2**（T3/T4/T6 + LIST/STATE/PING/HEARTBEAT/通道遥测 + 14 组金样帧 + 与 v1.1 差异）
docs/gate-rules.md    门禁规则文件规范（T7）
docs/firmware-notes.md    固件/装配说明（T2 串口与 HC-05 AT 设置、T5 表、金样帧）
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
| frontend | 七个页面（总览 / 电机 PID / 陀螺仪 / 整车 / 参数集与版本 / 日志 / 设置）按原型实现；uPlot 实时曲线 + 自写 LTTB 抽稀、非法点红色覆盖；Pinia store 统一 WS 请求（`rid` 关联）与事件；阶段四新增「日志 → 后端日志」（文件列表 / 导出持久日志 / 另存调试日志 / 查看调试环）与「设置 → 运行状态」（帧率、遥测批次、最近写入/整组耗时与 R15 预算）；`pnpm build` 通过 |
| backend | 阶段一：L1 framing（含属性测试）、SPP/Mock transport、七状态机与写权限矩阵、错误码表、日志与脱敏、单实例 + runtime.json、R34 安全、自检、CLI、WS/HTTP 服务、字节入口。阶段二：L2 `protocol`、双槽 `store`（RawValue CRC、主备回退、zip 导出/导入）、`pdef` 业务类型叠加、`gate` 声明式门禁（6 类规则 + CRC32 seal + 只收紧叠加）、`validate` 上下行校验。阶段三：`session`（seq 关联器 + 超时重试、单项/整组下发与回读、参数集版本规则、回读差异）、`transport` 会应答的模拟固件、`host` 参数集归档与遥测聚合、WS 命令面、看门狗重连、性能设置。阶段四：CLI `read/write/replay/export-logs/debug-log/soak/seal`、日志导出与调试环接口、回放（字节 + 结构化）、`session::autotune` 扩展接口、八类异常恢复自动化测试、审计日志收口。开放问题收口：协议升 v1.2、模拟固件故障注入（去重/无去重、持久化重启、拒绝注入、未知通道）、显示表封存、8 h 压测 CSV。`cargo build` / `cargo test --workspace` / `pnpm build` 通过 |
| 协议附录 A（L2） | **v1.2**（`docs/appendix-a-draft.md`）：LIST 单项、STATE `state+reason`、HEARTBEAT/PING `state`、通道遥测、reason/通道表、`proto_ver ≥ 0x0100` 去重；14 组金样帧逐字节比对 |
| 完成标准（DoD） | 见 `docs/test-cases.md` §1.1（V1–V27 映射）与 §4（许可证/安全公告/可移植包/回归）；`cargo deny` 全通过，release 单 exe + dist 已在空目录实测 |
| 验收 | 阶段一~三通过项保持；阶段四新增通过：AC-14（第 9 项拒绝注入）、AC-23（30 min 模拟压测；8 h 见 OI-10）、AC-24、AC-26、AC-27、AC-28、AC-29、AC-32、AC-33、AC-34、AC-38；仍部分通过/待真机：AC-10、AC-16、AC-17、AC-22、AC-37。详见 `docs/test-cases.md` §2.9–2.10 与 `docs/hw-validation.md` |

## 快速开始
```bash
# 前端
cd frontend && pnpm install && pnpm approve-builds && pnpm dev
cd frontend && pnpm build                    # 产物 frontend/dist，后端默认读取

# 后端（Windows；Rust stable）
cd backend && cargo build && cargo test
cargo run -p bt-debugd -- serve --sim --model HC-05 --business car --config-dir <配置目录> --no-open
#   启动日志会打印带一次性 token 的 URL；--mock-file 仅回放字节，不响应请求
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
- T1–T7 已全部确认：T2 串口 115200/8/1/None/无流控（HC-05 需 `AT+UART=115200,0,0`，见 `docs/firmware-notes.md`），T5 为 25 项 car 参数表。附录 A 升 **v1.2**，`protocol` 与 `interop_golden` 按 14 组金样帧逐字节测试；LIST/STATE/PING/HEARTBEAT/遥测布局与去重判据已关闭（OI-01..04），剩余 `TODO(固件确认)`：reason 码含义、整车遥测单位（OI-16/17）。
- 门禁规则文件由维护者直接编辑，UI/API 无修改入口；**手改后必须执行 `bt-debugd gate seal`**，否则启动时以 3004 拒绝。
- 重新 `pnpm build` 后浏览器可能仍缓存旧 `index.html`：强刷或给 URL 加查询串（如 `&cb=2`）。
- 后端重启会更换一次性 token，旧页面 URL 失效；从启动日志或 `runtime.json` 取新 URL。
- `soak` 不占用 COM 口、不监听端口，用进程内模拟固件；建议使用独立配置目录，避免与正在运行的 `serve` 争用参数集文件。
