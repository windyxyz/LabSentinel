<script setup>
import { onMounted, ref } from 'vue'
import { api, CHANNEL_NAMES } from '../api'
import AsyncState from '../components/AsyncState.vue'

// ---- 告警状态、静默与文案 ----
const cams = ref([])
const alertChannels = ref([])
const opsLoading = ref(false)
const opsError = ref('')
const deliveryMsg = ref('')
const alertTesting = ref(false)
const alertTestMsg = ref('')
const failedDeliveries = ref([])
const silences = ref([])
const silenceMsg = ref('')
const silenceScope = ref('global')
const silenceTarget = ref('')
const silenceDuration = ref(3600)
const silenceReason = ref('')

async function loadAlerts() {
  if (opsLoading.value) return
  opsLoading.value = true
  opsError.value = ''
  try {
    const [status, failed, active, cameras] = await Promise.all([
      api.alertsStatus(),
      api.alertDeliveries({ status: 'failed', limit: 10 }),
      api.alertSilences(),
      api.cameras(),
    ])
    if (![status?.channels, failed, active, cameras].every(Array.isArray)) {
      throw new Error('告警状态返回格式不正确，请重试')
    }
    alertChannels.value = status.channels
    failedDeliveries.value = failed
    silences.value = active
    cams.value = cameras
  } catch (error) {
    opsError.value = String(error.message || error)
  } finally {
    opsLoading.value = false
  }
}
async function addSilence(scope, target = silenceTarget.value, duration_s = silenceDuration.value) {
  silenceMsg.value = ''
  try {
    await api.addAlertSilence({ scope, target: target || null, duration_s, reason: silenceReason.value || null })
    silenceReason.value = ''
    loadAlerts()
  } catch (e) { silenceMsg.value = String(e.message || e) }
}
async function removeSilence(id) {
  try { await api.deleteAlertSilence(id); loadAlerts() }
  catch (e) { silenceMsg.value = String(e.message || e) }
}
async function runAlertTest() {
  alertTesting.value = true
  alertTestMsg.value = ''
  try {
    const raw = await api.alertTest()
    const results = Array.isArray(raw) ? raw : raw?.results
    if (!Array.isArray(results)) throw new Error('未收到有效的告警测试结果')
    if (!results.length) {
      alertTestMsg.value = '尚未配置任何渠道。请切到「渠道与策略」完成至少一个渠道配置。'
      loadAlerts()
      return
    }
    const okN = results.filter(r => r.ok).length
    alertTestMsg.value = `测试完成：${okN}/${results.length} 渠道成功` +
      results.filter(r => !r.ok).map(r => `（${CHANNEL_NAMES[r.channel] || r.channel}：${r.error || '失败'}）`).join('')
    loadAlerts()
  } catch (e) { alertTestMsg.value = String(e.message || e) }
  finally { alertTesting.value = false }
}
async function retryDelivery(d) {
  deliveryMsg.value = ''
  try { await api.alertDeliveryRetry(d.id); loadAlerts() }
  catch (e) { deliveryMsg.value = String(e.message || e) }
}

const tpl = ref({ text: '', title: '', placeholders: {} })
const tplPreview = ref('')
const tplBusy = ref(false)
const tplEditTitle = ref('')
const tplEditText = ref('')
const tplMsg = ref('')
const tplSample = ref({ level: 3, type: 'enter_no_ppe', camera_id: 1, track_id: 7, detail: '示例：有人未穿实验服进入试剂区' })

async function loadTemplate() {
  tplBusy.value = true
  try {
    const data = await api.alertTemplate()
    if (typeof data?.title !== 'string' || typeof data.text !== 'string') throw new Error('告警文案返回格式不正确')
    tpl.value = data
    tplEditTitle.value = tpl.value.title || ''
    tplEditText.value = tpl.value.text || ''
    tplPreview.value = ''
  } catch (e) { tplPreview.value = String(e.message || e) }
  finally { tplBusy.value = false }
}
async function saveTemplate() {
  tplBusy.value = true
  try {
    const r = await api.saveAlertTemplate({ title: tplEditTitle.value, text: tplEditText.value })
    tpl.value.text = r?.effective || tplEditText.value
    tplPreview.value = ''
    tplMsg.value = '告警文案已保存并即时生效'
  } catch (e) { tplPreview.value = String(e.message || e) }
  finally { tplBusy.value = false }
}
async function resetTemplate() {
  tplBusy.value = true
  try {
    await api.saveAlertTemplate({ title: '', text: '' })
    await loadTemplate()
    tplMsg.value = '已恢复默认文案'
  } catch (e) { tplPreview.value = String(e.message || e) }
  finally { tplBusy.value = false }
}
async function previewTemplate() {
  tplBusy.value = true
  try {
    const r = await api.alertTemplatePreview({ ...tplSample.value, title: tplEditTitle.value, text: tplEditText.value })
    tplPreview.value = `标题：${r.title}\n正文：${r.text}`
  } catch (e) { tplPreview.value = String(e.message || e) }
  finally { tplBusy.value = false }
}

onMounted(() => { loadAlerts(); loadTemplate() })
</script>

<template>
  <section class="panel alert-operations" aria-label="投递与静默">
    <AsyncState :loading="opsLoading" :error="opsError" @retry="loadAlerts">
      <h3 style="margin:0 0 10px">告警渠道状态</h3>
      <div class="ops-table">
      <table>
        <thead>
        <tr><th>渠道</th><th>配置状态</th><th>成功</th><th>失败</th><th>待发</th></tr>
        </thead>
        <tbody>
        <tr v-for="ch in alertChannels" :key="ch.name">
          <td>{{ CHANNEL_NAMES[ch.name] || ch.name }}</td>
          <td><span :class="'lv' + (ch.configured ? 1 : 2)">{{ ch.configured ? '已配置 ✓' : '未配置' }}</span></td>
          <td>{{ ch.deliveries?.ok ?? '—' }}</td>
          <td :style="ch.deliveries?.failed ? 'color:var(--l3); font-weight:600' : ''">{{ ch.deliveries?.failed ?? '—' }}</td>
          <td>{{ ch.deliveries?.pending ?? '—' }}</td>
        </tr>
        </tbody>
      </table>
      </div>
      <div class="row" style="margin-top:8px">
        <button :disabled="alertTesting" @click="runAlertTest">{{ alertTesting ? '测试中…' : '发送测试告警' }}</button>
        <span v-if="alertTestMsg" class="muted">{{ alertTestMsg }}</span>
        <a v-if="failedDeliveries.length || deliveryMsg" href="#/settings/service" class="diag-link">前往环境诊断与排障导出</a>
      </div>

      <h3 style="margin:14px 0 10px">失败投递（最近 10 条）</h3>
      <div class="ops-table" v-if="failedDeliveries.length">
      <table>
        <thead>
        <tr><th>ID</th><th>事件</th><th>渠道</th><th>尝试次数</th><th>最近错误</th><th></th></tr>
        </thead>
        <tbody>
        <tr v-for="d in failedDeliveries" :key="d.id">
          <td>{{ d.id }}</td><td>#{{ d.event_id }}</td><td>{{ CHANNEL_NAMES[d.channel] || d.channel }}</td>
          <td>{{ d.attempts }}</td>
          <td class="muted" style="max-width:280px; overflow:hidden; text-overflow:ellipsis; white-space:nowrap">{{ d.last_error || '-' }}</td>
          <td><button class="ghost" @click="retryDelivery(d)">重发</button></td>
        </tr>
        </tbody>
      </table>
      </div>
      <p v-else class="muted">无失败投递 ✓</p>
      <p v-if="deliveryMsg" role="alert">{{ deliveryMsg }}</p>

      <h3 style="margin:14px 0 10px">告警静默（维护窗口）</h3>
      <div class="row" style="align-items:center">
        <button class="ghost" @click="addSilence('global', null, 3600)">全局静默 1h</button>
        <select v-model="silenceTarget" aria-label="摄像头" style="max-width:160px">
          <option value="">选摄像头…</option>
          <option v-for="c in cams" :key="c.id" :value="String(c.id)">{{ c.name }}</option>
        </select>
        <button class="ghost" :disabled="!silenceTarget" @click="addSilence('camera', silenceTarget, 3600)">本摄像头静默 1h</button>
        <button class="ghost" :disabled="!silenceTarget" @click="addSilence('camera', silenceTarget, 14400)">4h</button>
        <button class="ghost" :disabled="!silenceTarget" @click="addSilence('camera', silenceTarget, 86400)">24h</button>
      </div>
      <div class="row" style="margin-top:6px; align-items:center">
        <select v-model="silenceScope" aria-label="静默范围">
          <option value="global">全局</option><option value="camera">摄像头（填 ID）</option>
          <option value="level">级别（1/2/3）</option><option value="type">类型</option>
        </select>
        <input v-model="silenceTarget" placeholder="target（ID/级别/类型）" style="width:140px" />
        <select v-model.number="silenceDuration" aria-label="时长">
          <option :value="3600">1 小时</option><option :value="14400">4 小时</option>
          <option :value="86400">24 小时</option><option :value="604800">7 天</option>
        </select>
        <input v-model="silenceReason" placeholder="原因（可选）" style="width:160px" />
        <button class="ghost" @click="addSilence(silenceScope)">添加</button>
      </div>
      <div class="ops-table" v-if="silences.length">
      <table style="margin-top:8px">
        <thead>
        <tr><th>ID</th><th>范围</th><th>目标</th><th>剩余</th><th>原因</th><th></th></tr>
        </thead>
        <tbody>
        <tr v-for="s in silences" :key="s.id">
          <td>#{{ s.id }}</td><td>{{ s.scope }}</td><td>{{ s.target ?? '—' }}</td>
          <td class="muted">{{ Number.isFinite(Number(s.remaining_s)) ? Math.ceil(Number(s.remaining_s) / 60) + ' 分钟' : (s.until_ts || '—') }}</td>
          <td class="muted">{{ s.reason || '—' }}</td>
          <td><button class="ghost" @click="removeSilence(s.id)">解除</button></td>
        </tr>
        </tbody>
      </table>
      </div>
      <p v-else class="muted">无静默（事件照常推送）</p>
      <p v-if="silenceMsg" class="muted" style="margin-top:4px">{{ silenceMsg }}</p>

    </AsyncState>

    <hr style="border:none;border-top:1px solid var(--divider);margin:14px 0" />
    <h3 style="margin:0 0 10px">告警文案模板 <span class="muted" style="font-size:12px">（网页编辑，保存即生效）</span></h3>
    <div class="row" style="align-items:center; margin-bottom:8px">
      <span class="muted" style="flex-shrink:0">标题：</span>
      <input v-model="tplEditTitle" aria-label="告警标题模板" style="flex:1" placeholder="LabSentinel 级别{level}告警" />
    </div>
    <textarea v-model="tplEditText" aria-label="告警正文模板"
              style="width:100%; height:96px; font-size:12.5px; line-height:1.5"
              placeholder="{icon} L{level} {type_text} · {ts}&#10;摄像头 #{camera_id}{track_part}&#10;{detail}"></textarea>
    <p class="muted" style="font-size:12px; margin:6px 0">
      可用占位符：{{ Object.keys(tpl.placeholders || {}).join(' / ') }}（正文需含 {detail} 或 {type_text}）</p>
    <div class="row" style="align-items:center">
      <button :disabled="tplBusy" @click="saveTemplate">{{ tplBusy ? '保存中…' : '保存并生效' }}</button>
      <button class="ghost" :disabled="tplBusy" @click="previewTemplate">用当前内容预览</button>
      <button class="ghost" :disabled="tplBusy" @click="resetTemplate">恢复默认</button>
      <button class="ghost" :disabled="tplBusy" @click="loadTemplate">放弃修改</button>
    </div>
    <p v-if="tplMsg" class="muted" style="margin-top:6px">{{ tplMsg }}</p>
    <div v-if="tplPreview" class="muted" style="white-space:pre-wrap; border:1px solid var(--divider); border-radius:6px; padding:8px; margin-top:6px">{{ tplPreview }}</div>
  </section>
</template>

<style scoped>
.ops-table { overflow-x: auto; }
.ops-table th, .ops-table button { white-space: nowrap; }
.alert-operations .row { flex-wrap: wrap; }
.diag-link { color: var(--accent-strong); font-size: 13px; }
</style>
