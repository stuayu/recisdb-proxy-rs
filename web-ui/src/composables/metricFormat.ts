/** グラフの値を、大きさに合わせた単位で表す。 */
export function formatMetric(value: number, unit: string): string {
  if (!Number.isFinite(value)) return '—'
  if (unit === 'bps') return scale(value, 1000, ['bps', 'Kbps', 'Mbps', 'Gbps', 'Tbps'])
  if (unit === 'Mbps') return formatMetric(value * 1_000_000, 'bps')
  if (unit === 'bytes') return scale(value, 1024, ['B', 'KB', 'MB', 'GB', 'TB'])
  if (unit === '%') return `${trim(value)}%`
  return `${trim(value)} ${unit}`
}

function trim(value: number): string {
  return String(Math.round(value * 10) / 10)
}

function scale(value: number, base: number, units: string[]): string {
  let index = 0
  let rest = value
  while (Math.abs(rest) >= base && index < units.length - 1) {
    rest /= base
    index += 1
  }
  return `${trim(rest)} ${units[index]}`
}

/** 目盛りの上限。表示単位で 1・2・5 の切りのよい値にする。 */
export function niceMax(max: number, unit: string): number {
  if (unit === '%') return Math.min(100, step(Math.max(max, 10)))
  if (unit === 'bps') {
    const base = 1000 ** Math.max(0, Math.floor(Math.log10(Math.max(max, 1000)) / 3))
    return step(Math.max(max, 1000) / base) * base
  }
  return step(Math.max(max, 1))
}

function step(value: number): number {
  const power = 10 ** Math.floor(Math.log10(value))
  return ([1, 2, 5, 10].find((n) => n * power >= value) ?? 10) * power
}

/** 縦軸の範囲。量は 0 起点、信号やメモリは変化が見えるようデータの周りを取る。 */
export function metricRange(values: number[], unit: string): [number, number] {
  const min = Math.min(...values)
  const max = Math.max(...values)
  if (unit === 'bytes' || unit === 'dB') {
    const pad = (max - min) * 0.1 || Math.abs(max) * 0.05 || 1
    return [Math.max(0, min - pad), max + pad]
  }
  return [0, niceMax(max, unit)]
}
