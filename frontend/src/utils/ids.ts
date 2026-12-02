/**
 * 操作号（面板上看到的）→ 线缆号（协议里的）。
 *
 * 用户口径是 1 起：底盘 **1..4**、升降/丝杆 **5**、舵机 **1**。
 * 线缆协议一律 0 起：底盘 `motor_id` 0..3、升降 4（`MOTOR_ID_LIFT`）、舵机 `servo_id` 0。
 *
 * 这一层**只存在于 UI**：协议、金样、后端与测试字节一个都不动 —— 面板显示 `5`，线上发的仍是 `4`。
 * 换算只在"给人看"的地方做，绝不放进请求构造里。
 */
export const UI_MOTOR_OFFSET = 1

/** 线缆 `motor_id` → 操作号（0..3 → 1..4；4 → 5）。 */
export function uiMotorNum(wireMotorId: number): number {
  return wireMotorId + UI_MOTOR_OFFSET
}

/** 线缆 `servo_id` → 操作号（0 → 1）。 */
export function uiServoNum(wireServoId: number): number {
  return wireServoId + UI_MOTOR_OFFSET
}
