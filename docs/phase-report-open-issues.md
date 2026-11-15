# 阶段报告：开放问题收口（2026-11-15）

> 输入：`agent-task-open-issues.md`（用户提供）+ 阶段四版 `docs/open-issues.md`。
> 协议权威：`docs/decisions-T3-T7.md`（**仓库中不存在**）→ 实际以 `docs/appendix-a-draft.md` 升 **v1.2** + 任务文档给出的金样字节为准。
> 结果：OI-01～04、OI-07、OI-11 关闭；OI-05/06/08/09/10 转为「待真机」并交付 `docs/hw-validation.md`；OI-12～15 仅防回归；新增 4 项 `TODO(固件确认)`。

## 1. 逐项完成情况

| # | 项 | 改了什么 | 测试 / 证据 | 结果 |
|---|---|---|---|---|
| D1 / OI-01 | LIST 每页 8 项 → 一次一项 | `protocol`：`encode/parse_list_request`、`ListItem`、`encode/parse_list_response`（`total\|index\|id_len\|id\|type\|value`，越界 0x02 无字段）；`session::ops::read_all` 逐项遍历、total 变化重来 1 次、index 不符重请求 2 次后 1007；删除分页常量 | `interop_golden::list_one_item_per_request_golden`；`sim_firmware::list_answers_one_item_per_request`；`ops_tests::{list_sweep_reads_every_item_by_index, list_total_change_restarts_once_then_fails_with_1007, list_index_mismatch_is_discarded_and_requested_again}` | ✅ 关闭 |
| D2 / OI-04 | 参数表前 4 项当遥测 → 通道帧 | `protocol::Telemetry` = `ch(1)+ts_ms(u32 BE)+cnt(1)+cnt×float32 BE`，长度精确 `6+4×cnt`；模拟固件按 SET_RATE 发 ch1/ch2（可配 ch3/未知 ch）；`configmap` 读封存的 `config/telemetry/<model>.json`，未知 ch → `ch0xNN.fK`，`ch01.err` 上位机计算；host 把 u32 `ts_ms` 回绕展开为单调 u64 | `interop_golden::telemetry_channel_golden`；`sim_firmware::set_rate_drives_the_telemetry_channel_cadence`（含未知 ch=9，100 Hz 10 s 980–1020 帧）；`host::tests::telemetry_timestamp_wraps_into_a_monotonic_timeline`；`config_seal::tampered_display_table_falls_back_to_generic_names` | ✅ 关闭 |
| D3 / OI-03 | 去重阈值看 fw_ver → 看 proto_ver | HELLO `proto_ver ≥ 0x0100` ⇒ 方案 A（SAVE/校准与读写同走 R12 重试，**同 seq**）；`< 0x0100` ⇒ 方案 B，不重试，超时 `OutcomeUnknown`「结果未知，请回读确认」；模拟固件按 (cmd,seq) 2 s 去重，`--no-dedup` 上报 0x00FF | `sim_firmware::{save_retry_with_same_seq_is_deduplicated, no_dedup_reports_0x00ff_and_executes_twice}`；`session::assoc` 重试逻辑（wire 只编码一次，两次发送同 seq） | ✅ 关闭 |
| OI-02 | PING / STATE / HEARTBEAT / reason | PING 应答 `state(1)`（尾部忽略，<1 字节 → 1004）；STATE `state(1)+reason(1)`（必须正好 2 字节）；HEARTBEAT `state(1)`；新增 `config/reason/<model>.json` 码表与 `原因码 0xNN` 回退；状态栏「状态 · 原因」，故障态 WARN 带 reason | `interop_golden::ping_state_and_heartbeat_golden`；`config_seal::reason_and_telemetry_tables_load_from_sealed_config` | ✅ 关闭 |
| OI-07 | 第 9 项失败 | 模拟固件 `--reject PARAM:code`、`--reject-nth N:code`；整组遇错即停、成功项不重发 | `ops_tests::group_of_twelve_stops_at_the_ninth_rejection_without_resending`（12 项表，9 次 SET，应用 8 项，变更记录 9 条）；`sim_firmware::reject_param_and_reject_nth_return_the_requested_code` | ✅ 关闭 |
| OI-08 | 同名设备 / 换模块 | 模拟固件 `--uid`/`--name`；身份 = 名称 + UID，目录 `_UID`；新增共享配置目录的双实例测试 | `phase4_ac::identity_is_name_plus_uid_ac17`：同名不同 UID → 两个目录 + `nameConflicts`；同 UID 换模块 → 复用归档；UID 全 0 → 拒绝建档（2004） | ✅ 自动化通过；真机见 HV-08 |
| OI-09 | 磁盘满 / 文件损坏 | `store` 抽 `Fs` trait，测试注入 ENOSPC；写失败 4001 且双槽不变；显示表篡改回退 | `store::disk_full_is_4001_and_keeps_both_slots`；`config_seal` 3 项；前端弹窗已接线 | ✅ 自动化通过；真实满盘卷见 HV-09 |
| OI-11 | 改表重启 | `bt-debugd seal` 支持 pdef/reason/telemetry；未封存拒绝加载；改范围后 seal → 新范围生效 | `config_seal::pdef_edit_requires_reseal_and_the_new_range_is_used` | ✅ 关闭 |
| OI-05/06/10 | 真机 / 8 h | 交付 `docs/hw-validation.md`：HV-05 SPP 30 min（含 CRC <0.1%）、HV-06 掉电保持、HV-10 8 h；每节含前置条件/步骤/判据/记录栏 | 模拟侧：`sim_firmware::persist_and_reboot_restore_only_saved_values`；30 min soak 见 §2 | 🟡 待真机 |
| OI-15 | 固件日志回放 | 回放解析新增 `[ms] TX\|RX <hex>`（大小写不敏感，空格/冒号/逗号分隔，偶数长度） | `cli::replay_parse_tests` | ✅ |
| OI-12～14 | 首版不做 | 未新增功能；autotune 2004、zip-slip、zip 9.5.1 许可证面保持 | 既有测试全过 | ✅ 防回归 |
| §2.1 | 与 C 固件库对齐 | `tests/interop_golden.rs`：LIST×4、PING×2、STATE、HEARTBEAT、TELEMETRY×2 + HELLO/SET，共 14 组，断言编码/解码/CRC | 5 个测试 | ✅ |
| §2.2 | 自检脚本 | 新增 `scripts/check.sh`：build + test + pnpm build；有 `firmware/` 才跑 `make -C firmware test`，缺失时打印说明并跳过（不算失败） | 脚本可执行、`bash -n` 通过 | ✅ |
| §2.3 | `sim --engine c` | **无法实现**：仓库无 `firmware/`、无 `btdbg.c`、无 C 工具链集成；模拟固件只有 Rust 引擎 | — | ⛔ 已在报告说明 |
| UI 冒烟 | Playwright 注入 `40 00 06 04` → 状态栏「故障 · 电机过流 / 堵转」；`40 00 06 99` → 「故障 · 原因码 0x99」；遥测 `ch=0x09` → 曲线 `ch0x09.f0`；心跳回到空闲后原因自动清除 | 截图 `docs/evidence/open-issues-smoke.png` | ✅ |
| 安全审查 | 自动审查指出 HTTP/WS 请求 URL 携带 token；改为首次导航设置 HttpOnly `btdv_token` cookie，前端 `history.replaceState` 移除地址栏 token，HTTP 用同源 cookie、WS 握手用 cookie（后端仍兼容 query token） | 浏览器实测：地址栏无 token、`/api/logs/files` 200、无 token WS 可握手并注入 STATE | ✅ |
| 文档 | appendix / README / config | appendix 升 v1.2（含「与 v1.1 的差异」）；README、`firmware-notes.md`、`fixtures/README.md`、`config.sample/README.md`、`test-cases.md` 同步 | — | ✅ |

## 2. 全量验证

| 项 | 命令 | 结果 |
|---|---|---|
| 构建 | `cargo build --workspace` | ✅ 通过 |
| 测试 | `cargo test --workspace` | ✅ **167 项通过**（17 个测试目标：22+3+5+6+5+7+3+11+13+4+7+14+31+13+7+9+7） |
| 前端 | `pnpm build`（含 `vue-tsc --noEmit`） | ✅ 通过 |
| 依赖 / 许可证 | `cargo deny --offline check` | ✅ advisories / bans / licenses / sources 全通过 |
| 30 min 压测（模拟固件） | `bt-debugd soak --seconds 1800 --interval-ms 200 --report soak30.csv` | ✅ **PASS**：1800 s，写 8243/8243、读 8243/8243、断连 0、CRC 错 0；RSS 20,602,880 → 22,290,432 B（+8.19 %，允许 2,060,288 B） |

## 3. `TODO(固件确认)` 清单

1. **reason 码表 0x00–0x07 的正式含义**（现为建议值；未知码显示 `原因码 0xNN`）——appendix v1.2 §5.2.1、`config.sample/reason/HC-05.json`。
2. **整车遥测 `ch=3` 三项单位与曲线形状**（暂用 m/s、m、°）——§5.4.1、`config.sample/telemetry/HC-05.json`。
3. **动作去重窗口（2 s）与缓存键的固件实现细节**（上位机只依赖 `proto_ver ≥ 0x0100` + 同 seq 重试）——§4。
4. **每通道最大 `cnt` 与推荐上报速率**（帧长按 `6+4×cnt` 精确校验）——§5.4。

## 4. 需要用户补充的仓库输入

| 项 | 影响 |
|---|---|
| `docs/decisions-T3-T7.md` 不存在 | 本轮以 appendix v1.2 + 任务文档字节为准；文件补入后需逐条复核 §4/§5 |
| `firmware/`（`btdbg.c`）不存在 | 金样帧固化为 `interop_golden.rs` 常量（**未手改期望值**）；`make -C firmware test` 与 `sim --engine c` 无法执行 |
| `scripts/`、根 `tests/` 不存在 | 已新增 `scripts/check.sh`；根测试目录无内容可跑 |

## 5. 失败与处理记录

| 现象 | 处理 |
|---|---|
| `pdef::tests::load_overlay_reads_plain_files_in_stacked_order` 因未封存失败 | 测试内先 `store::seal_file` 再加载（不绕过封存规则） |
| `cargo build` 无法替换 `bt-debugd.exe` | 压测进程占用；等 30 min soak 结束后重建（未绕过） |
| `scripts/check.sh` 初版为 CRLF | 转为 LF 并 `bash -n` 校验 |
| `check.sh` 从仓库根执行 `cargo` 找不到 workspace | 改用 `--manifest-path backend/Cargo.toml`，重跑全绿 |
