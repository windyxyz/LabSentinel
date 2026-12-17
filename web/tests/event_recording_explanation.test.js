import { flushPromises, mount } from '@vue/test-utils'
import { expect, it, vi } from 'vitest'
import EventExplanation from '../src/components/EventExplanation.vue'
import { api } from '../src/api'

vi.mock('../src/api', () => ({ api: { eventExplanation: vi.fn() } }))

it.each([
  ['original', 'no_keyframe', '已保存原编码视频', '关键帧缓存不足，仅保留了已捕获的片段'],
  ['unavailable', 'no_keyframe', '录像不可用', '没有可用于回放的关键帧'],
  ['unavailable', 'storage_quota', '录像不可用', '达到存储配额，录像未保存'],
  ['unavailable', 'storage_space', '录像不可用', '磁盘剩余空间不足，录像未保存'],
  ['unavailable', 'storage_clip_limit', '录像不可用', '转码片段超出可用空间或单片限额，未保存不完整录像'],
  ['unavailable', 'busy', '录像不可用', '并发录像已满'],
])('explains recording state %s with reason %s', async (state, code, status, reason) => {
  api.eventExplanation.mockResolvedValueOnce({
    id: 1, evidence: { recording: { state, reason: code } },
  })
  const wrapper = mount(EventExplanation, { props: { eventId: 1 } })
  try {
    await wrapper.get('button').trigger('click')
    await flushPromises()
    expect(wrapper.findAll('dd').map(item => item.text())).toEqual([status, reason, '待复核'])
  } finally {
    wrapper.unmount()
  }
})
