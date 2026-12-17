<script setup>
// 任务66：四页统一的 加载/错误/空 三态占位组件（不引 UI 框架，样式全 scoped）。
// 用法：<AsyncState :loading :error :empty empty-text @retry>…内容 slot…</AsyncState>
// notice：轮询失败但保留旧数据时的顶部轻提示（不打断内容展示）。
defineProps({
  loading: Boolean,
  error: { type: String, default: '' },
  empty: Boolean,
  emptyText: { type: String, default: '暂无数据' },
  notice: { type: String, default: '' },
})
defineEmits(['retry'])
</script>

<template>
  <div v-if="notice" class="as-notice" role="status">{{ notice }}</div>
  <div v-if="loading" class="as-loading" role="status">加载中…</div>
  <div v-else-if="error" class="as-error" role="alert">
    <span class="as-error-msg">{{ error }}</span>
    <button class="ghost" @click="$emit('retry')">重试</button>
  </div>
  <div v-else-if="empty" class="as-empty">{{ emptyText }}</div>
  <template v-else>
    <slot />
  </template>
</template>

<style scoped>
.as-loading { color: var(--text-secondary); padding: 14px 0; }
.as-error {
  display: flex; flex-wrap: wrap; align-items: center; gap: 8px;
  color: var(--sys-critical); background: var(--sys-critical-bg);
  border: 1px solid var(--sys-critical);
  border-radius: var(--overlay-radius, 8px); padding: 10px 12px; margin: 8px 0;
  font-size: 13px;
}
.as-error-msg { word-break: break-all; }
.as-empty { color: var(--text-secondary); padding: 14px 0; }
.as-notice {
  color: var(--sys-caution); font-size: 12px;
  background: var(--sys-caution-bg); border-radius: var(--overlay-radius, 8px);
  padding: 6px 10px; margin-bottom: 8px;
}
</style>
