/** Fixed build policy: no runtime/operator override; never infer physical stop from protocol. */
export const RECORDED_REPLAY_DISABLED_REASON =
  '物理停车未验证：ACK、tx_ok、DONE、IDLE 或就绪信号均不能证明车轮已停。本构建禁用所有自动运动回放，确认或状态恢复也不会启用；录制、手动停止和急停仍可用。'

/** Protocol pulse commands, not reusable parameter values (including legacy tables). */
export function isTriggerParam(id: string): boolean {
  return id === 'ESTOP_RESET' || id === 'LIFT_ZERO'
}

/**
 * Protocol-only classification, NOT evidence of physical stop or permission for another action.
 * Even normal-completion IDLE/DONE, an ACK or tx_ok cannot establish that the wheels stopped.
 */
export function motionProtocolTerminal(state: number, reason: number): 'complete' | 'waiting' | 'aborted' {
  if (reason !== 0) return 'aborted'
  if (state === 1) return 'complete'
  // STATE wire byte 2 is SelfTest, 3 is Running (device::DeviceState::report_value).
  return state === 3 ? 'waiting' : 'aborted'
}

export function reusableValues(values: Record<string, number>): Record<string, number> {
  return Object.fromEntries(Object.entries(values).filter(([id]) => !isTriggerParam(id)))
}

export interface PulseContext {
  generation: number
  uid: string
  connected: boolean
  busy: boolean
  state: string
  active: boolean
}

export function pulseApprovalStillValid(id: string, expected: PulseContext, current: PulseContext): boolean {
  return current.active && current.connected && !current.busy
    && current.uid === expected.uid && current.generation === expected.generation
    && (id !== 'LIFT_ZERO' || current.state === 'idle')
}

interface MotionReport { serial: number; state: number; reason: number }

/**
 * Parse fresh Running -> normal IDLE protocol reports only. A true result does NOT establish
 * physical stop and MUST NOT authorize replay/another motion. ACK, stale state, missing feedback
 * and elapsed time are not even protocol completion. Recorded replay is disabled independently.
 */
export async function waitForMotionProtocolTerminal(
  reports: () => MotionReport[],
  afterSerial: number,
  cancelled: () => boolean,
  maxMs: number,
  sleep: () => Promise<void> = () => new Promise((resolve) => setTimeout(resolve, 40)),
  now: () => number = () => performance.now(),
): Promise<boolean> {
  const started = now()
  let sawRunning = false
  let lastSeenSerial = afterSerial
  while (!cancelled() && now() - started < maxMs) {
    for (const report of reports()) {
      if (report.serial <= lastSeenSerial) continue
      lastSeenSerial = report.serial
      const terminal = motionProtocolTerminal(report.state, report.reason)
      if (terminal === 'waiting') sawRunning = true
      else if (terminal === 'aborted') return false
      else if (sawRunning) return true
      // Ignore a fresh IDLE until this run has been observed Running.
    }
    await sleep()
  }
  return false
}
