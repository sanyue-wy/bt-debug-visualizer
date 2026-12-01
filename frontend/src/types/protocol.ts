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
}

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
    }
  | { type: 'pong'; t: number }
  | { type: 'frame'; dir: string; hex: string; len: number }
  | { type: 'frame_error'; code: number; message: string; action: string }
  | { type: 'link'; connected: boolean; name: string }
  | { type: 'device_state'; state: DeviceState; label: string }
  | { type: 'state_reason'; state: number; reason: number; label: string }
  | { type: 'notice'; code: number; message: string; action: string }
  | { type: 'reset' }
  | { type: 'telemetry'; tickMs: number; rateHz: number; samples: TelemetrySample[] }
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
