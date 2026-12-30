<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { formatMetric, metricRange } from '../composables/metricFormat'

const props = defineProps<{
  source: unknown
  unit: string
  label: string
  height: number
}>()

type Sample = { x: number; y: number; value: number; ts: number | null }

function rawValues(source: unknown): { value: number; ts: number | null }[] {
  if (!Array.isArray(source)) return []
  return source
    .map((entry) => {
      if (Array.isArray(entry)) {
        const ts = Number(entry[0])
        return { value: Number(entry[1]), ts: Number.isFinite(ts) ? ts : null }
      }
      return { value: Number(entry), ts: null }
    })
    .filter((item) => Number.isFinite(item.value))
}

const padding = 6

/** 枠の実寸で描く。固定幅の viewBox だと中央に小さく縮んで表示される。 */
const svg = ref<SVGSVGElement | null>(null)
const width = ref(320)
let observer: ResizeObserver | null = null
onMounted(() => {
  if (!('ResizeObserver' in window) || !svg.value) return
  observer = new ResizeObserver(([entry]) => {
    width.value = Math.max(100, Math.floor(entry.contentRect.width))
  })
  observer.observe(svg.value)
})
onUnmounted(() => observer?.disconnect())

const range = computed<[number, number]>(() => {
  const values = rawValues(props.source).map((item) => item.value)
  return values.length ? metricRange(values, props.unit) : [0, 1]
})

const samples = computed<Sample[]>(() => {
  const items = rawValues(props.source)
  if (!items.length) return []
  const height = props.height
  const [min, max] = range.value
  const span = max - min || 1
  return items.map((item, index) => {
    const x = padding + (index / Math.max(1, items.length - 1)) * (width.value - padding * 2)
    const y = height - padding - ((item.value - min) / span) * (height - padding * 2)
    return { x, y, value: item.value, ts: item.ts }
  })
})

const points = computed(() =>
  samples.value.map((sample) => `${sample.x.toFixed(1)},${sample.y.toFixed(1)}`).join(' '),
)
const viewBox = computed(() => `0 0 ${width.value} ${props.height}`)

const hoverIndex = ref<number | null>(null)
const hovered = computed(() =>
  hoverIndex.value == null ? null : (samples.value[hoverIndex.value] ?? null),
)

function nearestIndex(clientX: number): number | null {
  if (!svg.value || !samples.value.length) return null
  const rect = svg.value.getBoundingClientRect()
  if (!rect.width) return null
  const localX = ((clientX - rect.left) / rect.width) * width.value
  let closest = 0
  let closestDist = Infinity
  samples.value.forEach((sample, index) => {
    const dist = Math.abs(sample.x - localX)
    if (dist < closestDist) {
      closestDist = dist
      closest = index
    }
  })
  return closest
}

function onMove(event: MouseEvent | TouchEvent) {
  const clientX = 'touches' in event ? event.touches[0]?.clientX : event.clientX
  if (clientX == null) return
  hoverIndex.value = nearestIndex(clientX)
}

function onLeave() {
  hoverIndex.value = null
}

function formatTime(ts: number | null): string {
  if (ts == null) return ''
  const date = new Date(ts)
  if (Number.isNaN(date.getTime())) return ''
  return date.toLocaleTimeString('ja-JP', { hour12: false })
}

const hoverLabel = computed(() => {
  const sample = hovered.value
  if (!sample) return ''
  const value = formatMetric(sample.value, props.unit)
  const time = formatTime(sample.ts)
  return time ? `${time}  ${value}` : value
})
/** 端でははみ出さないよう、左右の寄せ方を変える。 */
const tooltipStyle = computed(() => {
  const x = hovered.value?.x ?? 0
  return x > width.value / 2
    ? { right: `${width.value - x + 6}px` }
    : { left: `${x + 6}px` }
})
</script>

<template>
  <div class="metric-chart">
  <div class="metric-scale"><span>{{ samples.length ? formatMetric(range[1], unit) : 'データなし' }}</span></div>
  <div class="metric-plot">
  <svg
    ref="svg"
    :viewBox="viewBox"
    role="img"
    :aria-label="label"
    class="sparkline"
    @mousemove="onMove"
    @mouseleave="onLeave"
    @touchstart.passive="onMove"
    @touchmove.passive="onMove"
    @touchend="onLeave"
    @touchcancel="onLeave"
  >
    <polyline :points="points" />
    <line class="axis-line" x1="0" :x2="width" :y1="height - padding" :y2="height - padding" />
    <line class="axis-line" x1="0" :x2="width" :y1="padding" :y2="padding" />
    <g v-if="hovered">
      <line :x1="hovered.x" :x2="hovered.x" y1="0" :y2="height" class="hover-line" />
      <circle :cx="hovered.x" :cy="hovered.y" r="4" class="hover-dot" />
    </g>
  </svg>
  <div v-if="hovered" class="metric-tooltip" :style="tooltipStyle" v-text="hoverLabel" />
  </div>
  <div class="metric-scale"><span>{{ samples.length ? formatMetric(range[0], unit) : '' }}</span></div>
  </div>
</template>

<style scoped>
.sparkline {
  display: block;
  width: 100%;
  max-width: 100%;
  height: v-bind('`${height}px`');
  margin-top: 8px;
  cursor: crosshair;
  touch-action: pan-y;
}

.sparkline polyline {
  fill: none;
  stroke: var(--accent);
  stroke-width: 2;
  vector-effect: non-scaling-stroke;
}

.hover-line {
  stroke: var(--muted);
  stroke-width: 1;
  stroke-dasharray: 2 2;
  vector-effect: non-scaling-stroke;
}

.hover-dot {
  fill: var(--accent);
  stroke: var(--surface);
  stroke-width: 1.5;
  vector-effect: non-scaling-stroke;
}

.metric-chart {
  margin-top: 8px;
}

.metric-plot {
  position: relative;
}

.metric-plot .sparkline {
  margin-top: 0;
}

.metric-scale {
  min-height: 1.3em;
  color: var(--muted);
  font-size: 0.8rem;
  font-variant-numeric: tabular-nums;
}

.axis-line {
  stroke: var(--border);
  stroke-width: 1;
  vector-effect: non-scaling-stroke;
}

.metric-tooltip {
  position: absolute;
  top: 8px;
  padding: 4px 8px;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--surface);
  color: var(--text);
  font-size: 0.9rem;
  font-weight: 600;
  white-space: pre;
  pointer-events: none;
}
</style>
