// LS-010 / LS-011 / LS-012 前端契约与 UI 回归测试。
import { afterEach, describe, expect, it, vi } from 'vitest'
import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import { api, CHANNEL_NAMES } from '../src/api'
import AlertSettings from '../src/views/AlertSettings.vue'
import AlertOperations from '../src/views/AlertOperations.vue'
import DetectPanel from '../src/views/DetectPanel.vue'
import Cameras from '../src/views/Cameras.vue'
import DiagnosticsPanel from '../src/components/DiagnosticsPanel.vue'

enableAutoUnmount(afterEach)

function mockFetch(responses) {
  const fn = vi.fn().mockImplementation((url, opts = {}) => {
    const [path] = url.split('?')
    const fullKey = `${opts.method || 'GET'} ${url}`
    const pathKey = `${opts.method || 'GET'} ${path}`
    const spec = responses[fullKey] !== undefined ? responses[fullKey] : responses[pathKey]
    if (spec === undefined) {
      return Promise.resolve({ ok: false, status: 404, headers: new Headers(), json: async () => ({ detail: 'not found' }) })
    }
    return Promise.resolve({
      ok: true,
      status: 200,
      headers: new Headers(),
      json: async () => (typeof spec === 'function' ? spec(url, opts) : spec),
    })
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe('LS-010：告警渠道增强（Bark / 钉钉飞书加签 / Webhook 模板 / 代理 / Email 截图）', () => {
  it('CHANNEL_NAMES 包含 bark，推送策略提示覆盖邮件截图', async () => {
    expect(CHANNEL_NAMES.bark).toContain('Bark')
    vi.spyOn(api, 'alertConfig').mockResolvedValue({
      channels: {
        dingtalk: { configured: true, source: 'db', has_webhook: true, webhook: 'https://oapi.dingtalk.com/...', has_secret: true, has_proxy_url: true, proxy_url: 'http://127.0.0.1:7890' },
      },
    })
    vi.spyOn(api, 'pushPolicy').mockResolvedValue({ send_image: true, cooldown_s: 60 })
    const view = mount(AlertSettings)
    await flushPromises()
    expect(view.text()).toContain('企业微信、邮件、Webhook')

    // 切到钉钉：校验加签密钥脱敏占位与代理地址脱敏回显
    await view.get('.channel-select select').setValue('dingtalk')
    const secretInput = view.get('input[type="password"]')
    expect(secretInput.attributes('placeholder')).toBe('已配置（留空保持原值）')
    expect(view.text()).toContain('http://127.0.0.1:7890')
  })

  it('支持配置并保存 Bark、Webhook body_template、代理地址，且测试失败展示诊断直达链接', async () => {
    vi.spyOn(api, 'alertConfig').mockResolvedValue({ channels: {} })
    vi.spyOn(api, 'pushPolicy').mockResolvedValue({ send_image: true, cooldown_s: 60 })
    const save = vi.spyOn(api, 'saveAlertConfig').mockImplementation(async payload => ({
      channels: {
        bark: { configured: true, source: 'db', server_url: payload.bark?.server_url || '', has_device_key: true, group: payload.bark?.group || '' },
        webhook: { configured: true, source: 'db', has_url: true, body_template: payload.webhook?.body_template || '' },
      },
    }))
    vi.spyOn(api, 'alertTest').mockResolvedValue({ results: [{ channel: 'bark', ok: false, error: '连接超时' }] })

    const view = mount(AlertSettings)
    await flushPromises()
    const select = view.get('.channel-select select')

    // Bark 配置保存
    await select.setValue('bark')
    await view.get('input[placeholder*="api.day.app"]').setValue('https://bark.example.com')
    await view.get('input[type="password"]').setValue('my-device-key')
    await view.get('input[placeholder="LabSentinel"]').setValue('ChemLab')
    await view.get('input[placeholder*="alarm"]').setValue('bell')
    await view.get('input[placeholder*="7890"]').setValue('http://127.0.0.1:7890')
    await view.get('.channel-editor').trigger('submit')
    await flushPromises()
    expect(save).toHaveBeenCalledWith({
      bark: {
        server_url: 'https://bark.example.com',
        device_key: 'my-device-key',
        group: 'ChemLab',
        sound: 'bell',
        proxy_url: 'http://127.0.0.1:7890',
      },
    })

    // 测试失败时展示直达环境诊断链接
    await view.findAll('button').find(b => b.text() === '发送测试').trigger('click')
    await flushPromises()
    expect(view.get('.channel-editor a[href="#/settings/service"]').text()).toContain('环境诊断')

    // Webhook body_template 渲染与保存
    await select.setValue('webhook')
    expect(view.text()).toContain('{image_base64}')
    await view.get('input[placeholder*="your-server"]').setValue('https://hook.example.com/alert')
    await view.get('textarea').setValue('{"msg":"{title} - {content}"}')
    await view.get('.channel-editor').trigger('submit')
    await flushPromises()
    expect(save).toHaveBeenLastCalledWith({
      webhook: {
        url: 'https://hook.example.com/alert',
        body_template: '{"msg":"{title} - {content}"}',
        allow_http: false,
      },
    })
  })
})

describe('LS-011 & LS-012：环境诊断预检卡、更新镜像/验签、硬件指纹与慢推理健康告警', () => {
  it('api.updateCheck URL 与 refresh=1 参数契约', async () => {
    const fn = mockFetch({
      'GET /api/update/check': { current_version: '0.9.6', update_available: false },
      'GET /api/update/check?refresh=1': { current_version: '0.9.6', update_available: true, used_mirror: true },
    })
    await api.updateCheck()
    await api.updateCheck(true)
    expect(fn.mock.calls.map(([u]) => u)).toEqual(['/api/update/check', '/api/update/check?refresh=1'])
  })

  it('DiagnosticsPanel 完整渲染 GPU、角色设备、暂停态、慢推理、硬件指纹与镜像/验签状态', async () => {
    const fn = mockFetch({
      'GET /api/detect/config': {
        runtime: {
          adapters: [{ gpu_id: 'uuid:1', name: 'AMD Radeon RX 6600', eligible: true, verification: 'verified', budget_bytes: 8 * 1024 ** 3 }],
          camera_devices: [{ camera_id: 1, person_detail: { device: 'AMD Radeon RX 6600', interface: 'Vulkan', format: 'ncnn' }, ppe_detail: { device: 'AMD Radeon RX 6600', interface: 'DirectML', format: 'onnx' }, tracker: 'bytetrack' }],
          compute: { paused_tasks: [], cpu_fallback: { active: false } },
          hardware_validation: {
            verified_signature: 'abcdef1234567890',
            current_signature: 'abcdef1234567890',
            signature_matches: true,
            validated_engines: ['vulkan_ncnn', 'directml_onnx'],
            last_failed_engine: null,
            last_validation_error: null,
          },
          slow_inference: {
            active: true,
            threshold_ms: 250,
            consecutive_frames: 10,
            affected_cameras: [{ camera_id: 1, p95_ms: 312.4, consecutive_slow: 12, detail: '显存带宽饱和' }],
            message: '检测到 1 路持续慢推理',
          },
        },
      },
      'GET /api/system': { version: '0.9.6' },
      'GET /api/update/check': {
        current_version: '0.9.6',
        latest_version: '1.0.0',
        update_available: true,
        source_url: 'https://mirror.example.cn/latest.json',
        used_mirror: true,
        rate_limited: true,
        signature_verified: true,
        signature_status: 'verified',
        hint: '主源触发 403 限流，已自动回退镜像源。',
        attempts: [
          { url: 'https://github.com/.../latest.json', ok: false, status: 403, error: 'rate limited' },
          { url: 'https://mirror.example.cn/latest.json', ok: true, status: 200 },
        ],
      },
      'GET /api/update/check?refresh=1': {
        current_version: '0.9.6',
        latest_version: '1.0.0',
        update_available: true,
        signature_status: 'verified',
      },
    })

    const w = mount(DiagnosticsPanel)
    await flushPromises()
    expect(w.text()).toContain('AMD Radeon RX 6600')
    expect(w.text()).toContain('abcdef123456')
    expect(w.text()).toContain('vulkan_ncnn、directml_onnx')
    expect(w.text()).toContain('检测到 1 路持续慢推理')
    expect(w.text()).toContain('不会自动切换 CPU')
    expect(w.text()).toContain('已自动切换镜像源')
    expect(w.text()).toContain('403 限流')
    expect(w.text()).toContain('签名已校验')

    const recheckBtn = w.findAll('button').find(b => b.text() === '重新检查更新')
    await recheckBtn.trigger('click')
    await flushPromises()
    expect(fn.mock.calls.some(([u]) => u === '/api/update/check?refresh=1')).toBe(true)
  })

  it('DiagnosticsPanel 对非数组畸形字段安全防御不崩溃', async () => {
    mockFetch({
      'GET /api/detect/config': {
        runtime: {
          adapters: 'bad',
          camera_devices: null,
          compute: { paused_tasks: {}, cpu_fallback: null },
          hardware_validation: { validated_engines: 'bad', signature_matches: false, last_failed_engine: 'vulkan' },
          slow_inference: { active: true, affected_cameras: 'bad' },
        },
      },
      'GET /api/system': {},
      'GET /api/update/check': { attempts: 'bad', signature_status: 'invalid' },
    })
    const w = mount(DiagnosticsPanel)
    await flushPromises()
    expect(w.text()).toContain('最近失败引擎：vulkan')
    expect(w.text()).toContain('签名校验失败')
  })

  it('DetectPanel 展示硬件验证指纹、持续慢推理健康告警与直达诊断入口', async () => {
    mockFetch({
      'GET /api/detect/config': {
        mode: 'local',
        vlm: { provider: 'openai_compat', url: '', model: '', api_key_set: false, timeout_s: 30, allow_remote: false },
        cascade: { trigger: 'both', daily_budget: 200, on_negative: 'keep' },
        usage: { count: 0, budget: 200, exhausted: false },
        runtime: {
          backend: 'dml',
          compute: {
            paused_tasks: [{ task_id: 'camera:1', label: '机位 1', reason: 'GPU 不可用' }],
            cpu_fallback: { active: false },
          },
          hardware_validation: {
            verified_signature: 'deadbeef99887766',
            signature_matches: false,
            validated_engines: ['directml_onnx'],
            last_failed_engine: 'vulkan_ncnn',
            last_validation_error: 'Vulkan 队列初始化失败',
          },
          slow_inference: {
            active: true,
            threshold_ms: 200,
            consecutive_frames: 8,
            affected_cameras: [{ camera_id: 2, p95_ms: 275.5, consecutive_slow: 9 }],
            message: '2 号机位推理持续偏慢',
          },
        },
      },
      'GET /api/detect/profiles': { profiles: [], active: '' },
      'GET /api/detect/local-vlm': { status: 'stopped', runtime_available: false },
      'GET /api/models/local': { models: [] },
      'GET /api/models/ppe/status': { installed: true, enabled: true, mode: 'ppe', source: 'bundled' },
    })
    const w = mount(DetectPanel)
    await flushPromises()
    // 顶部暂停横幅直达诊断链接
    expect(w.get('.gpu-pause-banner a[href="#/settings/service"]').text()).toContain('环境诊断')
    // 切到设备与性能页签
    await w.findAll('.section-tab').find(b => b.text() === '设备与性能').trigger('click')
    expect(w.text()).toContain('硬件验证指纹')
    expect(w.text()).toContain('deadbeef9988')
    expect(w.text()).toContain('vulkan_ncnn')
    expect(w.text()).toContain('Vulkan 队列初始化失败')
    expect(w.text()).toContain('2 号机位推理持续偏慢')
    expect(w.text()).toContain('不会自动切换至 CPU')
    expect(w.get('.slow-infer-banner a[href="#/settings/service"]').exists()).toBe(true)
  })

  it('Cameras 异常行与 AlertOperations 失败投递均提供直达环境诊断链接', async () => {
    mockFetch({
      'GET /api/cameras': [{ id: 1, name: '异常机位', type: 'rtsp', status: 'error' }],
      'GET /api/system': { cameras: [{ id: 1, status: 'error', last_error: '连接超时' }] },
    })
    const cams = mount(Cameras)
    await flushPromises()
    expect(cams.find('a[href="#/settings/service"]').exists()).toBe(true)

    vi.spyOn(api, 'alertsStatus').mockResolvedValue({ channels: [] })
    vi.spyOn(api, 'alertDeliveries').mockResolvedValue([{ id: 1, event_id: 2, channel: 'bark', attempts: 3, last_error: 'timeout' }])
    vi.spyOn(api, 'alertSilences').mockResolvedValue([])
    vi.spyOn(api, 'cameras').mockResolvedValue([])
    vi.spyOn(api, 'alertTemplate').mockResolvedValue({ title: 'T', text: '{detail}', placeholders: {} })
    const ops = mount(AlertOperations)
    await flushPromises()
    expect(ops.find('a[href="#/settings/service"]').exists()).toBe(true)
    expect(ops.text()).toContain('Bark')
  })
})
