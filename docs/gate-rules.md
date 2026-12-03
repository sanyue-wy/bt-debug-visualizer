# 门禁规则文件规范（T7，已确认）

> 依据需求 V1.2 R6/R28/T7 与用户 2026-11-15 的确认。规则文件由开发/维护人员直接编辑；
> UI 与 API **不提供任何修改入口**（AC-06）。规则解析失败或校验和不一致时**拒绝启动**（V23）。

## 1. 文件位置与叠加顺序

```
config/gate/general.json                     通用规则
config/gate/model/<型号>.json                型号规则（如 JDY-31、HC-04）
config/gate/device/<型号>/<设备名_UID>.json   设备个体规则
```

- 加载顺序固定为 **通用 → 型号 → 设备**，三层依次叠加。
- 下层只能**收紧**上层；任何放宽都视为配置错误，拒绝启动，并报出文件名 + 行列号 + 规则 ID。
- 任一层文件缺失表示该层无规则；文件存在但解析失败则拒绝启动，不得以空规则运行。
- 加载结果写入持久日志（AC-05、AC-45 的裁决留痕）。

## 2. 文件格式

```json
{
  "_header": {
    "magic": "BTDG",
    "schema_version": 1,
    "payload_len": 123,
    "crc32": 305419896
  },
  "payload": {
    "rules": [
      {
        "id": "pos-kp-range",
        "type": "range",
        "target": { "group": "位置环" },
        "min": 0,
        "max": 10,
        "on_violation": "block"
      }
    ]
  }
}
```

- `_header.crc32` 覆盖 **payload 的规范序列化字节**（紧凑 JSON、键序按结构体定义）；
  `payload_len` 为同一字节数。
- 文件必须带 `_header`；缺失或 magic 不符视为解析失败。

### 2.1 目标（target）

| 形式 | 含义 |
|---|---|
| `{"param": "POS_KP"}` | 单个参数 ID |
| `{"group": "位置环"}` | 参数表中的一个组 |
| `{"all": true}` | 全部参数 |

三选一，同时出现多个或都不出现 → 解析失败。

## 3. 六种规则类型（已确认，不引入表达式语言）

| type | 字段 | 语义 | 收紧方式 |
|---|---|---|---|
| `range` | `min`, `max`, `on_violation`（`block`/`flag`，默认 block） | 值必须落在 `[min,max]` | 区间取交集；下层不得扩大 |
| `step` | `step` | 值必须是 `step` 的整数倍 | 下层 step 必须是上层 step 的整数倍且 ≥ 上层 |
| `enum` | `values`（数字数组） | 值必须属于枚举集合 | 集合取交集；下层不得新增 |
| `states` | `allowed`（状态名数组）, `direction`（`read`/`write`/`both`） | 特定方向只允许在列出的状态执行 | 集合取交集；下层不得新增状态 |
| `max_delta` | `max_delta` | 相对当前值的变化量绝对值不得超过它 | 取更小值；下层不得放大 |
| `compare` | `left`, `op`, `right` | 参数间比较，如“积分限幅 ≤ 输出限幅” | 多个比较规则按 AND 叠加，不可放宽 |

- 状态名：`disconnected`、`idle`、`self_test`、`running`、`calibrating`、`sleep`、`fault`、`any`。
- `compare.op`：`<=`、`<`、`>=`、`>`、`==`、`!=`；左右操作数均为参数 ID。
- `max_delta` 需要当前值；下发时若无当前值（首次连接未回读），该规则不阻断但记 WARN。
- `on_violation = flag` 仅对上行遥测有效；下行一律按 block 处理（V1）。

### 3.1 收紧判定与错误

| 情况 | 结果 |
|---|---|
| 下层 range 的 min 更小或 max 更大 | 拒绝启动（3005），报文件/行列/规则 ID |
| 下层 step 不是上层 step 的整数倍，或更小 | 拒绝启动（3005） |
| 下层 enum/states 新增了上层没有的值 | 拒绝启动（3005） |
| 下层 max_delta 更大 | 拒绝启动（3005） |
| compare 无法比较（参数 ID 不存在） | 拒绝启动（3002），报文件名/行列 |

## 4. 校验和（seal）

- 手工修改规则后必须执行：

```bash
bt-debugd gate seal --config-dir <配置目录>
# 或只处理一个文件
bt-debugd gate seal --file <规则文件>
```

- 命令重新计算 `payload_len` 与 `crc32`，并把文件重写为规范的紧凑 payload + 格式化外壳。
- 启动时逐个文件校验；`crc32` 或 `payload_len` 不一致 → 拒绝启动（3004），提示运行 seal。
- `seal` 只改 `_header` 与多余空白，不改变规则语义；它不提供任何 UI/API 入口（AC-06）。
- seal 的输出与校验使用同一份序列化实现，避免“键序/空白不同导致误判”。

## 5. 与校验层的关系

- 门禁层 = 规则文件与叠加裁决（本文件）；校验层 = 运行时执行（R1/R2）。
- 校验层的下行拒绝顺序：门禁 block → 参数表范围/类型 → 状态权限。
- `fault` 状态下状态权限默认拒绝一切写；唯一窄例外是 `ESTOP_RESET`（写 1 解除锁存），
  且仅限 `fault`：`self_test` / `calibrating` / `disconnected` 仍全禁。门禁侧还必须用
  `states` 规则显式允许 `fault`，否则会在第一步就被挡住。
- 上行只标记不阻断（V1）：门禁 flag 与参数表 `outOfRange=flag` 合并为「非法」标记。
- 规则解析失败不进入校验层，直接拒绝启动（1xxx 不参与，归 3xxx）。
