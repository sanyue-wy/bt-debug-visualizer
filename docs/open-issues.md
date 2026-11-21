# 未决问题清单（Open Issues）

> 最后更新：2026-11-15（按 `agent-task-open-issues.md` 完成 §0.1–§4 后）。
> 本文件只记录**尚未闭环**的问题：只能真机/长跑验证的项、待固件确认的事实、以及有意留到后续的增强。
> 需求依据：`docs/requirements-v1.2.pdf` V1.2；协议见 `docs/appendix-a-draft.md` **v1.2**。
> 关闭一项时：更新本表状态 → 同步 `docs/test-cases.md` 对应 AC → 在阶段报告中说明。

## 0. 本轮已关闭（2026-11-15）

| ID | 原问题 | 关闭依据 |
|---|---|---|
| OI-01 | LIST 分页字节布局未定 | 协议权威改为「一次一项」：请求 `index(u16 BE)`，应答 `total\|index\|id_len\|id\|type\|value`，越界 → `0x02` 且无字段（appendix v1.2 §5.6）。实现：`protocol::{encode_list_request,parse_list_request,ListItem,encode_list_response,parse_list_response}`；`session::ops::read_all` 逐项遍历、total 变化重来 1 次、index 不符重请求 2 次后 1007。测试：`interop_golden::list_one_item_per_request_golden`、`sim_firmware::list_answers_one_item_per_request`、`ops_tests::{list_sweep_reads_every_item_by_index, list_total_change_restarts_once_then_fails_with_1007, list_index_mismatch_is_discarded_and_requested_again}` |
| OI-02 | 状态帧 `reason` 与 PING 应答布局未定 | STATE = `state(1)+reason(1)`（必须正好 2 字节）；HEARTBEAT = `state(1)`；PING 应答载荷 `state(1)`（尾部忽略，<1 字节 → 1004）。reason 码表见 appendix v1.2 §5.2.1 + `config.sample/reason/HC-05.json`，界面按表显示，未知码显示 `原因码 0xNN`。测试：`interop_golden::ping_state_and_heartbeat_golden`、`config_seal::reason_and_telemetry_tables_load_from_sealed_config`；浏览器实测注入 `40 00 06 04` / `40 00 06 99` 分别显示「故障 · 电机过流 / 堵转」「故障 · 原因码 0x99」 |
| OI-03 | 动作类去重判据未定 | 判据改为 HELLO `proto_ver ≥ 0x0100`（与 `fw_ver` 无关）：SAVE/校准复用同一 seq 重试；`< 0x0100` 自动方案 B、不重试，超时 `ClientError::OutcomeUnknown`（「结果未知，请回读确认」）。模拟固件按 (cmd,seq) 2 s 去重。测试：`sim_firmware::{save_retry_with_same_seq_is_deduplicated, no_dedup_reports_0x00ff_and_executes_twice}`、`session::assoc` 单测、`interop_golden` HELLO |
| OI-04 | 遥测通道清单未定 | 改为按通道分帧 `ch(1)+ts_ms(u32 BE)+cnt(1)+cnt×float32 BE`，长度精确 `6+4×cnt`。通道表 `config.sample/telemetry/HC-05.json`（1 电机 5 项 + `ch01.err` 上位机计算、2 陀螺仪 3 项、3 整车 3 项），未知通道按 `ch0xNN.fK` 建曲线。测试：`interop_golden::telemetry_channel_golden`、`sim_firmware::set_rate_drives_the_telemetry_channel_cadence`（含未知通道 9）、`config_seal::tampered_display_table_falls_back_to_generic_names` |
| OI-07 | 第 9 项失败/下发中断未复现 | 模拟固件新增 `--reject-nth N:code`：`ops_tests::group_of_twelve_stops_at_the_ninth_rejection_without_resending` 证明 12 项表在第 9 次 SET 被拒绝后停止、前 8 项保留、失败项不重发、变更记录 9 条；断链场景由 `link_loss_mid_group_keeps_applied_items_and_stops` 覆盖。测试：`sim_firmware::reject_param_and_reject_nth_return_the_requested_code` |
| OI-11 | 参数表改表后重启的复测 | `config_seal::pdef_edit_requires_reseal_and_the_new_range_is_used`：改范围 → 未封存拒绝加载 → `bt-debugd seal` 后重启 → 新范围生效；UI 控件/校验全部由表派生 |

## 1. 只能真机/长跑验证（代码与模拟固件已就绪）

> 步骤、判据与记录表见 `docs/hw-validation.md` 对应 HV 小节。下表「自动化证据」列说明构建机上已覆盖到什么程度。

| ID | 问题 | 自动化证据（构建机） | 关闭条件 | 关联 AC |
|---|---|---|---|---|
| OI-05 | SPP 真机建链、30 min 不断连、HC-05 `AT+UART=115200,0,0` | 串口参数与重连逻辑单测；看门狗 3 s→5006、3×2 s 重连；30 min 模拟压测 **PASS**（1800 s，8243 写/8243 读全成功、0 断连、0 CRC 错、RSS +8.19 %） | 按 **HV-05** 接 HC-05 实机跑 30 min，`linkDrops=0`、读写无失败、RSS 达标 | AC-22、V21 |
| OI-06 | 标定参数掉电保持（设备 Flash） | `sim_firmware::persist_and_reboot_restore_only_saved_values`：只有 SAVE 的值在「重启」后保留；0x30/0x43 流程单测 | 按 **HV-06** 真机校准 → SAVE → 断电 → 回读一致；RAM-only 参数回默认 | AC-16、AC-20 |
| OI-08 | 同名设备改名、更换蓝牙模块（MAC 变、UID 变） | 设备键 = 名称 + UID（目录后缀 `_UID`）；`phase4_ac::identity_is_name_plus_uid_ac17`：同名不同 UID → 两个目录 + `nameConflicts` 提示；同 UID 换模块 → 复用归档、不新建；UID 全 0 → 拒绝建档（2004） | 按 **HV-08** 两台同型号设备 / 换模块实测 | AC-17 |
| OI-09 | 真实「配置目录满」与「参数集文件损坏」的界面提示 | `store::disk_full_is_4001_and_keeps_both_slots`（ENOSPC 注入 → 4001、双槽不变）；破坏主槽 → 4002 + 回拷的端到端测试；前端弹窗已接线 | 按 **HV-09** 在 50 MB 卷上手工走一遍 UI | AC-10、AC-27 |
| OI-10 | **8 h 连续运行稳定性未跑满** | `bt-debugd soak` 支持 `--report` CSV（逐秒 RSS/读写/断连/CRC + 末行 `# RESULT`）；30 min 模拟压测 **PASS**（1800 s，8243 写/8243 读全成功、0 断连、0 CRC 错、RSS +8.19 %） | 按 **HV-10** 在目标机 `soak --seconds 28800` 跑满 8 h，断连/读写失败为 0，RSS ≤ min(10 %, 50 MB) | AC-23、V13 |

## 2. 待固件确认的事实（不阻塞首版，标注 `TODO(固件确认)`）

| ID | 项 | 当前处理 | 关闭条件 |
|---|---|---|---|
| OI-16 | reason 码表 0x00–0x07 的具体含义 | 按建议值写入 appendix v1.2 §5.2.1 与 `config.sample/reason/HC-05.json`；未知码显示 `原因码 0xNN` | 固件给出正式码表后替换并重新 `seal` |
| OI-17 | 整车遥测 `ch=3` 三项单位与曲线形状 | 暂用 m/s、m、°；`config.sample/telemetry/HC-05.json` 标注 TODO | 固件/整车控制器确认单位与量程 |
| OI-18 | 动作去重窗口（2 s）与固件实现细节 | 上位机只依赖「同 seq 重试 + proto_ver ≥ 0x0100」，不假设窗口实现 | 固件说明缓存键/失效时间；若不同需回改 appendix §4 |
| OI-19 | 遥测默认速率与单通道点数上限 | 按 REPORT_RATE 1–100 Hz；单帧长度按 `6+4×cnt` 校验 | 固件给出每通道最大 `cnt` 与推荐速率 |

## 3. 首版有意不做 / 仅保留接口

| ID | 问题 | 现状 | 计划 |
|---|---|---|---|
| OI-12 | 自动整定 | `session::autotune`（`AutoTuner` trait、`UnsupportedTuner`、`unsupported()` → 2004）有单测；无算法、未接入下发表 | 后续版本实现算法，不改动下发表 |
| OI-13 | BLE 主链路 | **真机通过（2026-11-21，DX-BT24）**：`transport::ble`（btleplug 0.13，WinRT 栈），`serve --ble <名称\|MAC>`、`ble-scan`、界面「设置 → BLE 模组」；GATT FFE0/FFE1 默认，UUID 可覆盖；MTU 分片与断线检测。25 min 连续连接 0 帧错/0 CRC 错/0 断连，50 Hz×2ch + 1 Hz 心跳，断电复位后自动重连并 HELLO 成功（约 17 s，含 8 s 扫描窗口）。数据见 `docs/hw-validation.md` HV-11 | 剩余：8 h 长跑与 Windows 上行吞吐正式测量（手册未给，按 `docs/bt24-ble-link.md` §6.3）；DX-BT24-M 不能改波特率，需接受 9600 |
| OI-14 | 参数集 zip 导入/导出 UI | `store` 已实现 zip + manifest 与 zip-slip 防护；尚无前端入口。`zip` 9.5.1、仅 `deflate-flate2-zlib-rs`；导入仅支持 Stored/Deflated | 按需补 CLI/UI；若需 bzip2/zstd 再按需加特性 |
| OI-15 | 日志回放的“结构化入口”格式 | 已实现：`POST /api/replay`、WS `debug.inject_l2`、`bt-debugd replay <file|->`；字节行与 `{cmd,seq,payloadHex}`/`{hex}` 可混用 | 固件日志格式若有规定，按实际扩展解析器 |

## 4. 仓库缺失输入（需补充）

| 项 | 说明 | 影响 |
|---|---|---|
| `docs/decisions-T3-T7.md` | 任务文档指定的第一协议权威，仓库中**不存在** | 本轮以 `docs/appendix-a-draft.md`（升 v1.2）+ 任务文档给出的字节为准；文件补入后需逐条复核 §4/§5 结论 |
| `firmware/` | 任务文档称金样帧由 `firmware/src/btdbg.c` 生成，仓库中**不存在** | 金样帧改为固化为 `interop_golden.rs` 常量（来源为任务文档给出的字节），**未手改期望值**；`sim --engine c` 无法实现，模拟固件仅 Rust 引擎 |
| `scripts/`、根 `tests/` | 任务文档引用的脚本目录与根测试目录不存在 | 新增 `scripts/check.sh` 作为构建机自检入口；C 固件测试无法运行，脚本中显式跳过并说明 |

## 5. 使用注意（非缺陷）

- 一次性 token 每次启动变化：后端重启后旧页面 URL 失效，需要从启动日志/`runtime.json` 取新 URL。首次导航后后端设置 HttpOnly cookie，前端把 token 从地址栏移除，后续 HTTP/WS 走 cookie。
- 浏览器会缓存 `index.html`：重新 `pnpm build` 后请强刷或加查询串。
- 模拟固件重启会把设备参数与设备参数集版本恢复为初始值（用于复现 AC-11/AC-12 的重连差异）。
- `config/reason/*.json`、`config/telemetry/*.json`、`pdef/*.json` 修改后必须 `bt-debugd seal <文件>`，否则拒绝加载。
