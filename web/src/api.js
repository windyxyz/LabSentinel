const BASE = ''

export const accessChanged = () => window.dispatchEvent(new Event('ls-remote-changed'))

// Welcome 引导向导完成标记（localStorage）
export const setupDone = {
  isDone: () => localStorage.getItem('ls-welcome-done') === '1',
  mark: () => localStorage.setItem('ls-welcome-done', '1'),
}

// 本机回环免鉴权，移动端通过 HttpOnly Cookie (ls_remote) 自动携带认证，
// 无需逐图发 /api/media/sign 签名请求风暴。
export function mediaUrl(path) {
  if (!path || typeof path !== 'string') return ''
  return path
}

export async function fetchMedia(path, signal, etag) {
  const headers = {}
  if (etag) headers['If-None-Match'] = etag
  const response = await fetch(path, { headers, credentials: 'same-origin', cache: 'no-store', signal })
  if (!response.ok && !(etag && response.status === 304)) {
    if (response.status === 401 || response.status === 403) accessChanged()
    let message = `下载失败（HTTP ${response.status}）`
    if (response.headers.get('content-type')?.includes('application/json')) {
      const body = await response.json().catch(() => null)
      if (typeof body?.detail === 'string') message = body.detail
    }
    throw Object.assign(new Error(message), { status: response.status })
  }
  return response
}

export async function fetchBinary(path) {
  return (await fetchMedia(path)).blob()
}

export async function downloadBinary(path, filename) {
  const url = URL.createObjectURL(await fetchBinary(path))
  const anchor = document.createElement('a')
  anchor.href = url
  anchor.download = filename
  anchor.click()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

async function reqRaw(method, path, body, signal) {
  const isForm = body instanceof FormData
  const headers = body && !isForm ? { 'Content-Type': 'application/json' } : {}
  const r = await fetch(BASE + path, {
    method,
    headers,
    credentials: 'same-origin',
    body: body ? (isForm ? body : JSON.stringify(body)) : undefined,
    signal,
  })
  if (!r.ok) {
    let msg = `${method} ${path} -> ${r.status}`
    let code
    try {
      const error = await r.json()
      if (typeof error?.detail === 'string') msg = error.detail
      code = error?.code
    } catch {}
    if ((r.status === 401 || r.status === 403) && !path.startsWith('/api/remote/')) {
      accessChanged()
    }
    throw Object.assign(new Error(msg), { status: r.status, code })
  }
  return r
}

async function req(method, path, body, signal) {
  const r = await reqRaw(method, path, body, signal)
  return r.status === 204 ? null : r.json()
}

export const api = {
  // 轻量移动端远程访问（本机回环免密；手机端保留查看、AI 与控制）
  remoteConfig: () => req('GET', '/api/remote/config'),
  setRemoteConfig: (data) => req('PUT', '/api/remote/config', data),
  rotateRemoteToken: () => req('POST', '/api/remote/rotate', {}),
  remoteLogin: (token) => req('POST', '/api/remote/login', { token }),
  remoteLogout: () => req('POST', '/api/remote/logout', {}),

  // MCP 接入（保留全部 AI 能力）
  mcpConfig: () => req('GET', '/api/mcp/config'),
  saveMcpConfig: (data) => req('PUT', '/api/mcp/config', data),
  mcpTokens: () => req('GET', '/api/mcp/tokens'),
  createMcpToken: (data) => req('POST', '/api/mcp/tokens', data),
  revokeMcpToken: (id) => req('DELETE', `/api/mcp/tokens/${encodeURIComponent(id)}`),

  // 系统与监控源
  system: () => req('GET', '/api/system'),
  cameras: () => req('GET', '/api/cameras'),
  cameraStatus: (id) => req('GET', `/api/cameras/${id}/status`),
  usbDevices: (refresh = false) => req('GET', '/api/cameras/usb-devices' + (refresh ? '?refresh=1' : '')),
  addCamera: (d) => req('POST', '/api/cameras', d),
  setCameraGroup: (id, name) => req('PUT', `/api/cameras/${id}/group`, { group_name: name }),
  setAnalysisSource: (id, body) => req('PUT', `/api/cameras/${id}/analysis-source`, body),
  bulkCameras: (ids, action) => req('POST', '/api/cameras/bulk', { ids, action }),
  startCamera: (id) => req('POST', `/api/cameras/${id}/start`),
  stopCamera: (id) => req('POST', `/api/cameras/${id}/stop`),
  delCamera: (id) => req('DELETE', `/api/cameras/${id}`),
  setCameraAnalyzer: (id, analyzer) => req('PUT', `/api/cameras/${id}/analyzer`, { analyzer }),
  cameraWebrtc: (id, signal) => req('GET', `/api/cameras/${id}/webrtc`, undefined, signal),

  // 目标网段精准发现（先询问用户网段，不做无目标广域扫描）
  discoverySubnets: () => req('GET', '/api/discovery/subnets'),
  discoveryScan: (subnet, timeout = 2) => req('POST', '/api/discovery/scan', { subnet, timeout }),
  probeHost: (d) => req('POST', '/api/discovery/probe', d),

  // 文件系统与引导
  fsList: (path) => req('GET', '/api/fs/list?' + new URLSearchParams({ path })),
  setupStatus: () => req('GET', '/api/setup/status'),
  setModelActive: (path) => req('PUT', '/api/models/active', { path }),
  modelsLocal: () => req('GET', '/api/models/local'),

  // 检测与 AI / VLM 配置（保留全部 AI 功能）
  detectConfig: () => req('GET', '/api/detect/config'),
  runtimeCpuConsent: (payload) => req('POST', '/api/detect/runtime/cpu-consent', payload),
  runtimeCpuCap: (cap_percent) => req('PUT', '/api/detect/runtime/cpu-cap', { cap_percent }),
  runtimeRetryGpu: () => req('POST', '/api/detect/runtime/retry-gpu', {}),
  localVlm: (probe = false) => req('GET', '/api/detect/local-vlm' + (probe ? '?probe=true' : '')),
  startLocalVlm: (payload) => req('POST', '/api/detect/local-vlm/start', payload),
  stopLocalVlm: () => req('POST', '/api/detect/local-vlm/stop', {}),
  saveDetectConfig: (d) => req('PUT', '/api/detect/config', d),
  detectTest: () => req('POST', '/api/detect/test', {}),
  detectProfiles: () => req('GET', '/api/detect/profiles'),
  saveDetectProfile: (p) => req('POST', '/api/detect/profiles', p),
  activateDetectProfile: (id) => req('POST', `/api/detect/profiles/${id}/activate`, {}),
  deleteDetectProfile: (id) => req('DELETE', `/api/detect/profiles/${id}`),
  detectModels: (p) => req('POST', '/api/detect/models', p),

  // 实验服 PPE 模型管理
  ppeStatus: () => req('GET', '/api/models/ppe/status'),
  ppeConfig: (patch) => req('PUT', '/api/models/ppe/config', patch),
  ppeUpload: (file) => {
    const fd = new FormData()
    fd.append('file', file)
    return req('POST', '/api/models/ppe/upload', fd)
  },
  ppeReset: () => req('POST', '/api/models/ppe/reset', {}),
  ppeBenchmark: (candidate_path, activate = false, candidate_format = 'auto') =>
    req('POST', '/api/models/ppe/benchmark', { candidate_path, activate, candidate_format }),

  // AI 安全助手与报表
  aiSessions: (offset = 0) => req('GET', '/api/assistant/sessions?' + new URLSearchParams({ offset })),
  aiOpenSession: (body) => req('POST', '/api/assistant/sessions', body),
  aiSession: (id, offset = 0) => req('GET', `/api/assistant/sessions/${id}?` + new URLSearchParams({ offset })),
  aiAsk: (id, body) => req('POST', `/api/assistant/sessions/${id}/messages`, body),
  aiReports: (archived = false, offset = 0) => req('GET', '/api/assistant/reports?' + new URLSearchParams({ archived, offset })),
  aiGenerateReport: (body) => req('POST', '/api/assistant/reports', body),
  aiArchiveReport: (id, archived) => req('PATCH', `/api/assistant/reports/${id}`, { archived }),
  aiExportReport: (id) => downloadBinary(`/api/assistant/reports/${id}/export.md`, `safety-report-${id}.md`),
  aiRoles: () => req('GET', '/api/assistant/roles'),
  aiSaveRoles: (body) => req('PUT', '/api/assistant/roles', body),
  aiTestEmbeddings: () => req('POST', '/api/assistant/roles/embeddings/test', {}),

  // 语义检索（SigLIP2）
  semanticStatus: () => req('GET', '/api/events/explore/settings'),
  semanticConfigure: (enabled) => req('PUT', '/api/events/explore/settings', { enabled }),
  semanticSearch: (params) => req('GET', '/api/events/explore?' + new URLSearchParams(params)),

  // 网页标注池（保留）
  datasetSamples: (params = {}) => req('GET', '/api/dataset/samples?' + new URLSearchParams(params)),
  datasetFromEvent: (eid) => req('POST', `/api/dataset/samples/from-event/${eid}`, {}),
  datasetFromFolder: (iid) => req('POST', `/api/dataset/samples/from-folder/${iid}`, {}),
  datasetCapture: (cid) => req('POST', `/api/dataset/samples/capture/${cid}`, {}),
  datasetUpdate: (id, d) => req('PUT', `/api/dataset/samples/${id}`, d),
  datasetDelete: (id) => req('DELETE', `/api/dataset/samples/${id}`),
  datasetExportUrl: (params = {}) => {
    const query = new URLSearchParams(params).toString()
    return query ? '/api/dataset/export.zip?' + query : '/api/dataset/export.zip'
  },

  // 事件查询（单次请求同时从 X-Total-Count 取总数，取消 /api/events/count 重复请求）
  events: (params = {}) => req('GET', '/api/events?' + new URLSearchParams(params)),
  async eventsPage(params = {}) {
    const r = await reqRaw('GET', '/api/events?' + new URLSearchParams(params))
    const rows = await r.json()
    const totalHdr = r.headers.get('X-Total-Count')
    const list = Array.isArray(rows) ? rows : []
    const total = totalHdr !== null && totalHdr !== '' ? Number(totalHdr) : list.length
    return { rows: list, total: Number.isFinite(total) ? total : list.length }
  },
  eventsTimeline: (params = {}) => req('GET', '/api/events/timeline?' + new URLSearchParams(params)),
  eventNotes: (id, signal) => req('GET', `/api/events/${id}/notes`, undefined, signal),
  addEventNote: (id, text) => req('POST', `/api/events/${id}/notes`, { text }),
  setEventStatus: (id, status) => req('POST', `/api/events/${id}/status`, { status }),
  bulkStatus: (payload) => req('POST', '/api/events/bulk-status', payload),
  rememberEventSpot: (id) => req('POST', `/api/events/${id}/remember-spot`),
  eventOverlay: (id) => req('GET', `/api/events/${id}/overlay`),
  eventExplanation: (id) => req('GET', `/api/events/${id}/explain`),
  suppressions: (filters) => req('GET', '/api/review/suppressions?' + new URLSearchParams(filters)),
  saveSuppressionSample: (id) => req('POST', `/api/review/suppressions/${id}/sample`),
  suppressionSnapshot: async (id) => fetchBinary(`/api/review/suppressions/${id}/snapshot`),

  // 图片文件夹
  folderImagesSummary: (params = {}) => req('GET', '/api/folder-images/summary?' + new URLSearchParams(params)),
  folderImages: (params = {}) => req('GET', '/api/folder-images?' + new URLSearchParams(params)),
  folderScan: (id) => req('POST', `/api/folders/${id}/scan`),

  // 安全区与规则
  zones: (cid) => req('GET', `/api/zones?camera_id=${cid}`),
  addZone: (d) => req('POST', '/api/zones', d),
  updateZone: (id, polygon) => req('PUT', `/api/zones/${id}`, { polygon }),
  updateZoneSpatial: (id, settings) => req('PUT', `/api/zones/${id}`, settings),
  spatialSettings: (cid) => req('GET', `/api/cameras/${cid}/spatial`),
  cameraLabRules: (cid) => req('GET', `/api/cameras/${cid}/lab-rules`),
  saveCameraLabRules: (cid, data) => req('PUT', `/api/cameras/${cid}/lab-rules`, data),
  scenePacks: () => req('GET', '/api/scene-packs'),
  previewScenePack: (choice) => req('POST', '/api/scene-packs/preview', choice),
  applyScenePack: (choice) => req('POST', '/api/scene-packs/apply', choice),
  addCameraMask: (cid, data) => req('POST', `/api/cameras/${cid}/masks`, data),
  deleteCameraMask: (cid, id) => req('DELETE', `/api/cameras/${cid}/masks/${id}`),
  deleteFpSpot: (cid, id) => req('DELETE', `/api/cameras/${cid}/fp-spots/${id}`),
  delZone: (id) => req('DELETE', `/api/zones/${id}`),
  copyConfig: (cid, payload) => req('POST', `/api/cameras/${cid}/copy-config`, payload),
  rules: (cid) => req('GET', `/api/rules?camera_id=${cid}`),
  addRule: (d) => req('POST', '/api/rules', d),
  updateRuleGrace: (id, data) => req('PUT', `/api/rules/${id}`, data),
  delRule: (id) => req('DELETE', `/api/rules/${id}`),
  calendar: () => req('GET', '/api/calendar'),
  setCalendar: (d) => req('POST', '/api/calendar', d),
  delCalendar: (date) => req('DELETE', `/api/calendar/${date}`),
  ruleTemplates: () => req('GET', '/api/rule-templates'),
  createRuleTemplate: (d) => req('POST', '/api/rule-templates', d),
  applyRuleTemplate: (id, d) => req('POST', `/api/rule-templates/${id}/apply`, d),
  delRuleTemplate: (id) => req('DELETE', `/api/rule-templates/${id}`),

  // 告警中心（已移除物理声光报警器）
  alertsStatus: () => req('GET', '/api/alerts/status'),
  alertConfig: () => req('GET', '/api/alerts/config'),
  saveAlertConfig: (data) => req('PUT', '/api/alerts/config', data),
  resetAlertConfig: (channel) => req('POST', '/api/alerts/config/reset' + (channel ? `?channel=${encodeURIComponent(channel)}` : '')),
  pushPolicy: () => req('GET', '/api/alerts/push-policy'),
  savePushPolicy: (d) => req('PUT', '/api/alerts/push-policy', d),
  alertTest: (channel) => req('POST', '/api/alert-test' + (channel ? `?channel=${encodeURIComponent(channel)}` : '')),
  alertDeliveries: (params = {}, signal) => req('GET', '/api/alert-deliveries?' + new URLSearchParams(params), undefined, signal),
  alertDeliveryRetry: (id) => req('POST', `/api/alert-deliveries/${id}/retry`),
  alertSilences: (active = 1) => req('GET', '/api/alert-silences' + (active ? '?active=1' : '')),
  addAlertSilence: (d) => req('POST', '/api/alert-silences', d),
  deleteAlertSilence: (id) => req('DELETE', `/api/alert-silences/${id}`),
  alertTemplate: () => req('GET', '/api/alert-template'),
  saveAlertTemplate: (d) => req('PUT', '/api/alert-template', d),
  alertTemplatePreview: (d) => req('POST', '/api/alert-template/preview', d),
  audit: (params = {}) => req('GET', '/api/audit?' + new URLSearchParams(params)),

  // 统一存储管理与磁盘配额
  storageUsage: () => req('GET', '/api/storage'),
  storagePreview: (selection) => req('POST', '/api/storage/preview', selection),
  storageCleanup: (request) => req('POST', '/api/storage/cleanup', request),
  storageCompact: () => req('POST', '/api/storage/compact', {}),
  storagePolicy: (payload) => req('PUT', '/api/storage/policy', payload),

  // 系统运维、日志、go2rtc、网络、导入导出
  logsTail: (limit = 200) => req('GET', '/api/logs?limit=' + limit),
  diagnosticsBundleUrl: () => '/api/diagnostics/bundle.zip',
  updateCheck: (refresh = false) => req('GET', '/api/update/check' + (refresh ? '?refresh=1' : '')),
  go2rtcStatus: () => req('GET', '/api/go2rtc/status'),
  go2rtcConfig: (enabled) => req('PUT', '/api/go2rtc/config', { enabled }),
  reportSchedule: () => req('GET', '/api/reports/schedule'),
  saveReportSchedule: (d) => req('PUT', '/api/reports/schedule', d),
  reportSendNow: () => req('POST', '/api/reports/send-now', {}),
  networkConfig: () => req('GET', '/api/system/network'),
  saveNetworkConfig: (d) => req('PUT', '/api/system/network', d),
  autostartStatus: () => req('GET', '/api/system/autostart'),
  setAutostart: (enabled) => req('PUT', '/api/system/autostart', { enabled }),
  restartServer: () => req('POST', '/api/system/restart', {}),
  shutdownServer: () => req('POST', '/api/system/shutdown'),
  async configExportDownload() {
    const r = await reqRaw('GET', '/api/config/export')
    const blob = await r.blob()
    const d = new Date()
    const name = `labsentinel-config-${d.getFullYear()}${String(d.getMonth() + 1).padStart(2, '0')}${String(d.getDate()).padStart(2, '0')}.json`
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url; a.download = name; a.click()
    setTimeout(() => URL.revokeObjectURL(url), 1000)
    return JSON.parse(await blob.text())
  },
  configImport: (payload) => req('POST', '/api/config/import', payload),

  // 人脸识别（统一 /api/face/library 唯一实现）
  faceConfig: () => req('GET', '/api/face/config'),
  saveFaceConfig: (patch) => req('PUT', '/api/face/config', patch),
  installFaceLocal: () => req('POST', '/api/face/models/local/install', {}),
  testFaceApi: (id) => req('POST', `/api/face/models/${id}/test`, {}),
  setFaceCamera: (id, permission, alert_on_match) => req('PUT', `/api/face/cameras/${id}`, { permission, alert_on_match }),
  recognizeFace: (form) => req('POST', '/api/face/recognize', form),
  faceLibrary: () => req('GET', '/api/face/library'),
  faceRegister: (formData) => req('POST', '/api/face/library', formData),
  removeFacePerson: (id) => req('DELETE', `/api/face/library/${id}`),
  faceClearAll: () => req('DELETE', '/api/face/library'),
  faceEventMatch: (id, signal) => req('GET', `/api/face/events/${id}`, undefined, signal),

  // 统计
  statsDaily: (params = {}) => req('GET', '/api/stats/daily?' + new URLSearchParams(params)),
  statsCompliance: (params = {}) => req('GET', '/api/stats/compliance?' + new URLSearchParams(params)),
  statsWeekly: (params = {}) => req('GET', '/api/stats/weekly?' + new URLSearchParams(params)),
  statsSummary: (params = {}) => req('GET', '/api/stats/summary?' + new URLSearchParams(params)),
  statsQuality: (params = {}) => req('GET', '/api/stats/quality?' + new URLSearchParams(params)),
  statsHourly: (params = {}) => req('GET', '/api/stats/hourly?' + new URLSearchParams(params)),
  statsHotspots: (params = {}) => req('GET', '/api/stats/hotspots?' + new URLSearchParams(params)),
}

export const TYPE_TEXT = {
  motion_recording: '运动触发录像',
  alert_resolved: '违规已恢复',
  ppe_policy: '区域穿戴不合规',
  hood_lean: '通风橱探身',
  sash_limit: '通风橱拉门过高',
  person_fall: '疑似跌倒',
  thermal_overheat: '温度传感器超限',
  incubator_door_open: '培养箱门持续开启',
  spill_or_leak: '泼洒或泄漏',
  glove_contamination: '手套疑似交叉接触',
  photo_check: '图片检查',
  video_check: '视频检查',
  face_match: '识别到已录入人员',
  enter_no_ppe: '进入安全区未穿实验服',
  enter: '进入安全区',
  exit: '离开安全区',
  occupancy_over: '在场人数超限',
  stranger: '陌生人进入',
  solo_after_hours: '单人留守超时',
  no_gloves: '未戴手套',
  no_goggles: '未戴护目镜',
  no_mask: '未戴口罩',
  camera_offline: '摄像头断流',
  camera_recovered: '摄像头恢复',
  camera_tamper: '摄像头画面异常',
}

export const CHANNEL_NAMES = {
  wecom: '企业微信', dingtalk: '钉钉', feishu: '飞书', serverchan: 'Server酱·微信',
  pushplus: 'PushPlus·微信', qmsg: 'Qmsg·QQ', bark: 'Bark（iOS）', email: '邮件', webhook: 'Webhook',
}

export const STATUS_TEXT = {
  recorded: '已记录',
  new: '未处置',
  acked: '已确认',
  false_positive: '误报',
  ignored: '忽略',
}

export function connectEvents(onEvent, onState, onUpdate, { since = null, onHistoryReset, onCursor } = {}) {
  let ws, timer, closed = false
  let cursor = Number.isSafeInteger(since) && since >= 0 ? since : null
  function open() {
    if (closed) return
    const url = new URL('/ws/events', location.href)
    url.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
    url.searchParams.set('since', cursor ?? 'latest')
    ws = new WebSocket(url.toString())
    ws.onopen = () => onState && onState('ok')
    ws.onmessage = (m) => {
      if (closed) return
      try {
        const event = JSON.parse(m.data)
        if (Number.isSafeInteger(event?.stream_cursor)) {
          cursor = event.stream_cursor
          if (event.stream_history_reset === true) onHistoryReset?.()
          else onCursor?.()
        } else if ((event?.op === 'episode_update' || event?.op === 'recording_update') && Number.isSafeInteger(event.id)) {
          onUpdate?.(event)
        } else if (Number.isSafeInteger(event?.id) && (cursor === null || event.id > cursor)) {
          cursor = event.id
          onEvent(event)
        }
      } catch { /* Malformed event payload. */ }
    }
    ws.onclose = () => {
      if (closed) return
      onState && onState('重连中')
      timer = setTimeout(open, 3000)
    }
    ws.onerror = () => ws.close()
  }
  open()
  return () => {
    closed = true
    clearTimeout(timer)
    if (ws) ws.close()
  }
}
