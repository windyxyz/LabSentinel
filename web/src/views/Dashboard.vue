<script setup>
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { api, TYPE_TEXT } from '../api'
import { useAppState } from '../composables/useAppState'
import { ensurePermission, permissionState, notifyEnabled, setNotifyEnabled } from '../notify'
import AsyncState from '../components/AsyncState.vue'

const { wsState, liveEvents: feed } = useAppState()
// 任务115：桌面通知状态与开关
const notifPerm = ref(permissionState())
const notifOn = ref(notifyEnabled())

async function enableNotify() {
  notifPerm.value = await ensurePermission()
  if (notifPerm.value === 'granted') {
    setNotifyEnabled(true)
    notifOn.value = true
  }
}
function toggleNotify() {
  setNotifyEnabled(!notifOn.value)
  notifOn.value = !notifOn.value
}

const releaseUrl = 'https://github.com/windyxyz/LabSentinel/releases/latest'
const sys = ref(null)
const monitoring = computed(() => {
  const counts = { total: 0, running: 0, starting: 0, stopped: 0, offline: 0, paused: 0 }
  const cameras = sys.value?.cameras
  if (!Array.isArray(cameras)) return null
  for (const camera of cameras) {
    if (!camera || typeof camera.id !== 'number' || camera.type === 'folder') continue
    counts.total++
    if (camera.status === 'gpu_paused') { counts.paused++; continue }
    if (camera.offline_since && camera.status !== 'stopped') { counts.offline++; continue }
    switch (camera.status) {
      case 'running': counts.running++; break
      case 'starting':
      case 'reconnecting': counts.starting++; break
      case 'stopped':
      case 'completed': counts.stopped++; break
      default: counts.offline++
    }
  }
  return counts
})
function openEvents() {
  window.location.hash = '#/events'
}
const loading = ref(true)
const error = ref('')
const notice = ref('')
let pollTimer = null
let inFlight = null
let storageAt = 0
let mounted = false
const storage = ref(null)
const lowDisk = computed(() => {
  if (!storage.value) return false
  const freeGb = (storage.value.free_bytes ?? Infinity) / 1e9
  const quotaBytes = (storage.value.max_total_mb ?? 2048) * 1024 * 1024
  return freeGb < 2 || (storage.value.used_bytes ?? 0) > quotaBytes * 0.9
})

async function refreshSystem() {
  error.value = ''
  try {
    const s = await api.system()
    sys.value = s
    notice.value = ''
  } catch (e) {
    if (sys.value) notice.value = '刷新失败，正在重试…（仍显示上一次数据）'
    else error.value = String(e.message || e)
  } finally {
    loading.value = false
  }
}

function refreshStorage() {
  if (Date.now() - storageAt < 30000) return
  storageAt = Date.now()
  return api.storageUsage().then((status) => { storage.value = status }).catch(() => {})
}

function scheduleRefresh() {
  clearTimeout(pollTimer)
  if (mounted && !document.hidden) pollTimer = setTimeout(reload, 5000)
}

function reload() {
  if (!inFlight) inFlight = Promise.all([refreshSystem(), refreshStorage()]).finally(() => {
    inFlight = null
    scheduleRefresh()
  })
  return inFlight
}

function syncVisibility() {
  clearTimeout(pollTimer)
  if (!document.hidden) reload()
}

onMounted(() => {
  mounted = true
  document.addEventListener('visibilitychange', syncVisibility)
  reload()
})
onBeforeUnmount(() => {
  mounted = false
  clearTimeout(pollTimer)
  document.removeEventListener('visibilitychange', syncVisibility)
})
</script>

<template>
  <AsyncState :loading="loading" :error="error" :notice="notice" @retry="reload">
    <div class="cards" v-if="sys">
      <div class="card monitor-card">
        <div class="muted">监控状态</div>
        <template v-if="monitoring?.total">
          <div class="num">{{ monitoring.running }} / {{ monitoring.total }}<span class="muted stat-unit">路运行</span></div>
          <div class="muted stat-detail">
            {{ monitoring.starting }} 路连接中 · {{ monitoring.offline }} 路离线 · {{ monitoring.stopped }} 路停止<template v-if="monitoring.paused"> · <span class="st-err">{{ monitoring.paused }} 路 GPU 暂停</span></template>
          </div>
        </template>
        <p v-else class="muted stat-detail">{{ monitoring ? '尚未添加摄像头' : '暂时无法读取摄像头状态' }}</p>
        <div class="stat-links">
          <a :href="monitoring?.offline ? '#/sources/cams?status=offline' : monitoring?.paused ? '#/sources/cams?status=gpu_paused' : '#/sources/cams'" class="stat-link">
            {{ monitoring?.total === 0 ? '添加摄像头' : monitoring?.offline ? '查看离线摄像头' : monitoring?.paused ? '查看 GPU 暂停源' : '查看摄像头' }}
          </a>
          <a v-if="monitoring?.paused" href="#/settings/detect" class="stat-link">处理 GPU 暂停</a>
        </div>
      </div>
      <div class="card"><div class="muted">今日事件</div><div class="num">{{ Object.values(sys.today_counts || {}).reduce((a, b) => a + b, 0) }}</div></div>
      <div class="card">
        <div class="muted">今日待处置</div>
        <div class="num" :style="{ color: sys.unhandled_today > 0 ? 'var(--l2)' : undefined }">{{ sys.unhandled_today ?? 0 }}</div>
        <a href="#/events?status=new&today=1" class="stat-link">查看待处置事件</a>
      </div>
      <div class="card"><div class="muted">警告(L2)</div><div class="num">{{ sys.today_counts?.['2'] || 0 }}</div></div>
      <div class="card"><div class="muted">严重(L3)</div><div class="num">{{ sys.today_counts?.['3'] || 0 }}</div></div>
      <div class="card"><div class="muted">实时通道</div><div class="num" :style="{ fontSize: '18px', paddingTop: '6px' }">{{ wsState }}</div></div>
      <div class="card">
        <div class="muted">当前版本</div>
        <div class="num version">{{ sys.version || '—' }}</div>
        <a class="stat-link" :href="releaseUrl" target="_blank" rel="noopener noreferrer">查看更新</a>
      </div>
      <div class="card" :title="`通知权限：${notifPerm}；页面在后台时 L2/L3 弹桌面通知`">
        <div class="muted">桌面通知</div>
        <div style="padding-top:6px">
          <button v-if="notifPerm !== 'granted'" class="ghost" @click="enableNotify">开启桌面通知</button>
          <label v-else class="muted" style="font-size:13px">
            <input type="checkbox" :checked="notifOn" @change="toggleNotify" style="margin:0 4px 0 0" />
            {{ notifOn ? '已开启' : '已暂停' }}</label>
        </div>
      </div>
      <div v-if="storage" class="card" :style="lowDisk ? 'border-color:var(--sys-critical); background:var(--sys-critical-bg)' : undefined">
        <div class="muted">存储占用{{ lowDisk ? ' ⚠ 接近上限' : '' }}</div>
        <div class="num" :style="lowDisk ? { color: 'var(--sys-critical)', fontSize: '18px' } : { fontSize: '18px' }">
          {{ ((storage.used_bytes || 0) / (1024 * 1024)).toFixed(0) }} / {{ storage.max_total_mb ?? 2048 }} MB</div>
        <div class="muted" style="font-size:11px">
          磁盘剩余 {{ storage.free_bytes != null ? (storage.free_bytes / 1e9).toFixed(1) : '-' }} GB ·
          <a href="#/settings/storage" class="stat-link" style="margin-top:0">管理</a>
        </div>
      </div>
    </div>
  </AsyncState>

  <div class="panel">
    <h3 style="margin-bottom:10px">实时事件</h3>
    <table v-if="feed.length">
      <tbody>
        <tr v-for="(e, i) in feed" :key="e.id ?? i" :class="{ 'new-item': i === 0 }"
            style="cursor:pointer" @click="openEvents">
          <td>{{ e.ts }}</td>
          <td>摄像头#{{ e.camera_id }}</td>
          <td>{{ TYPE_TEXT[e.type] || e.type }}</td>
          <td><span :class="'lv' + e.level">L{{ e.level }}</span></td>
          <td class="muted">{{ e.detail }}</td>
        </tr>
      </tbody>
    </table>
    <p v-else-if="sys" class="muted">暂无实时事件 —— 去摄像头页添加/启动摄像头，触发行为会实时出现在这里</p>
    <p v-else class="muted">等待事件…（配置安全区与规则后，触发行为会实时出现在这里）</p>
  </div>
</template>

<style scoped>
/* 任务17B：375px 小屏适配（scoped，不动全局样式） */
.cards { flex-wrap: wrap; }
.card { min-width: 140px; }
.monitor-card { flex: 1.6 1 210px; }
.stat-unit { font-size: 13px; font-weight: 400; margin-left: 5px; }
.stat-detail { font-size: 12px; margin-top: 4px; }
.stat-links { display: flex; flex-wrap: wrap; gap: 10px; }
.stat-link { display: inline-block; margin-top: 6px; color: var(--accent-strong); }
.card .version { font-size: 20px; }
.panel { overflow-x: auto; }
button { min-height: 40px; }
</style>
