import { afterEach, describe, expect, it, vi } from 'vitest'
import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import { api } from '../src/api'
import AlertSettings from '../src/views/AlertSettings.vue'

enableAutoUnmount(afterEach)
afterEach(() => vi.restoreAllMocks())

async function viewWithChannels() {
  vi.spyOn(api, 'alertConfig').mockResolvedValue({ channels: {} })
  vi.spyOn(api, 'pushPolicy').mockResolvedValue({ send_image: false, cooldown_s: 60 })
  const view = mount(AlertSettings)
  await flushPromises()
  return view
}

describe('告警渠道编辑器', () => {
  it('切换渠道和保存只更新相应表单，其他渠道的草稿继续保留', async () => {
    const save = vi.spyOn(api, 'saveAlertConfig').mockResolvedValue({
      channels: { webhook: { configured: true, source: 'db', allow_http: true, has_url: true } },
    })
    const view = await viewWithChannels()
    const select = view.get('.channel-select select')
    await select.setValue('email')
    await view.get('input[placeholder="smtp.qq.com"]').setValue('smtp.example.test')
    await select.setValue('webhook')
    expect(view.findAll('.channel-editor')).toHaveLength(1)
    const url = view.get('.channel-editor input[type="url"]')
    await url.setValue('https://example.test/hook')
    await view.get('.field-toggle input').setValue(true)
    await view.get('.channel-editor').trigger('submit')
    await flushPromises()
    expect(save).toHaveBeenCalledWith({ webhook: { url: 'https://example.test/hook', allow_http: true } })
    expect(view.get('.channel-editor input[type="url"]').element.value).toBe('')
    await select.setValue('email')
    expect(view.get('input[placeholder="smtp.qq.com"]').element.value).toBe('smtp.example.test')
  })

  it('显示失败时的可读反馈并保留渠道测试结果', async () => {
    vi.spyOn(api, 'alertTest').mockResolvedValue({ results: {} })
    const view = await viewWithChannels()
    const editor = view.get('.channel-editor')
    await editor.get('button[type="button"]').trigger('click')
    await flushPromises()
    expect(editor.get('[role="status"]').text()).toContain('服务未返回测试结果')
    expect(view.get('.channel-choice[aria-pressed="true"]').text()).toContain('测试失败')
  })
})


describe('告警设置的统一入口', () => {
  it('只打开投递与静默时才读取，沿用原有操作且保留渠道草稿', async () => {
    const status = vi.spyOn(api, 'alertsStatus').mockResolvedValue({ channels: [] })
    vi.spyOn(api, 'alertDeliveries').mockResolvedValue([{ id: 5, event_id: 4, channel: 'webhook' }])
    vi.spyOn(api, 'alertSilences').mockResolvedValue([])
    vi.spyOn(api, 'alertTemplate').mockResolvedValue({ title: '模板标题', text: '{detail}', placeholders: {} })
    vi.spyOn(api, 'cameras').mockResolvedValue([])
    vi.spyOn(api, 'addAlertSilence').mockResolvedValue({ ok: true })
    const retry = vi.spyOn(api, 'alertDeliveryRetry').mockResolvedValue({ ok: true })
    const view = await viewWithChannels()
    expect(status).not.toHaveBeenCalled()
    const input = view.get('.channel-editor input[type="url"]')
    await input.setValue('https://example.test/draft')
    const nav = text => view.findAll('.alert-sections button').find(node => node.text() === text)
    await nav('投递与静默').trigger('click')
    await flushPromises()
    expect(status).toHaveBeenCalledTimes(1)
    expect(view.get('[aria-label="告警标题模板"]').element.value).toBe('模板标题')
    const button = text => view.findAll('.alert-operations button').find(node => node.text() === text)
    await button('重发').trigger('click')
    await flushPromises()
    expect(retry).toHaveBeenCalledExactlyOnceWith(5)
    await button('全局静默 1h').trigger('click')
    await flushPromises()
    expect(api.addAlertSilence).toHaveBeenCalledExactlyOnceWith({
      scope: 'global', target: null, duration_s: 3600, reason: null,
    })
    await nav('渠道与策略').trigger('click')
    expect(input.element.value).toBe('https://example.test/draft')
  })

  it('投递查询失败时不显示无失败或无静默', async () => {
    vi.spyOn(api, 'alertsStatus').mockRejectedValue(new Error('服务繁忙'))
    vi.spyOn(api, 'alertDeliveries').mockResolvedValue([])
    vi.spyOn(api, 'alertSilences').mockResolvedValue([])
    vi.spyOn(api, 'alertTemplate').mockResolvedValue({ title: '', text: '', placeholders: {} })
    vi.spyOn(api, 'cameras').mockResolvedValue([])
    const view = await viewWithChannels()
    await view.findAll('.alert-sections button').find(node => node.text() === '投递与静默').trigger('click')
    await flushPromises()
    const ops = view.get('.alert-operations')
    expect(ops.get('[role="alert"]').text()).toContain('服务繁忙')
    expect(ops.text()).not.toMatch(/无失败投递|无静默/)
  })
})
