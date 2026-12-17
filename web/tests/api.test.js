// 任务133：api.js 契约测试（mock fetch，零网络）。
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api, mediaUrl, connectEvents } from '../src/api'

function mockFetch(status, body) {
  const fn = vi.fn().mockResolvedValue({
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('mediaUrl 安全防御', () => {
  it('直接返回合法路径并对空值安全返回空串', () => {
    expect(mediaUrl('/api/events/1/snapshot')).toBe('/api/events/1/snapshot')
    expect(mediaUrl('/api/cameras/1/snapshot?x=1')).toBe('/api/cameras/1/snapshot?x=1')
    expect(mediaUrl('')).toBe('')
    expect(mediaUrl(null)).toBe('')
    expect(mediaUrl(undefined)).toBe('')
  })
})

describe('req 错误契约', () => {
  it('2xx 返回解析后的 JSON', async () => {
    mockFetch(200, { ok: 1 })
    await expect(api.system()).resolves.toEqual({ ok: 1 })
  })

  it('非 2xx 抛 detail', async () => {
    mockFetch(400, { detail: 'days must be 1-365' })
    await expect(api.statsQuality({})).rejects.toThrow('days must be 1-365')
  })

  it('401 派发 ls-remote-changed 事件', async () => {
    const fired = vi.fn()
    window.addEventListener('ls-remote-changed', fired)
    mockFetch(401, { detail: 'nope' })
    try {
      await expect(api.system()).rejects.toThrow('nope')
      expect(fired).toHaveBeenCalledTimes(1)
    } finally {
      window.removeEventListener('ls-remote-changed', fired)
    }
  })

  it('写请求带 same-origin 凭证与 JSON Content-Type', async () => {
    const fn = mockFetch(200, {})
    await api.addCamera({ name: 'x' })
    const [url, init] = fn.mock.calls[0]
    expect(url).toBe('/api/cameras')
    expect(init.credentials).toBe('same-origin')
    expect(init.headers['Content-Type']).toBe('application/json')
    expect(init.body).toBe(JSON.stringify({ name: 'x' }))
  })
})

describe('URL 拼装（现行方法抽检）', () => {
  it.each([
    ['usbDevices', [], '/api/cameras/usb-devices'],
    ['usbDevices', [true], '/api/cameras/usb-devices?refresh=1'],
    ['discoverySubnets', [], '/api/discovery/subnets'],
    ['remoteConfig', [], '/api/remote/config'],
  ])('%s', async (method, args, url) => {
    const fn = mockFetch(200, {})
    await api[method](...args)
    expect(fn.mock.calls[0][0]).toBe(url)
  })

  it.each([
    ['setCameraGroup', [3, 'g'], '/api/cameras/3/group'],
    ['rotateRemoteToken', [], '/api/remote/rotate'],
    ['runtimeRetryGpu', [], '/api/detect/runtime/retry-gpu'],
  ])('%s POST/PUT 语义', async (method, args, url) => {
    const fn = mockFetch(200, {})
    await api[method](...args)
    const [got, init] = fn.mock.calls[0]
    expect(got).toBe(url)
    expect(['POST', 'PUT']).toContain(init.method)
  })
})

describe('connectEvents WS 契约', () => {
  const makeWs = () => {
    const spy = vi.fn()
    class FakeWS {
      constructor(...args) { spy(...args); this.close = vi.fn(); this.onopen = null; this.onmessage = null; this.onclose = null }
    }
    vi.stubGlobal('WebSocket', FakeWS)
    return spy
  }

  it('按同源 ws/wss 拼装 /ws/events?since=latest（不带子协议令牌）', () => {
    const wsSpy = makeWs()
    vi.stubGlobal('location', { protocol: 'http:', href: 'http://127.0.0.1:8000/' })
    const stop = connectEvents(() => {}, () => {})
    expect(wsSpy.mock.calls[0][0]).toBe('ws://127.0.0.1:8000/ws/events?since=latest')
    expect(wsSpy.mock.calls[0][1]).toBeUndefined()
    stop()

    const wsSpy2 = makeWs()
    vi.stubGlobal('location', { protocol: 'https:', href: 'https://ls.example/' })
    const stop2 = connectEvents(() => {}, () => {})
    expect(wsSpy2.mock.calls[0][0]).toBe('wss://ls.example/ws/events?since=latest')
    expect(wsSpy2.mock.calls[0][1]).toBeUndefined()
    stop2()
  })
})
