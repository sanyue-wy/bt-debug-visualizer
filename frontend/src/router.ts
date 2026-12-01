import { createRouter, createWebHashHistory } from 'vue-router'

// One route per sidebar item in the prototype. Port each page from design/prototype/index.html.
export const routes = [
  { path: '/', redirect: '/pid' },
  { path: '/overview', name: '总览', component: () => import('./views/OverviewView.vue') },
  { path: '/workbench', name: '工作台', component: () => import('./views/WorkbenchView.vue') },
  { path: '/pid', name: '电机 PID', component: () => import('./views/PidView.vue') },
  { path: '/gyro', name: '陀螺仪', component: () => import('./views/GyroView.vue') },
  { path: '/vehicle', name: '整车', component: () => import('./views/VehicleView.vue') },
  { path: '/servo', name: '舵机', component: () => import('./views/ServoView.vue') },
  { path: '/paramsets', name: '参数集与版本', component: () => import('./views/ParamSetView.vue') },
  { path: '/logs', name: '日志', component: () => import('./views/LogsView.vue') },
  { path: '/settings', name: '设置', component: () => import('./views/SettingsView.vue') },
]
export const router = createRouter({ history: createWebHashHistory(), routes })
