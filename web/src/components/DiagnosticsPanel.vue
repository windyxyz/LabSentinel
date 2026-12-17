<script setup>
import { computed, onMounted, ref } from 'vue'
import { api, downloadBinary } from '../api'

const loading = ref(true)
const refreshBusy = ref(false)
const updateBusy = ref(false)
const exportBusy = ref(false)
const diagError = ref('')
const updateError = ref('')
const exportMessage = ref('')

const detectCfg = ref(null)
const systemInfo = ref(null)
const updateInfo = ref(null)

const runtime = computed(() => detectCfg.value?.runtime || systemInfo.value?.runtime || {})
const adapters = computed(() =>
  Array.isArray(runtime.value?.adapters) ? runtime.value.adapters : []
)
const cameraDevices = computed(() =>
  Array.isArray(runtime.value?.camera_devices) ? runtime.value.camera_devices : []
)
const computeInfo = computed(() => runtime.value?.compute || {})
const pausedTasks = computed(() =>
  Array.isArray(computeInfo.value?.paused_tasks) ? computeInfo.value.paused_tasks : []
)
const cpuFallback = computed(() => computeInfo.value?.cpu_fallback || {})
const hwValidation = computed(() => runtime.value?.hardware_validation || null)
const validatedEngines = computed(() =>
  Array.isArray(hwValidation.value?.validated_engines) ? hwValidation.value.validated_engines : []
)
const slowInference = computed(() => runtime.value?.slow_inference || systemInfo.value?.slow_inference || null)
const slowCameras = computed(() =>
  Array.isArray(slowInference.value?.affected_cameras) ? slowInference.value.affected_cameras : []
)
const updateAttempts = computed(() =>
  Array.isArray(updateInfo.value?.attempts) ? updateInfo.value.attempts : []
)

const SIG_STATUS_LABEL = {
  verified: '签名已校验（minisig Ed25519）',
  unverified_no_pubkey: '未配置校验公钥（跳过验签）',
  invalid: '签名校验失败（已拦截）',
  missing: '缺少签名文件（.minisig）',
}

function adapterTag(adapter) {
  if (!adapter) return ''
  if (adapter.eligible === false) return adapter.ineligible_reason || '不可用'
  return adapter.verification === 'verified' ? '已实机验证' : '未实机验证'
}

function formatRoleDevice(detail, fallback) {
  if (detail && typeof detail === 'object') {
    const dev = typeof detail.device === 'string' ? detail.device.trim() : ''
    const iface = typeof detail.interface === 'string' ? detail.interface.trim() : ''
    const fmt = typeof detail.format === 'string' ? detail.format.trim() : ''
    const proto = [iface, fmt].filter(Boolean).join('/')
    if (dev && proto && !dev.toLowerCase().includes(proto.toLowerCase())) {
      return `${dev}（${proto}）`
    }
    if (dev || proto) return dev || proto
    if (typeof detail.label === 'string' && detail.label.trim()) return detail.label.trim()
  }
  return fallback || '未加载'
}

async function loadCore() {
  refreshBusy.value = true
  diagError.value = ''
  try {
    const [cfgRes, sysRes] = await Promise.allSettled([api.detectConfig(), api.system()])
    if (cfgRes.status === 'fulfilled') detectCfg.value = cfgRes.value
    if (sysRes.status === 'fulfilled') systemInfo.value = sysRes.value
    if (cfgRes.status === 'rejected' && sysRes.status === 'rejected') {
      diagError.value = String(cfgRes.reason?.message || cfgRes.reason || '诊断状态读取失败')
    }
  } finally {
    loading.value = false
    refreshBusy.value = false
  }
}

async function loadUpdate(refresh = false) {
  updateBusy.value = true
  updateError.value = ''
  try {
    updateInfo.value = await api.updateCheck(refresh)
  } catch (err) {
    updateError.value = String(err?.message || err)
  } finally {
    updateBusy.value = false
  }
}

async function refreshAll() {
  await Promise.all([loadCore(), loadUpdate(false)])
}

async function exportDiagnostics() {
  if (exportBusy.value) return
  exportBusy.value = true
  exportMessage.value = ''
  try {
    await downloadBinary(api.diagnosticsBundleUrl(), 'labsentinel-diagnostics.zip')
    exportMessage.value = '诊断包已开始下载。'
  } catch (err) {
    exportMessage.value = String(err?.message || err)
  } finally {
    exportBusy.value = false
  }
}

onMounted(refreshAll)
</script>

<template>
  <section class="diag-panel" aria-labelledby="diag-panel-title">
    <div class="row diag-head">
      <h4 id="diag-panel-title">环境诊断与排障导出</h4>
      <div class="row" style="margin:0">
        <button type="button" class="ghost" :disabled="refreshBusy" @click="loadCore">
          {{ refreshBusy ? '刷新中…' : '刷新诊断' }}
        </button>
        <button type="button" class="ghost" :disabled="updateBusy" @click="loadUpdate(true)">
          {{ updateBusy ? '检查中…' : '重新检查更新' }}
        </button>
        <button type="button" :disabled="exportBusy" @click="exportDiagnostics">
          {{ exportBusy ? '打包中…' : '导出诊断包（脱敏 ZIP）' }}
        </button>
      </div>
    </div>
    <p class="muted" style="font-size:12px; margin:0 0 10px">
      诊断包自动脱敏，含版本、物理 GPU 列表、按角色推理设备、暂停/CPU 限额快照、慢推理健康态、最近失败告警与崩溃摘要（不含密钥或密码）。
    </p>
    <p v-if="exportMessage" role="status" class="muted" style="margin:0 0 8px">{{ exportMessage }}</p>
    <p v-if="diagError" role="alert" class="st-err" style="margin:0 0 8px">{{ diagError }}</p>

    <p v-if="loading" class="muted">正在读取环境诊断信息…</p>
    <div v-else class="diag-grid">
      <!-- 1. 物理 GPU 与硬件验证 -->
      <div class="diag-card">
        <h5>物理 GPU 枚举</h5>
        <ul v-if="adapters.length" class="diag-list">
          <li v-for="(ad, idx) in adapters" :key="ad.gpu_id || ad.dxgi_index || idx">
            <b>{{ ad.name || '未知显卡' }}</b>
            <span :class="ad.eligible === false ? 'st-err' : ad.verification === 'verified' ? 'st-ok' : 'muted'">
              （{{ adapterTag(ad) }}）
            </span>
            <span v-if="ad.budget_bytes" class="muted"> · 显存预算 {{ (ad.budget_bytes / (1024 ** 3)).toFixed(1) }} GB</span>
          </li>
        </ul>
        <p v-else class="muted">未枚举到可用物理 GPU。</p>

        <div v-if="hwValidation" class="hw-validation">
          <div class="row" style="margin:4px 0; gap:6px">
            <span>硬件验证指纹：</span>
            <code v-if="hwValidation.verified_signature">{{ String(hwValidation.verified_signature).slice(0, 12) }}</code>
            <span v-else class="muted">未记录</span>
            <span :class="hwValidation.signature_matches ? 'st-ok' : 'st-caution'">
              {{ hwValidation.signature_matches ? '已匹配当前环境' : '待重验' }}
            </span>
          </div>
          <p class="muted" style="font-size:12px; margin:2px 0">
            已验证引擎：{{ validatedEngines.length ? validatedEngines.join('、') : '暂无' }}
          </p>
          <p v-if="hwValidation.last_failed_engine" class="st-err" style="font-size:12px; margin:2px 0">
            最近失败引擎：{{ hwValidation.last_failed_engine }}
            <template v-if="hwValidation.last_validation_error"> · {{ hwValidation.last_validation_error }}</template>
          </p>
        </div>
      </div>

      <!-- 2. 按角色真实推理设备 -->
      <div class="diag-card">
        <h5>按角色真实推理设备</h5>
        <ul v-if="cameraDevices.length" class="diag-list">
          <li v-for="dev in cameraDevices" :key="dev.camera_id">
            #{{ dev.camera_id }} ·
            人员 {{ formatRoleDevice(dev.person_detail, dev.person) }} ·
            PPE {{ formatRoleDevice(dev.ppe_detail, dev.ppe) }}
            <template v-if="dev.tracker"> · 跟踪 {{ dev.tracker === 'bytetrack' ? 'ByteTrack' : dev.tracker }}</template>
          </li>
        </ul>
        <p v-else class="muted">暂无运行中的分析源。</p>
      </div>

      <!-- 3. 暂停与受限 CPU 状态 -->
      <div class="diag-card">
        <h5>算力准入与 CPU 限额</h5>
        <p v-if="pausedTasks.length" class="st-err" style="margin:2px 0">
          GPU 不可用暂停：{{ pausedTasks.length }} 项
          <a href="#/settings/detect" class="diag-link">去处理</a>
        </p>
        <ul v-if="pausedTasks.length" class="diag-list">
          <li v-for="task in pausedTasks" :key="task.task_id">
            <b>{{ task.label || task.task_id }}</b> · {{ task.reason }}
          </li>
        </ul>
        <p v-else-if="cpuFallback.active" class="st-caution" style="margin:2px 0">
          受限 CPU 临时运行中：上限 {{ cpuFallback.cap_percent }}%（{{ cpuFallback.cap_enforced ? '系统限额生效' : '限额未激活' }}）
          <template v-if="cpuFallback.measured_cpu_percent != null">
            · 实时 {{ Number(cpuFallback.measured_cpu_percent).toFixed(1) }}%
          </template>
        </p>
        <p v-else class="st-ok" style="margin:2px 0">GPU 优先模式正常（无暂停任务，未启用 CPU 兜底）。</p>
      </div>

      <!-- 4. 慢推理健康状态 -->
      <div class="diag-card" :class="{ 'diag-caution': slowInference?.active }">
        <h5>推理延迟健康态</h5>
        <template v-if="slowInference?.active">
          <p class="st-caution" role="status" style="margin:2px 0; font-weight:600">
            {{ slowInference.message || '检测到持续慢推理' }}
          </p>
          <p class="muted" style="font-size:12px; margin:2px 0">
            阈值 {{ slowInference.threshold_ms ?? '—' }} ms · 连续 {{ slowInference.consecutive_frames ?? '—' }} 帧（仅健康告警，不会自动切换 CPU）。
          </p>
          <ul v-if="slowCameras.length" class="diag-list">
            <li v-for="cam in slowCameras" :key="cam.camera_id">
              机位 #{{ cam.camera_id }} · P95 {{ Number.isFinite(cam.p95_ms) ? cam.p95_ms.toFixed(1) : '—' }} ms
              <template v-if="cam.consecutive_slow != null"> · 连续 {{ cam.consecutive_slow }} 帧</template>
              <template v-if="cam.detail"> · {{ cam.detail }}</template>
            </li>
          </ul>
        </template>
        <p v-else class="st-ok" style="margin:2px 0">正常（未触发持续慢推理健康告警）。</p>
      </div>
    </div>

    <!-- 5. 更新检查与镜像/验签状态 -->
    <div class="diag-card" style="margin-top:10px">
      <h5>更新检查与镜像验签状态</h5>
      <p v-if="updateError" role="alert" class="st-err" style="margin:4px 0">{{ updateError }}</p>
      <template v-else-if="updateInfo">
        <div class="row" style="margin:4px 0; gap:10px">
          <span>当前版本：<b>{{ updateInfo.current_version || systemInfo?.version || '—' }}</b></span>
          <span v-if="updateInfo.latest_version">最新版本：<b>{{ updateInfo.latest_version }}</b></span>
          <span v-if="updateInfo.update_available" class="st-caution">发现新版本</span>
          <span v-if="updateInfo.used_mirror" class="muted">· 已自动切换镜像源</span>
          <span v-if="updateInfo.rate_limited" class="st-caution">· 源站触发 403 限流</span>
        </div>
        <p v-if="updateInfo.source_url" class="muted" style="font-size:12px; margin:2px 0">
          命中清单源：<code>{{ updateInfo.source_url }}</code>
        </p>
        <p v-if="updateInfo.signature_status" style="font-size:12px; margin:2px 0"
           :class="updateInfo.signature_status === 'verified' ? 'st-ok' : updateInfo.signature_status === 'invalid' ? 'st-err' : 'muted'">
          验签状态：{{ SIG_STATUS_LABEL[updateInfo.signature_status] || updateInfo.signature_status }}
        </p>
        <p v-if="updateInfo.hint" class="muted" style="font-size:12.5px; margin:4px 0">{{ updateInfo.hint }}</p>
        <details v-if="updateAttempts.length" style="margin-top:6px">
          <summary class="muted" style="cursor:pointer; font-size:12px">清单源尝试记录（{{ updateAttempts.length }}）</summary>
          <ul class="diag-list" style="margin-top:4px">
            <li v-for="(att, idx) in updateAttempts" :key="att.url || idx">
              <code>{{ att.url }}</code> ·
              <span :class="att.ok ? 'st-ok' : 'st-err'">{{ att.ok ? '成功' : '失败' }}</span>
              <span v-if="att.status">（HTTP {{ att.status }}）</span>
              <span v-if="att.error" class="muted"> · {{ att.error }}</span>
            </li>
          </ul>
        </details>
      </template>
      <p v-else class="muted" style="margin:4px 0">暂未获取到更新检查状态，可点击上方「重新检查更新」。</p>
    </div>
  </section>
</template>

<style scoped>
.diag-panel {
  border: 1px solid var(--stroke-default);
  border-radius: var(--overlay-radius);
  padding: 12px 14px;
  margin-bottom: 12px;
  background: var(--card-bg-secondary);
}
.diag-head { justify-content: space-between; align-items: center; margin-bottom: 6px; }
.diag-head h4 { margin: 0; font-size: 14.5px; }
.diag-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
  gap: 10px;
}
.diag-card {
  border: 1px solid var(--stroke-default);
  border-radius: var(--control-radius);
  padding: 10px 12px;
  background: var(--card-bg);
  font-size: 13px;
}
.diag-card h5 { margin: 0 0 6px; font-size: 13px; color: var(--text-primary); }
.diag-caution {
  border-color: var(--sys-caution);
  background: var(--sys-caution-bg);
}
.diag-list { margin: 4px 0 0; padding-left: 18px; }
.diag-list li { margin: 2px 0; overflow-wrap: anywhere; }
.hw-validation { margin-top: 8px; padding-top: 6px; border-top: 1px solid var(--divider); }
.st-caution { color: var(--sys-caution); }
.diag-link { margin-left: 6px; color: var(--accent-strong); font-weight: 500; }
code { font-family: var(--font-mono); font-size: 12px; overflow-wrap: anywhere; }
</style>
