R7 配置目录样例：
- gate/general.json                 通用门禁规则（T7，已 seal）
- gate/model/<型号>.json            型号门禁规则（示例：HC-05.json）
- gate/device/<型号>/<设备名_UID>.json   设备个体门禁规则（可选）
- pdef/<型号>/<业务类型>.json       参数元数据表（R22 十四列）；`HC-05/car_primary.json` 为 T5 确认的 25 项表，配 `_backup.json` 双槽
- params/<型号>/<业务类型>/<设备名_UID>/  参数集 _primary.json + _backup.json
- reason/<型号>.json                原因码表（STATE `reason(1)` 显示用；未知码显示 `原因码 0xNN`）
- telemetry/<型号>.json             遥测通道表（ch → 名称/序列/单位；整车单位标 TODO(固件确认)）
- settings/                         软件设置（performance.json 等）
- logs/                             持久日志（按天滚动，保留 7 天）

门禁规则（docs/gate-rules.md）：
- 规则文件必须带 `_header`（magic=BTDG、schema_version、payload_len、crc32），crc32 覆盖 payload 的规范紧凑字节。
- 手改任何规则文件后执行 `bt-debugd gate seal --config-dir <配置目录>`（或 `--file <文件>`）重算校验和。
- 启动时逐个校验；校验和不一致拒绝启动（3004），下层规则放宽上层拒绝启动（3005）。
- 叠加顺序固定为 通用 → 型号 → 设备，下层只能收紧。

参数表（pdef）与参数集（params）同样是 `_header` + 双槽格式。手改后执行：

```bash
cd backend
cargo run -p bt-debugd -- seal --config-dir ../config.sample     # pdef/ + reason/ + telemetry/
cargo run -p bt-debugd -- seal <文件> [<文件>…]                   # 单个文件
```

`*_primary.json` 会同时写出相同的 `*_backup.json`。`reason/`、`telemetry/` 表未封存或 CRC 不符时拒绝加载：界面回退为 `原因码 0xNN` / `chNN.fK`，不阻塞调试。
