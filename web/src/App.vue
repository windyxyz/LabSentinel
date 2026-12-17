<script setup>
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { api } from './api'
import { useAppState } from './composables/useAppState'
import Insights from './views/Insights.vue'
import Sources from './views/Sources.vue'
import Events from './views/Events.vue'
import SafetyAssistant from './views/SafetyAssistant.vue'
import AlertSettings from './views/AlertSettings.vue'
import Settings from './views/Settings.vue'
import Wall from './views/Wall.vue'
import Welcome from './components/Welcome.vue'

const tabs = [
  { key: 'dash', label: '仪表盘',
    icon: '<rect x="2" y="2" width="5" height="5" rx="1"/><rect x="9" y="2" width="5" height="5" rx="1"/><rect x="2" y="9" width="5" height="5" rx="1"/><rect x="9" y="9" width="5" height="5" rx="1"/>' },
  { key: 'sources', label: '监控源',
    icon: '<rect x="2" y="5" width="9" height="7" rx="1.5"/><path d="M11 8.2l3-1.8v5.2l-3-1.8"/><path d="M3 3h6"/>' },
  { key: 'events', label: '事件',
    icon: '<path d="M3 4h10M3 8h10M3 12h7"/>' },
  { key: 'assistant', label: 'AI 安全助手',
    icon: '<path d="M3 3h10v7H8l-4 3v-3H3zM5 6h6M5 8h4"/>' },
  { key: 'alerts', label: '告警',
    icon: '<path d="M8 2.5a3.5 3.5 0 0 1 3.5 3.5v3l1.5 2.5H3l1.5-2.5v-3A3.5 3.5 0 0 1 8 2.5z"/><path d="M6.5 13a1.8 1.8 0 0 0 3 0"/>' },
  { key: 'settings', label: '设置',
    icon: '<path d="M3 5h10M3 11h10"/><circle cx="6" cy="5" r="1.6"/><circle cx="10" cy="11" r="1.6"/>' },
]

const LEGACY = {
  cams: '#/sources/cams', images: '#/sources/images', zones: '#/sources/zones',
  reports: '#/dash/reports', face: '#/settings/face', models: '#/settings/detect',
  devices: '#/settings/remote', access: '#/settings/remote',
}
function normalizeHash() {
  const h = window.location.hash.replace(/^#\/?/, '')
  const key = h.split(/[/?]/, 1)[0]
  if (LEGACY[key]) window.history.replaceState(null, '', LEGACY[key])
}
normalizeHash()

function hashTab() {
  const key = window.location.hash.replace(/^#\/?/, '').split(/[/?]/, 1)[0]
  return tabs.some((t) => t.key === key) ? key : 'dash'
}
function isWallPath() {
  return location.pathname.replace(/\/+$/, '') === '/wall' || location.hash.split('?')[0] === '#/wall'
}

const active = ref(hashTab())
const routeQuery = ref(window.location.hash.split('?')[1] || '')
const wallPath = ref(isWallPath())
const showWelcome = ref(true)
const logoUrl = '/icons/icon-512-app.png'

const remote = ref(null)
const remoteError = ref('')
const tokenInput = ref('')
const loginBusy = ref(false)
const loginError = ref('')
const appState = useAppState()

const ready = computed(() => remote.value && (!remote.value.is_remote || (remote.value.enabled && remote.value.authenticated)))

function go(key) {
  if (active.value === key && !routeQuery.value) return
  active.value = key
  routeQuery.value = ''
  window.history.pushState(null, '', `#/${key}`)
}

function syncRoute() {
  normalizeHash()
  active.value = hashTab()
  routeQuery.value = window.location.hash.split('?')[1] || ''
  wallPath.value = isWallPath()
}

async function checkRemote() {
  remoteError.value = ''
  try {
    const status = await api.remoteConfig()
    remote.value = status
    if (!status.is_remote || (status.enabled && status.authenticated)) {
      appState.startEventStream()
    } else {
      appState.stopEventStream()
    }
  } catch (err) {
    remoteError.value = String(err.message || err)
  }
}

async function submitRemoteToken() {
  const tok = tokenInput.value.trim()
  if (!tok || loginBusy.value) return
  loginBusy.value = true
  loginError.value = ''
  try {
    await api.remoteLogin(tok)
    tokenInput.value = ''
    await checkRemote()
  } catch (err) {
    loginError.value = String(err.message || err)
  } finally {
    loginBusy.value = false
  }
}

async function signOutRemote() {
  try { await api.remoteLogout() } catch {}
  appState.stopEventStream()
  await checkRemote()
}

onMounted(() => {
  window.addEventListener('hashchange', syncRoute)
  window.addEventListener('popstate', syncRoute)
  window.addEventListener('ls-remote-changed', checkRemote)
  checkRemote()
})
onBeforeUnmount(() => {
  window.removeEventListener('hashchange', syncRoute)
  window.removeEventListener('popstate', syncRoute)
  window.removeEventListener('ls-remote-changed', checkRemote)
  appState.stopEventStream()
})
</script>

<template>
  <main v-if="!remote" class="access-loading">
    <div class="panel">
      <p v-if="remoteError" role="alert">{{ remoteError }}</p>
      <p v-else role="status">正在连接 LabSentinel…</p>
      <button v-if="remoteError" type="button" class="ghost" @click="checkRemote">重试</button>
    </div>
  </main>

  <main v-else-if="remote.is_remote && !remote.enabled" class="access-loading">
    <div class="panel" style="max-width:440px">
      <h2>远程访问未开启</h2>
      <p class="muted" style="margin:8px 0">
        当前主机未开启手机/局域网远程访问。请先在本机浏览器打开 LabSentinel，进入「设置 → 手机远程访问」开启并获取访问码或直达链接。
      </p>
      <button type="button" class="ghost" @click="checkRemote">重新检查</button>
    </div>
  </main>

  <main v-else-if="remote.is_remote && !remote.authenticated" class="access-loading">
    <form class="panel" style="width:min(400px, 92vw)" @submit.prevent="submitRemoteToken">
      <h2>LabSentinel 远程连接</h2>
      <p class="muted" style="margin:6px 0 12px">
        请输入本机「设置 → 手机远程访问」中显示的访问码，登录后即可查看实时状态、使用 AI 安全助手并进行控制。
      </p>
      <input v-model="tokenInput" type="password" autocomplete="off" placeholder="粘贴访问码"
             style="width:100%; margin-bottom:10px" />
      <p v-if="loginError" role="alert" style="color:var(--sys-critical); margin-bottom:8px">{{ loginError }}</p>
      <button type="submit" :disabled="loginBusy || !tokenInput.trim()">{{ loginBusy ? '验证中…' : '进入控制台' }}</button>
    </form>
  </main>

  <Wall v-else-if="wallPath" :signed-in="remote.is_remote && remote.authenticated" @sign-out="signOutRemote" />

  <div v-else-if="ready" class="layout">
    <nav>
      <h1><img class="logo" :src="logoUrl" alt="LabSentinel 图标" />LabSentinel</h1>
      <a v-for="t in tabs" :key="t.key" :class="{ active: active === t.key }"
         :href="`#/${t.key}`" @click.prevent="go(t.key)">
        <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3"
             stroke-linecap="round" stroke-linejoin="round" v-html="t.icon"></svg>
        <span>{{ t.label }}</span>
      </a>
      <button v-if="remote.is_remote && remote.authenticated" type="button" class="ghost sign-out" @click="signOutRemote">退出远程会话</button>
    </nav>
    <main>
      <Insights v-if="active === 'dash'" />
      <Sources v-else-if="active === 'sources'" :route-query="routeQuery" />
      <Events v-else-if="active === 'events'" :route-query="routeQuery" />
      <SafetyAssistant v-else-if="active === 'assistant'" :route-query="routeQuery" />
      <AlertSettings v-else-if="active === 'alerts'" />
      <Settings v-else />
    </main>
    <Welcome v-if="showWelcome && !remote.is_remote" @done="() => (showWelcome = false)" />
  </div>
</template>

<style scoped>
nav a { cursor: pointer; }
nav .logo {
  width: 26px; height: 26px;
  border-radius: 6px; object-fit: contain;
  flex-shrink: 0;
}
.access-loading { min-height: 100vh; max-width: none; display: grid; place-items: center; }
.access-loading button { margin-top: 8px; }
.sign-out { margin: auto 4px 4px; }
@media (max-width: 760px) { .sign-out { margin: 0 0 0 auto; white-space: nowrap; } }
</style>
