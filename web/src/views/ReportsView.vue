<script setup>
// 统计报表：按天折线图 + 按小时柱状图 + 每日明细表。
// 图表用原生 SVG（体积敏感，不引 ECharts）。
import { computed, onMounted, ref, watch } from 'vue'
import { api, TYPE_TEXT, mediaUrl } from '../api'
import AsyncState from '../components/AsyncState.vue'
import ReportSchedule from './ReportSchedule.vue'

const scheduleOpened = ref(false)
function showSchedule(event) {
  if (event.currentTarget.open) scheduleOpened.value = true
}

const days = ref(7)
const camId = ref('')
const cams = ref([])
const daily = ref([])
const hourly = ref([])
const hotspotCells = ref([])
const hotspotRows = computed(() => {
  const grouped = new Map()
  for (const cell of hotspotCells.value) {
    if (!Number.isInteger(cell?.hour) || cell.hour < 0 || cell.hour >= 24 || !Number.isFinite(cell.count)) continue
    const key = `${cell.camera_id}:${cell.zone_id}`
    const row = grouped.get(key) ?? { ...cell, values: Array(24).fill(0) }
    row.values[cell.hour] = cell.count
    grouped.set(key, row)
  }
  return [...grouped.values()]
})
const hotspotLink = (row, hour) => '#/events?' + new URLSearchParams({ category: 'alert', camera_id: row.camera_id, zone_id: row.zone_id, date: hourDate.value, hour })
// 2026-10-30 审阅修复：toISOString() 是 UTC 日期，东八区早 8 点前"今日"实为昨天——改本地日期
function localToday() {
  const d = new Date()
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`
}
const hourDate = ref(localToday())
// 任务21：周视图 / 汇总卡片 / 自定义日期范围
const viewMode = ref('day')            // 'day' | 'week'
const weekCount = ref(4)               // 周视图周数（4/12）
const weekly = ref([])
const summary = ref(null)
const quality = ref(null)  // 任务102：处置质量统计
const rangeStart = ref('')
const rangeEnd = ref('')
const customDaily = computed(() => viewMode.value === 'day' && Boolean(rangeStart.value && rangeEnd.value))
const dailyScope = computed(() => ({
  ...(customDaily.value ? { start_ts: rangeStart.value, end_ts: rangeEnd.value } : { days: days.value }),
  ...(camId.value ? { camera_id: camId.value } : {}),
}))
function csvLink(name) {
  return mediaUrl('/api/export/' + name + '.csv?' + new URLSearchParams(dailyScope.value))
}

// 任务66：三态
const loading = ref(true)
const stale = ref(false)  // 有旧图表时的刷新失败（只提示，不进错误分支）
const error = ref('')
let loadSeq = 0           // 2026-10-30 审阅：请求序号（watch 六个值连续触发时防旧响应覆盖）

function normalizeHourly(raw) {
  if (Array.isArray(raw)) return raw
  if (raw && typeof raw === 'object') {
    return Array.from({ length: 24 }, (_, hour) => {
      const k = String(hour).padStart(2, '0')
      const row = raw[k] || raw[String(hour)] || {}
      return { hour, total: Number(row.total) || 0, l1: Number(row.l1) || 0, l2: Number(row.l2) || 0, l3: Number(row.l3) || 0, ...row }
    })
  }
  return []
}

async function load() {
  const seq = ++loadSeq
  const base = camId.value ? { camera_id: camId.value } : {}
  try {
    const trendPromise = viewMode.value === 'week'
      ? api.statsWeekly({ weeks: weekCount.value, ...base })
      : api.statsDaily(dailyScope.value)
    const [s, hr, tr, hs, q] = await Promise.all([
      api.statsSummary({ days: 30, ...base }),
      api.statsHourly({ date: hourDate.value, ...base }),
      trendPromise,
      api.statsHotspots({ date: hourDate.value, ...base }).catch(() => null),
      api.statsQuality({ days: days.value, ...base }).catch(() => null),
    ])
    if (seq !== loadSeq) return
    summary.value = s || { total: 0, by_level: {}, top_days: [] }
    hourly.value = normalizeHourly(hr?.hours ?? hr)
    hotspotCells.value = hs?.date === hourDate.value && Array.isArray(hs.cells) ? hs.cells : []
    if (viewMode.value === 'week') {
      weekly.value = Array.isArray(tr?.weeks) ? tr.weeks : (Array.isArray(tr) ? tr : [])
    } else {
      daily.value = Array.isArray(tr?.days) ? tr.days : (Array.isArray(tr) ? tr : [])
    }
    if (q) quality.value = q
    error.value = ''
    stale.value = false
  } catch (e) {
    if (seq !== loadSeq) return
    if (summary.value) stale.value = true
    else error.value = String(e.message || e)
  } finally {
    if (seq === loadSeq) loading.value = false
  }
}
function setView(m) {
  viewMode.value = m
  if (m === 'week') weekCount.value = 4
  load()
}
// 任务87：审计
const auditItems = ref([])
const auditTotal = ref(0)
const auditOffset = ref(0)
const auditActor = ref('')
const auditLoading = ref(false)
const auditError = ref('')

async function loadAudit() {
  auditLoading.value = true
  try {
    const params = { limit: 50, offset: auditOffset.value }
    if (auditActor.value) params.actor = auditActor.value
    const r = await api.audit(params)
    auditItems.value = Array.isArray(r?.items) ? r.items : []
    auditTotal.value = Number(r?.total) || 0
    auditError.value = ''
  } catch (e) { auditError.value = String(e.message || e) }
  auditLoading.value = false
}

onMounted(() => {
  // 2026-10-30 审阅修复：原 await api.cameras() 失败会跳过 load()，页面永久卡加载中
  load()
  api.cameras().then(list => { cams.value = Array.isArray(list) ? list : [] }).catch(() => { /* 摄像头筛选留空 */ })
})
watch([days, camId, hourDate, weekCount, rangeStart, rangeEnd], load)

// 表格里的行为类型列（只显示数据里出现过的类型）
const typeKeys = computed(() => {
  const s = new Set()
  daily.value.forEach(r => Object.keys(r).forEach(k => { if (TYPE_TEXT[k]) s.add(k) }))
  return [...s]
})

// ---- 折线图几何（viewBox 720x220；日/周视图共用）----
const W = 720, H = 220, PAD = 34
const trendRows = computed(() => viewMode.value === 'week' ? weekly.value : daily.value)
const trendKey = computed(() => viewMode.value === 'week' ? 'week_start' : 'date')
const maxTotal = computed(() => Math.max(1, ...(Array.isArray(trendRows.value) ? trendRows.value : []).map(r => Number(r?.total) || 0)))
function linePoints(key) {
  const n = trendRows.value.length
  if (n < 2) return ''
  return trendRows.value.map((r, i) => {
    const x = PAD + i * (W - 2 * PAD) / (n - 1)
    const y = H - PAD - (r[key] || 0) / maxTotal.value * (H - 2 * PAD)
    return `${x.toFixed(1)},${y.toFixed(1)}`
  }).join(' ')
}
function xTick(i) { return PAD + i * (W - 2 * PAD) / Math.max(1, trendRows.value.length - 1) }

function printReport() {
  window.print()
}

// ---- 柱状图几何 ----
const maxHour = computed(() => Math.max(1, ...(Array.isArray(hourly.value) ? hourly.value : []).map(h => Number(h?.total) || 0)))
function barGeom(h) {
  const bw = (W - 2 * PAD) / 24
  const bh = (Number(h?.total) || 0) / maxHour.value * (H - 2 * PAD)
  return { x: PAD + (Number(h?.hour) || 0) * bw + bw * 0.15, y: H - PAD - bh, w: bw * 0.7, h: bh }
}
</script>

<template>
  <div class="reports-page">
    <h2 class="report-print-title">LabSentinel 统计报表 <small v-if="customDaily">（{{ rangeStart }} 至 {{ rangeEnd }}）</small></h2>
    <div class="cards" v-if="summary">
      <div class="card"><div class="muted">近{{ summary.days }}天事件</div><div class="num">{{ summary.total }}</div></div>
      <div class="card"><div class="muted">L1 提示</div><div class="num">{{ summary.by_level?.[1] || 0 }}</div></div>
      <div class="card"><div class="muted">L2 警告</div><div class="num">{{ summary.by_level?.[2] || 0 }}</div></div>
      <div class="card"><div class="muted">L3 严重</div><div class="num">{{ summary.by_level?.[3] || 0 }}</div></div>
      <div class="card"><div class="muted">最高事件日</div><div class="num" style="font-size:16px">{{ summary.top_days?.[0]?.date || '-' }}（{{ summary.top_days?.[0]?.total || 0 }}）</div></div>
    </div>

    <!-- 任务102：处置质量（误报率=已处置中误报占比，分母不含未处置） -->
    <div class="cards" v-if="quality && quality.total > 0">
      <div class="card"><div class="muted">未处置</div><div class="num">{{ quality.unhandled }}</div></div>
      <div class="card"><div class="muted">L3 严重（窗口内）</div><div class="num">{{ quality.l3_total }}</div></div>
      <div class="card"><div class="muted">误报率（已处置口径）</div>
        <div class="num">{{ (quality.false_positive_rate * 100).toFixed(1) }}%</div></div>
      <div class="card"><div class="muted">已处置 / 总数</div>
        <div class="num" style="font-size:16px">{{ quality.handled ?? quality.total - quality.unhandled }} / {{ quality.total }}</div></div>
    </div>
    <div class="panel" v-if="quality && quality.total > 0">
      <b>按摄像头处置质量（近 {{ quality.days }} 天，最多 10 路）</b>
      <table style="margin-top:8px">
        <thead><tr><th>摄像头</th><th>事件</th><th>误报</th><th>误报率</th></tr></thead>
        <tbody>
        <tr v-for="c in (Array.isArray(quality.by_camera) ? quality.by_camera : []).slice(0, 10)" :key="c.camera_id">
          <td>{{ c.name || ('#' + c.camera_id) }}</td>
          <td>{{ c.total }}</td>
          <td>{{ c.false_positive }}</td>
          <td>{{ (c.rate * 100).toFixed(1) }}%</td>
        </tr>
        </tbody>
      </table>
      <!-- 任务132：AI 复核小计（仅供参考，误报率仍以人工处置为准） -->
      <p v-if="quality.by_ai_verdict" class="muted" style="margin:8px 0 0">
        AI 复核小计：疑似真实 {{ quality.by_ai_verdict.likely_true ?? 0 }} ·
        疑似误报 {{ quality.by_ai_verdict.likely_false ?? 0 }} ·
        不确定 {{ quality.by_ai_verdict.uncertain ?? 0 }}
      </p>
    </div>
    <div class="panel" v-else-if="quality && quality.total === 0">暂无数据（统计窗口内无事件）</div>

    <div class="panel report-controls">
      <div class="row">
        <b>统计报表</b>
        <button :class="viewMode === 'day' ? '' : 'ghost'" @click="setView('day')">日</button>
        <button :class="viewMode === 'week' ? '' : 'ghost'" @click="setView('week')">周</button>
        <select v-if="viewMode === 'day'" v-model.number="days">
          <option :value="7">最近 7 天</option>
          <option :value="30">最近 30 天</option>
        </select>
        <select v-else v-model.number="weekCount">
          <option :value="4">最近 4 周</option>
          <option :value="12">最近 12 周</option>
        </select>
        <template v-if="viewMode === 'day'">
          <input type="date" v-model="rangeStart" :max="rangeEnd || undefined" title="自定义开始日期（填起止生效）" />
          <input type="date" v-model="rangeEnd" :min="rangeStart || undefined" title="自定义结束日期" />
        </template>
        <select v-model="camId">
          <option value="">全部摄像头</option>
          <option v-for="c in cams" :key="c.id" :value="c.id">{{ c.name }}</option>
        </select>
        <input type="date" v-model="hourDate" />
        <button class="ghost" @click="load">刷新</button>
        <a :href="csvLink('events')" download>
          <button class="ghost">导出事件 CSV</button>
        </a>
        <a :href="csvLink('stats')" download>
          <button class="ghost">导出每日统计 CSV</button>
        </a>
        <button class="ghost" @click="printReport">打印 / 存为 PDF</button>
      </div>
    </div>

    <AsyncState :loading="loading" :error="error" :notice="stale ? '刷新失败，仍显示上一次数据' : ''"
                :empty="summary && (customDaily ? !daily.some(row => row?.total > 0) : summary.total === 0)"
                empty-text="所选区间没有事件数据 —— 试试更换日期范围、选择全部摄像头，或先去摄像头页启动采集"
                @retry="load">
      <div class="panel" v-if="hotspotRows.length">
        <b>{{ hourDate }} 告警热点</b>
        <div style="overflow-x:auto;margin-top:8px">
          <div v-for="row in hotspotRows" :key="`${row.camera_id}:${row.zone_id}`" style="display:grid;grid-template-columns:minmax(9rem,1fr) repeat(24,minmax(1.7rem,auto));gap:2px;align-items:center">
            <span>{{ row.camera }} · {{ row.zone || '整画面' }}</span>
            <template v-for="(count, hour) in row.values" :key="hour">
              <a v-if="count" class="ghost" style="border-bottom:2px solid var(--accent);text-align:center" :href="hotspotLink(row, hour)" :title="`${hour}:00  ${count} 条告警`">{{ count }}</a>
              <span v-else class="muted" style="text-align:center" :title="`${hour}:00  0 条告警`">·</span>
            </template>
          </div>
        </div>
      </div>
      <div class="panel">
      <b>{{ viewMode === 'week' ? '每周事件趋势' : '每日事件趋势' }}</b>
      <svg :viewBox="`0 0 ${W} ${H}`" style="width:100%; margin-top:8px">
        <!-- 网格与 Y 轴刻度 -->
        <line v-for="i in 5" :key="i" :x1="PAD" :x2="W - PAD"
              :y1="H - PAD - (i - 1) * (H - 2 * PAD) / 4" :y2="H - PAD - (i - 1) * (H - 2 * PAD) / 4"
              style="stroke:var(--divider)" stroke-width="1" />
        <text v-for="i in 5" :key="'t' + i" :x="4" :y="H - PAD - (i - 1) * (H - 2 * PAD) / 4 + 4"
              fill="var(--text-secondary)" font-size="10">{{ Math.round((i - 1) * maxTotal / 4) }}</text>
        <polyline :points="linePoints('total')" fill="none" stroke="var(--accent)" stroke-width="2" />
        <polyline :points="linePoints('l3')" fill="none" stroke="var(--l3)" stroke-width="1.5" />
        <polyline :points="linePoints('l2')" fill="none" stroke="var(--l2)" stroke-width="1.5" />
        <polyline :points="linePoints('l1')" fill="none" stroke="var(--l1)" stroke-width="1.5" />
        <!-- X 轴日期（最多标 8 个）-->
        <text v-for="(r, i) in trendRows" :key="'x' + (r?.[trendKey] ?? i)" v-show="i % Math.ceil(trendRows.length / 8) === 0"
              :x="xTick(i)" :y="H - PAD + 14" fill="var(--text-secondary)" font-size="10" text-anchor="middle">{{ String(r?.[trendKey] ?? '').slice(5) }}</text>
      </svg>
      <div class="row muted" style="margin:0">
        <span>— 合计</span><span style="color:var(--l3)">— L3</span>
        <span style="color:var(--l2)">— L2</span><span style="color:var(--l1)">— L1</span>
      </div>
    </div>

    <div class="panel">
      <b>小时分布（{{ hourDate }}）</b>
      <svg :viewBox="`0 0 ${W} ${H}`" style="width:100%; margin-top:8px">
        <line :x1="PAD" :x2="W - PAD" :y1="H - PAD" :y2="H - PAD" style="stroke:var(--divider)" />
        <rect v-for="h in hourly" :key="h.hour" :x="barGeom(h).x" :y="barGeom(h).y"
              :width="barGeom(h).w" :height="barGeom(h).h" fill="var(--accent)" opacity="0.85" />
        <text v-for="h in hourly" v-show="h.hour % 3 === 0" :key="'hx' + h.hour"
              :x="PAD + (h.hour + 0.5) * (W - 2 * PAD) / 24" :y="H - PAD + 14"
              fill="var(--text-secondary)" font-size="10" text-anchor="middle">{{ h.hour }}</text>
      </svg>
    </div>

    <div class="panel">
      <b>每日明细</b>
      <table style="margin-top:8px">
        <thead><tr>
          <th>日期</th><th>合计</th><th>L1</th><th>L2</th><th>L3</th>
          <th v-for="k in typeKeys" :key="k">{{ TYPE_TEXT[k] }}</th>
        </tr></thead>
        <tbody>
        <tr v-for="r in daily" :key="r.date">
          <td>{{ r.date }}</td><td>{{ r.total }}</td><td>{{ r.l1 }}</td><td>{{ r.l2 }}</td><td>{{ r.l3 }}</td>
          <td v-for="k in typeKeys" :key="k">{{ r[k] || 0 }}</td>
        </tr>
        </tbody>
      </table>
    </div>
    </AsyncState>

    <details class="panel report-schedule" @toggle="showSchedule">
      <summary>日报／周报推送</summary>
      <ReportSchedule v-if="scheduleOpened" />
    </details>

    <details class="panel report-audit" style="margin-top:10px">
      <summary style="cursor:pointer"><b>操作审计</b></summary>
      <div class="row" style="margin-top:8px">
        <select v-model="auditActor" aria-label="操作者筛选">
          <option value="">全部操作者</option>
          <option value="admin">admin</option>
          <option value="anonymous">anonymous</option>
        </select>
        <button class="ghost" @click="loadAudit">加载</button>
      </div>
      <AsyncState :loading="auditLoading" :error="auditError" :empty="!auditItems.length"
                  empty-text="暂无操作记录" @retry="loadAudit">
        <table style="margin-top:8px">
          <thead><tr><th>时间</th><th>操作者</th><th>动作</th><th>目标</th><th>状态码</th><th>request_id</th></tr></thead>
          <tbody>
          <tr v-for="a in auditItems" :key="a.id">
            <td class="muted">{{ a.ts }}</td><td>{{ a.actor }}</td><td>{{ a.action }}</td>
            <td class="muted">{{ a.target || '—' }}</td>
            <td><span :class="a.status_code < 400 ? '' : 'st-err'">{{ a.status_code }}</span></td>
            <td class="muted" style="font-size:11px">{{ a.request_id?.slice(0, 8) }}…</td>
          </tr>
          </tbody>
        </table>
        <div class="row pager">
          <button class="ghost" :disabled="auditOffset === 0" @click="auditOffset = Math.max(0, auditOffset - 50); loadAudit()">上一页</button>
          <span class="muted">共 {{ auditTotal }} 条</span>
          <button class="ghost" :disabled="auditOffset + 50 >= auditTotal" @click="auditOffset += 50; loadAudit()">下一页</button>
        </div>
      </AsyncState>
    </details>

  </div>
</template>

<style>
.report-print-title { display: none; }
.report-schedule > summary { cursor: pointer; font-weight: 600; }

@media print {
  body:has(.reports-page) {
    color-scheme: light;
    background: #fff;
    --text-primary: #111;
    --text-secondary: #444;
    --text-tertiary: #555;
    --card-bg: #fff;
    --stroke-default: #bbb;
    --divider: #ddd;
    --accent: #1755a5;
  }
  body:has(.reports-page) :is(.layout, .layout > main) {
    display: block;
    min-height: 0;
    max-width: none;
    overflow: visible;
    padding: 0;
  }
  body:has(.reports-page) :is(.layout > nav, .seg),
  .reports-page :is(.report-controls, .report-audit, .report-schedule) { display: none !important; }

  .report-print-title { display: block; margin: 0 0 12px; }
  .reports-page :is(.panel, .card) {
    animation: none !important;
    opacity: 1;
    transform: none;
    box-shadow: none;
  }
  .reports-page :is(.card, tr, svg) { break-inside: avoid; }
  .reports-page .card { min-width: 80px; }
}
</style>
