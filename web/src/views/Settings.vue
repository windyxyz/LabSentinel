<script setup>
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api, downloadBinary } from '../api'
import DetectPanel from './DetectPanel.vue'
import Face from './Face.vue'
import McpSettings from './McpSettings.vue'
import StorageSettings from './StorageSettings.vue'
import RemoteAccessPanel from '../components/RemoteAccessPanel.vue'
import SemanticSettings from '../components/SemanticSettings.vue'
import AnnotatorModal from '../components/AnnotatorModal.vue'
import DiagnosticsPanel from '../components/DiagnosticsPanel.vue'

const search = ref('')
const active = ref('detect')
const sections = [
  { id: 'detect', label: '模型与检测', kw: '检测模式 本地 api 联网 协作 cascade 精判 省钱 预算 置信度 模型 vlm ppe 实验服 vulkan 语义', icon: '<rect x="2.5" y="3" width="11" height="10" rx="1.5"/><path d="M5 7h6M5 10h4"/>' },
  { id: 'remote', label: '手机远程访问', kw: '手机 远程 局域网 令牌 token 访问码 扫码 控制 ai', icon: '<rect x="4.5" y="2" width="7" height="12" rx="1.5"/><path d="M7 12.2h2"/>' },
  { id: 'mcp', label: 'MCP 接入', kw: '模型上下文协议 工具权限 只读 令牌 token 局域网 审计 客户端 ai', icon: '<path d="m5 4-4 4 4 4m6-8 4 4-4 4M9.5 2.5l-3 11"/>' },
  { id: 'face', label: '人脸识别', kw: '人脸 名册 注册 同意 合规 陌生人 删除', icon: '<circle cx="8" cy="5.5" r="2.8"/><path d="M2.5 13.8c.9-2.7 3-4 5.5-4s4.6 1.3 5.5 4"/>' },
  { id: 'dataset', label: '网页标注池', kw: '标注 样本 训练集 yolo 导出 数据飞轮', icon: '<rect x="2.5" y="2.5" width="11" height="11" rx="1.5"/><path d="M5 8h6M8 5v6"/>' },
  { id: 'storage', label: '存储与配额', kw: '磁盘 清理 缓存 日志 事件 原图 标注池 自动保留 配额 上限', icon: '<rect x="2.5" y="3" width="11" height="10" rx="1.5"/><path d="M2.5 9h11M5 11h1"/>' },
  { id: 'data', label: '配置导入导出', kw: '导入 导出 备份 配置 json 迁移', icon: '<path d="M3 5.5C3 4.1 5.2 3 8 3s5 1.1 5 2.5S10.8 8 8 8 3 6.9 3 5.5z"/><path d="M3 5.5v5C3 11.9 5.2 13 8 13s5-1.1 5-2.5v-5"/>' },
  { id: 'network', label: '网络与运维', kw: '局域网 端口 开机自启 重启', icon: '<circle cx="8" cy="8" r="5.5"/><path d="M2.5 8h11M8 2.5c2 1.8 2 9.2 0 11M8 2.5c-2 1.8-2 9.2 0 11"/>' },
  { id: 'service', label: '服务控制与诊断', kw: '停止 服务 重启 退出 关机 日志 尾部 诊断包 排障 gpu 慢推理 更新 镜像 go2rtc', icon: '<path d="M8 2.5v5.5"/><path d="M4.6 4.8a4.8 4.8 0 1 0 6.8 0"/>' },
]

const visibleSections = computed(() => {
  const q = search.value.trim().toLowerCase()
  if (!q) return sections
  return sections.filter(s => (s.label + s.kw).toLowerCase().includes(q))
})
function show(id) {
  const q = search.value.trim().toLowerCase()
  if (q) {
    const s = sections.find(item => item.id === id)
    return Boolean(s && (s.label + s.kw).toLowerCase().includes(q))
  }
  return active.value === id
}
function go(id) {
  active.value = id
  search.value = ''
  window.history.pushState(null, '', `#/settings/${id}`)
}

// 按需懒加载记录（打开设置页不再一次狂发 14 个请求 + 拉 2000 条标注样本）
const loadedSections = new Set()
function ensureSectionLoaded(id) {
  if (loadedSections.has(id)) return
  loadedSections.add(id)
  if (id === 'dataset') { loadPool() }
  else if (id === 'network') { loadNetwork() }
  else if (id === 'service') { loadGo2rtc() }
}

// ---- 配置导入导出 ----
const cfgBusy = ref(false)
const cfgMsg = ref('')
const importMode = ref('merge')
const confirmReplace = ref(false)
const importFile = ref(null)

async function exportConfig() {
  cfgBusy.value = true; cfgMsg.value = ''
  try {
    const data = await api.configExportDownload()
    cfgMsg.value = `已导出 ${data.cameras?.length ?? 0} 摄像头 / ${data.zones?.length ?? 0} 区域 / ${data.rules?.length ?? 0} 规则`
  } catch (e) { cfgMsg.value = String(e.message || e) }
  finally { cfgBusy.value = false }
}
function onImportFile(ev) {
  importFile.value = ev.target.files?.[0] || null
  cfgMsg.value = ''
}
async function importConfig() {
  if (!importFile.value || cfgBusy.value) return
  if (importMode.value === 'replace' && !confirmReplace.value) {
    cfgMsg.value = 'replace 模式需先勾选确认（将清空现有摄像头/区域/规则）'
    return
  }
  cfgBusy.value = true; cfgMsg.value = '解析中…'
  try {
    const data = JSON.parse(await importFile.value.text())
    cfgMsg.value = '导入中…'
    const r = await api.configImport({ mode: importMode.value, confirm_replace: confirmReplace.value, data })
    const warnings = Array.isArray(r?.warnings) ? r.warnings : []
    cfgMsg.value = `导入完成：新建 ${r?.created?.cameras ?? 0} 摄像头 / ${r?.created?.zones ?? 0} 区域 / ${r?.created?.rules ?? 0} 规则` + (warnings.length ? `\n${warnings.join('\n')}` : '')
  } catch (e) { cfgMsg.value = String(e.message || e) }
  finally { cfgBusy.value = false; importFile.value = null }
}

// ---- 网页标注池（独立按需加载）----
const pool = ref(null)
const poolStatus = ref('')
const poolClass = ref('')
const poolSet = ref('')
const poolLighting = ref('')
const poolExcluded = ref([])
const poolBusy = ref(false)
const poolPage = ref(0)
const poolPageSize = 50
const trainingSets = { coat: '实验服', mask: '口罩', gloves: '手套', goggles: '护目镜', person: '人员' }
const poolMessage = ref('')
const poolClasses = ref([])
const annotator = ref(null)

async function loadPool() {
  poolBusy.value = true
  try {
    const result = await api.datasetSamples({
      status: poolStatus.value, class: poolClass.value, set: poolSet.value, lighting: poolLighting.value, limit: 500,
    })
    pool.value = { total: Number(result?.total) || 0, samples: Array.isArray(result?.samples) ? result.samples : [] }
    poolPage.value = Math.min(poolPage.value, Math.max(0, Math.ceil(pool.value.samples.length / poolPageSize) - 1))
    poolClasses.value = Array.isArray(result?.class_counts) ? result.class_counts : []
  } catch (err) { poolMessage.value = err.message }
  finally { poolBusy.value = false }
}
async function exportDataset() {
  poolBusy.value = true; poolMessage.value = ''
  try {
    const params = { set: poolSet.value || 'all' }
    if (poolLighting.value) params.lighting = poolLighting.value
    if (poolExcluded.value.length) params.exclude = poolExcluded.value.join(',')
    await downloadBinary(api.datasetExportUrl(params), `labsentinel-yolo-${params.set}.zip`)
    poolMessage.value = '训练集 ZIP 已生成。'
  } catch (err) { poolMessage.value = err.message }
  finally { poolBusy.value = false }
}
async function removePoolSamples(ids) {
  if (poolBusy.value || !ids.length || !window.confirm(`删除标注池中这 ${ids.length} 个样本及其标注？源图片和事件记录保留。`)) return
  poolBusy.value = true; poolMessage.value = ''
  const results = await Promise.allSettled(ids.map(id => api.datasetDelete(id)))
  const deleted = new Set(ids.filter((_, index) => results[index].status === 'fulfilled'))
  poolExcluded.value = poolExcluded.value.filter(id => !deleted.has(id))
  await loadPool()
  const failed = ids.length - deleted.size
  poolMessage.value = `已删除 ${deleted.size} 个样本${failed ? `，${failed} 个未删除` : ''}。`
  poolBusy.value = false
}
function openAnnotator(s) {
  annotator.value = { sample: s, imageUrl: `/api/dataset/samples/${s.id}/image` }
}
async function onAnnotationSaved({ id, next }) {
  const list = Array.isArray(pool.value?.samples) ? pool.value.samples : []
  const index = list.findIndex(sample => sample.id === id)
  const following = next && index >= 0 ? list[index + 1] : null
  annotator.value = null
  await loadPool()
  if (following) openAnnotator(following)
}

// ---- 网络与运维 ----
const net = ref(null)
const autostart = ref(null)
const netBusy = ref(false)
const netMsg = ref('')

async function loadNetwork() {
  const [n, a] = await Promise.all([
    api.networkConfig().catch(() => null),
    api.autostartStatus().catch(() => null),
  ])
  net.value = n; autostart.value = a
}
async function saveNetwork() {
  if (!net.value) return
  netBusy.value = true; netMsg.value = ''
  try {
    await api.saveNetworkConfig({ lan: net.value.lan, port: net.value.port, trusted_hosts: net.value.trusted_hosts })
    await loadNetwork()
    netMsg.value = '已写入 .env（重启服务后生效）'
  } catch (e) { netMsg.value = String(e.message || e) }
  finally { netBusy.value = false }
}
async function toggleAutostart() {
  if (!autostart.value?.supported || autostart.value.managed_by_scm) return
  netBusy.value = true
  try {
    await api.setAutostart(!autostart.value.enabled)
    await loadNetwork()
    netMsg.value = autostart.value.enabled ? '已开启开机自启' : '已关闭开机自启'
  } catch (e) { netMsg.value = String(e.message || e) }
  finally { netBusy.value = false }
}
async function restartServer() {
  if (!confirm('立即重启服务？当前分析与页面会短暂中断。')) return
  netBusy.value = true
  try { await api.restartServer(); netMsg.value = '正在重启，稍后刷新页面…' }
  catch (e) { netMsg.value = String(e.message || e) }
  finally { netBusy.value = false }
}

// ---- 服务控制 ----
const serverLog = ref(null)
const serverLogBusy = ref(false)
const go2rtc = ref(null)
const go2rtcBusy = ref(false)

async function loadGo2rtc() {
  try { go2rtc.value = await api.go2rtcStatus() } catch {}
}
async function toggleGo2rtc() {
  if (!go2rtc.value) return
  go2rtcBusy.value = true
  try { await api.go2rtcConfig(!go2rtc.value.enabled); await loadGo2rtc() }
  catch (e) { serverLog.value = { file: '', lines: String(e.message || e) } }
  finally { go2rtcBusy.value = false }
}
async function loadServerLog() {
  serverLogBusy.value = true
  try {
    const r = await api.logsTail(200)
    const lines = Array.isArray(r?.lines) ? r.lines : []
    serverLog.value = { file: r?.file || 'logs/server.log', lines: lines.length ? lines.join('\n') : '（暂无落盘日志）' }
  } catch (e) { serverLog.value = { file: '', lines: String(e.message || e) } }
  finally { serverLogBusy.value = false }
}
async function shutdownServer() {
  if (!confirm('确定停止 LabSentinel 服务？\n停止后面板将断开，重新启动程序后才能再次访问。')) return
  try { await api.shutdownServer() } catch {}
  alert('停止指令已发出。服务退出后本页面将无法刷新；可关闭浏览器窗口。')
}

function syncSection() {
  if (!window.location.hash.startsWith('#/settings')) return
  const hashSection = window.location.hash.split('/')[2]
  const alias = { token: 'remote', access: 'remote', devices: 'remote' }
  const sub = alias[hashSection] || hashSection
  active.value = sections.some((s) => s.id === sub) ? sub : 'detect'
  search.value = ''
}

watch([active, search], () => {
  for (const s of sections) {
    if (show(s.id)) ensureSectionLoaded(s.id)
  }
}, { immediate: true })

onMounted(() => {
  syncSection()
  ensureSectionLoaded(active.value)
  window.addEventListener('hashchange', syncSection)
  window.addEventListener('popstate', syncSection)
})
onBeforeUnmount(() => {
  window.removeEventListener('hashchange', syncSection)
  window.removeEventListener('popstate', syncSection)
})
</script>

<template>
  <div class="settings-layout">
    <aside class="settings-nav">
      <input v-model="search" class="settings-search" placeholder="搜索设置" aria-label="搜索设置" type="search" />
      <div v-for="s in visibleSections" :key="s.id" class="settings-item"
           :class="{ active: active === s.id && !search.trim() }"
           :aria-current="active === s.id ? 'true' : undefined" @click="go(s.id)">
        <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3"
             stroke-linecap="round" stroke-linejoin="round" v-html="s.icon"></svg>
        <span>{{ s.label }}</span>
      </div>
      <p v-if="!visibleSections.length" class="muted settings-empty">未找到匹配的设置</p>
    </aside>

    <div class="settings-body">
      <section v-if="show('detect')" class="panel detect-panel-host">
        <DetectPanel />
        <SemanticSettings />
      </section>

      <section v-if="show('remote')" class="panel">
        <RemoteAccessPanel />
      </section>

      <section v-if="show('mcp')" class="panel">
        <McpSettings />
      </section>

      <section v-if="show('face')" class="panel">
        <Face />
      </section>

      <section v-if="show('dataset')" class="panel">
        <h3 style="margin:0 0 8px">网页标注池与训练数据导出</h3>
        <div class="row" style="align-items:center;flex-wrap:wrap;gap:8px">
          <select v-model="poolStatus" aria-label="样本状态筛选" @change="loadPool">
            <option value="">全部状态</option><option value="pending">待标注</option>
            <option value="verified">已核验</option><option value="ambiguous">模糊弃用</option>
          </select>
          <select v-model="poolSet" aria-label="训练集" @change="poolPage = 0; loadPool()">
            <option value="">全部训练集</option>
            <option v-for="(name, id) in trainingSets" :key="id" :value="id">{{ name }}</option>
          </select>
          <select v-model="poolLighting" aria-label="样本光照筛选" @change="poolPage = 0; loadPool()">
            <option value="">全部光照</option><option value="low_light">低光验证</option>
            <option value="normal">常规光照</option><option value="unknown">光照未标记</option>
          </select>
          <button class="ghost" :disabled="poolBusy" @click="loadPool">刷新</button>
          <button class="ghost" :disabled="poolBusy" @click="exportDataset">导出已核验样本 ZIP</button>
          <template v-if="poolExcluded.length">
            <button class="ghost" :disabled="poolBusy" @click="removePoolSamples([...poolExcluded])">删除已排除的 {{ poolExcluded.length }} 项</button>
            <button class="ghost" :disabled="poolBusy" @click="poolExcluded = []">清除排除</button>
          </template>
          <select v-model="poolClass" aria-label="样本类别筛选" @change="loadPool">
            <option value="">所有类别</option>
            <option v-for="c in poolClasses" :key="c.class" :value="c.class">{{ c.class }}</option>
          </select>
          <span class="muted" style="font-size:12px">共 {{ pool?.total ?? 0 }} 个样本</span>
          <span v-if="poolMessage" class="muted" role="status">{{ poolMessage }}</span>
        </div>
        <div v-if="poolClasses.length" class="muted" style="font-size:12px;margin-top:6px">
          <div v-for="c in poolClasses" :key="c.class">
            <span>{{ c.class }} · {{ c.count }}</span>
            <progress :aria-label="c.class" :value="c.count" :max="Math.max(1, ...poolClasses.map(item => item.count))" />
          </div>
        </div>
        <table v-if="pool?.samples?.length" style="margin-top:8px">
          <tr><th>排除导出</th><th>ID</th><th>来源</th><th>状态</th><th>训练集</th><th>框数</th><th></th></tr>
          <tr v-for="s in pool.samples.slice(poolPage * poolPageSize, (poolPage + 1) * poolPageSize)" :key="s.id">
            <td><input v-model="poolExcluded" :value="s.id" type="checkbox" :disabled="poolBusy" :aria-label="`本次不导出样本 ${s.id}`" /></td>
            <td>#{{ s.id }}</td>
            <td>{{ s.source_type }} {{ s.source_id }}<br v-if="s.lighting === 'low_light' || s.is_hard_negative" />
              <small v-if="s.lighting === 'low_light'">低光验证</small>
              <small v-if="s.is_hard_negative"> 困难负样本</small>
            </td>
            <td><span :class="s.status === 'verified' ? 'st-ok' : 'st-idle'">{{ s.status }}</span></td>
            <td>{{ Array.isArray(s.training_sets) ? s.training_sets.map(id => trainingSets[id]).filter(Boolean).join('、') || '—' : '—' }}</td>
            <td>{{ Array.isArray(s.boxes) ? s.boxes.length : 0 }}</td>
            <td>
              <button class="ghost" @click="openAnnotator(s)">标注</button>
              <button class="ghost" :disabled="poolBusy" @click="removePoolSamples([s.id])">删除</button>
            </td>
          </tr>
        </table>
        <p v-else class="muted" style="margin-top:8px">暂无样本——在事件详情或图片文件夹详情点「加入标注池」，或从实时画面抓拍。</p>
        <div v-if="pool?.samples?.length > poolPageSize" class="row" style="margin-top:8px">
          <button class="ghost" :disabled="poolPage === 0" @click="poolPage--">上一页</button>
          <span>第 {{ poolPage + 1 }} 页</span>
          <button class="ghost" :disabled="(poolPage + 1) * poolPageSize >= pool.samples.length" @click="poolPage++">下一页</button>
        </div>
      </section>

      <section v-if="show('storage')" class="panel">
        <StorageSettings />
      </section>

      <section v-if="show('data')" class="panel">
        <h3 style="margin:0 0 10px">配置导入导出</h3>
        <div class="row" style="align-items:center">
          <button class="ghost" :disabled="cfgBusy" @click="exportConfig">{{ cfgBusy ? '导出中…' : '导出配置 JSON' }}</button>
          <input type="file" accept=".json,application/json" style="max-width:220px" aria-label="选择配置 JSON 文件" @change="onImportFile" />
          <select v-model="importMode" aria-label="导入模式">
            <option value="merge">合并（跳过同名）</option>
            <option value="replace">替换（清空现有配置）</option>
          </select>
          <label v-if="importMode === 'replace'" class="muted">
            <input type="checkbox" v-model="confirmReplace" style="margin:0 4px 0 0" />
            确认清空现有摄像头/区域/规则（事件保留但失去关联）
          </label>
          <button :disabled="cfgBusy || !importFile" @click="importConfig">{{ cfgBusy ? '导入中…' : '导入' }}</button>
        </div>
        <p v-if="cfgMsg" class="muted" style="margin-top:6px; white-space:pre-wrap">{{ cfgMsg }}</p>
        <p class="muted" style="margin-top:4px">导出的配置不含摄像头密码（已脱敏）；导入后不会自动启动摄像头。</p>
      </section>

      <section v-if="show('network')" class="panel">
        <h3 style="margin:0 0 10px">网络与运维</h3>
        <template v-if="net">
          <div class="row" style="align-items:center;flex-wrap:wrap;gap:8px">
            <label class="muted"><input type="checkbox" v-model="net.lan" /> 监听局域网网卡（0.0.0.0，供手机连接）</label>
            <label class="muted">端口 <input v-model.number="net.port" type="number" min="1" max="65535" style="width:90px" /></label>
            <label class="muted">信任主机 <input v-model="net.trusted_hosts" placeholder="可选，逗号分隔" style="width:200px" /></label>
            <button :disabled="netBusy" @click="saveNetwork">保存网络配置</button>
            <button class="ghost" :disabled="netBusy" @click="restartServer">立即重启生效</button>
          </div>
          <p class="muted" style="font-size:12px">监听设置保存在数据目录 .env，重启后生效。手机远程开关与访问码请在「手机远程访问」分区管理。</p>
        </template>
        <hr style="border:none;border-top:1px solid var(--divider);margin:12px 0" />
        <template v-if="autostart">
          <div class="row" style="align-items:center;gap:8px;margin-top:10px">
            <b>开机自启</b>
            <span v-if="autostart.managed_by_scm" class="muted">由 Windows 服务管理器设置</span>
            <span v-else-if="!autostart.supported" class="muted">（当前平台不支持）</span>
            <template v-else>
              <span :class="autostart.enabled ? 'st-ok' : 'st-idle'">{{ autostart.enabled ? '已开启' : '已关闭' }}</span>
              <button class="ghost" :disabled="netBusy" @click="toggleAutostart">{{ autostart.enabled ? '关闭' : '开启' }}</button>
            </template>
          </div>
        </template>
        <p v-if="netMsg" class="muted" style="margin-top:8px">{{ netMsg }}</p>
      </section>

      <section v-if="show('service')" class="panel">
        <h3 style="margin:0 0 10px">服务控制与环境诊断</h3>
        <DiagnosticsPanel />
        <div class="row" style="align-items:center">
          <button class="ghost" @click="shutdownServer">停止服务…</button>
          <button class="ghost" :disabled="serverLogBusy" @click="loadServerLog">
            {{ serverLogBusy ? '读取中…' : '查看服务日志（尾部 200 行）' }}</button>
          <span class="muted">停止后摄像头分析与事件推送将暂停；重新启动程序后恢复。</span>
        </div>
        <div v-if="go2rtc" class="row" style="align-items:center; margin-top:10px; flex-wrap:wrap">
          <b>实时画面服务（go2rtc）</b>
          <span :class="go2rtc.running ? 'st-ok' : 'st-idle'">
            {{ go2rtc.running ? `运行中（PID ${go2rtc.pid}）` : (go2rtc.enabled ? '未运行' : '已关闭') }}</span>
          <button class="ghost" :disabled="go2rtcBusy" @click="toggleGo2rtc">{{ go2rtc.enabled ? '关闭托管' : '开启托管' }}</button>
          <span v-if="go2rtc.last_error" class="muted" style="font-size:12px">{{ go2rtc.last_error }}</span>
        </div>
        <div v-if="serverLog" class="muted" style="white-space:pre-wrap; border:1px solid var(--divider); border-radius:6px; padding:8px; margin-top:8px; max-height:260px; overflow:auto; font-size:12px">{{ serverLog.file ? `[${serverLog.file}]\n` : '' }}{{ serverLog.lines }}</div>
      </section>
    </div>
  </div>

  <AnnotatorModal v-if="annotator" :sample="annotator.sample" :image-url="annotator.imageUrl"
                  @close="annotator = null" @saved="onAnnotationSaved" />
</template>

<style scoped>
.settings-layout { display: flex; gap: 16px; align-items: flex-start; }
.settings-nav {
  width: 200px; flex-shrink: 0; position: sticky; top: 16px;
  background: var(--card-bg); border: 1px solid var(--stroke-default);
  border-radius: var(--overlay-radius); padding: 10px;
}
.settings-search { width: 100%; margin: 0 0 8px; }
.settings-item {
  display: flex; align-items: center; gap: 10px; min-height: 36px; padding: 0 10px;
  border-radius: var(--control-radius); color: var(--text-secondary);
  cursor: pointer; font-size: 13px; position: relative;
  transition: background-color var(--fast-duration) var(--fast-out-slow-in),
              color var(--fast-duration) var(--fast-out-slow-in);
}
.settings-item:hover { background: var(--subtle-hover); color: var(--text-primary); }
.settings-item.active { background: var(--ctrl-fill); color: var(--text-primary); font-weight: 500; }
.settings-item.active::before {
  content: ""; position: absolute; left: -10px; top: 50%;
  width: 3px; height: 16px; transform: translateY(-50%);
  border-radius: 2px; background: var(--accent);
}
.settings-item svg { width: 15px; height: 15px; flex-shrink: 0; opacity: 0.9; }
.settings-empty { padding: 6px 10px; font-size: 12px; }
.settings-body { flex: 1; min-width: 0; }
.settings-body .panel:last-child { margin-bottom: 0; }

@media (max-width: 760px) {
  .settings-layout { flex-direction: column; }
  .settings-nav { width: 100%; position: static; }
  .settings-item.active::before { display: none; }
}
</style>
