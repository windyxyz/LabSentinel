import { flushPromises, mount } from '@vue/test-utils'
import { expect, it, vi } from 'vitest'
import StorageSettings from '../src/views/StorageSettings.vue'
import { api } from '../src/api'

vi.mock('../src/api', () => ({ api: { storageUsage: vi.fn(), storagePolicy: vi.fn() } }))

it('shows the latest evidence denial without claiming all writes are capped', async () => {
  api.storageUsage.mockResolvedValue({
    groups: [], policy: [], max_total_mb: 256,
    evidence_writes_denied: 2, last_evidence_denial: 'storage_quota',
  })
  const wrapper = mount(StorageSettings)
  try {
    await flushPromises()
    expect(wrapper.get('[role=status]').text()).toContain('2 次媒体、样本或导出写入被拒绝')
    expect(wrapper.get('[role=status]').text()).toContain('超过存储配额')
  } finally {
    wrapper.unmount()
  }
})

it('saves an automatic cleanup rule in the same object contract as the quota', async () => {
  api.storageUsage.mockResolvedValue({
    groups: [], policy: [], max_total_mb: 2048,
  })
  api.storagePolicy.mockResolvedValue({ policy: [{ category: 'cache', days: 7 }], max_total_mb: 2048 })
  const wrapper = mount(StorageSettings)
  try {
    await flushPromises()
    const save = wrapper.findAll('button').find(button => button.text() === '保存自动清理')
    await save.trigger('click')
    await flushPromises()
    expect(api.storagePolicy).toHaveBeenCalledWith({ policy: [{ category: 'cache', days: 7 }] })
  } finally {
    wrapper.unmount()
  }
})
