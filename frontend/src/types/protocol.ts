/** Wire types shared with the Rust backend (serde camelCase). */

export type DeviceState =
  | 'disconnected'
  | 'idle'
  | 'self_test'
  | 'running'
  | 'calibrating'
  | 'sleep'
  | 'fault'

export interface ParamMeta {
  id: string
  displayName: string
  group: string
  dtype: 'float32' | 'float64' | 'int32' | 'uint8' | 'uint16' | 'bool' | 'enum' | 'string'
  unit: string
  min: number
  max: number
  step: number
  default: number
  persistence: 'ram' | 'persistable' | 'readonly'
  outOfRange: 'block' | 'flag'
  access: 'rw' | 'r'
  paramSetVersion: number
  description: string
  condition?: string
}

export interface ModelTable {
  model: string
  businessType: string
  params: ParamMeta[]
}

export interface Hello {
  protoVer: number
  state: DeviceState
  uid: string
  uidValid: boolean
  fwVer: number
  psetVer: number
  rate: number
  /** v1.3 HELLO tail (`0x0103+`); absent on v1.2 or a malformed tail. */
  caps?: number
  deviceModel?: string
  /** Present in the `status` snapshot: negotiated fallback flag (authoritative). */
  capsFallback?: boolean
  capsWarning?: string | null
}

/* ── v1.3 capability bits (appendix A §1) ────────────────────────────────────────────────
 * These are the ONLY source of truth for whether an `0x31..0x34` command may be sent;
 * never infer them from the profile file or a UI checkbox (contract rule 1). */
export const CAP_ESTOP = 0x0001
export const CAP_MOTOR_CTRL = 0x0002
export const CAP_SERVO_CTRL = 0x0004
export const CAP_CHASSIS_DIFF = 0x0008
export const CAP_CHASSIS_MECANUM = 0x0010
export const CAP_IMU_GYRO = 0x0020
export const CAP_LIFT_AXIS = 0x0040

/** Wire command bytes for the v1.3 action class (`0x31..0x34`). */
export const CMD_ESTOP = 0x31
export const CMD_MOTOR_CTRL = 0x32
export const CMD_SERVO_CTRL = 0x33
export const CMD_CHASSIS_MOVE = 0x34

export interface StoredValue {
  value: number
  wireType: number
  updatedAtMs: number
}

export interface ChangeEntry {
  atMs: number
  paramId: string
  oldValue: number | null
  newValue: number
  result: 'applied' | 'readback_mismatch' | 'rejected' | 'timeout' | 'blocked'
  code: number | null
  batch: string | null
}

export interface ParamSetInfo {
  name: string
  uid: string
  version: number
  business: string[]
  values: Record<string, StoredValue>
  changeLog: ChangeEntry[]
}

export interface Status {
  link: boolean
  state: DeviceState
  stateLabel: string
  hello: Hello | null
  devicePsetVersion: number
  reportHz: number
  pset: ParamSetInfo | null
  needsCreate: boolean
  versionMismatch: boolean
  groups: string[]
  values: Record<string, number>
  illegal: string[]
  nameConflicts?: string[]
}

export interface WriteOutcome {
  paramId: string
  requested: number
  previous: number | null
  deviceValue: number | null
  readback: number | null
  readbackOk: boolean
  result: 'applied' | 'readback_mismatch' | 'rejected' | 'timeout' | 'blocked'
  code: number | null
  message: string
  elapsedMs: number
}

export interface BatchOutcome {
  group: string | null
  items: WriteOutcome[]
  applied: number
  failed: number
  partial: boolean
  stoppedAt: string | null
  versionBumped: boolean
  psetVersion: number
  elapsedMs: number
}

/** `servo.set` result: one `WriteOutcome` per slot, in request order. */
export interface ServoOutcome {
  servos: WriteOutcome[]
  applied: number
  failed: number
  elapsedMs: number
}

export interface ReadOutcome {
  values: Record<string, number>
  illegal: string[]
  source: string
  elapsedMs: number
}

export type DiffKind = 'same' | 'changed' | 'only_local' | 'only_device'

export interface DiffEntry {
  paramId: string
  kind: DiffKind
  local: number | null
  device: number | null
}

export interface DiffReport {
  version: number
  deviceVersion: number
  versionMismatch: boolean
  changed: number
  entries: DiffEntry[]
  illegal: string[]
}

export interface Performance {
  commandTimeoutMs: number
  commandRetries: number
  linkConnectTimeoutMs: number
  linkLossTimeoutMs: number
  batchLimit: number
  telemetryBatchMs: number
  reconnectAttempts: number
  reconnectIntervalMs: number
  readbackShowMs: number
  paramSetTimeoutMs: number
}

export interface PortInfo {
  portName: string
  kind: string
  product: string | null
}

/** One BLE peripheral from `link.scan_ble` (DX-BT24 and similar transparent modules). */
export interface BleDeviceInfo {
  name: string | null
  address: string
  rssi: number | null
  advertisesService: boolean
}

/** Settings → 设备快捷启动 entry (`<config>/devices.json`). */
export interface DevicePreset {
  id: string
  name: string
  model: string
  kind: 'sim' | 'com' | 'ble'
  target: string
}

export interface HostError {
  code: number
  message: string
  meaning?: string
  action?: string
}

export type ResultMsg =
  | { type: 'result'; request: string; ok: true; data: unknown; rid?: number }
  | { type: 'result'; request: string; ok: false; error: HostError; rid?: number }

export interface ReasonEntry {
  code: number
  name: string
}

export interface TelemetrySeriesMeta {
  index: number
  id: string
  name: string
  unit: string
  /** v1.3 `telemetry_meta`: UI display unit (wire stays `mm`/`mm/s`; the UI converts). */
  displayUnit?: string | null
  /** v1.3 `telemetry_meta`: semantic role (e.g. target/measured/speed/output). */
  kind?: string | null
  /** v1.3 `telemetry_meta`: counter wrap modulus (counts are mod 2^24). */
  wrapMod?: number | null
  /** v1.3 `telemetry_meta`: decimals to render. */
  decimals?: number | null
}

export interface TelemetryChannelMeta {
  ch: number
  name: string
  series: TelemetrySeriesMeta[]
  /** Host-derived series (PID error = target − actual); never on the wire. */
  error?: TelemetrySeriesMeta
}

export interface TelemetrySample {
  id: string
  value: number
  illegal: boolean
}

/* ── v1.3 ProfileView (WS contract §2/§3; camelCase mirror of `pdef::ActiveProfile`) ────────
 * Field names/shapes follow `backend/crates/pdef/src/profile.rs` (renamed to camelCase at the
 * WS layer). `telemetryChannels[].fields[]` order is the on-wire `f32` order — never reorder. */

export interface LimitRange {
  min: number
  max: number
}

export interface MotorLimits {
  /** `mode = 1`: mm/s. */
  speedMmps: LimitRange
  /** `mode = 2`: mm of travel (lift only; `0..0` for wheels). */
  positionMm: LimitRange
  /** `mode = 3`: percent, open loop. */
  openLoopPct: LimitRange
}

export type MotorKind = 'wheel' | 'lift'

export interface MotorProfile {
  /** `motor_id` on the wire. */
  id: number
  name: string
  kind: MotorKind
  /** Accepted `0x32` mode bytes. */
  modes: number[]
  unit: string
  limits: MotorLimits
  encoderCpr?: number | null
  invBit?: number | null
}

export interface ServoProfile {
  /** `servo_id` on the wire (`0` = bucket on Example_Car). */
  id: number
  name: string
  unit: string
  /** Requested angles outside this range are refused before sending. */
  requestDeg: LimitRange
  /** Firmware clamp; the device answers with `clampedDeg` and the UI must mirror it. */
  softLimitDeg: LimitRange
  /** Mechanical centre / calibration angle. */
  homeDeg: number
  maxDurationMs: number
}

export type ChassisKind = 'diff' | 'mecanum'

export interface ChassisProfile {
  kind: ChassisKind
  /** Accepted `0x34` mode bytes (`0` stop always accepted). */
  modes: number[]
  maxDistanceMm: number
  maxTurnDeg: number
  maxStrafeMm: number
  /** `0x34` `speed` for translation modes (`1` travel / `3` strafe), mm/s. */
  speedMmps: LimitRange
  maxSpeedMmps: number
  /**
   * `0x34` `speed` for the rotation mode (`2`), **deg/s** — a different quantity sharing the same
   * wire field. `null` when the profile declares no rotation envelope, in which case a turning
   * command must stay disabled rather than be sent with the translation envelope applied.
   */
  rotateSpeedDps: LimitRange | null
}

export interface ParamGroups {
  /** Portable tuning values: safe to push to another unit of the same model. */
  shared: string[]
  /** Per-unit calibration (this car's offsets/limits): unchecked by default. */
  perUnitCalib: string[]
}

export type AutotuneActuator = 'chassis' | 'lift'

export interface ParamTriple {
  kp: string
  ki: string
  kd: string
}

export interface AutotunePreconditions {
  wheelsOffGround: boolean
  homed: boolean
  startMidTravel: boolean
  softLimitGuard: boolean
}

export interface AutotuneProfile {
  enabled: boolean
  actuator: AutotuneActuator
  motorId: number
  stepSizes: number[]
  stepHoldMs: number
  settleMs: number
  maxOvershootPct: number
  speedLoop: ParamTriple
  positionLoop: ParamTriple
  softLimitMm?: number | null
  maxRounds: number
  preconditions: AutotunePreconditions
}

export type TelemetryFieldKind = 'value' | 'setpoint' | 'measured' | 'counter' | 'derived'

/** `ProfileView.telemetryChannels[].fields[]` — `key` order is the on-wire `f32` order. */
export interface ProfileTelemetryField {
  key: string
  label: string
  unit: string
  displayUnit?: string | null
  kind: TelemetryFieldKind
  wrapMod?: number | null
  decimals?: number | null
}

export interface ProfileTelemetryChannel {
  ch: number
  /** Stable slug used by the UI store (`diag`, `motor`, `servo`). */
  name: string
  label: string
  rateDivisor?: number | null
  fixedHz?: number | null
  fields: ProfileTelemetryField[]
  notes?: string | null
}

export interface ProfileView {
  profileVersion: number
  deviceModel: string
  displayName: string
  protoVer: number
  caps: number
  businessTypes: string[]
  actionTimeoutMs: number
  telemMotionThreshold: number
  telemetryChannels: ProfileTelemetryChannel[]
  motors: MotorProfile[]
  servos: ServoProfile[]
  chassis: ChassisProfile
  params: ParamGroups
  autotune: AutotuneProfile
}

/* ── v1.3 telemetry_meta event (WS contract §3) ────────────────────────────────────────── */

export interface TelemetrySeriesView {
  id: string
  name: string
  unit: string
  displayUnit?: string | null
  kind?: TelemetryFieldKind | null
  wrapMod?: number | null
  decimals?: number | null
}

export interface TelemetryMetaChannel {
  ch: number
  name: string
  series: TelemetrySeriesView[]
}

/* ── v1.3 ActionView / latency (WS contract §2/§3) ─────────────────────────────────────── */

export interface LatencyView {
  sentToAckMs: number | null
  ackToMotionMs: number | null
  sentToMotionMs: number | null
  pingRttMs: number | null
}

export interface ActionView {
  /** Raw wire command byte (`0x31..0x34`). */
  cmd: number
  seq?: number
  /** Raw result code (`0 = OK`; `255` no result byte). */
  result: number
  ok: boolean
  attempts: number
  /** Non-idempotent timeout: "may have executed" — never retried automatically. */
  unconfirmed: boolean
  motorId?: number | null
  servoId?: number | null
  mode?: number | null
  /** `servo.ctrl` only: the firmware-clamped angle the slider must adopt. */
  clampedDeg?: number | null
  message?: string | null
  latency?: LatencyView
}

/* ── v1.3 request payloads (WS contract §2) ────────────────────────────────────────────── */

export interface MotorCtrlReq {
  motorId: number
  mode: number
  target: number
  timeoutMs: number
}
export interface ServoCtrlReq {
  servoId: number
  angleDeg: number
  durationMs: number
}
export interface ChassisMoveReq {
  mode: number
  value: number
  speed: number
  timeoutMs: number
}
export interface TelemetrySubscribeReq {
  channels: number[]
  reportHz?: number
}
export interface AutotuneConfirm {
  wheelsOffGround?: boolean
  homed?: boolean
  startMidTravel?: boolean
}
export interface AutotuneStartReq {
  actuator: AutotuneActuator
  motorId: number
  confirm: AutotuneConfirm
}
export interface AutotuneParamFit {
  id?: string
  kp: number
  ki: number
  kd: number
}
export interface AutotuneStatusView {
  runId?: string
  /** TunePhase, snake_case: idle/precheck/stepping/fitting/applying/verifying/done/aborted. */
  phase: string
  round: number
  maxRounds: number
  stepIndex?: number
  /** Session emits `ParamFit[]`; the WS-contract summary shows a single triple — accept both. */
  fitted?: AutotuneParamFit | AutotuneParamFit[] | null
  lastOvershootPct?: number | null
  abort?: string | null
  message?: string | null
}
export interface AutotuneCommitResult {
  applied: { kp: number; ki: number; kd: number }[]
  saved: boolean
}

export type ServerEvent =
  | {
      type: 'hello'
      version: string
      protocol: string
      port: number
      mock: boolean
      device: unknown
      /** Sealed display tables (`config/telemetry/<model>.json`, appendix A v1.2 §9). */
      telemetry?: TelemetryChannelMeta[]
      /** `config/reason/<model>.json` (appendix A v1.2 §5.2.1). */
      reasons?: ReasonEntry[]
      /** v1.3 HELLO tail: capability bitmap from the HELLO negotiation (contract rule 1). */
      caps?: number
      deviceModel?: string
      /** `true` on v1.2 / malformed tail: render v1.2 mode, estop visible but disabled. */
      capsFallback?: boolean
      capsWarning?: string | null
      /** Active profile data (T1); `null` when only `generic_v1_2` matched. */
      profile?: ProfileView | null
    }
  | { type: 'pong'; t: number }
  | { type: 'frame'; dir: string; hex: string; len: number }
  | { type: 'frame_error'; code: number; message: string; action: string }
  | {
      type: 'link'
      connected: boolean
      name: string
      /** v1.3: transport type and human label — display directly, never guess. */
      linkType?: 'serial' | 'ble' | 'mock'
      linkName?: string
    }
  | { type: 'device_state'; state: DeviceState; label: string }
  | { type: 'state_reason'; state: number; reason: number; label: string }
  | { type: 'notice'; code: number; message: string; action: string }
  | { type: 'reset' }
  | { type: 'telemetry'; tickMs: number; rateHz: number; samples: TelemetrySample[]; ch?: number }
  | ({ type: 'action' } & ActionView)
  | {
      type: 'latency'
      cmd: number
      pingRttMs: number | null
      sentToAckMs: number | null
      ackToMotionMs: number | null
      sentToMotionMs: number | null
    }
  | { type: 'estop'; source: 'host' | 'device'; reason: number; reasonLabel: string }
  | ({ type: 'profile' } & ProfileView)
  | { type: 'telemetry_meta'; channels: TelemetryMetaChannel[] }
  | {
      type: 'transaction'
      paramId: string
      requested: number
      readback: number | null
      applied: boolean
      code: number | null
      message: string
      elapsedMs: number
    }
  | {
      type: 'batch'
      group: string | null
      applied: number
      failed: number
      partial: boolean
      stoppedAt: string | null
      versionBumped: boolean
      psetVersion: number
      elapsedMs: number
    }
  | { type: 'calib'; result: number; mask: number; timedOut: boolean }

export interface Result<T> {
  ok: boolean
  data?: T
  error?: HostError
}
