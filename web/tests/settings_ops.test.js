import { afterEach, describe, expect, it, vi } from 'vitest'
import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import { api } from '../src/api'
import ReportsView from '../src/views/ReportsView.vue'
import Settings from '../src/views/Settings.vue'

enableAutoUnmount(afterEach)
afterEach(() => {
  vi.restoreAllMocks()
  history.replaceState(null, '', '/')
})

describe('网络设置与报表推送分开', () => {
  it('保存网络设置不会加载报表调度', async () => {
    history.replaceState(null, '', '#/settings/network')
    vi.spyOn(api, 'networkConfig').mockResolvedValue({ lan: false, port: 8000, trusted_hosts: '' })
    vi.spyOn(api, 'autostartStatus').mockResolvedValue({ supported: true, enabled: false })
    const schedule = vi.spyOn(api, 'reportSchedule').mockResolvedValue({})
    const save = vi.spyOn(api, 'saveNetworkConfig').mockResolvedValue({ ok: true })
    const view = mount(Settings, { global: { stubs: { DetectPanel: true } } })
    await flushPromises()
    const control = view.findAll('label').find(node => node.text().includes('监听局域网网卡'))
    await control.get('input').setValue(true)
    await view.findAll('button').find(node => node.text() === '保存网络配置').trigger('click')
    await flushPromises()
    expect(save).toHaveBeenCalledWith({ lan: true, port: 8000, trusted_hosts: '' })
    expect(schedule).not.toHaveBeenCalled()
    expect(view.text()).not.toContain('保存调度')
  })

  it('报表折叠区按需加载，保存调度并按同一入口发送测试', async () => {
    for (const method of ['cameras', 'statsSummary', 'statsHourly', 'statsDaily', 'statsHotspots', 'statsQuality']) {
      vi.spyOn(api, method).mockResolvedValue([])
    }
    const schedule = vi.spyOn(api, 'reportSchedule').mockResolvedValue({
      daily_enabled: true, daily_time: '18:00', weekly_enabled: false,
      weekly_day: 1, weekly_time: '18:00', last_daily_date: '',
    })
    const save = vi.spyOn(api, 'saveReportSchedule').mockResolvedValue({ ok: true })
    const send = vi.spyOn(api, 'reportSendNow').mockResolvedValue({ sent: 1, channels: 1, errors: [] })
    const view = mount(ReportsView)
    await flushPromises()
    expect(schedule).not.toHaveBeenCalled()
    const details = view.get('details.report-schedule')
    details.element.open = true
    await details.trigger('toggle')
    await flushPromises()
    expect(schedule).toHaveBeenCalledTimes(1)
    await details.get('input[aria-label="日报时间"]').setValue('19:30')
    await details.get('form').trigger('submit')
    await flushPromises()
    expect(save).toHaveBeenCalledExactlyOnceWith({
      daily_enabled: true, daily_time: '19:30', weekly_enabled: false, weekly_day: 1, weekly_time: '18:00',
    })
    await details.findAll('button').find(node => node.text() === '立即发送测试').trigger('click')
    await flushPromises()
    expect(send).toHaveBeenCalledTimes(1)
    expect(details.text()).toContain('已发送 1/1 个渠道')
  })
})
