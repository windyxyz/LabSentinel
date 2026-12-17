// Exercises the shipped go2rtc protocol, fallback, recovery and current console routes in Chromium.
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { mkdtempSync, rmSync } from 'node:fs'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { chromium } from 'playwright'

const pkg = resolve(process.argv[2] || '../Resources/dist/rust/labsentinel-server')
const ffmpeg = join(pkg, 'tools', 'ffmpeg', 'ffmpeg.exe')
const go2rtc = join(pkg, 'tools', 'go2rtc.exe')
const work = mkdtempSync(join(tmpdir(), 'labsentinel-playback-'))
const logs = []

async function freePort() {
  const socket = createServer()
  socket.listen(0, '127.0.0.1')
  await once(socket, 'listening')
  const { port } = socket.address()
  await new Promise(done => socket.close(done))
  return port
}

function silentChild(program, args, env = process.env, cwd = work) {
  const child = spawn(program, args, { cwd, env, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] })
  for (const stream of [child.stdout, child.stderr]) {
    stream.on('data', data => {
      logs.push(data.toString().trim())
      if (logs.length > 50) logs.shift()
    })
  }
  return child
}

async function until(action, name, timeout = 18000) {
  const end = Date.now() + timeout
  while (Date.now() < end) {
    try { if (await action()) return } catch { /* transient startup or reconnect */ }
    await delay(150)
  }
  throw new Error(name + ' timed out')
}

async function stop(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null || !child.pid) return
  const exit = once(child, 'exit')
  child.kill()
  await exit
}

const ports = await Promise.all(Array.from({ length: 6 }, freePort))
const [sourceApi, sourceRtsp, appPort, mediaApi, mediaRtsp, mediaRtc] = ports
const origin = 'http://127.0.0.1:' + appPort

async function call(path, method = 'GET', value) {
  const res = await fetch(origin + path, {
    method,
    headers: { 'Content-Type': 'application/json' },
    body: value === undefined ? undefined : JSON.stringify(value),
    signal: AbortSignal.timeout(15000),
  })
  if (!res.ok) throw new Error(method + ' ' + path + ' returned ' + res.status + ': ' + await res.text())
  return res.json()
}

async function consentPausedCpuIfNeeded() {
  const cfg = await call('/api/detect/config')
  const paused = Array.isArray(cfg?.runtime?.compute?.paused_tasks) ? cfg.runtime.compute.paused_tasks : []
  if (!paused.length) return false
  await call('/api/detect/runtime/cpu-consent', 'POST', {
    task_ids: paused.map(t => t.task_id),
    cap_percent: 50,
  })
  return true
}

let producer
let server
let browser
try {
  const fixture = spawnSync(ffmpeg, [
    '-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=640x360:r=12',
    '-t', '5', '-an', '-pix_fmt', 'yuv420p', '-c:v', 'libx264', '-profile:v', 'baseline',
    '-g', '12', '-preset', 'ultrafast', 'fixture.mp4',
  ], { cwd: work, windowsHide: true, encoding: 'utf8' })
  assert.equal(fixture.status, 0, fixture.stderr)
  producer = silentChild(go2rtc, ['-c', JSON.stringify({
    api: { listen: '127.0.0.1:' + sourceApi },
    rtsp: { listen: '127.0.0.1:' + sourceRtsp },
    webrtc: { listen: '' },
    ffmpeg: { bin: ffmpeg, file: '-re -stream_loop -1 -i {input}' },
    streams: { fixture: 'ffmpeg:fixture.mp4#video=copy' },
  })])
  await until(async () => (await fetch('http://127.0.0.1:' + sourceApi + '/api/streams')).ok, 'source gateway')
  const rtsp = 'rtsp://127.0.0.1:' + sourceRtsp + '/fixture'
  const decoded = spawnSync(ffmpeg, [
    '-hide_banner', '-loglevel', 'error', '-rtsp_transport', 'tcp', '-timeout', '10000000',
    '-i', rtsp, '-an', '-sn', '-dn', '-vf', 'fps=5,scale=1280:720',
    '-frames:v', '1', '-pix_fmt', 'bgr24', '-f', 'rawvideo', 'pipe:1',
  ], { windowsHide: true, timeout: 18000, maxBuffer: 4 * 1024 * 1024 })
  assert.equal(decoded.status, 0, String(decoded.stderr || decoded.error || 'failed to decode RTSP fixture'))
  assert.equal(decoded.stdout.length, 1280 * 720 * 3)

  const env = {
    ...process.env, LS_HOST: '127.0.0.1', LS_PORT: String(appPort),
    LS_DATA_DIR: join(work, 'data'), LS_DB_PATH: join(work, 'data', 'labsentinel.db'),
    LS_INSTALL_DIR: pkg, LS_WEB_DIST: join(pkg, 'web'),
    LS_GPU: '0', LS_FFMPEG: ffmpeg, ORT_DYLIB_PATH: join(pkg, 'onnxruntime.dll'),
    LS_GO2RTC: go2rtc, LS_GO2RTC_PORT: String(mediaApi),
    LS_GO2RTC_RTSP_LISTEN: '127.0.0.1:' + mediaRtsp,
    LS_GO2RTC_WEBRTC_LISTEN: ':' + mediaRtc,
  }
  delete env.LS_GO2RTC_ADDR
  server = silentChild(join(pkg, 'labsentinel-server.exe'), [], env, pkg)
  await until(async () => (await call('/api/health/ready')).status === 'ready', 'LabSentinel')
  const camera = await call('/api/cameras', 'POST', {
    name: 'Playback fixture', type: 'rtsp', source: rtsp, autostart: true,
  })
  const cameraPath = '/api/cameras/' + camera.id
  await until(async () => (await call(cameraPath + '/webrtc')).mode === 'webrtc', 'camera registration')
  const analysisSource = (mode) => until(async () => {
    await consentPausedCpuIfNeeded()
    const system = await call('/api/system')
    return Array.isArray(system.perf?.analysis) && system.perf.analysis.some(
      level => level.camera_id === camera.id && level.input === mode,
    )
  }, 'analysis source ' + mode)
  await analysisSource('main')
  await call(cameraPath + '/analysis-source', 'PUT', { mode: 'substream', source: rtsp })
  await analysisSource('substream')
  await call(cameraPath + '/analysis-source', 'PUT', { mode: 'substream', source: rtsp + '-missing' })
  await analysisSource('main')
  await call(cameraPath + '/analysis-source', 'PUT', { mode: 'relay' })
  await analysisSource('relay')
  console.log('PASS · analysis substream, direct fallback and shared relay')
  browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required'] })
  const admin = await browser.newPage()
  admin.on('console', message => { if (message.type() === 'error') logs.push(message.text()) })
  await admin.addInitScript(() => {
    localStorage.setItem('ls-welcome-done', '1')
  })
  await admin.goto(origin + '/#/wall')
  const frameReady = () => {
    const video = document.querySelector('.camera-preview video')
    return !!video && video.videoWidth > 0 && video.currentTime > 0
  }
  await admin.waitForFunction(frameReady, null, { timeout: 25000 })
  console.log('PASS · WebRTC decoded frame')

  await call('/api/go2rtc/config', 'PUT', { enabled: false })
  await analysisSource('main')
  await admin.locator('.camera-preview img').waitFor({ timeout: 15000 })
  assert.ok((await admin.locator('.snapshot-time').textContent()).match(/\d/))
  await call('/api/go2rtc/config', 'PUT', { enabled: true })
  await admin.waitForFunction(frameReady, null, { timeout: 25000 })
  console.log('PASS · snapshot fallback and gateway recovery')

  await admin.goto(origin + '/#/settings/remote')
  await admin.getByRole('heading', { name: /手机远程访问/ }).waitFor({ timeout: 15000 })
  await admin.getByRole('button', { name: '开启远程访问' }).click()
  const tokenText = (await admin.locator('code.token-code').textContent())?.trim()
  assert.ok(tokenText && tokenText.length >= 8, 'remote access token was not rendered')
  await admin.getByRole('button', { name: '关闭远程访问' }).click()
  await admin.getByRole('button', { name: '开启远程访问' }).waitFor({ timeout: 10000 })
  console.log('PASS · remote access toggle and token rendering')

  await admin.goto(origin + '/#/sources/cams')
  await admin.getByText('Playback fixture').waitFor({ timeout: 15000 })
  console.log('PASS · sources/cams route renders active camera')
} catch (err) {
  console.error(logs.join('\n'))
  throw err
} finally {
  await browser?.close()
  if (server && server.exitCode === null) {
    try {
      const exited = once(server, 'exit')
      await call('/api/system/shutdown', 'POST', {})
      await Promise.race([exited, delay(5000)])
    } catch { /* terminate only the test child */ }
  }
  await stop(server)
  await stop(producer)
  rmSync(work, { recursive: true, force: true, maxRetries: 8, retryDelay: 200 })
}
