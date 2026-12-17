<script setup>
import { computed, onMounted, ref } from 'vue'
import { api } from '../api'

const config = ref(null)
const loading = ref(true)
const busy = ref(false)
const msg = ref('')
const err = ref('')

const port = computed(() => window.location.port ? `:${window.location.port}` : '')
const proto = computed(() => window.location.protocol || 'http:')
const links = computed(() => {
  const token = config.value?.token
  const ips = Array.isArray(config.value?.lan_addresses) ? config.value.lan_addresses : []
  if (!token) return []
  return ips.map(ip => `${proto.value}//${ip}${port.value}/api/remote/auth?token=${encodeURIComponent(token)}`)
})

async function load() {
  err.value = ''
  try {
    config.value = await api.remoteConfig()
  } catch (e) {
    err.value = String(e.message || e)
  } finally {
    loading.value = false
  }
}

async function toggleEnabled() {
  if (!config.value || busy.value) return
  busy.value = true
  msg.value = ''
  err.value = ''
  try {
    const next = !config.value.enabled
    await api.setRemoteConfig({ enabled: next })
    await load()
    msg.value = next
      ? '已开启手机远程访问（若当前仅监听 127.0.0.1，请同时在「网络与运维」开启局域网监听并重启一次）。'
      : '已关闭手机远程访问，所有已连接手机会话将立即失效。'
  } catch (e) {
    err.value = String(e.message || e)
  } finally {
    busy.value = false
  }
}

async function rotateToken() {
  if (busy.value) return
  if (!confirm('确定重置远程访问令牌？已登录的手机需要重新扫码或输入新访问码。')) return
  busy.value = true
  msg.value = ''
  err.value = ''
  try {
    await api.rotateRemoteToken()
    await load()
    msg.value = '已生成新访问令牌，旧会话已全部失效。'
  } catch (e) {
    err.value = String(e.message || e)
  } finally {
    busy.value = false
  }
}

async function copyText(text, label) {
  try {
    await navigator.clipboard.writeText(text)
    msg.value = `已复制${label}`
  } catch {
    msg.value = '浏览器不支持自动复制，请手动选中复制。'
  }
}

onMounted(load)
</script>

<template>
  <h3>手机远程访问（轻量模式）</h3>
  <p class="muted" style="margin:6px 0 12px">
    本机控制台（127.0.0.1 / localhost）默认免登录直连；局域网/手机访问默认关闭。开启后，手机通过一键链接或访问码登录，完整保留实时查看、AI 安全助手与远程控制能力。
  </p>

  <p v-if="loading" class="muted">加载中…</p>
  <template v-else-if="config">
    <div v-if="config.is_remote" class="row" style="margin-bottom:10px">
      <span class="st-ok">当前通过远程会话连接</span>
      <span class="muted">如需开关远程访问或重置令牌，请在本机浏览器打开控制台操作。</span>
    </div>
    <template v-else>
      <div class="row" style="align-items:center; gap:10px; flex-wrap:wrap">
        <span>当前状态：<strong :class="config.enabled ? 'st-ok' : 'st-idle'">{{ config.enabled ? '已开启' : '已关闭' }}</strong></span>
        <button :disabled="busy" @click="toggleEnabled">{{ config.enabled ? '关闭远程访问' : '开启远程访问' }}</button>
        <button v-if="config.enabled" class="ghost" :disabled="busy" @click="rotateToken">重置访问令牌</button>
      </div>

      <div v-if="config.enabled && config.token" class="remote-box">
        <div class="row" style="align-items:center; gap:8px; flex-wrap:wrap">
          <span class="muted">访问码：</span>
          <code class="token-code">{{ config.token }}</code>
          <button class="ghost" @click="copyText(config.token, '访问码')">复制访问码</button>
        </div>

        <div v-if="links.length" style="margin-top:10px">
          <div class="muted" style="font-size:12px; margin-bottom:4px">手机免输码一键直达链接（同一局域网打开即自动登录）：</div>
          <div v-for="link in links" :key="link" class="row" style="align-items:center; gap:8px; margin-top:6px; flex-wrap:wrap">
            <code class="link-code">{{ link }}</code>
            <button class="ghost" @click="copyText(link, '直达链接')">复制链接</button>
          </div>
        </div>
        <p v-else class="muted" style="margin-top:8px; font-size:12px">
          未检测到局域网 IPv4 地址；请确认主机已连入局域网。
        </p>
      </div>
    </template>
  </template>

  <p v-if="err" role="alert" style="color:var(--sys-critical); margin-top:8px">{{ err }}</p>
  <p v-if="msg" role="status" class="muted" style="margin-top:8px">{{ msg }}</p>
</template>

<style scoped>
.remote-box {
  margin-top: 12px;
  padding: 12px;
  border: 1px solid var(--stroke-default);
  border-radius: var(--control-radius);
  background: var(--card-bg);
}
.token-code, .link-code {
  padding: 3px 8px;
  border-radius: 4px;
  background: var(--ctrl-fill);
  color: var(--text-primary);
  font-size: 12.5px;
  word-break: break-all;
}
</style>
