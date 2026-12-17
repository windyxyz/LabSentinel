import { mount } from '@vue/test-utils'
import { expect, it } from 'vitest'
import EventVideo from '../src/components/EventVideo.vue'

it.each([
  [4, '当前浏览器无法读取此录像格式'],
  [2, '暂时无法播放此录像'],
])('offers the original event clip after media error %s', async (code, message) => {
  const wrapper = mount(EventVideo, { props: { eventId: 22 } })
  try {
    const video = wrapper.get('video')
    Object.defineProperty(video.element, 'error', { value: { code } })
    await video.trigger('error')
    expect(wrapper.get('[role=status]').text()).toContain(message)
    expect(wrapper.get('a[download]').attributes('href')).toBe('/api/events/22/video')
    expect(wrapper.find('video').exists()).toBe(false)
    await wrapper.setProps({ eventId: 23 })
    expect(wrapper.find('[role=status]').exists()).toBe(false)
    expect(wrapper.get('video').attributes('src')).toBe('/api/events/23/video')
  } finally {
    wrapper.unmount()
  }
})
