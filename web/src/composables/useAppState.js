import { ref } from 'vue'
import { connectEvents } from '../api'
import { notifyEvent } from '../notify'

const MAX_LIVE_EVENTS = 100

const wsState = ref('连接中')
const liveEvents = ref([])
let closeFn = null
let awaitingInitialCursor = true
const listeners = new Set()

function publish(kind, event) {
  for (const fn of listeners) fn({ kind, event })
}

function startEventStream() {
  if (closeFn) return
  awaitingInitialCursor = true
  closeFn = connectEvents(
    (ev) => {
      liveEvents.value = [ev, ...liveEvents.value].slice(0, MAX_LIVE_EVENTS)
      notifyEvent(ev)
      publish('event', ev)
    },
    (state) => { wsState.value = state },
    (upd) => {
      const idx = liveEvents.value.findIndex(item => item.id === upd.id)
      if (idx >= 0) {
        const next = [...liveEvents.value]
        next[idx] = { ...next[idx], ...upd }
        liveEvents.value = next
      }
      publish('update', upd)
    },
    {
      onCursor: () => {
        if (!awaitingInitialCursor) return
        awaitingInitialCursor = false
        publish('ready')
      },
      onHistoryReset: () => {
        awaitingInitialCursor = false
        liveEvents.value = []
        publish('history_reset')
      },
    },
  )
}

function stopEventStream() {
  if (closeFn) {
    closeFn()
    closeFn = null
  }
  wsState.value = '已断开'
}

function subscribeEvents(fn) {
  listeners.add(fn)
  return () => listeners.delete(fn)
}

export function useAppState() {
  return {
    wsState,
    liveEvents,
    startEventStream,
    stopEventStream,
    subscribeEvents,
  }
}
