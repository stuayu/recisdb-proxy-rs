<script setup lang="ts">
import { shortDriverPath } from '../driverName'
import { computed, onMounted, onUnmounted, reactive, ref, shallowRef, watch } from 'vue'
import { api, downloadApi, unwrapArray, type JsonRecord } from '../api'
import EntityLookup, { type LookupEntity } from './EntityLookup.vue'
import PreviewPlayer from './PreviewPlayer.vue'
import {
  buildChannelListParams,
  createLatestRequestGate,
  pageSizeChangeAction,
} from '../composables/channelList'
import { channelFormPayload } from '../composables/channelForm'

type Column = {
  key: string
  label: string
  compact?: boolean
}

const columns: Column[] = [
  { key: 'is_enabled', label: '有効', compact: true },
  { key: 'channel_name', label: '名称', compact: true },
  { key: 'nid', label: 'NID', compact: true },
  { key: 'sid', label: 'SID', compact: true },
  { key: 'tsid', label: 'TSID' },
  { key: 'band_type', label: 'バンド' },
  { key: 'terrestrial_region', label: '地域' },
  { key: 'network_name', label: 'ネットワーク' },
  { key: 'bon_driver_path', label: 'BonDriver' },
  { key: 'bon_space', label: 'BonSpace' },
  { key: 'bon_channel', label: 'BonChannel' },
  { key: 'priority', label: '優先度', compact: true },
  { key: 'id', label: 'ID' },
  { key: 'raw_name', label: 'raw名' },
  { key: 'manual_sheet', label: '枝番' },
  { key: 'physical_ch', label: '物理CH' },
  { key: 'remote_control_key', label: 'リモコン' },
  { key: 'service_type', label: 'サービス種別' },
  { key: 'failure_count', label: '失敗回数' },
  { key: 'scan_time', label: 'スキャン日時' },
  { key: 'last_seen', label: '最終確認' },
  { key: 'created_at', label: '登録日時' },
  { key: 'updated_at', label: '更新日時' },
]

const defaultKeys = columns.slice(0, 12).map((column) => column.key)
const rows = shallowRef<JsonRecord[]>([])
const drivers = ref<LookupEntity[]>([])
const query = ref('')
const error = ref('')
const message = ref('')
const loading = ref(false)
const editing = ref<number | null>(null)
const editMode = ref(false)
const importFile = ref<HTMLInputElement | null>(null)
const selected = ref<number[]>([])
const bulkPriority = ref<number | null>(null)
const bulkEnabled = ref('')
const bulkDelete = ref(false)
const sortKey = ref('channel_name')
const descending = ref(false)
const sortKey2 = ref('')
const descending2 = ref(false)
const sortKey3 = ref('')
const descending3 = ref(false)
const compactViewport = ref(false)
// 狭い画面では compact 指定の主要列だけに絞る(トグルで全列表示に戻せる)。
const compactColumnsOnly = ref(true)
let media: MediaQueryList | null = null
let mediaHandler: (() => void) | null = null
const previewRow = ref<JsonRecord | null>(null)
const previewSid = computed<string | number>(() => {
  const value = previewRow.value?.sid
  return typeof value === 'number' || typeof value === 'string' ? value : ''
})
const previewNid = computed<string | number | null>(() => {
  const value = previewRow.value?.nid
  return typeof value === 'number' || typeof value === 'string' ? value : null
})
function openPreview(row: JsonRecord) {
  if (row.sid == null) return
  previewRow.value = row
}
function closePreview() {
  previewRow.value = null
}
function onPreviewKeydown(event: KeyboardEvent) {
  if (event.key === 'Escape') closePreview()
}

const savedColumns = localStorage.getItem('channelColumns')
function initialColumns(): string[] {
  if (!savedColumns) return defaultKeys
  try {
    const parsed = JSON.parse(savedColumns)
    if (Array.isArray(parsed)) {
      const valid = parsed.filter(
        (key): key is string =>
          typeof key === 'string' && columns.some((column) => column.key === key),
      )
      if (valid.length) return valid
    }
  } catch {
    localStorage.removeItem('channelColumns')
  }
  return defaultKeys
}
const visibleKeys = ref<string[]>(initialColumns())

const form = reactive({
  bon_driver_id: 0,
  nid: 0,
  sid: 0,
  tsid: 0,
  channel_name: '',
  bon_space: null as number | null,
  bon_channel: null as number | null,
  priority: 0,
  is_enabled: true,
})

/**
 * 絞り込み入力のデバウンス。1600行規模では1打鍵ごとに再フィルタ・再ソート・再描画が
 * 走ると入力自体が詰まるため、打ち終わってから適用する。
 */
const appliedQuery = ref('')
let queryTimer: ReturnType<typeof setTimeout> | null = null
watch(query, (value) => {
  if (queryTimer) clearTimeout(queryTimer)
  queryTimer = setTimeout(() => {
    appliedQuery.value = value
    queryTimer = null
  }, 300)
})

const pageSizeOptions = [50, 100, 200, 500]
const savedPageSize = Number(localStorage.getItem('channelPageSize'))
const pageSize = ref(pageSizeOptions.includes(savedPageSize) ? savedPageSize : 100)
const page = ref(1)
const total = ref(0)
const totalPages = computed(() => Math.max(1, Math.ceil(total.value / pageSize.value)))
const channelLoadGate = createLatestRequestGate()
const pageRows = computed(() => rows.value)
const sorted = computed(() => rows.value)
const rangeStart = computed(() => (total.value ? (page.value - 1) * pageSize.value + 1 : 0))
const rangeEnd = computed(() => Math.min(rangeStart.value + rows.value.length - 1, total.value))
watch([appliedQuery, sortKey, descending, sortKey2, descending2, sortKey3, descending3], () => {
  page.value = 1
  void load()
})
watch(pageSize, (value) => {
  const action = pageSizeChangeAction(page.value)
  page.value = action.page
  localStorage.setItem('channelPageSize', String(value))
  if (action.reload) void load()
})
watch(page, () => void load())
watch(totalPages, (value) => {
  if (page.value > value) page.value = value
})
function goToPage(next: number) {
  page.value = Math.min(Math.max(1, next), totalPages.value)
}

const visibleColumns = computed(() => {
  const selectedKeys = new Set(visibleKeys.value)
  const chosen = columns.filter((column) => selectedKeys.has(column.key))
  if (!compactViewport.value || !compactColumnsOnly.value) return chosen
  const compact = chosen.filter((column) => column.compact)
  return compact.length ? compact : chosen.slice(0, 4)
})

// selected を配列のまま includes すると 全行×選択数 になるため Set で引く。
const selectedIds = computed(() => new Set(selected.value))
const allSelected = computed(
  () =>
    sorted.value.length > 0 && sorted.value.every((row) => selectedIds.value.has(Number(row.id))),
)

async function load() {
  const request = channelLoadGate.begin()
  loading.value = true
  try {
    const params = buildChannelListParams({
      page: page.value,
      pageSize: pageSize.value,
      query: appliedQuery.value,
      sorts: [
        { key: sortKey.value, descending: descending.value },
        { key: sortKey2.value, descending: descending2.value },
        { key: sortKey3.value, descending: descending3.value },
      ],
    })
    const [channelResponse, driverResponse] = await Promise.all([
      api<JsonRecord>(`/channels?${params.toString()}`),
      api<JsonRecord>('/bondrivers'),
    ])
    if (!channelLoadGate.isCurrent(request)) return
    rows.value = unwrapArray(channelResponse, ['channels'])
    total.value = Number(channelResponse.total ?? channelResponse.count ?? rows.value.length)
    const driverRows = unwrapArray(driverResponse, ['bondrivers', 'tuners'])
    drivers.value = driverRows.map((driver) => ({
      id: Number(driver.id),
      name: String(
        driver.display_name ?? driver.driver_name ?? driver.dll_path ?? `Driver ${driver.id}`,
      ),
      description: String(driver.dll_path ?? ''),
      secondary: 'ローカル',
    }))
    const knownIds = new Set(rows.value.map((row) => Number(row.id)))
    selected.value = selected.value.filter((id) => knownIds.has(id))
    error.value = ''
  } catch (cause) {
    if (channelLoadGate.isCurrent(request)) {
      error.value = cause instanceof Error ? cause.message : String(cause)
    }
  } finally {
    if (channelLoadGate.isCurrent(request)) loading.value = false
  }
}

function startCreate() {
  editMode.value = true
  reset()
}
function reset() {
  editing.value = null
  Object.assign(form, {
    bon_driver_id: 0,
    nid: 0,
    sid: 0,
    tsid: 0,
    channel_name: '',
    bon_space: null,
    bon_channel: null,
    priority: 0,
    is_enabled: true,
  })
}

async function edit(row: JsonRecord) {
  editing.value = Number(row.id)
  editMode.value = true
  for (const key of Object.keys(form)) {
    const value = row[key]
    if (value !== undefined) (form as Record<string, unknown>)[key] = value
  }
  // 一覧に値が無い行で前回編集の BonSpace/BonChannel を引き継がない。
  // undefined のまま送信すると JSON から省かれ、サーバー側で既存値を変えない。
  for (const key of ['bon_space', 'bon_channel'] as const) {
    if (row[key] === undefined) (form as Record<string, unknown>)[key] = undefined
  }
  try {
    const response = await api<JsonRecord>(`/channels/${String(row.id)}/candidate-tuners`)
    const candidates = unwrapArray(response, ['tuners'])
    drivers.value = candidates.map((driver) => ({
      id: Number(driver.id),
      name: String(driver.name ?? `Tuner ${driver.id}`),
      description: String(driver.description ?? ''),
      secondary: String(driver.secondary ?? ''),
    }))
    if (!drivers.value.length && response.reason)
      error.value = '対応する受信帯域のチューナーがありません'
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  }
  requestAnimationFrame(() =>
    document.getElementById('channel-form')?.scrollIntoView({ behavior: 'smooth' }),
  )
}

async function save() {
  try {
    const path = editing.value ? `/channel/${editing.value}` : '/channel'
    await api(path, { method: 'POST', body: JSON.stringify(channelFormPayload(form)) })
    message.value = editing.value ? 'チャンネルを更新しました' : 'チャンネルを登録しました'
    reset()
    await load()
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  }
}

async function remove(id: unknown) {
  if (!confirm('チャンネルを削除しますか？')) return
  try {
    await api(`/channel/${id}`, { method: 'DELETE' })
    message.value = 'チャンネルを削除しました'
    await load()
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  }
}

async function toggle(row: JsonRecord) {
  try {
    await api(`/channel/${row.id}/toggle`, {
      method: 'POST',
      body: JSON.stringify({ enabled: !row.is_enabled }),
    })
    await load()
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  }
}

async function importCsv(event: Event) {
  const input = event.target as HTMLInputElement
  const file = input.files?.[0]
  if (!file) return
  try {
    const result = await api<JsonRecord>('/channels/import', {
      method: 'POST',
      headers: { 'Content-Type': 'text/csv; charset=utf-8' },
      body: await file.text(),
    })
    const inserted = Number(result.inserted ?? 0)
    const updated = Number(result.updated ?? 0)
    const errors = Array.isArray(result.errors) ? result.errors : []
    message.value = `${inserted}件登録、${updated}件更新${errors.length ? `、${errors.length}件エラー` : ''}`
    if (errors.length) error.value = errors.map(String).join('\n')
    await load()
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  } finally {
    input.value = ''
  }
}

async function exportCsv() {
  try {
    await downloadApi('/channels/export', 'channels.csv')
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  }
}

async function applyBulk() {
  if (!selected.value.length) return
  if (bulkDelete.value && !confirm(`${selected.value.length}件を削除しますか？`)) return
  const payload = selected.value.map((id) => ({
    id,
    priority: bulkPriority.value ?? undefined,
    is_enabled: bulkEnabled.value === '' ? undefined : bulkEnabled.value === 'true',
    deleted: bulkDelete.value || undefined,
  }))
  try {
    await api('/channels/batch', { method: 'POST', body: JSON.stringify(payload) })
    message.value = `${selected.value.length}件を一括更新しました`
    selected.value = []
    bulkPriority.value = null
    bulkEnabled.value = ''
    bulkDelete.value = false
    await load()
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  }
}

function toggleAll() {
  if (allSelected.value) {
    const visibleIds = new Set(sorted.value.map((row) => Number(row.id)))
    selected.value = selected.value.filter((id) => !visibleIds.has(id))
  } else {
    selected.value = Array.from(
      new Set([...selected.value, ...sorted.value.map((row) => Number(row.id))]),
    )
  }
}

function sort(column: string) {
  if (sortKey.value === column) descending.value = !descending.value
  else {
    sortKey.value = column
    descending.value = false
  }
}

function setColumn(key: string, checked: boolean) {
  const next = new Set(visibleKeys.value)
  if (checked) next.add(key)
  else next.delete(key)
  visibleKeys.value = columns.map((column) => column.key).filter((column) => next.has(column))
  localStorage.setItem('channelColumns', JSON.stringify(visibleKeys.value))
}

function resetColumns() {
  visibleKeys.value = defaultKeys
  localStorage.removeItem('channelColumns')
}

/**
 * Per-row logo fallback state: 'own' (try /logos/{nid}_{sid}.png, the default),
 * 'main' (own failed; try the group's main-sid logo instead), 'hidden' (both failed,
 * or the row is its own group's main so there is nothing left to fall back to).
 * Keyed by row id so re-sorts/re-renders don't reset an already-failed lookup.
 */
const logoFallback = reactive(new Map<string, 'own' | 'main' | 'hidden'>())

/** Lowest sid per (nid, tsid) group — the "main channel" whose logo subs fall back to. */
const mainSidByGroup = computed(() => {
  const map = new Map<string, number>()
  for (const row of rows.value) {
    const nid = Number(row.nid)
    const tsid = Number(row.tsid)
    const sid = Number(row.sid)
    if (!Number.isFinite(nid) || !Number.isFinite(tsid) || !Number.isFinite(sid)) continue
    const key = `${nid}:${tsid}`
    const current = map.get(key)
    if (current === undefined || sid < current) map.set(key, sid)
  }
  return map
})

function logoSrc(row: JsonRecord): string {
  const nid = Number(row.nid)
  const sid = Number(row.sid)
  const tsid = Number(row.tsid)
  if (!Number.isFinite(nid) || !Number.isFinite(sid)) return ''
  const state = logoFallback.get(String(row.id)) ?? 'own'
  if (state === 'own') return `/logos/${nid}_${sid}.png`
  if (state === 'main' && Number.isFinite(tsid)) {
    const mainSid = mainSidByGroup.value.get(`${nid}:${tsid}`)
    if (mainSid !== undefined && mainSid !== sid) return `/logos/${nid}_${mainSid}.png`
  }
  return ''
}

function onLogoError(row: JsonRecord) {
  const id = String(row.id)
  const state = logoFallback.get(id) ?? 'own'
  logoFallback.set(id, state === 'own' ? 'main' : 'hidden')
}

function display(row: JsonRecord, key: string): string {
  const value = row[key]
  if (value === null || value === undefined || value === '') return '—'
  if (['scan_time', 'last_seen', 'created_at', 'updated_at'].includes(key)) {
    const seconds = Number(value)
    return seconds > 0 ? new Date(seconds * 1000).toLocaleString('ja-JP') : '—'
  }
  if (key === 'service_type') {
    const number = Number(value)
    const labels: Record<number, string> = {
      1: 'TV',
      2: '音声',
      161: '臨時',
      165: 'プロモ',
      192: 'データ',
    }
    return labels[number] ?? `0x${number.toString(16).toUpperCase()}`
  }
  if (key === 'bon_driver_path') return shortDriverPath(String(value))
  if (Array.isArray(value)) return value.map(String).join(', ')
  return typeof value === 'object' ? JSON.stringify(value) : String(value)
}

onMounted(() => {
  media = window.matchMedia('(max-width: 1100px)')
  mediaHandler = () => (compactViewport.value = media?.matches ?? false)
  mediaHandler()
  media.addEventListener('change', mediaHandler)
  window.addEventListener('keydown', onPreviewKeydown)
  void load()
})

onUnmounted(() => {
  // 無名関数を渡していたため今まで解除できていなかった。同じ参照を渡す。
  if (media && mediaHandler) media.removeEventListener('change', mediaHandler)
  window.removeEventListener('keydown', onPreviewKeydown)
  if (queryTimer) clearTimeout(queryTimer)
})
</script>

<template>
  <section class="view">
    <div class="view-heading">
      <div>
        <h2>チャンネル</h2>
        <p>検索・ソート・表示列・登録・編集・一括更新・CSV入出力</p>
      </div>
      <div class="actions">
        <input
          ref="importFile"
          class="visually-hidden"
          type="file"
          accept=".csv,text/csv"
          @change="importCsv"
        />
        <button class="button secondary" @click="importFile?.click()">CSV読込</button>
        <button class="button secondary" @click="exportCsv">CSV出力</button>
        <button
          class="button secondary"
          @click="editMode = !editMode"
          v-text="editMode ? '編集を閉じる' : '編集モード'"
        />
        <button class="button" @click="startCreate()">新規</button>
      </div>
    </div>

    <div class="channel-toolbar">
      <label class="search">
        <span>絞り込み</span>
        <input v-model="query" type="search" placeholder="名称、NID、SID、地域など" />
      </label>
      <label class="mobile-sort">
        <span>並び替え（第1キー）</span>
        <select v-model="sortKey">
          <option
            v-for="column in columns"
            :key="column.key"
            :value="column.key"
            v-text="column.label"
          />
        </select>
        <button
          class="button small secondary"
          @click="descending = !descending"
          v-text="descending ? '降順' : '昇順'"
        />
      </label>
      <label class="mobile-sort">
        <span>第2キー</span>
        <select v-model="sortKey2">
          <option value="">なし</option>
          <option
            v-for="column in columns"
            :key="column.key"
            :value="column.key"
            v-text="column.label"
          />
        </select>
        <button
          class="button small secondary"
          :disabled="!sortKey2"
          @click="descending2 = !descending2"
          v-text="descending2 ? '降順' : '昇順'"
        />
      </label>
      <label class="mobile-sort">
        <span>第3キー</span>
        <select v-model="sortKey3">
          <option value="">なし</option>
          <option
            v-for="column in columns"
            :key="column.key"
            :value="column.key"
            v-text="column.label"
          />
        </select>
        <button
          class="button small secondary"
          :disabled="!sortKey3"
          @click="descending3 = !descending3"
          v-text="descending3 ? '降順' : '昇順'"
        />
      </label>
      <details class="column-picker">
        <summary><span v-text="`表示列を調整（${visibleColumns.length}列）`" /></summary>
        <div class="column-options">
          <label v-for="column in columns" :key="column.key" class="check compact-check">
            <input
              type="checkbox"
              :checked="visibleKeys.includes(column.key)"
              @change="setColumn(column.key, ($event.target as HTMLInputElement).checked)"
            />
            <span v-text="column.label" />
          </label>
        </div>
        <button class="button small secondary" @click="resetColumns">既定に戻す</button>
      </details>
      <label v-if="compactViewport" class="check compact-check">
        <input v-model="compactColumnsOnly" type="checkbox" />
        狭い画面では主要列だけ表示
      </label>
    </div>

    <p v-if="message" class="notice success" aria-live="polite" v-text="message" />
    <p v-if="error" class="notice error preserve-lines" role="alert" v-text="error" />

    <div v-if="editMode" class="bulk-bar">
      <strong v-text="`${selected.length}件を選択`" />
      <label>優先度 <input v-model.number="bulkPriority" type="number" /></label>
      <label>
        有効
        <select v-model="bulkEnabled">
          <option value="">変更なし</option>
          <option value="true">有効</option>
          <option value="false">無効</option>
        </select>
      </label>
      <label class="check compact-check">
        <input v-model="bulkDelete" type="checkbox" />削除
      </label>
      <button class="button small" :disabled="!selected.length" @click="applyBulk">一括更新</button>
    </div>

    <div :class="['split', 'wide', { 'without-panel': !editMode }]">
      <div class="channel-list">
        <div class="table-region" role="region" aria-label="チャンネル一覧" tabindex="0">
          <table class="data-table channel-table">
            <thead>
              <tr>
                <th v-if="editMode">
                  <input
                    type="checkbox"
                    :checked="allSelected"
                    aria-label="絞り込み結果のチャンネルをすべて選択"
                    @change="toggleAll"
                  />
                </th>
                <th aria-label="プレビュー" />
                <th v-for="column in visibleColumns" :key="column.key">
                  <button class="sort-button" @click="sort(column.key)">
                    <span v-text="column.label" />
                    <span
                      aria-hidden="true"
                      v-text="sortKey === column.key ? (descending ? '↓' : '↑') : '↕'"
                    />
                  </button>
                </th>
                <th v-if="editMode">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="loading">
                <td :colspan="visibleColumns.length + (editMode ? 3 : 2)" class="loading-state">
                  読み込み中…
                </td>
              </tr>
              <tr v-for="row in pageRows" :key="String(row.id)">
                <td v-if="editMode" data-label="選択">
                  <input
                    v-model="selected"
                    type="checkbox"
                    :value="Number(row.id)"
                    :aria-label="`${String(row.channel_name ?? row.id)}を選択`"
                  />
                </td>
                <td data-label="プレビュー">
                  <button
                    class="button small secondary preview-button"
                    :disabled="row.sid == null || !row.is_enabled"
                    :title="
                      row.sid == null
                        ? 'SID不明のためプレビューできません'
                        : row.is_enabled
                          ? 'ブラウザでプレビュー再生'
                          : '無効チャンネルはプレビューできません'
                    "
                    :aria-label="`${String(row.channel_name ?? row.id)}をプレビュー`"
                    @click="openPreview(row)"
                  >
                    ▶
                  </button>
                </td>
                <td v-for="column in visibleColumns" :key="column.key" :data-label="column.label">
                  <button
                    v-if="column.key === 'is_enabled'"
                    class="status-button"
                    :aria-label="`${String(row.channel_name ?? row.id)}を${row.is_enabled ? '無効' : '有効'}にする`"
                    @click="toggle(row)"
                    v-text="row.is_enabled ? '有効' : '無効'"
                  />
                  <span v-else-if="column.key === 'channel_name'" class="channel-name-cell">
                    <img
                      v-if="logoSrc(row)"
                      :src="logoSrc(row)"
                      class="channel-logo"
                      alt=""
                      loading="lazy"
                      @error="onLogoError(row)"
                    />
                    <span v-text="display(row, column.key)" />
                  </span>
                  <span
                    v-else
                    :title="String(row[column.key] ?? '')"
                    v-text="display(row, column.key)"
                  />
                </td>
                <td v-if="editMode" data-label="操作">
                  <div class="actions">
                    <button class="button small secondary" @click="edit(row)">編集</button>
                    <button class="button small danger" @click="remove(row.id)">削除</button>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
          <p v-if="!loading && !sorted.length" class="empty-state">
            該当するチャンネルはありません
          </p>
        </div>
        <div v-if="total" class="channel-pager">
          <span
            class="pager-status"
            v-text="`${rangeStart}〜${rangeEnd}件目 / 全${sorted.length}件`"
          />
          <div class="pager-controls">
            <button
              class="button small secondary"
              :disabled="page <= 1"
              aria-label="最初のページ"
              @click="goToPage(1)"
            >
              «
            </button>
            <button
              class="button small secondary"
              :disabled="page <= 1"
              @click="goToPage(page - 1)"
            >
              前へ
            </button>
            <span class="pager-position" v-text="`${page} / ${totalPages}`" />
            <button
              class="button small secondary"
              :disabled="page >= totalPages"
              @click="goToPage(page + 1)"
            >
              次へ
            </button>
            <button
              class="button small secondary"
              :disabled="page >= totalPages"
              aria-label="最後のページ"
              @click="goToPage(totalPages)"
            >
              »
            </button>
          </div>
          <label class="pager-size">
            <span>表示件数</span>
            <select v-model.number="pageSize">
              <option
                v-for="size in pageSizeOptions"
                :key="size"
                :value="size"
                v-text="`${size}件`"
              />
            </select>
          </label>
        </div>
      </div>

      <form v-if="editMode" id="channel-form" class="panel" @submit.prevent="save">
        <h3 v-text="editing ? 'チャンネル編集' : 'チャンネル登録'" />
        <EntityLookup
          v-model="form.bon_driver_id"
          :entities="drivers"
          label="チューナー"
          placeholder="名前・パスで検索"
        />
        <div class="form-grid">
          <label class="field"
            ><span>NID</span
            ><input v-model.number="form.nid" type="number" min="0" max="65535" required
          /></label>
          <label class="field"
            ><span>SID</span
            ><input v-model.number="form.sid" type="number" min="0" max="65535" required
          /></label>
          <label class="field"
            ><span>TSID</span
            ><input v-model.number="form.tsid" type="number" min="0" max="65535" required
          /></label>
        </div>
        <label class="field"><span>名称</span><input v-model="form.channel_name" /></label>
        <div class="form-grid two-columns">
          <label class="field"
            ><span>BonSpace</span><input v-model.number="form.bon_space" type="number" min="0"
          /></label>
          <label class="field"
            ><span>BonChannel</span><input v-model.number="form.bon_channel" type="number" min="0"
          /></label>
        </div>
        <label class="field"
          ><span>優先度</span><input v-model.number="form.priority" type="number"
        /></label>
        <label class="check"><input v-model="form.is_enabled" type="checkbox" />有効</label>
        <div class="actions">
          <button class="button" type="submit">保存</button>
          <button class="button secondary" type="button" @click="reset">リセット</button>
        </div>
      </form>
    </div>

    <div v-if="previewRow" class="dialog-backdrop" @click.self="closePreview">
      <section
        class="dialog preview-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="channel-preview-player-title"
      >
        <div class="view-heading">
          <div>
            <h2 id="channel-preview-player-title">ブラウザプレビュー</h2>
            <p
              class="muted"
              v-text="`${String(previewRow.channel_name ?? '—')}（SID ${String(previewRow.sid)}）`"
            />
          </div>
          <button class="button secondary" @click="closePreview">閉じる</button>
        </div>
        <PreviewPlayer
          :key="`${previewNid}-${previewSid}`"
          :initial-sid="previewSid"
          :initial-nid="previewNid"
        />
      </section>
    </div>
  </section>
</template>

<style scoped>
.channel-list {
  min-width: 0;
}

.channel-pager {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 12px;
  margin-top: 12px;
  padding: 10px 12px;
  background: var(--soft);
  border: 1px solid var(--border);
  border-radius: 8px;
}

.pager-status {
  color: var(--muted);
}

.pager-controls {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}

.pager-position {
  min-width: 5ch;
  text-align: center;
}

.pager-size {
  display: flex;
  align-items: center;
  gap: 6px;
  margin-left: auto;
}

.pager-size select {
  min-height: 36px;
  padding: 4px 8px;
  color: var(--text);
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 6px;
}

@media (max-width: 700px) {
  .channel-pager {
    flex-direction: column;
    align-items: stretch;
  }

  .pager-controls {
    justify-content: space-between;
  }

  .pager-controls .button {
    min-height: 44px;
  }

  .pager-size {
    margin-left: 0;
    justify-content: space-between;
  }

  .pager-size select {
    min-height: 44px;
  }
}
</style>
