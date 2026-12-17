<script setup>
import { onMounted, ref } from 'vue'
import { api } from '../api'
import AsyncState from '../components/AsyncState.vue'

const schedule = ref(null)
const loading = ref(true)
const error = ref('')
const busy = ref(false)
const message = ref('')
const weekdays = ['周一', '周二', '周三', '周四', '周五', '周六', '周日']

async function load() {
  loading.value = true
  error.value = ''
  try {
    const data = await api.reportSchedule()
    if (typeof data?.daily_enabled !== 'boolean' || typeof data.weekly_enabled !== 'boolean'
        || typeof data.daily_time !== 'string' || typeof data.weekly_time !== 'string'
        || !Number.isInteger(data.weekly_day) || data.weekly_day < 1 || data.weekly_day > 7) {
      throw new Error('报表调度返回格式不正确')
    }
    schedule.value = data
  } catch (err) {
    error.value = String(err.message || err)
  } finally { loading.value = false }
}

async function runAction(action) {
  if (busy.value || !schedule.value) return
  busy.value = true
  message.value = ''
  try { message.value = await action() }
  catch (err) { message.value = String(err.message || err) }
  finally { busy.value = false }
}
function save() {
  return runAction(async () => {
    const { daily_enabled, daily_time, weekly_enabled, weekly_day, weekly_time } = schedule.value
    await api.saveReportSchedule({ daily_enabled, daily_time, weekly_enabled, weekly_day, weekly_time })
    return '日报／周报调度已保存'
  })
}
function sendNow() {
  return runAction(async () => {
    const result = await api.reportSendNow()
    if (!Number.isInteger(result?.sent) || !Number.isInteger(result?.channels)) {
      throw new Error('服务未返回投递结果')
    }
    const failures = Array.isArray(result.errors) ? result.errors : []
    return '已发送 ' + result.sent + '/' + result.channels + ' 个渠道'
      + (failures.length ? '；失败：' + failures.join('；') : '')
  })
}
onMounted(load)
</script>

<template>
  <AsyncState :loading="loading" :error="error" @retry="load">
    <form v-if="schedule" class="schedule-fields" @submit.prevent="save">
      <label><input v-model="schedule.daily_enabled" type="checkbox" /> 每日</label>
      <input v-model="schedule.daily_time" aria-label="日报时间" type="time" required />
      <label><input v-model="schedule.weekly_enabled" type="checkbox" /> 每周</label>
      <select v-model.number="schedule.weekly_day" aria-label="周报发送日">
        <option v-for="(day, i) in weekdays" :key="day" :value="i + 1">{{ day }}</option>
      </select>
      <input v-model="schedule.weekly_time" aria-label="周报时间" type="time" required />
      <button :disabled="busy" type="submit">保存调度</button>
      <button :disabled="busy" type="button" class="ghost" @click="sendNow">立即发送测试</button>
    </form>
    <p v-if="schedule" class="muted">
      复用已配置的告警渠道；同日／同周自动去重。上次日报：{{ schedule.last_daily_date || '—' }}。
    </p>
    <p v-if="message" role="status">{{ message }}</p>
  </AsyncState>
</template>

<style scoped>
.schedule-fields { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; margin-block: 10px; }
</style>
