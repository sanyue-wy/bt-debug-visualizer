# 固件与装配说明（T2 / T5 / 联调对照）

> 依据用户 2026-11-15 的 T2/T5/HELLO/附录 A 意见。上位机侧已完成对应实现；
> 本文件给固件与装配人员使用，协议细节以 `docs/appendix-a-draft.md` **v1.2** 为准。

## 1. 串口参数（T2，已确认）

| 项 | 值 | 说明 |
|---|---|---|
| 波特率 | 115200 | 上位机与 HC-05 之间的 SPP 虚拟 COM |
| 数据位 / 停止位 / 校验 | 8 / 1 / None | |
| 流控 | 无 | |
| 字节序 | 大端 | 所有多字节字段 |

- Windows 的 SPP 虚拟 COM **波特率设置实际不起作用**；真正要一致的是 **HC-05 ↔ 单片机 UART**。
- **HC-05 出厂数据模式为 9600 8N1，AT 模式为 38400**。必须先在 AT 模式执行：

  ```
  AT+UART=115200,0,0
  ```

  否则链路会出现乱码或 CRC 错（1003）。更改后用 `AT+UART?` 复核。
- 部分 ZS-040 克隆板出厂即为 38400，以 `AT+UART?` 实测为准，不要照抄 9600。
- **ZS-040 作为下位机发送方**的完整配置（HC-05 / HC-06 克隆判型、AT 序列、发送调度与去重）见 `docs/zs-040-device-side.md`。
- **BLE 模组（DX-BT24 系列）不走 SPP**：PC 侧无虚拟 COM 口，链路与 AT 配置见 `docs/bt24-ble-link.md`；
  协议帧相同，但上位机用 `serve --ble <名称|MAC>` 而非 `--com`。两者不可混用。
- 以上步骤应写入装配/调试作业指导书。

## 2. 参数表（T5，已确认）

- 参数清单：`config.sample/pdef/HC-05/car_primary.json`，33 项（原 25 项 + 8 路舵机角度槽）、十四列齐全；正式配置放在
  `config/pdef/<型号>/<业务类型>_primary.json` + `_backup.json`（双槽，`_header` 的 crc32 覆盖 payload 原始字节）。
- 分组：位置环 6、速度环 5、转向环 2（首版只预留，不做差速联动）、陀螺仪 6、整车 5、系统 1、舵机 8。
- 规则：
  - PID 与运动参数（`persistence = ram`）只写 RAM，可在**空闲或运行中**写；
  - 标定类/结构类（`persistable`）可写 Flash，**仅空闲时**写；
  - 下行越界一律阻断；
  - ID 大写下划线，≤16 字符（本表最长 13）。
- 默认值与范围是建议值，实车整定后再改。
- 门禁（`config.sample/gate/`，共 10 条规则）：
  - `compare`：`POS_I_LIM ≤ POS_OUT_LIM`、`SPD_I_LIM ≤ SPD_OUT_LIM`；
  - `states`：持久化参数（陀螺仪组 + `CG_OFFSET`/`WHEEL_DIA`/`ENC_CPR`）只允许在 `idle` 写入；
  - `enum`：`GYRO_FILT ∈ {0,1,2}`；`range`/`step` 示例见型号文件。
- 手工修改参数表后执行：

  ```bash
  cd backend
  cargo run -p bt-debugd -- seal --config-dir ../config.sample   # pdef/ + reason/ + telemetry/
  # 或单个文件：cargo run -p bt-debugd -- seal ../config.sample/pdef/HC-05/car_primary.json
  ```

  `config/reason/<型号>.json`、`config/telemetry/<型号>.json` 同样必须封存，否则加载被拒绝。

### 2.1 舵机调试角度槽（新增，固件待实现）

上位机「舵机」页**不新增命令码**，复用现有 `0x10 GET` / `0x11 SET`。每路舵机是一个 RAM 参数：

| 参数 ID | 含义 | dtype | 范围 | 步进 | 默认 | 持久化 | 权限 |
|---|---|---|---|---|---|---|---|
| `SERVO1_ANGLE` … `SERVO8_ANGLE` | 第 1–8 路目标角度 | `float32` | 0–270° | 1° | 90° | `ram` | `rw` |

固件侧约定：

- `SET` 成功后立即把角度换算成脉宽并输出；应答沿用 `0x11` 的「结果码 + 参数 ID + 回显值」。
- `GET` 返回**最近一次被接受的目标角度**（不是原始 CCR/脉宽），便于上位机回读校验。
- 越界（<0 或 >270）返回 `2007 ILLEGAL_VALUE`，保持上一角度不变；非有限值同理。
- 未接线的槽位对 `GET`/`SET` 返回 `2004 UNSUPPORTED_PARAM`，**不要**静默返回 0。
- `persistence = ram`：不参与 `0x13 SAVE`，断电回默认；上电不要主动动作。
- 动作类语义：上位机按 1→N 顺序逐路下发，某一路失败继续发其余路；**不写** `0x21` 参数集版本。
- 同一 `(cmd, seq)` 的重发不得造成二次动作（附录 A §4 去重）。
- **本板映射（2026-11-21 核对）**：
  - SERVO1 → 铲斗 `TIM3_CH1/PA6`（已确认，50 Hz）；
  - SERVO2 → `TIM3_CH2/PA7`（CubeMX 已配 50 Hz，但第二路是否接线**待用户确认**）；
  - SERVO3–8 → 未接线。
  - TIM1 不可用：`TIM1_CH1/PA8` 已被 20 kHz 升降电机占用，`TIM1_CH2/CH3` 对应 `PA9/PA10` 即 USART1；`User/Device/servo` 与 `Grip` 是另一台分拣机的遗留代码，不参与编译。
- **门控（用户确认）**：保持 `Bucket_Arm` 门控。idle/未 Arm 时 `SET` 只记录目标角度（`GET` 返回该记录值），不输出 PWM；`Bucket_Arm()` 仍先回 STOW，建议同时清掉调试记录值，避免 Arm 瞬间跳到调试角度。Arm 后 `SET` 按门控立即输出。
- **未登记槽位**：固件只需登记实际接线的 `SERVOn_ANGLE`；未登记的 ID 由 `btdbg` 自然返回 `BTDBG_E_UNSUPPORTED`（上位机 2004）。上位机全量读取会跳过 2004 行，`0x12 LIST` 不需要凑 33 项。
- 单路应答应小于上位机命令超时（默认 500 ms）；8 路批量最坏约 4 s（含一次重试）。

## 3. 金样帧（联调逐字节比对）

见 `fixtures/README.md`「金样帧」一节和 `docs/appendix-a-draft.md` §5.7：

| 用途 | wire（COBS + 0x00） |
|---|---|
| HELLO 请求 seq=1 | `05 01 01 3E 1F 00` |
| HELLO 应答 | `03 81 01 02 01 0E 01 11 ... 07 32 CA E1 00` |
| SET POS_KP=2.4 seq=2 | `11 11 02 06 50 4F 53 5F 4B 50 07 40 19 99 9A 21 EF 00` |
| SET 应答成功 seq=2 | `03 91 02 0F 06 ... 9A B3 B0 00` |
| LIST 请求 index=0 seq=4 | `03 12 04 01 03 AE CF 00` |
| PING 应答 state=1 seq=3 | `03 82 03 04 01 FD E1 00` |
| STATE 故障 reason=4 | `02 40 03 06 04 02 7E 00` |
| HEARTBEAT 空闲 | `02 42 04 01 AF 70 00` |
| TELEMETRY ch=2 (0.5,−0.25,1.0) | `02 41 02 02 01 05 04 D2 03 3F 01 01 03 BE 80 01 03 3F 80 01 03 91 3D 00` |

- CRC-16/CCITT-FALSE，校验向量 `"123456789"` → `0x29B1`。
- 固件自测建议：收到 HELLO 后先按上表比对 wire 字节，再比对 `float32` 的 `2.4 = 40 19 99 9A`。

## 4. 仍需固件确认的内容（`TODO(固件确认)`）

1. **reason 码表**（附录 A v1.2 §5.2.1）：0x00–0x07 目前为建议值，需固件给出正式含义；未知码上位机显示 `原因码 0xNN`。
2. **整车遥测 `ch=3` 三项单位与曲线形状**（§5.4.1）：现暂用 m/s、m、°。
3. **动作去重实现细节**（§4）：上位机只依赖 `HELLO.proto_ver ≥ 0x0100` + 同 seq 重试；2 s 窗口与缓存键按固件实现确认，若不同需回改附录。
4. **每通道最大点数 `cnt` 与推荐速率**：帧长按 `6+4×cnt` 精确校验，固件需保证不超单帧上限。
