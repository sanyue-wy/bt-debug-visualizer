import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { Script } from 'node:vm'
import ts from 'typescript'
import {
  RECORDED_REPLAY_DISABLED_REASON,
  isTriggerParam,
  motionProtocolTerminal,
  pulseApprovalStillValid,
  reusableValues,
  waitForMotionProtocolTerminal,
} from '../src/utils/command-safety.ts'

// Probe the actual SFC entry, not a separate guard that production could bypass. No app/device runs.
const workbench = readFileSync(new URL('../src/views/WorkbenchView.vue', import.meta.url), 'utf8')
const script = workbench.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)?.[1]
assert.ok(script, 'Workbench script setup must be extractable')
const source = ts.createSourceFile('WorkbenchView.ts', script, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS)

function probeWorkbenchFunction(name, context) {
  const entry = source.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === name)
  assert.ok(entry, `actual Workbench ${name} entry must exist`)
  const { outputText } = ts.transpileModule(entry.getText(source), {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.None },
  })
  return new Script(`${outputText}\n;${name}`).runInNewContext(context, { timeout: 1000 })
}

test('actual replay entry is frozen before approval, sequence access, scheduling or any motion command', async () => {
  for (const approved of [false, true]) {
    const calls = { confirmation: 0, motion: 0, reports: 0, steps: 0, scheduled: 0, toasts: [] }
    const dev = {
      connected: true, wsOpen: true, state: 'idle', safetyGeneration: 1,
      motionReports: [], ready: true, ack: null, tx_ok: false,
      askConfirm: async () => { calls.confirmation++; return approved },
      chassisMove: async () => { calls.motion++; return { ok: true } },
      toast: (...args) => { calls.toasts.push(args) },
    }
    const context = {
      dev, RECORDED_REPLAY_DISABLED_REASON,
      steps: { get value() { calls.steps++; return [{ mode: 1, value: 200, speed: 100, timeoutMs: 8000 }] } },
      playing: { value: false }, playIndex: { value: -1 }, chassisLock: { value: false },
      playbackGeneration: 0, workbenchActive: true,
      waitForMotionProtocolTerminal: async () => { calls.reports++; return true },
      // Also catch accidental restoration of the former executor without relying on missing symbols.
      waitForMotionTerminal: async () => { calls.reports++; return true },
      setTimeout: () => { calls.scheduled++; return 0 },
      setInterval: () => { calls.scheduled++; return 0 },
      queueMicrotask: () => { calls.scheduled++ },
    }
    const playSteps = probeWorkbenchFunction('playSteps', context)
    const signals = [
      { state: 'idle', ready: true },
      { state: 'running', motionReports: [{ serial: 4, state: 3, reason: 0 }] },
      { state: 'idle', done: true, motionReports: [{ serial: 4, state: 3, reason: 0 }, { serial: 5, state: 1, reason: 0 }] },
      { ack: { ok: true, unconfirmed: false }, tx_ok: true },
      { state: 'idle', ready: true, feedbackReady: true, busy: false },
      { state: 'idle', motionReports: [{ serial: 6, state: 1, reason: 9 }] },
      { state: 'fault', safetyGeneration: 2, motionReports: [{ serial: 7, state: 4, reason: 0x10 }] },
      { connected: false, wsOpen: false, ready: false },
      { connected: true, wsOpen: true, state: 'idle', ready: true, safetyGeneration: 3 },
    ]
    for (const signal of signals) {
      Object.assign(dev, signal)
      await playSteps()
      assert.equal(calls.confirmation, 0, 'freeze precedes even an approving confirmation')
      assert.equal(calls.steps, 0, 'no sequence snapshot/loop may begin')
      assert.equal(calls.motion, 0, 'no chassisMove, including mode-0 fallback, may be sent')
      assert.equal(calls.reports, 0, 'protocol-only results must not gate/resume replay')
      assert.equal(calls.scheduled, 0, 'no deferred replay may be scheduled')
    }
    assert.equal(calls.toasts.length, signals.length)
    for (const toast of calls.toasts) assert.equal(toast[2], RECORDED_REPLAY_DISABLED_REASON)
  }
})

test('replay button is unconditionally disabled with a visible physical-stop-unverified warning', () => {
  const template = workbench.match(/<template>([\s\S]*)<\/template>/)?.[1]
  assert.ok(template)
  const buttons = [...template.matchAll(/<button\b([^>]*@click="playSteps\(\); blurEv\(\$event\)"[^>]*)>/g)]
  assert.equal(buttons.length, 1)
  assert.match(buttons[0][1], /(?:^|\s)disabled(?=\s|$)/)
  assert.doesNotMatch(buttons[0][1], /:disabled\s*=/)
  assert.match(template, /<p\b[^>]*role="alert"[^>]*>\s*\{\{ RECORDED_REPLAY_DISABLED_REASON \}\}\s*<\/p>/)
  assert.match(RECORDED_REPLAY_DISABLED_REASON, /物理停车未验证/)
  for (const signal of ['ACK', 'tx_ok', 'DONE', 'IDLE', '就绪']) {
    assert.ok(RECORDED_REPLAY_DISABLED_REASON.includes(signal))
  }
  assert.match(RECORDED_REPLAY_DISABLED_REASON, /手动停止和急停仍可用/)

  const autoReplayCalls = []
  function visit(node) {
    if (ts.isCallExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === 'playSteps') {
      autoReplayCalls.push(node)
    }
    ts.forEachChild(node, visit)
  }
  visit(source)
  assert.equal(autoReplayCalls.length, 0, 'no state/readiness watcher may restart replay')
})

test('actual manual stop remains available despite motion locks and recording stays capped', async () => {
  const commands = []
  const context = {
    dev: {
      connected: true,
      chassisMove: async (command) => { commands.push({ ...command }); return { ok: true } },
      toast: () => {},
    },
    chassisSupported: { value: true }, chassisLock: { value: true }, chassisPending: { value: true },
    chassisModeEnabled: () => true, chassisValueFor: () => 200, chassisSpeedFor: () => 100,
    chassis: { timeoutMs: 8000 }, recording: { value: true }, steps: { value: [] },
  }
  const cap = source.statements.flatMap((node) => ts.isVariableStatement(node) ? [...node.declarationList.declarations] : [])
    .find((node) => ts.isIdentifier(node.name) && node.name.text === 'MAX_MOTION_STEPS')
  assert.equal(cap?.initializer?.getText(source), '1000', 'preserve the existing recording cap')
  context.MAX_MOTION_STEPS = Number(cap.initializer.getText(source))
  const chassisMove = probeWorkbenchFunction('chassisMove', context)
  await chassisMove(0)
  assert.deepEqual(commands, [{ mode: 0, value: 0, speed: 0, timeoutMs: 0 }])
  assert.equal(context.steps.value.length, 0)
  context.chassisLock.value = false
  context.chassisPending.value = false
  context.steps.value = Array.from({ length: context.MAX_MOTION_STEPS - 1 }, () => ({ mode: 1, value: 200, speed: 100, timeoutMs: 8000 }))
  await chassisMove(1)
  assert.equal(context.steps.value.length, context.MAX_MOTION_STEPS)
  assert.equal(context.recording.value, false)
  assert.equal(context.chassisPending.value, false)
  context.recording.value = true
  await chassisMove(1)
  assert.equal(context.steps.value.length, context.MAX_MOTION_STEPS)
  assert.equal(context.recording.value, false)
})

test('pulse commands are excluded from reusable downloads without modifying input', () => {
  const values = { ESTOP_RESET: 1, LIFT_ZERO: 1, CHASSIS_SPD_KP: 0.8 }
  assert.deepEqual(reusableValues(values), { CHASSIS_SPD_KP: 0.8 })
  assert.equal(values.ESTOP_RESET, 1)
  assert.equal(isTriggerParam('ESTOP_RESET'), true)
  assert.equal(isTriggerParam('LIFT_ZERO'), true)
  assert.equal(isTriggerParam('SERVO_MIN_DEG'), false)
})

test('pulse approvals are invalidated by unmount, reconnect, new faults, busy state and lift motion', () => {
  const approvedAt = { generation: 7, uid: 'device-A', connected: true, busy: false, state: 'fault', active: true }
  assert.equal(pulseApprovalStillValid('ESTOP_RESET', approvedAt, { ...approvedAt }), true)
  assert.equal(pulseApprovalStillValid('ESTOP_RESET', approvedAt, { ...approvedAt, active: false }), false)
  assert.equal(pulseApprovalStillValid('ESTOP_RESET', approvedAt, { ...approvedAt, uid: 'device-B' }), false)
  assert.equal(pulseApprovalStillValid('ESTOP_RESET', approvedAt, { ...approvedAt, generation: 8 }), false)
  assert.equal(pulseApprovalStillValid('ESTOP_RESET', approvedAt, { ...approvedAt, connected: false }), false)
  assert.equal(pulseApprovalStillValid('ESTOP_RESET', approvedAt, { ...approvedAt, busy: true }), false)
  assert.equal(pulseApprovalStillValid('LIFT_ZERO', { ...approvedAt, state: 'idle' }, { ...approvedAt, state: 'running' }), false)
})

test('only normal-reason IDLE classifies as protocol completion, never evidence of physical stop', () => {
  assert.equal(motionProtocolTerminal(1, 0), 'complete')
  assert.equal(motionProtocolTerminal(3, 0), 'waiting')
  for (const reason of [1, 2, 7, 8, 9, 0x10, 0x11, 0x12]) {
    assert.equal(motionProtocolTerminal(1, reason), 'aborted')
  }
  for (const state of [0, 2, 4, 255]) assert.equal(motionProtocolTerminal(state, 0), 'aborted')
})

async function simulateProtocolReports(reports, cancelAfter = Infinity, after = 3) {
  let elapsed = 0
  return waitForMotionProtocolTerminal(
    () => reports,
    after,
    () => elapsed >= cancelAfter,
    100,
    async () => { elapsed += 20 },
    () => elapsed,
  )
}

test('missing/stale feedback or IDLE without fresh Running is not protocol completion', async () => {
  assert.equal(await simulateProtocolReports([]), false)
  assert.equal(await simulateProtocolReports([{ serial: 3, state: 1, reason: 0 }]), false)
  assert.equal(await simulateProtocolReports([{ serial: 4, state: 3, reason: 0 }]), false)
  assert.equal(await simulateProtocolReports([{ serial: 4, state: 1, reason: 0 }]), false)
  assert.equal(await simulateProtocolReports([
    { serial: 4, state: 2, reason: 0 }, // wire 2 = SelfTest, never a motion start
    { serial: 5, state: 1, reason: 0 },
  ]), false)
})

test('buffered Running -> normal IDLE is protocol-only completion, not physical stop or permission to replay', async () => {
  assert.equal(await simulateProtocolReports([
    { serial: 4, state: 3, reason: 0 },
    { serial: 5, state: 1, reason: 0 },
  ]), true)
})

test('protocol report history preserves Running then IDLE between polling intervals without proving physical stop', async () => {
  let elapsed = 0
  const history = [
    { serial: 4, state: 3, reason: 0 },
    { serial: 5, state: 1, reason: 0 },
  ]
  const protocolComplete = await waitForMotionProtocolTerminal(
    () => elapsed === 0 ? [] : history,
    3,
    () => false,
    100,
    async () => { elapsed = 40 },
    () => elapsed,
  )
  assert.equal(protocolComplete, true)
})

test('soft timeout, fault, stop reason or cancellation is not normal protocol completion', async () => {
  for (const reason of [2, 7, 8, 9, 0x10, 0x11, 0x12]) {
    assert.equal(await simulateProtocolReports([{ serial: 4, state: 1, reason }]), false)
  }
  assert.equal(await simulateProtocolReports([
    { serial: 4, state: 3, reason: 0 },
    { serial: 5, state: 1, reason: 0 },
  ], 0), false)
})
