<script setup>
import { computed, ref, watch } from 'vue'
import { mediaUrl } from '../api'

const props = defineProps({ eventId: { type: Number, required: true }, autoplay: Boolean })
const failure = ref('')
const source = computed(() => mediaUrl(`/api/events/${props.eventId}/video`))
watch(() => props.eventId, () => { failure.value = '' })

function showPlaybackError(event) {
  // HTML MediaError code 4: the source cannot be used by this player.
  failure.value = event.currentTarget.error?.code === 4
    ? '当前浏览器无法读取此录像格式。'
    : '暂时无法播放此录像。'
}
</script>

<template>
  <div class="event-video">
    <video v-if="!failure" :key="eventId" :src="source" controls :autoplay="autoplay" preload="metadata"
           aria-label="事件视频回放" @error="showPlaybackError" />
    <p v-else class="muted" role="status">
      {{ failure }}可查看事件截图，或<a :href="source" :download="`event-${eventId}.mp4`">下载原录像</a>后用本机播放器打开。
    </p>
  </div>
</template>

<style scoped>
video { display: block; width: 100%; max-height: 92vh; border-radius: var(--overlay-radius); background: #000; }
p { margin: 6px 0; }
</style>
