# 样本帧（fixtures）

阶段一交付的 L1 字节流样本，用于 AC-03（非法帧拦截与重同步）、AC-31（字节入口）、
AC-04（模拟型号）与回归测试。文件由 `backend/crates/framing/examples/gen_fixtures.rs` 确定性生成：

```bash
cd backend
cargo run -p framing --example gen_fixtures
```

生成器末尾会对每个文件做一次自解析校验；`cargo test -p framing` 也会读取这些文件断言行为。
**不要手工编辑 .bin**，格式变更时重新生成并提交。

## 文件一览

| 文件 | 大小 | 内容 | 期望解析结果 |
|---|---|---|---|
| `valid.bin` | 22 B | 两个合法帧 `hello-1`、`hello-2` | 2 个 Ok |
| `crc_error.bin` | 27 B | CRC 被篡改的帧 + 合法帧 `after-crc` | `1003 BadCrc`，随后 Ok(`after-crc`) |
| `oversized.bin` | 317 B | 300 字节原始体（超 256 上限）的 COBS 帧 + 合法帧 `after-long` | `1001 TooLong`，随后 Ok(`after-long`) |
| `bad_cobs.bin` | 18 B | 非法 COBS（`0x05` 声称 4 字节但只有 2 字节）+ 合法帧 `after-cobs` | `1002 BadCobs`，随后 Ok(`after-cobs`) |
| `sticky.bin` | 23 B | 三个连续帧 `one`、`two`、`three`（粘包） | 3 个 Ok，顺序不变 |
| `split.bin` | 12 B | 单个合法帧 `split-me`（分包用） | 逐字节喂入后 1 个 Ok |
| `garbage_then_valid.bin` | 23 B | 无帧垃圾 + `0x00` + 合法帧 `after-garbage` | 丢弃垃圾，Ok(`after-garbage`) |
| `golden_hello_req.bin` | 6 B | HELLO 请求 seq=1（金样） | Ok，L2 = `01 01` |
| `golden_hello_resp.bin` | 29 B | HELLO 应答（金样，25 字节 L2） | Ok，`protocol::HelloInfo::decode` 还原 proto/UID/版本 |
| `golden_set.bin` | 18 B | SET POS_KP=2.4 seq=2（金样） | Ok，L2 = `11 02 06 POS_KP 07 40 19 99 9A` |
| `golden_set_resp.bin` | 19 B | SET 应答成功 seq=2（金样，回显 ID+值） | Ok，`parse_set_response` 还原 POS_KP=2.4 |

字节样例（前 40 字节）：

```
valid.bin              0a 68 65 6c 6c 6f 2d 31 a8 e5 00 0a 68 65 6c 6c 6f 2d 32 98 86 00
crc_error.bin          0d 63 6f 72 72 75 70 2e 2d 6d 65 b6 c5 00 0c 61 66 74 65 72 2d 63 72 63 f8 b1 00
oversized.bin          ff ab ab ab ... (298×ab + CRC + COBS + 0x00) ... 10 61 66 74 65 72 2d 6c 6f 6e 67 ...
bad_cobs.bin           05 41 42 00 0d 61 66 74 65 72 2d 63 6f 62 73 a3 e0 00
sticky.bin             06 6f 6e 65 6f e0 00 06 74 77 6f c4 d3 00 08 74 68 72 65 65 27 29 00
split.bin              0b 73 70 6c 69 74 2d 6d 65 25 1b 00
garbage_then_valid.bin 11 22 33 44 55 00 10 61 66 74 65 72 2d 67 61 72 62 61 67 65 de b7 00
```

## 使用方式

1. **单元/回归测试**：`framing` 测试直接读取本目录，断言各文件结果（见 `framing/src/lib.rs`）。
2. **字节入口注入（AC-31）**：启动后端后用 WebSocket 发送：

   ```json
   {"type":"debug.inject","hex":"0a68656c6c6f2d31a8e5000a68656c6c6f2d32988600"}
   ```

   即 `valid.bin` 的 hex；`{"type":"debug.reset"}` 清空当前半帧。
3. **模拟型号适配器（AC-04）**：`bt-debugd serve --mock-file ../fixtures/valid.bin`，
   后端通过 `MockTransport` 回放该文件，上层只看到 `BluetoothTransport` 接口。

## 说明

- L1 帧格式：`COBS(payload || CRC16_BE) || 0x00`，CRC-16/CCITT-FALSE，单帧编码前 ≤256 字节（payload+CRC）。
- `bad_cobs.bin` 使用「最后一个块长度超出剩余字节」构造非法序列；`cobs` crate 的解码器对此较宽松，
  因此 `framing` 采用严格解码器返回 1002（与 V2/AC-03 的判定一致）。
- 所有样本都不含 L2 业务语义；L2 帧内结构见 `docs/appendix-a-draft.md`（**v1.2**）。

## 金样帧（2026-11-15 与固件侧约定，逐字节比对）

| 用途 | 未编码（不含 CRC） | wire（COBS + 0x00） |
|---|---|---|
| HELLO 请求 seq=1 | `01 01` | `05 01 01 3E 1F 00` |
| HELLO 应答（proto 0x0100，空闲，UID 11..1C，fw 1，pset 7，50 Hz） | `81 01 00 01 00 01 11 12 13 14 15 16 17 18 19 1A 1B 1C 00 01 00 00 00 07 32` | `03 81 01 02 01 0E 01 11 12 13 14 15 16 17 18 19 1A 1B 1C 02 01 01 01 05 07 32 CA E1 00` |
| SET POS_KP=2.4 seq=2 | `11 02 06 50 4F 53 5F 4B 50 07 40 19 99 9A` | `11 11 02 06 50 4F 53 5F 4B 50 07 40 19 99 9A 21 EF 00` |
| SET 应答成功 seq=2（回显 ID+值） | `91 02 00 06 50 4F 53 5F 4B 50 07 40 19 99 9A` | `03 91 02 0F 06 50 4F 53 5F 4B 50 07 40 19 99 9A B3 B0 00` |

- CRC 为 CRC-16/CCITT-FALSE（多项式 0x1021、初值 0xFFFF、不反射），大端追加在帧尾，覆盖 CRC 之前全部字节；校验向量 `"123456789"` → `0x29B1`。
- 注意：`float32` 必须是 IEEE-754 大端（2.4 = `40 19 99 9A`）。
- HELLO 应答为 **25 字节**（cmd+seq+结果码+22 字节载荷），加 CRC 共 27 字节；解析要求 ≥25 字节，多出的尾部忽略，留给次版本扩展。
- 生成：`cd backend && cargo run -p protocol --example gen_golden_fixtures`；生成器会先与上表逐字节比对，不一致即失败。
- 单元测试：`protocol` 的 `golden::*` 四项直接使用这四组字节（同时覆盖 COBS 与 CRC16）。
- v1.2 追加的 LIST×4、PING×2、STATE、HEARTBEAT、TELEMETRY×2 共 10 组**不落 .bin**，固化在
  `backend/bin/bt-debugd/tests/interop_golden.rs`（逐字节断言；期望值来自固件参考输出，禁止手改）。