// 前端接手审阅修复回归：接口解包防御、gpu_paused 跨页筛选、SemanticSettings 409、SafetyAssistant 错误令牌。
import { afterEach, describe, expect, it, vi } from 'vitest'
import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import Cameras from '../src/views/Cameras.vue'
import ReportsView from '../src/views/ReportsView.vue'
import Events from '../src/views/Events.vue'
import Settings from '../src/views/Settings.vue'
import SemanticSettings from '../src/components/SemanticSettings.vue'
import SafetyAssistant from '../src/views/SafetyAssistant.vue'

enableAutoUnmount(afterEach)

function mockFetch(responses) {
  const fn = vi.fn().mockImplementation((url, opts = {}) => {
    const key = `${opts.method || 'GET'} ${url.split('?')[0]}`
    const spec = responses[key]
    if (spec === undefined) {
      return Promise.resolve({ ok: false, status: 404, headers: new Headers(), json: async () => ({ detail: 'not found' }) })
    }
    if (spec && typeof spec === 'object' && '__status' in spec) {
      return Promise.resolve({
        ok: spec.__status >= 200 && spec.__status < 300,
        status: spec.__status,
        headers: new Headers(),
        json: async () => spec.body,
      })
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
  history.replaceState(null, '', '/')
})

describe('前端审阅修复回归', () => {
  it('Cameras：支持 status=gpu_paused 筛选且对非数组 bulk/usb 响应不崩溃', async () => {
    vi.stubGlobal('confirm', () => true)
    vi.stubGlobal('alert', vi.fn())
    mockFetch({
      'GET /api/cameras': [
        { id: 1, name: '离线机位', type: 'rtsp', status: 'error' },
        { id: 2, name: 'GPU暂停机位', type: 'rtsp', status: 'gpu_paused' },
      ],
      'GET /api/system': { cameras: [] },
      'GET /api/cameras/usb-devices': { devices: 'bad-shape' },
      'POST /api/cameras/bulk': { failed: null, missing: null },
    })
    const w = mount(Cameras, { props: { routeQuery: 'status=gpu_paused' } })
    await flushPromises()
    expect(w.text()).toContain('GPU暂停机位')
    expect(w.text()).not.toContain('离线机位')
    // 勾选并批量操作：failed 为 null 不抛错
    await w.get('tbody input[type="checkbox"]').setValue(true)
    await w.findAll('button').find(b => b.text().includes('批量启动')).trigger('click')
    await flushPromises()
    // 切换 USB 类型触发 loadUsb：devices 为非数组不抛错
    await w.findAll('select')[0].setValue('usb')
    await flushPromises()
    expect(w.text()).not.toContain('Retina')
  })

  it('ReportsView：by_camera / audit.items / cameras 为异常非数组形状时不崩溃', async () => {
    mockFetch({
      'GET /api/cameras': { invalid: true },
      'GET /api/stats/summary': { total: 2, by_level: {}, top_days: [], days: 30 },
      'GET /api/stats/hourly': { hours: [] },
      'GET /api/stats/daily': { days: [{ date: null, total: 2, l2: 2 }] },
      'GET /api/stats/quality': { days: 7, total: 2, unhandled: 1, l3_total: 0, false_positive_rate: 0, by_camera: null },
      'GET /api/audit': { items: null, total: 'NaN' },
    })
    const w = mount(ReportsView)
    await flushPromises()
    const loadAuditBtn = w.findAll('button').find(b => b.text() === '加载')
    await loadAuditBtn.trigger('click')
    await flushPromises()
    expect(w.text()).toContain('暂无操作记录')
  })

  it('Events：时间线返回畸形 days_list / hours / date 时不崩溃', async () => {
    mockFetch({
      'GET /api/cameras': [],
      'GET /api/events': [],
      'GET /api/events/timeline': { days_list: [{ date: null, hours: 'bad', total: 1 }] },
    })
    const w = mount(Events)
    await flushPromises()
    expect(w.text()).toContain('事件时间线')
  })

  it('Settings：logsTail 返回非数组 lines 时安全降级不抛异常', async () => {
    history.replaceState(null, '', '#/settings/service')
    mockFetch({
      'GET /api/go2rtc/status': { enabled: true, running: false },
      'GET /api/logs': { file: 'logs/server.log', lines: 'not-an-array' },
    })
    const w = mount(Settings, { global: { stubs: { DetectPanel: true } } })
    await flushPromises()
    const btn = w.findAll('button').find(b => b.text().includes('查看服务日志'))
    await btn.trigger('click')
    await flushPromises()
    expect(w.text()).toContain('暂无落盘日志')
  })

  it('SemanticSettings：文案对齐算力准入，409 gpu_paused 给出友好提示', async () => {
    mockFetch({
      'GET /api/events/explore/settings': { enabled: false, available: true, directory: 'models/siglip2' },
      'PUT /api/events/explore/settings': { __status: 409, body: { code: 'gpu_paused', detail: 'GPU 不可用' } },
    })
    const w = mount(SemanticSettings)
    await flushPromises()
    expect(w.text()).not.toContain('在本机 CPU 逐张索引')
    await w.findAll('button')[0].trigger('click')
    await flushPromises()
    expect(w.get('[role="alert"]').text()).toContain('受限 CPU')
  })

  it('SafetyAssistant：错误提示使用全局设计令牌 .st-err', async () => {
    mockFetch({
      'GET /api/assistant/sessions': { __status: 500, body: { detail: '后端错误' } },
      'GET /api/cameras': [],
    })
    const w = mount(SafetyAssistant)
    await flushPromises()
    expect(w.get('[role="alert"]').classes()).toContain('st-err')
  })
})
