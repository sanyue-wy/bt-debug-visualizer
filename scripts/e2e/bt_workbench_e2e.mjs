/**
 * bt-debug-visualizer（v1.3 平台改造）— 工作台/顶栏/舵机 **步骤清单**。
 *
 * 这是给本机 `ego-browser`（人工或 Agent 驱动）执行的一份**声明式步骤表**，不是自动化测试，
 * 也**不进自动门禁**：不引入任何依赖（只用 Node 内置），不被 `scripts/check.sh` 调用。
 *
 * 运行方式（仅把清单打印出来，供人或 Agent 据此操作浏览器）：
 *   node scripts/e2e/bt_workbench_e2e.mjs
 *   node scripts/e2e/bt_workbench_e2e.mjs --base http://127.0.0.1:52341
 *
 * 前置：先 `app.cmd start` 启动（后端 + 构好的前端），打开启动器给出的带一次性 token 的 URL；
 * 建议在「设置 → 链路」连接一个设备（真机/串口/BLE/Mock）。未连接时顶栏仍应可见（急停置灰）。
 *
 * 约定：`url` 为 hash 路由路径，拼接在 `base` 之后；选择器为 CSS；`assert` 里的 `text` 为
 * **必须出现**的字面子串（用于断言当前区域与预期一致），`absent` 为**不得出现**的子串。
 */

const META = {
  title: 'bt-debug-visualizer v1.3 工作台 E2E 步骤清单',
  schema: 'btdv-e2e-steps-v1',
  router: 'hash', // createWebHashHistory → URL 形如 <base>/#/workbench
  notes: [
    '未连接设备时：顶栏急停可见但置灰（v1.2 兼容或无 CAP_ESTOP）；工作台显示 v1.2 兼容模式提示条。',
    '连接 v1.2 设备：应回退 servo.set，舵机页模式徽标显示「servo.set（v1.2 回退）」。',
    '连接 v1.3 设备（CAP_SERVO_CTRL）：舵机页模式徽标显示「servo.ctrl（v1.3）」。',
    '工作台所有标签/单位/通道来自设备 Profile，不得出现硬编码机型名（如 example_car_warman39 以外的写死文案）。',
  ],
}

/** @typedef {{id:string,title:string,url:string,actions:Array<object>,assert:Array<object>}} Step */

/** @type {Step[]} */
const steps = [
  {
    id: 'topbar-estop',
    title: '顶栏：红色急停按钮可见，未连接/不支持时置灰',
    url: '/workbench',
    actions: [{ type: 'waitFor', selector: '.top .estop' }],
    assert: [
      { selector: '.top .estop', text: '急停', count: 1 },
      // 未连接或无 CAP_ESTOP：disabled；连接且支持：可点。
      { selector: '.top .estop', state: 'visible' },
      { selector: '.top .estop .glyph', text: '■' },
    ],
  },
  {
    id: 'topbar-latency',
    title: '顶栏：纯 PING RTT 与三段延迟四格可见',
    url: '/workbench',
    actions: [],
    assert: [
      { selector: '.top .latency', text: 'RTT' },
      { selector: '.top .latency', text: '发→ACK' },
      { selector: '.top .latency', text: 'ACK→动' },
      { selector: '.top .latency', text: '发→动' },
      { selector: '.top .latency .unit', text: 'ms' },
    ],
  },
  {
    id: 'topbar-linktype',
    title: '顶栏：linkType 直接显示（BLE (BT24) / 串口），不自猜',
    url: '/workbench',
    actions: [],
    assert: [{ selector: '.top .linkchip', state: 'visible' }],
  },
  {
    id: 'estop-keyboard',
    title: 'Esc 触发急停（仅当固件支持 CAP_ESTOP）',
    url: '/workbench',
    actions: [
      { type: 'pressKey', key: 'Escape' },
      { type: 'wait', ms: 800 },
    ],
    assert: [
      // 支持时：出现急停红条；不支持时：无变化（此断言仅在支持机型上严格成立）。
      { selector: 'body', optional: true, text: '急停' },
    ],
  },
  {
    id: 'workbench-profile',
    title: '工作台：Profile 卡片显示机型/能力位，无硬编码',
    url: '/workbench',
    actions: [{ type: 'waitFor', selector: '.page .panel' }],
    assert: [
      { selector: '.ph h3', text: 'Profile', count: 1 },
      { selector: '.caps .mini', text: '能力位 caps' },
    ],
  },
  {
    id: 'workbench-telemetry-channels',
    title: '工作台：遥测通道按 telemetry_meta/Profile 生成，字段与单位可见',
    url: '/workbench',
    actions: [],
    assert: [
      { selector: '.ph h3', text: '遥测通道' },
      { selector: '.chan .fields li', countAtLeast: 1, optional: true },
      { selector: '.chan .mini-btn', text: '订阅', optional: true },
    ],
  },
  {
    id: 'workbench-motor-loop',
    title: '工作台：单电机闭环波形含前端计算的误差',
    url: '/workbench',
    actions: [],
    assert: [
      { selector: '.ph h3', text: '单电机闭环' },
      { selector: '.readouts', text: '误差' },
      { selector: '.readouts', text: '目标' },
      { selector: '.readouts', text: '实际' },
    ],
  },
  {
    id: 'workbench-chassis',
    title: '工作台：整车面板按钮互斥、未应答前置灰、单位换算',
    url: '/workbench',
    actions: [{ type: 'clickIfEnabled', selector: '.chassis-btns .btn', nth: 1 }],
    assert: [
      { selector: '.ph h3', text: '整车' },
      { selector: '.chassis-btns .btn', text: '停止' },
      { selector: '.chassis-btns .btn', text: '前后' },
      { selector: '.chassis .mini', text: '显示单位' },
    ],
  },
  {
    id: 'workbench-no-gyro-notice',
    title: '工作台：无 CAP_IMU_GYRO 时提示编码器推算',
    url: '/workbench',
    actions: [],
    assert: [
      { selector: '.notice', text: '无陀螺仪', optional: true },
    ],
  },
  {
    id: 'workbench-shared-params',
    title: '工作台：UID 档案跨机下发默认只勾共享调参',
    url: '/workbench',
    actions: [],
    assert: [
      { selector: '.ph h3', text: 'UID 档案跨机下发' },
      { selector: '.col h4', text: 'shared' },
      { selector: '.col h4', text: 'perUnitCalib' },
      { selector: '.col .chk', text: '本车标定', optional: true },
    ],
  },
  {
    id: 'workbench-autotune',
    title: '工作台：AutoTuner 面板（按执行器动态确认文案）',
    url: '/workbench',
    actions: [
      { type: 'clickIfEnabled', selector: '.at-controls .btn', text: '开始整定' },
      { type: 'waitForAny', selector: ['.mask', '.at-progress'] },
    ],
    assert: [
      { selector: '.ph h3', text: '自整定' },
      // 确认框或进度区二者其一出现；确认框文案随执行器（底盘「车轮离地」/升降「行程中部」）。
      { selector: 'body', optional: true, text: '车轮离地' },
      { selector: 'body', optional: true, text: '行程中部' },
    ],
  },
  {
    id: 'autotune-cancel',
    title: 'AutoTuner：取消按钮回滚本轮（仅 RAM）',
    url: '/workbench',
    actions: [
      { type: 'clickIfEnabled', selector: '.at-controls .btn.danger' },
      { type: 'wait', ms: 500 },
    ],
    assert: [{ selector: '.toasts', optional: true, text: '已取消' }],
  },
  {
    id: 'autotune-commit-confirm',
    title: 'AutoTuner：commit 二次确认，含「保存至 Flash」勾选',
    url: '/workbench',
    actions: [
      { type: 'checkIfEnabled', selector: '.at-commit input[type=checkbox]' },
      { type: 'clickIfEnabled', selector: '.at-commit .btn' },
      { type: 'waitFor', selector: '.mask', optional: true },
    ],
    assert: [
      { selector: '.mask', optional: true, text: '保存到 Flash' },
    ],
  },
  {
    id: 'servo-fallback-mode',
    title: '舵机页：v1.2 回退模式徽标与 servo.set 路径',
    url: '/servo',
    actions: [{ type: 'waitFor', selector: '.page-h' }],
    assert: [
      { selector: '.page-h h1', text: '舵机' },
      { selector: '.hright .mode', text: 'servo.set', optional: true },
      { selector: '.ffoot .btn.primary', text: '确定并发送', optional: true },
      // 单一舵机页：不应存在第二个舵机路由/标题
      { selector: '.page-h h1', absent: '舵机（v1.3）', optional: true },
    ],
  },
  {
    id: 'servo-ctrl-mode',
    title: '舵机页：v1.3 模式徽标与 clampedDeg 回写滑块',
    url: '/servo',
    actions: [
      { type: 'waitFor', selector: '.hright .mode', optional: true },
      { type: 'inputIfPresent', selector: '.servo .range', value: 120 },
      { type: 'wait', ms: 200 },
    ],
    assert: [
      { selector: '.hright .mode', text: 'servo.ctrl', optional: true },
      { selector: '.dur', text: '过渡时间', optional: true },
    ],
  },
]

// ── 仅用于把清单打印出来（无依赖；不驱动浏览器） ─────────────────────────────────────────

function printPlan() {
  const baseArg = process.argv.find((a) => a === '--base' || a.startsWith('--base='))
  let base = 'http://127.0.0.1:<port>'
  if (baseArg) {
    base = baseArg.includes('=') ? baseArg.split('=')[1] : process.argv[process.argv.indexOf(baseArg) + 1] || base
  }
  const out = {
    ...META,
    base,
    resolveUrl: (p) => `${base}/#${p}`,
    steps: steps.map((s) => ({ ...s, absoluteUrl: `${base}/#${s.url}` })),
  }
  process.stdout.write(JSON.stringify(out, null, 2) + '\n')
}

const invokedDirectly = process.argv[1] && process.argv[1].replace(/\\/g, '/').endsWith('scripts/e2e/bt_workbench_e2e.mjs')
if (invokedDirectly) printPlan()

export { META, steps }
