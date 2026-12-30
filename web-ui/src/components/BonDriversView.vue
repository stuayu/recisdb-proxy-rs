<script setup lang="ts">
import { shortDriverPath } from '../driverName'
import { onMounted, ref } from 'vue'
import { api, unwrapArray, type JsonRecord } from '../api'
import { useColumnVisibility, type ColumnDef } from '../columns'
import ColumnPicker from './ColumnPicker.vue'
import BonDriverEditor from './BonDriverEditor.vue'
import { isBondPath } from '../composables/bondPath'
const rankingColumns: ColumnDef[] = [
  { key: 'driver', label: 'BonDriver' },
  { key: 'quality_score', label: '品質スコア' },
  { key: 'recent_drop_rate', label: '直近Drop率' },
  { key: 'total_sessions', label: '総セッション' },
]
const {
  visibleKeys: rankingVisibleKeys,
  isVisible: rankingIsVisible,
  setColumn: rankingSetColumn,
  resetColumns: rankingResetColumns,
} = useColumnVisibility('columns:bondriver-ranking', () => rankingColumns)
const rows = ref<JsonRecord[]>([])
const ranking = ref<JsonRecord[]>([])
const error = ref('')
/** 開いている行。'new' と 'new-bond' は未登録の行。 */
const open = ref<number | 'new' | 'new-bond' | null>(null)

async function load() {
  try {
    const [drivers, rankingResult, tunerResult, clientResult] = await Promise.all([
      api<unknown>('/bondrivers'),
      api<unknown>('/bondrivers/ranking'),
      api<unknown>('/tuners'),
      api<unknown>('/clients'),
    ])
    const runtimeByPath = new Map<string, JsonRecord>(
      unwrapArray(tunerResult, ['tuners']).map((row) => [String(row.dll_path ?? ''), row]),
    )
    const users = new Map<string, number>()
    for (const client of unwrapArray(clientResult, ['clients'])) {
      const path = String(client.tuner_path ?? '')
      users.set(path, (users.get(path) ?? 0) + 1)
    }
    rows.value = unwrapArray(drivers, ['bondrivers']).map((row) => ({
      ...row,
      ...(runtimeByPath.get(String(row.dll_path ?? '')) ?? {}),
      // 実行時の情報で上書きされないよう、登録内容の id を保つ。
      id: row.id,
      users: users.get(String(row.dll_path ?? '')) ?? 0,
    }))
    ranking.value = unwrapArray(rankingResult, ['items', 'ranking', 'data'])
    error.value = ''
  } catch (e) {
    error.value = e instanceof Error ? e.message : String(e)
  }
}
function toggle(id: unknown) {
  open.value = open.value === Number(id) ? null : Number(id)
}
async function done() {
  open.value = null
  await load()
}
function title(row: JsonRecord): string {
  return shortDriverPath(String(row.driver_name || row.dll_path || '—'))
}
function kind(row: JsonRecord): string {
  if (isBondPath(String(row.dll_path ?? ''))) return '8K 合成'
  return row.stream_format === 'mmttlv' ? '4K' : 'TS'
}
function stopping(row: JsonRecord): number {
  return Number(row.stopping_readers ?? (row.state === 'Stopping' ? 1 : 0))
}
/** 利用できない・占有されている理由は必ず出す。 */
function statuses(row: JsonRecord): { text: string; tone: string }[] {
  const list: { text: string; tone: string }[] = []
  if (row.startup_state === 'starting')
    list.push({ text: `開始中（${Number(row.startup_elapsed_seconds ?? 0)}秒）`, tone: 'badge-scanning' })
  if (stopping(row) > 0) list.push({ text: `停止待ち（${stopping(row)}件）`, tone: 'badge-breaker-open' })
  if (row.is_scanning) list.push({ text: 'スキャン中', tone: 'badge-scanning' })
  if (row.breaker_state === 'open')
    list.push({
      text: `オープン失敗中${row.breaker_retry_in_secs ? `（あと${row.breaker_retry_in_secs}秒）` : ''}`,
      tone: 'badge-breaker-open',
    })
  else if (row.breaker_state === 'half_open') list.push({ text: '復旧確認中', tone: 'badge-degraded' })
  else if (row.breaker_state === 'degraded') list.push({ text: '動作が遅い', tone: 'badge-degraded' })
  return list
}
function rankedDriver(item: JsonRecord): JsonRecord {
  const value = item.driver
  return value && typeof value === 'object' && !Array.isArray(value) ? (value as JsonRecord) : {}
}
onMounted(load)
</script>
<template>
  <section class="view">
    <div class="view-heading">
      <div>
        <h2>BonDriver</h2>
        <p>チューナードライバーの登録・編集・スキャン</p>
      </div>
      <div class="actions">
        <button class="button" @click="open = 'new'">＋ 追加</button>
        <button class="button secondary" @click="open = 'new-bond'">＋ BS8K合成</button>
      </div>
    </div>
    <p v-if="error" class="notice error" v-text="error" />
    <ul class="driver-list">
      <li v-if="open === 'new' || open === 'new-bond'" class="driver-item open">
        <div class="driver-line">
          <div class="driver-name"><strong>{{ open === 'new' ? '新しい BonDriver' : '新しい BS8K 合成' }}</strong></div>
          <button class="button small secondary driver-toggle" @click="open = null">閉じる</button>
        </div>
        <BonDriverEditor :key="open" :driver="null" :bonded="open === 'new-bond'" @saved="done" />
      </li>
      <li v-for="row in rows" :key="String(row.id)" class="driver-item" :class="{ open: open === Number(row.id) }">
        <div class="driver-line">
          <div class="driver-name">
            <strong>{{ title(row) }}</strong>
            <small :title="String(row.dll_path ?? '')">{{ shortDriverPath(String(row.dll_path ?? '')) }}</small>
          </div>
          <span class="badge driver-kind">{{ kind(row) }}</span>
          <span class="driver-count">同時 {{ row.max_instances ?? 1 }}</span>
          <div class="driver-state">
            <span v-for="status in statuses(row)" :key="status.text" class="badge" :class="status.tone">{{ status.text }}</span>
            <span v-if="Number(row.users) > 0" class="driver-busy">使用中 {{ row.users }}</span>
            <span v-else-if="!statuses(row).length" class="driver-idle">● 待機中</span>
          </div>
          <button
            class="button small secondary driver-toggle"
            :aria-expanded="open === Number(row.id)"
            @click="toggle(row.id)"
          >{{ open === Number(row.id) ? '閉じる' : '編集' }}</button>
        </div>
        <BonDriverEditor v-if="open === Number(row.id)" :driver="row" :bonded="false" @saved="done" @deleted="done" />
      </li>
    </ul>
    <p v-if="!rows.length && !error" class="empty-state">BonDriver はまだ登録されていません</p>
    <details class="quality-panel">
      <summary>品質ランキング</summary>
      <ColumnPicker
        :columns="rankingColumns"
        :visible-keys="rankingVisibleKeys"
        @set="rankingSetColumn"
        @reset="rankingResetColumns"
      />
      <div class="table-region">
        <table v-if="ranking.length" class="data-table compact">
          <thead>
            <tr>
              <th v-if="rankingIsVisible('driver')">BonDriver</th>
              <th v-if="rankingIsVisible('quality_score')">品質スコア</th>
              <th v-if="rankingIsVisible('recent_drop_rate')">直近Drop率</th>
              <th v-if="rankingIsVisible('total_sessions')">総セッション</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="item in ranking" :key="String(rankedDriver(item).id ?? item.id)">
              <td
                v-if="rankingIsVisible('driver')"
                data-label="BonDriver"
                v-text="
                  shortDriverPath(String(rankedDriver(item).driver_name ?? rankedDriver(item).dll_path ?? '—'))
                "
              />
              <td
                v-if="rankingIsVisible('quality_score')"
                data-label="品質スコア"
                v-text="item.quality_score == null ? '—' : Number(item.quality_score).toFixed(2)"
              />
              <td
                v-if="rankingIsVisible('recent_drop_rate')"
                data-label="直近Drop率"
                v-text="item.recent_drop_rate == null ? '—' : `${Number(item.recent_drop_rate).toFixed(3)}%`"
              />
              <td
                v-if="rankingIsVisible('total_sessions')"
                data-label="総セッション"
                v-text="String(item.total_sessions ?? 0)"
              />
            </tr>
          </tbody>
        </table>
        <p v-else class="empty-state">品質データはまだありません</p>
      </div>
    </details>
  </section>
</template>
