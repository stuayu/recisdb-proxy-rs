import type { JsonRecord } from '../api'

export type ClientFilter = {
  query: string
  protocol: string
  channel: string
  streamClass: string
  problemsOnly: boolean
}
export type ClientSort = { key: string; descending: boolean }
export type ClientSortValue = number | string | null

const collator = new Intl.Collator('ja', { numeric: true })
const problemKeys = ['packets_dropped', 'packets_scrambled', 'packets_error']

// 全角英数字や半角カナの違いを無視して比べるため、検索語と対象の両方に掛ける。
export function normalizeSearchText(text: string): string {
  return text.normalize('NFKC').toLowerCase()
}

// チャンネル欄と同じ値 (channel_name があればそれ、無ければ channel_info)。
export function clientChannel(row: JsonRecord): string {
  return String(row.channel_name ?? row.channel_info ?? '')
}

function textField(row: JsonRecord, key: string): string {
  return String(row[key] ?? '')
}

export function filterClients(
  rows: JsonRecord[],
  filter: ClientFilter,
  textOf: (row: JsonRecord) => string,
): JsonRecord[] {
  const words = normalizeSearchText(filter.query).split(/\s+/).filter(Boolean)
  return rows.filter((row) => {
    if (words.length) {
      const haystack = normalizeSearchText(textOf(row))
      if (!words.every((word) => haystack.includes(word))) return false
    }
    if (filter.protocol && textField(row, 'protocol') !== filter.protocol) return false
    if (filter.channel && clientChannel(row) !== filter.channel) return false
    if (filter.streamClass && textField(row, 'stream_class') !== filter.streamClass) return false
    if (filter.problemsOnly && !problemKeys.some((key) => Number(row[key] ?? 0) > 0)) return false
    return true
  })
}

function usableValue(value: ClientSortValue | undefined): ClientSortValue {
  if (typeof value === 'number') return Number.isFinite(value) ? value : null
  if (typeof value === 'string') return value
  return null
}

// 同値の並びが再取得のたびに入れ替わらないよう、session_id の昇順で必ず決着させる。
function sessionOrder(row: JsonRecord): number {
  const id = Number(row.session_id)
  return Number.isFinite(id) ? id : Number.POSITIVE_INFINITY
}

function compareSimple(a: number, b: number): number {
  return a < b ? -1 : a > b ? 1 : 0
}

function compareValues(a: number | string, b: number | string): number {
  if (typeof a === 'number' && typeof b === 'number') return compareSimple(a, b)
  return collator.compare(String(a), String(b))
}

export function sortClients(
  rows: JsonRecord[],
  key: string,
  descending: boolean,
  valueOf: (row: JsonRecord, key: string) => ClientSortValue,
): JsonRecord[] {
  const direction = descending ? -1 : 1
  const entries = rows.map((row) => ({
    row,
    value: usableValue(valueOf(row, key)),
    order: sessionOrder(row),
  }))
  entries.sort((a, b) => {
    // 値が無い行は昇順・降順のどちらでも末尾に置く。
    if (a.value === null && b.value === null) return compareSimple(a.order, b.order)
    if (a.value === null) return 1
    if (b.value === null) return -1
    const result = compareValues(a.value, b.value) * direction
    return result || compareSimple(a.order, b.order)
  })
  return entries.map((entry) => entry.row)
}

// 選択中の値が行から消えても select が空にならないよう、選択値は必ず候補に残す。
export function clientOptions(values: string[], selected: string): string[] {
  const set = new Set(values.filter(Boolean))
  if (selected) set.add(selected)
  return [...set].sort((a, b) => collator.compare(a, b))
}

// 保存値が壊れている・列の無い key を指している場合は null (既定の並びに戻す)。
export function parseClientSort(raw: string | null, keys: string[]): ClientSort | null {
  if (!raw) return null
  try {
    const parsed: unknown = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object') return null
    const { key, descending } = parsed as { key?: unknown; descending?: unknown }
    if (typeof key === 'string' && keys.includes(key) && typeof descending === 'boolean') {
      return { key, descending }
    }
    return null
  } catch {
    return null
  }
}
