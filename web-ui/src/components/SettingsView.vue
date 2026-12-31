<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { vAutosize } from '../composables/autosize'
import { api, type JsonRecord } from '../api'
import { boncaslinkNetworkReaderPayload } from '../composables/boncaslinkSettings'
import { latestScanCompletedAt } from '../composables/useEpgEvents'

const tabs = [
  { id: 'epg', label: '番組表', short: '番組表' },
  { id: 'preview', label: 'ブラウザー視聴', short: '視聴' },
  { id: 'tuner', label: '選局と録画', short: '選局' },
  { id: 'scan', label: 'チャンネルスキャン', short: 'スキャン' },
  { id: 'bcas', label: 'B-CAS', short: 'B-CAS' },
  { id: 'encode', label: '再エンコード', short: '再エンコード' },
  { id: 'log', label: 'ログ', short: 'ログ' },
  { id: 'history', label: 'セッション履歴', short: '履歴' },
  { id: 'server', label: 'サーバーと更新', short: 'サーバー' },
] as const
type TabId = (typeof tabs)[number]['id']
const EPG = '/settings/epg'
/** 共通の読み込み・保存を使うタブと、その API。 */
const tabEndpoint: Partial<Record<TabId, string>> = {
  epg: EPG,
  preview: '/preview-config',
  tuner: '/tuner-config',
  scan: '/scan-config',
  encode: '/tsreplace-config',
  log: '/log-config',
  history: '/session-history-config',
}
const tab = ref<TabId>('epg')
const configs = reactive<Record<string, JsonRecord>>({})
/** 読み込んだ時点の内容。変更の有無と、未保存の入力を上書きしないために使う。 */
const snapshots = reactive<Record<string, string>>({})
const epg = computed<JsonRecord>(() => configs[EPG] ?? {})
const message = ref('')
const error = ref('')
const saving = ref(false)
const guideDefaultRegion = ref<string | null>(null)
const guideRegions = ref<JsonRecord[]>([])
const guideSnapshot = ref<string | null>(null)
const presetSnapshot = ref<number | null>(null)
const epgPresets = ref<JsonRecord[]>([])
const selectedEpgPreset = ref<number | null>(null)
const epgEffective = ref<JsonRecord | null>(null)
const epgEffectiveConfig = computed<JsonRecord>(() => (epgEffective.value?.effective as JsonRecord) ?? {})
const epgStatus = ref<JsonRecord | null>(null)
const editingPreset = ref<JsonRecord | null>(null)
const creatingPreset = ref(false)
const presetGroups = [
  { label: '基本', keys: ['enabled', 'target_refresh_secs', 'max_stale_secs', 'min_future_coverage_hours', 'target_future_coverage_hours'] },
  { label: 'チューナー', keys: ['prefer_local'] },
  { label: '負荷', keys: ['cpu_soft_limit_percent', 'cpu_hard_limit_percent'] },
  { label: 'リモート', keys: ['allow_remote', 'remote_prefer_metadata_execution', 'remote_allow_ts_transport'] },
  { label: '詳細', keys: ['min_dwell_secs', 'normal_dwell_secs', 'max_dwell_secs', 'idle_section_timeout_secs'] },
] as const
const presetLabels: Record<string, string> = {
  enabled: '有効', target_refresh_secs: '更新間隔(秒)', max_stale_secs: '最大古さ(秒)',
  min_future_coverage_hours: '最低coverage(時間)', target_future_coverage_hours: '目標coverage(時間)',
  prefer_local: 'ローカル優先',
  cpu_soft_limit_percent: 'CPU延期上限(%)', cpu_hard_limit_percent: 'CPU中断上限(%)', allow_remote: 'リモート許可',
  remote_prefer_metadata_execution: 'リモート解析優先', remote_allow_ts_transport: 'TS転送許可',
  min_dwell_secs: '最小滞在(秒)', normal_dwell_secs: '通常滞在(秒)', max_dwell_secs: '最大滞在(秒)', idle_section_timeout_secs: '無受信タイムアウト(秒)',
}
const presetSettingKeys = presetGroups.flatMap((group) => [...group.keys])
const epgReasonLabels: Record<string, string> = {
  scheduled: '取得を開始しました', scan_failed: 'EPG取得に失敗しました',
  disabled: 'EPG自動取得が無効です', not_due: '更新時刻にはまだ達していません',
  no_tuner_available: '利用可能なチューナーがありません', cpu_soft_limit: 'CPU負荷が設定値を超過しました',
  cpu_hard_limit: 'CPU負荷が高いため取得を中断しました', backoff: '前回の失敗後の待機中です',
  preempted_by_record: '録画を優先して取得を延期しました', preempted_by_view: '視聴を優先して取得を延期しました',
  no_compatible_tuner: '対応する受信帯域のチューナーがありません',
  auto_tuner_scan_disabled: 'チューナーの自動起動がOFFのため、視聴・録画中とペアノードからの同期でだけ更新します',
  mux_lease_unavailable: '他のノードが同じ系統を取得中です',
  remote_metadata_failed: 'リモートノードでの取得に失敗しました',
  remote_ts_failed: 'リモートノードからのTS取得に失敗しました',
}
function epgReasonLabel(value: unknown): string {
  if (value && typeof value === 'object') {
    const reason = value as JsonRecord
    const code = String(reason.code ?? '')
    return epgReasonLabels[code] ?? '取得理由を確認できません（未知の理由コード）'
  }
  return value == null ? '—' : '取得理由を確認できません（不正な理由データ）'
}
function epgReasonNetworkText(value: unknown): string {
  if (!value || typeof value !== 'object') return '系統を確認できません'
  const reason = value as JsonRecord
  const networkId = Number(reason.networkId)
  const tsid = Number(reason.tsid)
  const label = typeof reason.label === 'string' && reason.label.length > 0
    ? reason.label
    : `NID ${networkId} / TSID ${tsid}`
  const tuner = reason.tunerId !== null && reason.tunerId !== undefined ? `チューナー#${reason.tunerId}` : ''
  const node = typeof reason.nodeId === 'string' && reason.nodeId ? reason.nodeId : ''
  const source = [tuner, node].filter(Boolean).join(' / ')
  return `${label} (${networkId}/${tsid})${source ? ` ${source}` : ''}`
}
const epgReasonList = computed(() => {
  const values = epgStatus.value?.reasons
  return Array.isArray(values) ? values : epgStatus.value?.reason ? [epgStatus.value.reason] : []
})
const epgReasonGroups = computed(() => {
  const groups = new Map<string, { code: string; count: number; reasons: unknown[] }>()
  for (const reason of epgReasonList.value) {
    const code = reason && typeof reason === 'object' ? String((reason as JsonRecord).code ?? '') : ''
    const group = groups.get(code) ?? { code, count: 0, reasons: [] }
    group.count = Math.max(group.count, Number((reason as JsonRecord)?.count) || 0)
    group.reasons.push(reason)
    groups.set(code, group)
  }
  return [...groups.values()]
})
function formatEpoch(value: unknown): string {
  return typeof value === 'number'
    ? new Date(value * 1000).toLocaleString('ja-JP', { dateStyle: 'short', timeStyle: 'short' })
    : '—'
}
function epgStateValue(key: string): unknown {
  const state = epgStatus.value?.state
  return state && typeof state === 'object' ? (state as JsonRecord)[key] : null
}
const protectedKeys = new Set([
  'command_path',
  'preprocessor_path',
  'env_override',
  'effective_level',
])
const LOG_LEVELS = ['trace', 'debug', 'info', 'warn', 'error'] as const
function displayName(key: string) {
  const names: Record<string, string> = {
    check_interval_secs: '確認間隔（秒）',
    max_concurrent_scans: '同時スキャン数',
    scan_timeout_secs: 'スキャンタイムアウト（秒）',
    signal_lock_wait_ms: '信号ロック待機（ms）',
    ts_read_timeout_ms: 'TS読み取りタイムアウト（ms）',
    keep_alive_secs: 'チューナー維持時間（秒）',
    prewarm_enabled: 'プリウォームを有効化',
    prewarm_timeout_secs: 'プリウォーム時間（秒）',
    set_channel_retry_interval_ms: '選局再試行間隔（ms）',
    set_channel_retry_timeout_ms: '選局再試行タイムアウト（ms）',
    signal_poll_interval_ms: '信号ポーリング間隔（ms）',
    signal_wait_timeout_ms: '信号待機タイムアウト（ms）',
    min_hold_secs: 'チューナー最低保持時間（秒）',
    reject_cooldown_ms: '選局拒否クールダウン（ms）',
    no_data_timeout_secs: '無データ回収タイムアウト（秒）',
    prefill_view_ms: '視聴プリフィル（ms）',
    prefill_preview_ms: 'プレビュープリフィル（ms）',
    prefill_record_ms: '録画プリフィル（ms）',
    jitter_safety_factor: 'ジッター安全係数',
    enabled: '有効にする',
    arguments: 'エンコーダーの引数',
    read_timeout_ms: '読み取りの待ち時間（ms）',
    passthrough_on_error: '失敗したら無変換で続ける',
    max_concurrent_encoders: '同時にエンコードする数',
    preprocessor_arguments: '前処理の引数',
    command_path: '実行ファイル',
    preprocessor_path: '前処理プログラム',
    level: 'ログレベル',
    retention_days: 'ログを残す日数',
    effective_level: '現在適用中のレベル',
    env_override: 'RUST_LOG による上書き',
    ts_queue_record_ms: '送信バッファ 録画（ms）',
    ts_queue_view_ms: '送信バッファ 視聴（ms）',
    ts_queue_preview_ms: '送信バッファ ブラウザー（ms）',
  }
  return names[key] ?? key
}

type Field = { key: string; label: string; unit?: string; scale?: number }
const tunerBasics: Field[] = [
  { key: 'keep_alive_secs', label: '使い終わった後も開けておく', unit: '秒' },
  { key: 'prewarm_enabled', label: '次の局を先に準備する' },
  { key: 'prewarm_timeout_secs', label: '準備しておく時間', unit: '秒' },
  { key: 'no_data_timeout_secs', label: '映像が来ないとき切断', unit: '秒' },
]
const tunerBuffers: Field[] = [
  { key: 'prefill_record_ms', label: '録画', unit: '秒', scale: 1000 },
  { key: 'prefill_view_ms', label: '視聴', unit: '秒', scale: 1000 },
  { key: 'prefill_preview_ms', label: 'ブラウザー', unit: '秒', scale: 1000 },
]
const scanFields: Field[] = [
  { key: 'check_interval_secs', label: '確認間隔', unit: '秒' },
  { key: 'max_concurrent_scans', label: '同時スキャン数' },
  { key: 'scan_timeout_secs', label: 'スキャンの打ち切り', unit: '秒' },
  { key: 'signal_lock_wait_ms', label: '信号ロックの待ち時間', unit: 'ms' },
  { key: 'ts_read_timeout_ms', label: 'TS 読み取りの待ち時間', unit: '秒', scale: 1000 },
]
const encodeSwitches: Field[] = [
  { key: 'enabled', label: '配信を再エンコードする' },
  { key: 'passthrough_on_error', label: '失敗したら無変換で続ける' },
]
const encodeNumbers: Field[] = [
  { key: 'max_concurrent_encoders', label: '同時にエンコードする数' },
  { key: 'read_timeout_ms', label: '読み取りの待ち時間', unit: '秒', scale: 1000 },
]
const previewFields: Field[] = [
  { key: 'enabled', label: 'ブラウザーで視聴できるようにする' },
  { key: 'read_timeout_ms', label: '読み取りの待ち時間', unit: '秒', scale: 1000 },
]
const logFields: Field[] = [{ key: 'retention_days', label: 'ログを残す日数', unit: '日' }]
const historyFields: Field[] = [{ key: 'retention_days', label: '履歴を残す日数', unit: '日' }]
const argumentKeys = ['arguments', 'preprocessor_arguments']
const programKeys = ['command_path', 'preprocessor_path']

function values(endpoint: string): JsonRecord {
  return configs[endpoint] ?? {}
}
/** サーバーが返した項目だけを出す。 */
function present(endpoint: string, fields: Field[]): Field[] {
  return fields.filter((field) => field.key in values(endpoint))
}
/** 主な欄に出していない項目。増えた設定が画面から消えないようにする。 */
function others(endpoint: string, shown: Field[]): string[] {
  const done = new Set([...shown.map((field) => field.key), ...argumentKeys, ...programKeys])
  return Object.keys(values(endpoint)).filter((key) => !done.has(key) && !protectedKeys.has(key))
}
function numberValue(endpoint: string, field: Field): number {
  return Number(values(endpoint)[field.key]) / (field.scale ?? 1)
}
function setNumber(endpoint: string, key: string, event: Event, scale = 1) {
  const value = Number((event.target as HTMLInputElement).value) * scale
  configs[endpoint]![key] = scale === 1 ? value : Math.round(value)
}

function isDirty(endpoint: string): boolean {
  return endpoint in configs && JSON.stringify(configs[endpoint]) !== snapshots[endpoint]
}
const dirty = computed(() => {
  if (tab.value === 'bcas') return cardDirty.value || boncaslinkDirty.value
  const endpoint = tabEndpoint[tab.value]
  if (!endpoint) return false
  if (tab.value === 'epg')
    return (
      isDirty(EPG) ||
      selectedEpgPreset.value !== presetSnapshot.value ||
      guideDefaultRegion.value !== guideSnapshot.value
    )
  return isDirty(endpoint)
})

async function fetchConfig(endpoint: string) {
  const response = await api<JsonRecord>(endpoint)
  const value = response.config
  configs[endpoint] =
    value && typeof value === 'object' && !Array.isArray(value)
      ? { ...(value as JsonRecord) }
      : { ...response }
  snapshots[endpoint] = JSON.stringify(configs[endpoint])
}
async function loadEpg() {
  await fetchConfig(EPG)
  const [presets, status, effective, guide] = await Promise.all([
    api<JsonRecord>('/epg-presets'),
    api<JsonRecord>('/epg/status'),
    api<JsonRecord>('/epg-effective'),
    api<JsonRecord>('/guide-config'),
  ])
  epgPresets.value = Array.isArray(presets.presets) ? (presets.presets as JsonRecord[]) : []
  const chosen = configs[EPG]!.selected_preset_id
  selectedEpgPreset.value = typeof chosen === 'number' ? chosen : null
  presetSnapshot.value = selectedEpgPreset.value
  epgStatus.value = status
  epgEffective.value = effective
  guideDefaultRegion.value = guide.default_region == null ? null : String(guide.default_region)
  guideSnapshot.value = guideDefaultRegion.value
  guideRegions.value = Array.isArray(guide.regions) ? (guide.regions as JsonRecord[]) : []
}
async function load() {
  message.value = ''
  error.value = ''
  try {
    if (tab.value === 'bcas') await Promise.all([loadCardReaders(), loadBonCaslink()])
    else if (tab.value === 'server') await Promise.all([loadService(), loadTokenStatus()])
    else if (tab.value === 'epg') await loadEpg()
    else await fetchConfig(tabEndpoint[tab.value]!)
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  }
}
function selectTab(id: TabId) {
  tab.value = id
  // 未保存の入力があるタブは読み直さない。
  if (!dirty.value) void load()
}
function toggleEpgPreset(id: number, enabled: boolean) {
  selectedEpgPreset.value = enabled ? id : null
}
function onEpgPresetToggle(id: number, event: Event) {
  toggleEpgPreset(id, (event.target as HTMLInputElement).checked)
}
async function save() {
  saving.value = true
  message.value = ''
  error.value = ''
  try {
    if (tab.value === 'bcas') {
      if (cardDirty.value) await saveCardReader()
      if (boncaslinkDirty.value) await saveBonCaslink()
      return
    }
    const endpoint = tabEndpoint[tab.value]
    if (!endpoint) return
    if (tab.value === 'epg') {
      if (guideDefaultRegion.value !== guideSnapshot.value)
        await api('/guide-config', { method: 'POST', body: JSON.stringify({ default_region: guideDefaultRegion.value }) })
      configs[EPG]!.selected_preset_id = selectedEpgPreset.value
      await api(EPG, { method: 'PUT', body: JSON.stringify(configs[EPG]) })
    } else {
      const payload = Object.fromEntries(Object.entries(values(endpoint)).filter(([key]) => !protectedKeys.has(key)))
      await api(endpoint, { method: 'POST', body: JSON.stringify(payload) })
    }
    await load()
    message.value = '保存しました。'
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  } finally {
    saving.value = false
  }
}
async function duplicateEpgPreset(preset: JsonRecord) {
  try {
    const copy = Object.fromEntries(presetSettingKeys.map((key) => [key, preset[key] ?? null]))
    await api('/epg-presets', { method: 'POST', body: JSON.stringify({
      name: `${String(preset.name)}（コピー）`,
      description: preset.description ?? '',
      ...copy,
    }) })
    await loadEpg()
    message.value = 'プリセットを複製しました。'
  } catch (cause) { error.value = cause instanceof Error ? cause.message : String(cause) }
}
function editEpgPreset(preset: JsonRecord) {
  if (preset.is_system) return
  editingPreset.value = { ...preset }
}
function startCreateEpgPreset() {
  creatingPreset.value = true
  editingPreset.value = {
    name: '', description: '', enabled: true,
    ...Object.fromEntries(presetSettingKeys.filter((key) => key !== 'enabled').map((key) => [key, null])),
  }
}
function clearPresetValue(key: string) {
  if (editingPreset.value) editingPreset.value[key] = null
}
function updatePresetText(key: string, event: Event) {
  if (editingPreset.value) editingPreset.value[key] = (event.target as HTMLTextAreaElement).value
}
function updatePresetNumber(key: string, event: Event) {
  if (!editingPreset.value) return
  const value = (event.target as HTMLInputElement).value.trim()
  editingPreset.value[key] = value === '' ? null : Number(value)
}
function presetValue(value: unknown, unit: 'seconds' | 'hours' | 'percent' | 'boolean'): string {
  if (value === null || value === undefined) return '全体設定'
  if (unit === 'boolean') return value ? 'はい' : 'いいえ'
  const number = Number(value)
  if (!Number.isFinite(number)) return '—'
  if (unit === 'percent') return `${number}%`
  if (unit === 'hours') {
    if (number % 24 === 0) return `${number / 24}日`
    return `${number}時間`
  }
  if (number >= 86400 && number % 86400 === 0) return `約${number / 86400}日`
  if (number >= 3600 && number % 3600 === 0) return `約${number / 3600}時間`
  if (number >= 60 && number % 60 === 0) return `約${number / 60}分`
  return `約${number}秒`
}
function effectiveValue(key: string, unit: 'seconds' | 'hours' | 'percent' | 'boolean'): string {
  const value = presetValue(epgEffectiveConfig.value[key], unit)
  const source = epgEffective.value?.source
  const origin = source && typeof source === 'object' ? String((source as JsonRecord)[key] ?? '') : ''
  const labels: Record<string, string> = { global: '全体設定', preset: 'プリセット', tunerOverride: 'チューナー個別設定' }
  return origin && labels[origin] ? `${value}（${labels[origin]}）` : value
}
function presetPlaceholder(key: string): string {
  const examples: Record<string, string> = {
    target_refresh_secs: '全体設定の値(例: 21600)',
    target_future_coverage_hours: '全体設定の値(例: 168)',
  }
  return examples[key] ?? '全体設定の値'
}
async function saveEpgPreset() {
  if (!editingPreset.value) return
  try {
    const isNew = creatingPreset.value
    if (!String(editingPreset.value.name ?? '').trim()) { error.value = 'プリセット名を入力してください'; return }
    await api(isNew ? '/epg-presets' : `/epg-presets/${String(editingPreset.value.id)}`, { method: isNew ? 'POST' : 'PUT', body: JSON.stringify(editingPreset.value) })
    creatingPreset.value = false
    editingPreset.value = null
    await loadEpg()
    message.value = 'プリセットを保存しました。'
  } catch (cause) { error.value = cause instanceof Error ? cause.message : String(cause) }
}
async function deleteEpgPreset(preset: JsonRecord) {
  if (preset.is_system || !window.confirm(`「${String(preset.name)}」を削除しますか？`)) return
  try {
    await api(`/epg-presets/${String(preset.id)}`, { method: 'DELETE' })
    await loadEpg()
    message.value = 'プリセットを削除しました。'
  } catch (cause) { error.value = cause instanceof Error ? cause.message : String(cause) }
}
// --- サーバー(OSサービス)状態と再起動 -------------------------------
type ServiceStatus = {
  supported: boolean
  manager: string
  name: string
  scope: string
  installed: boolean
  running: boolean
  enabled: boolean
  detail: string | null
}
type ServiceStatusResponse = {
  supported: boolean
  running_under_service_manager: boolean
  restart_method: string
  service: ServiceStatus
}

const service = ref<ServiceStatusResponse | null>(null)
const serviceError = ref('')
const restarting = ref(false)
const restartMessage = ref('')

const restartMethodLabel: Record<string, string> = {
  service_manager_respawn: 'サービスマネージャーによる自動再起動',
  service_control_manager: 'Windowsサービスの停止→開始',
  exec_self: 'プロセスの再実行',
}
const scopeLabel: Record<string, string> = { system: 'システム', user: 'ユーザー' }

async function loadService() {
  try {
    service.value = await api<ServiceStatusResponse>('/service/status')
    serviceError.value = ''
  } catch (cause) {
    serviceError.value = cause instanceof Error ? cause.message : String(cause)
  }
}

/** サーバーが再び応答するまで待つ(再起動には数秒かかる)。 */
async function waitForServer(timeoutMs = 60000) {
  const deadline = Date.now() + timeoutMs
  // 停止し切る前に成功と判定しないよう、まず少し待つ。
  await new Promise((resolve) => setTimeout(resolve, 3000))
  while (Date.now() < deadline) {
    try {
      await api('/version')
      return true
    } catch {
      await new Promise((resolve) => setTimeout(resolve, 2000))
    }
  }
  return false
}

async function restartServer() {
  const ok = window.confirm(
    'recisdb-proxy を再起動します。視聴中・録画中のセッションはすべて切断されます。よろしいですか？',
  )
  if (!ok) return
  restarting.value = true
  restartMessage.value = '再起動を要求しました。サーバーの復帰を待っています…'
  try {
    await api('/service/restart', { method: 'POST' })
  } catch (cause) {
    restarting.value = false
    restartMessage.value = ''
    serviceError.value = cause instanceof Error ? cause.message : String(cause)
    return
  }
  const back = await waitForServer()
  restarting.value = false
  restartMessage.value = back
    ? 'サーバーが再起動しました。'
    : 'サーバーが時間内に応答しませんでした。手動での起動が必要かもしれません。'
  if (back) await loadService()
}

// --- ブラウザプレビューの自動セットアップ ----------------------------
// エンコーダ(ffmpeg)と前段処理(tsreadex)を検出、無ければ取得して有効化する。
// 実行ファイルのパスはサーバー側の検出結果しか使わないため、ここからは何も送らない。
type PreviewSetupReport = {
  enabled: boolean
  encoder_path: string
  encoder_source: string
  video_encoder: string
  preprocessor_path: string
  warnings: string[]
}

// ---- 開発版 (GitHub Actions のアーティファクト) への更新 ----
//
// アーティファクトのダウンロードは公開リポジトリでも認証が要るため、
// トークンが無いと一覧は見えても更新できない。その状態を先に見せる。
type DevBuild = {
  run_id: number
  branch: string | null
  sha: string | null
  title: string | null
  created_at: string | null
  html_url: string | null
  artifact_id: number | null
  size_in_bytes: number | null
  installable: boolean
}
type DevBuildsResponse = {
  success: boolean
  supported: boolean
  token_configured: boolean
  reason?: string
  error?: string
  artifact_name?: string
  builds: DevBuild[]
}

const devBuilds = ref<DevBuildsResponse | null>(null)
const devBuildsLoading = ref(false)
const devError = ref('')
const devMessage = ref('')
const githubToken = ref('')
const tokenConfigured = ref(false)
const devApplying = ref<number | null>(null)
const devStatus = ref('')

/// 保存済みかどうかだけを問い合わせる（値はサーバーが返さない）。
///
/// 一覧の取得と分けているのは、`/update/dev-builds` が GitHub API を
/// 「ラン一覧 + ラン毎の成果物」で十数回叩くため。未認証の GitHub API は
/// 1時間60回しかないので、設定画面を開くたびに消費させない。
async function loadTokenStatus() {
  try {
    const result = await api<{ configured: boolean }>('/update/github-token')
    tokenConfigured.value = result.configured
  } catch {
    // 取れなくても画面は使える（未設定として扱う）
  }
}

async function loadDevBuilds() {
  devBuildsLoading.value = true
  devError.value = ''
  try {
    const result = await api<DevBuildsResponse>('/update/dev-builds')
    devBuilds.value = result
    tokenConfigured.value = result.token_configured
    if (result.error) devError.value = result.error
  } catch (e) {
    devError.value = e instanceof Error ? e.message : String(e)
  } finally {
    devBuildsLoading.value = false
  }
}

async function saveGithubToken() {
  devError.value = ''
  devMessage.value = ''
  try {
    await api('/update/github-token', {
      method: 'POST',
      body: JSON.stringify({ token: githubToken.value }),
    })
    githubToken.value = ''
    devMessage.value = 'トークンを保存しました。'
    await loadDevBuilds()
  } catch (e) {
    devError.value = e instanceof Error ? e.message : String(e)
  }
}

function formatSize(bytes: number | null) {
  if (!bytes) return '—'
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`
}

// GitHub API は ISO8601 (UTC) を返すので JST に直して表示する
function formatJst(iso: string | null) {
  if (!iso) return '—'
  const d = new Date(iso)
  if (Number.isNaN(d.getTime())) return iso
  return d.toLocaleString('ja-JP', {
    timeZone: 'Asia/Tokyo',
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  })
}

async function applyDevBuild(build: DevBuild) {
  if (build.artifact_id == null) return
  const ok = window.confirm(
    `開発版 (${build.branch ?? '?'} / ${(build.sha ?? '').slice(0, 7)}) に更新します。\n` +
      'proxy本体、recisdb、セットアップツールを同じビルドの一式へ更新します。WindowsではクライアントDLLも更新します。サーバー再起動時に視聴中・録画中のセッションはすべて切断されます。よろしいですか？',
  )
  if (!ok) return

  devApplying.value = build.artifact_id
  devError.value = ''
  devMessage.value = ''
  devStatus.value = '開始しています…'
  try {
    await api('/update/dev-build', {
      method: 'POST',
      body: JSON.stringify({
        artifact_id: build.artifact_id,
        label: `${build.branch ?? 'dev'}@${(build.sha ?? '').slice(0, 7)}`,
      }),
    })
    // 進捗は /update/status に出る。再起動まで見届けて自動で再読込する。
    const deadline = Date.now() + 10 * 60 * 1000
    while (Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 1000))
      try {
        const status = await api<{ state: string; message?: string | null }>('/update/status')
        devStatus.value = status.message || status.state
        if (status.state === 'error') {
          devError.value = status.message || '更新に失敗しました。'
          devApplying.value = null
          return
        }
        if (status.state === 'restarting') break
      } catch {
        // 再起動で一時的に落ちるのは想定内
        break
      }
    }
    devStatus.value = '再起動を待っています…'
    if (await waitForServer()) {
      location.reload()
    } else {
      devError.value = 'サーバーの再起動を確認できませんでした。手動で確認してください。'
    }
  } catch (e) {
    devError.value = e instanceof Error ? e.message : String(e)
  } finally {
    devApplying.value = null
  }
}

const previewSetup = ref<PreviewSetupReport | null>(null)
const previewSetupBusy = ref(false)
const previewSetupError = ref('')

const encoderSourceLabel: Record<string, string> = {
  detected: 'インストール済みのものを検出',
  downloaded: '自動ダウンロード',
  homebrew: 'Homebrewでインストール',
}

async function runPreviewAutoSetup() {
  previewSetupBusy.value = true
  previewSetupError.value = ''
  previewSetup.value = null
  try {
    const response = await api<{ report: PreviewSetupReport }>('/preview-config/auto-setup', {
      method: 'POST',
    })
    previewSetup.value = response.report
    // 有効化された結果を反映する。
    await fetchConfig('/preview-config')
  } catch (cause) {
    previewSetupError.value = cause instanceof Error ? cause.message : String(cause)
  } finally {
    previewSetupBusy.value = false
  }
}

// --- B-CASカードリーダーの選択 --------------------------------------
// 未選択だと libaribb25 が見つかったリーダーへ順に接続を試すため、B-CAS以外の
// リーダー(EMV等)が挿さっているとリーダー起動が十数秒待たされ、しかも間違った
// 方が採用されうる。接続されているものから名指しで選べるようにする。
type CardReaderResponse = {
  readers: string[]
  selected: string
  selected_present: boolean
}

const cardReaders = ref<CardReaderResponse | null>(null)
const cardReaderChoice = ref('')
const cardReaderMessage = ref('')
const cardReaderError = ref('')
const cardReaderBusy = ref(false)
const cardDirty = computed(() => cardReaders.value !== null && cardReaderChoice.value !== cardReaders.value.selected)

// BonCasLink設定は有効値と出所をAPIから受け取り、継承判断はサーバーに任せる。
type BonCaslinkEntry = { nid: number; value: string; source: 'db' | 'toml' | 'none' }
type BonCaslinkResponse = {
  b25: { value: string | null; source: 'db' | 'toml' | 'none' }
  network_readers: BonCaslinkEntry[]
  readers: string[]
}
type BonCaslinkEdit = { nid: string; reader: string; custom: boolean; source: 'db' | 'toml' | 'none' }
const boncaslink = ref<BonCaslinkResponse | null>(null)
const boncaslinkB25 = ref('')
const boncaslinkRows = ref<BonCaslinkEdit[]>([])
const boncaslinkBusy = ref(false)
const boncaslinkSnapshot = ref('')
const boncaslinkState = () => JSON.stringify([boncaslinkB25.value, boncaslinkRows.value])
const boncaslinkDirty = computed(() => boncaslink.value !== null && boncaslinkState() !== boncaslinkSnapshot.value)
const boncaslinkMessage = ref('')
const boncaslinkError = ref('')
const boncaslinkTestMessage = ref<Record<string, string>>({})

function sourceLabel(source: 'db' | 'toml' | 'none') {
  return source === 'db' ? 'ダッシュボード保存値' : source === 'toml' ? '設定ファイル由来' : '未設定'
}

function editBonCaslinkRow(row: BonCaslinkEntry): BonCaslinkEdit {
  const isAddress = row.value.startsWith('boncaslink://')
  return { nid: row.nid.toString(16).toUpperCase().padStart(4, '0'), reader: row.value, custom: isAddress || !boncaslink.value?.readers.includes(row.value), source: row.source }
}

async function loadBonCaslink() {
  boncaslinkBusy.value = true
  try {
    const response = await api<BonCaslinkResponse>('/boncaslink')
    boncaslink.value = response
    boncaslinkB25.value = response.b25.value ?? ''
    boncaslinkRows.value = response.network_readers.map(editBonCaslinkRow)
    boncaslinkSnapshot.value = boncaslinkState()
    boncaslinkError.value = ''
  } catch (cause) {
    boncaslinkError.value = cause instanceof Error ? cause.message : String(cause)
  } finally {
    boncaslinkBusy.value = false
  }
}

function addBonCaslinkRow() {
  boncaslinkRows.value.push({ nid: '', reader: '', custom: false, source: 'none' })
}

async function testBonCaslink(key: string, address: string) {
  boncaslinkTestMessage.value[key] = '接続確認中…'
  try {
    const result = await api<{ ok?: boolean; connected?: boolean; message?: string; error?: string }>('/boncaslink/test', {
      method: 'POST', body: JSON.stringify({ address }),
    })
    const connected = result.ok ?? result.connected ?? false
    boncaslinkTestMessage.value[key] = result.message ?? result.error ?? (connected ? '接続できました。' : '接続できませんでした。')
  } catch (cause) {
    boncaslinkTestMessage.value[key] = cause instanceof Error ? cause.message : String(cause)
  }
}

async function saveBonCaslink() {
  boncaslinkBusy.value = true
  boncaslinkError.value = ''
  boncaslinkMessage.value = ''
  try {
    for (const [index, row] of boncaslinkRows.value.entries()) {
      if (!/^[0-9a-fA-F]{1,4}$/.test(row.nid.trim())) {
        throw new Error(`${index + 1}行目のNIDは16進数1〜4桁で入力してください。`)
      }
      if (!row.reader.trim()) {
        throw new Error(`${index + 1}行目のリーダーを選択してください。`)
      }
    }
    await api('/boncaslink', {
      method: 'POST',
      body: JSON.stringify({
        b25_server: boncaslinkB25.value,
        network_readers: boncaslinkNetworkReaderPayload(boncaslinkRows.value),
      }),
    })
    boncaslinkMessage.value = '保存しました。次にチューナーを起動したときから反映されます。'
    await loadBonCaslink()
  } catch (cause) {
    boncaslinkError.value = cause instanceof Error ? cause.message : String(cause)
  } finally {
    boncaslinkBusy.value = false
  }
}

async function loadCardReaders() {
  cardReaderBusy.value = true
  try {
    const response = await api<CardReaderResponse>('/card-reader')
    cardReaders.value = response
    cardReaderChoice.value = response.selected
    cardReaderError.value = ''
  } catch (cause) {
    cardReaderError.value = cause instanceof Error ? cause.message : String(cause)
  } finally {
    cardReaderBusy.value = false
  }
}

async function saveCardReader() {
  cardReaderBusy.value = true
  try {
    await api('/card-reader', {
      method: 'POST',
      body: JSON.stringify({ name: cardReaderChoice.value }),
    })
    cardReaderMessage.value = cardReaderChoice.value
      ? '保存しました。次にチューナーを開いたときから使われます。'
      : '自動選択に戻しました。次にチューナーを開いたときから有効になります。'
    cardReaderError.value = ''
    await loadCardReaders()
  } catch (cause) {
    cardReaderError.value = cause instanceof Error ? cause.message : String(cause)
    cardReaderMessage.value = ''
  } finally {
    cardReaderBusy.value = false
  }
}

onMounted(load)
</script>
<template>
  <section class="view settings-view">
    <h2>設定</h2>
    <div class="set-tabs" role="tablist" aria-label="設定の項目">
      <button v-for="item in tabs" :key="item.id" type="button" role="tab" :data-tab="item.id" :aria-selected="tab === item.id" :aria-label="item.label" @click="selectTab(item.id)">
        <span class="set-tab-long">{{ item.label }}</span><span class="set-tab-short">{{ item.short }}</span>
      </button>
    </div>
    <p v-if="error" class="notice error" role="alert" v-text="error" />

    <form class="set-panel" role="tabpanel" novalidate @submit.prevent="save">
      <template v-if="tab === 'epg' && configs[EPG]">
        <div class="set-card epg-status">
          <strong>{{ epgStatus?.active ? '● 取得中' : '● 待機中' }}</strong>
          <span>最終取得 {{ formatEpoch(latestScanCompletedAt(epgStatus?.states)) }}</span>
          <span class="muted">番組情報 {{ formatEpoch(epgStateValue('coverageUntil')) }} まで</span>
          <details v-if="epgReasonGroups.length">
            <summary>延期・終了した理由</summary>
          <div v-if="epgReasonGroups.length" class="muted" role="status"><p>取得を延期・終了した理由</p><ul><li v-for="group in epgReasonGroups" :key="group.code"><span class="epg-reason-main">{{ epgReasonLabel(group.reasons[0]) }}</span><span class="epg-reason-networks"><span v-for="(reason, index) in group.reasons" :key="index">{{ epgReasonNetworkText(reason) }}</span><span v-if="group.count > group.reasons.length">ほか{{ group.count - group.reasons.length }}系統</span></span></li></ul></div>
          </details>
        </div>
        <div class="set-columns">
          <div class="set-card">
            <h3>自動取得</h3>
            <label class="set-row"><span>番組表を自動で取得する<small>録画と視聴を優先します</small></span><input v-model="configs[EPG]!.enabled" type="checkbox" role="switch" class="set-switch" /></label>
            <label class="set-row"><span>取得のためにチューナーを起動する<small>切ると、使用中のチューナーから取り込みます</small></span><input v-model="configs[EPG]!.autoTunerScanEnabled" type="checkbox" role="switch" class="set-switch" /></label>
            <label class="set-row"><span>ローカルのチューナーを優先</span><input v-model="configs[EPG]!.prefer_local" type="checkbox" role="switch" class="set-switch" /></label>
          </div>
          <div class="set-card">
            <h3>内容</h3>
            <label class="set-row"><span>おすすめの組み合わせ</span><select v-model="selectedEpgPreset"><option :value="null">指定なし</option><option v-for="preset in epgPresets" :key="String(preset.id)" :value="Number(preset.id)">{{ preset.name }}</option></select></label>
            <label class="set-row"><span>更新の間隔</span><select v-model.number="configs[EPG]!.target_refresh_secs"><option :value="3600">約1時間</option><option :value="21600">約6時間</option><option :value="43200">約12時間</option><option v-if="![3600, 21600, 43200].includes(Number(epg.target_refresh_secs))" :value="epg.target_refresh_secs">{{ presetValue(epg.target_refresh_secs, 'seconds') }}</option></select></label>
            <label class="set-row"><span>何日先まで残すか</span><select v-model.number="configs[EPG]!.target_future_coverage_hours"><option :value="72">3日</option><option :value="168">7日</option><option :value="336">14日</option><option v-if="![72, 168, 336].includes(Number(epg.target_future_coverage_hours))" :value="epg.target_future_coverage_hours">{{ presetValue(epg.target_future_coverage_hours, 'hours') }}</option></select></label>
            <label class="set-row"><span>番組表を開いたときの地域</span><select v-model="guideDefaultRegion"><option :value="null">自動</option><option value="*">すべての地域</option><option v-for="region in guideRegions" :key="String(region.name)" :value="String(region.name)">{{ String(region.name) }}</option></select></label>
          </div>
        </div>
        <details class="set-card">
          <summary>詳しい設定（間隔、滞在時間、プリセットの編集）</summary>
        <div class="epg-setting-help"><p><strong>候補再評価間隔</strong>：候補を再評価する間隔。スキャン終了時は即座に再評価する。</p><p><strong>起動待ち時間とばらつき</strong>：起動直後に一斉にスキャンを始めないための待ち時間とばらつき。</p><p><strong>録画・視聴の優先</strong>：EPGは最低優先度で動作し、録画・視聴の要求が来たら取得を中断して譲る。</p></div>
        <div class="epg-friendly-grid">
          <label class="field"><span>候補再評価間隔(秒)</span><input v-model.number="configs[EPG]!.scheduler_interval_secs" type="number" min="1" /></label>
          <label class="field"><span>起動待ち(秒)</span><input v-model.number="configs[EPG]!.startup_delay_secs" type="number" min="0" /></label>
          <label class="field"><span>起動ばらつき(秒)</span><input v-model.number="configs[EPG]!.startup_jitter_secs" type="number" min="0" /></label>
        </div>
        <div>
          <p class="muted">秒単位の値。推奨: 最小30秒 / 通常180秒 / 最大600秒 / 無受信タイムアウト90秒。</p>
          <div class="epg-friendly-grid"><label class="field"><span>最小滞在(秒)</span><input v-model.number="configs[EPG]!.min_dwell_secs" type="number" min="1" /></label><label class="field"><span>通常滞在(秒)</span><input v-model.number="configs[EPG]!.normal_dwell_secs" type="number" min="1" /></label><label class="field"><span>最大滞在(秒)</span><input v-model.number="configs[EPG]!.max_dwell_secs" type="number" min="1" /></label><label class="field"><span>CPU上限(%)</span><input v-model.number="configs[EPG]!.cpu_hard_limit_percent" type="number" min="1" max="100" /></label></div>
        </div>
          <p class="muted">この設定では、最大{{ epg.max_concurrent_scans }}台の取得チューナーを使います。</p>
        <fieldset>
          <legend>更新方針とプリセット</legend>
          <p class="muted">組み込み初期値 → 全体設定 → プリセット → 物理チューナー個別設定の順に上書きされます。プリセットで空欄の項目は全体設定の値が使われます。</p>
          <div class="table-region epg-preset-table-region" role="region" aria-label="EPGプリセット一覧" tabindex="0">
            <table class="data-table epg-preset-table">
              <thead><tr><th>プリセット名</th><th>説明</th><th>更新頻度</th><th>維持日数</th><th>CPU延期上限</th><th>チューナー自動起動収集</th><th>操作</th></tr></thead>
              <tbody>
                <tr v-if="epgEffective?.effective" class="epg-effective-row">
                  <td data-label="プリセット名"><strong>現在有効な設定</strong></td>
                  <td data-label="説明">APIの実効値</td>
                  <td data-label="更新頻度">{{ effectiveValue('target_refresh_secs', 'seconds') }}</td>
                  <td data-label="維持日数">{{ effectiveValue('target_future_coverage_hours', 'hours') }}</td>
                  <td data-label="CPU延期上限">{{ effectiveValue('cpu_soft_limit_percent', 'percent') }}</td>
                  <td data-label="チューナー自動起動収集">{{ effectiveValue('auto_tuner_scan_enabled', 'boolean') }}</td>
                  <td data-label="操作">—</td>
                </tr>
                <tr v-for="preset in epgPresets" :key="String(preset.id)" :class="{ 'is-selected': selectedEpgPreset === Number(preset.id) }">
                  <td data-label="プリセット名"><span class="epg-preset-name"><strong v-text="String(preset.name)" /><span v-if="preset.is_system" class="badge">おすすめ</span><span v-if="selectedEpgPreset === Number(preset.id)" class="badge">使用中</span></span><label class="epg-toggle"><input type="checkbox" role="switch" :checked="selectedEpgPreset === Number(preset.id)" :aria-label="`${String(preset.name)}を使用`" @change="onEpgPresetToggle(Number(preset.id), $event)" /><span aria-hidden="true" /></label></td>
                  <td data-label="説明" v-text="String(preset.description ?? '')" />
                  <td data-label="更新頻度">{{ presetValue(preset.target_refresh_secs, 'seconds') }}</td>
                  <td data-label="維持日数">{{ presetValue(preset.target_future_coverage_hours, 'hours') }}</td>
                  <td data-label="CPU延期上限">{{ presetValue(preset.cpu_soft_limit_percent, 'percent') }}</td>
                  <td data-label="チューナー自動起動収集">{{ presetValue(preset.autoTunerScanEnabled, 'boolean') }}</td>
                  <td data-label="操作"><span class="actions epg-preset-actions"><button class="button secondary" type="button" :disabled="Boolean(preset.is_system)" @click="editEpgPreset(preset)">{{ preset.is_system ? '複製して編集' : '編集' }}</button><button class="button secondary" type="button" @click="duplicateEpgPreset(preset)">複製</button><button v-if="!preset.is_system" class="button secondary" type="button" @click="deleteEpgPreset(preset)">削除</button></span></td>
                </tr>
                <tr :class="{ 'is-selected': selectedEpgPreset === null }">
                  <td data-label="プリセット名"><span class="epg-preset-name"><strong>プリセットなし</strong><span v-if="selectedEpgPreset === null" class="badge">使用中</span></span><label class="epg-toggle"><input type="checkbox" role="switch" :checked="selectedEpgPreset === null" aria-label="プリセットなし（全体設定のみ）を使用" @change="selectedEpgPreset = null" /><span aria-hidden="true" /></label></td>
                  <td data-label="説明">全体設定のみ</td><td data-label="更新頻度">{{ presetValue(null, 'seconds') }}</td><td data-label="維持日数">{{ presetValue(null, 'hours') }}</td><td data-label="CPU延期上限">{{ presetValue(null, 'percent') }}</td><td data-label="チューナー自動起動収集">{{ presetValue(null, 'boolean') }}</td><td data-label="操作">—</td>
                </tr>
              </tbody>
            </table>
          </div>
          <div class="actions"><button class="button secondary" type="button" @click="startCreateEpgPreset">新規作成</button><a class="button secondary" href="#bondrivers">チューナー個別設定を開く</a></div>
          <p class="muted">プリセットを物理チューナーへ割り当てる場合は、<a href="#bondrivers">BonDriver（チューナー個別設定）</a>から設定します。</p>
        </fieldset>
        <section class="epg-presets" aria-labelledby="epg-presets-title">
          <h4 id="epg-presets-title">プリセットを編集</h4>
          <div v-if="editingPreset" class="panel preset-editor">
            <h5>{{ creatingPreset ? '新しいプリセット' : `プリセット編集: ${String(editingPreset.name)}` }}</h5>
            <label class="field"><span>名前</span><input v-model="editingPreset.name" type="text" /></label>
            <label class="field"><span>説明</span><textarea :value="String(editingPreset.description ?? '')" rows="2" @input="updatePresetText('description', $event)" /></label>
            <fieldset v-for="group in presetGroups" :key="group.label"><legend>{{ group.label }}</legend><div class="epg-friendly-grid"><label v-for="key in group.keys" :key="key" class="field"><span>{{ presetLabels[key] }} <small v-if="editingPreset[key] === null">（全体設定を使用）</small></span><input v-if="typeof editingPreset[key] === 'boolean'" v-model="editingPreset[key]" type="checkbox" /><input v-else :value="editingPreset[key] ?? ''" :placeholder="editingPreset[key] === null ? presetPlaceholder(key) : undefined" type="number" min="0" @input="updatePresetNumber(key, $event)" /><button v-if="editingPreset[key] !== null && key !== 'enabled'" class="button secondary" type="button" @click="clearPresetValue(key)">全体設定に戻す</button></label></div></fieldset>
            <div class="actions"><button class="button" type="button" @click="saveEpgPreset">保存</button><button class="button secondary" type="button" @click="editingPreset = null; creatingPreset = false">キャンセル</button></div>
          </div>
        </section>
        </details>
      </template>

      <template v-else-if="tab === 'preview'">
        <div class="set-columns">
          <div class="set-card">
            <h3>ブラウザー視聴</h3>
            <template v-for="field in present('/preview-config', previewFields)" :key="field.key">
              <label v-if="typeof values('/preview-config')[field.key] === 'boolean'" class="set-row">
                <span>{{ field.label }}</span>
                <input v-model="configs['/preview-config']![field.key]" type="checkbox" role="switch" class="set-switch" />
              </label>
              <label v-else class="set-row">
                <span>{{ field.label }}</span>
                <span class="set-number"><input type="number" step="any" :value="numberValue('/preview-config', field)" @input="setNumber('/preview-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
              </label>
            </template>
          </div>
          <div class="set-card">
            <h3>必要なプログラムの準備</h3>
            <p class="muted">ffmpeg と tsreadex を使います。入っていなければ自動で用意します（数分かかることがあります）。</p>
      <p v-if="previewSetupError" class="notice error" role="alert" v-text="previewSetupError" />
      <dl v-if="previewSetup" class="service-status">
        <dt>エンコーダー</dt>
        <dd>
          {{ previewSetup.encoder_path }}（{{
            encoderSourceLabel[previewSetup.encoder_source] ?? previewSetup.encoder_source
          }}）
        </dd>
        <dt>映像エンコード</dt>
        <dd v-text="previewSetup.video_encoder" />
        <dt>前段処理</dt>
        <dd v-text="previewSetup.preprocessor_path || '（なし）'" />
      </dl>
      <p v-if="previewSetup && previewSetup.warnings.length === 0" class="notice success">
        プレビューを有効にしました。
      </p>
      <p
        v-for="warning in previewSetup?.warnings ?? []"
        :key="warning"
        class="notice"
        v-text="warning"
      />
      <button
        class="button"
        type="button"
        :disabled="previewSetupBusy"
        @click="runPreviewAutoSetup"
      >
        {{
          previewSetupBusy ? '準備中…（数分かかることがあります）' : 'プレビューを使えるようにする'
        }}
      </button>
          </div>
        </div>
        <div v-if="configs['/preview-config']" class="set-card">
          <label v-if="'arguments' in values('/preview-config')" class="field set-argument">
            <span>エンコーダーの引数</span>
            <textarea v-model="configs['/preview-config']!['arguments'] as string" v-autosize rows="1" spellcheck="false" placeholder="指定なし"></textarea>
          </label>
          <label v-if="'preprocessor_arguments' in values('/preview-config')" class="field set-argument">
            <span>前処理の引数</span>
            <textarea v-model="configs['/preview-config']!['preprocessor_arguments'] as string" v-autosize rows="1" spellcheck="false" placeholder="指定なし"></textarea>
          </label>
        </div>
        <details v-if="others('/preview-config', previewFields).length" class="set-card">
          <summary>詳しい設定</summary>
          <div class="set-grid">
              <template v-for="key in others('/preview-config', previewFields)" :key="key">
                <label v-if="typeof values('/preview-config')[key] === 'boolean'" class="check"><input v-model="configs['/preview-config']![key]" type="checkbox" />{{ displayName(key) }}</label>
                <label v-else-if="typeof values('/preview-config')[key] === 'number'" class="field"><span>{{ displayName(key) }}</span><input type="number" step="any" :value="Number(values('/preview-config')[key])" @input="setNumber('/preview-config', key, $event)" /></label>
                <label v-else class="field"><span>{{ displayName(key) }}</span><input v-model="configs['/preview-config']![key]" type="text" /></label>
              </template>
            </div>
        </details>
        <details class="set-card">
          <summary>使用しているプログラム</summary>
          <dl class="service-status">
            <template v-for="key in programKeys" :key="key">
              <template v-if="key in values('/preview-config')"><dt>{{ displayName(key) }}</dt><dd>{{ values('/preview-config')[key] || '指定なし' }}</dd></template>
            </template>
          </dl>
          <p class="muted">実行ファイルは安全のため画面から変更できません。recisdb-proxy.toml で設定してください。</p>
        </details>
      </template>

      <template v-else-if="tab === 'tuner' && configs['/tuner-config']">
        <div class="set-columns">
          <div class="set-card">
            <h3>チューナーの扱い</h3>
            <template v-for="field in present('/tuner-config', tunerBasics)" :key="field.key">
              <label v-if="typeof values('/tuner-config')[field.key] === 'boolean'" class="set-row">
                <span>{{ field.label }}</span>
                <input v-model="configs['/tuner-config']![field.key]" type="checkbox" role="switch" class="set-switch" />
              </label>
              <label v-else class="set-row">
                <span>{{ field.label }}</span>
                <span class="set-number"><input type="number" step="any" :value="numberValue('/tuner-config', field)" @input="setNumber('/tuner-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
              </label>
            </template>
          </div>
          <div class="set-card">
            <h3>開始前にためる長さ</h3>
            <p class="muted">長いほど途切れにくく、始まりが遅くなります。</p>
            <template v-for="field in present('/tuner-config', tunerBuffers)" :key="field.key">
              <label v-if="typeof values('/tuner-config')[field.key] === 'boolean'" class="set-row">
                <span>{{ field.label }}</span>
                <input v-model="configs['/tuner-config']![field.key]" type="checkbox" role="switch" class="set-switch" />
              </label>
              <label v-else class="set-row">
                <span>{{ field.label }}</span>
                <span class="set-number"><input type="number" step="any" :value="numberValue('/tuner-config', field)" @input="setNumber('/tuner-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
              </label>
            </template>
          </div>
        </div>
        <details class="set-card">
          <summary>詳しい設定（再試行、信号の待ち時間、送信バッファ）</summary>
          <div class="set-grid">
              <template v-for="key in others('/tuner-config', [...tunerBasics, ...tunerBuffers])" :key="key">
                <label v-if="typeof values('/tuner-config')[key] === 'boolean'" class="check"><input v-model="configs['/tuner-config']![key]" type="checkbox" />{{ displayName(key) }}</label>
                <label v-else-if="typeof values('/tuner-config')[key] === 'number'" class="field"><span>{{ displayName(key) }}</span><input type="number" step="any" :value="Number(values('/tuner-config')[key])" @input="setNumber('/tuner-config', key, $event)" /></label>
                <label v-else class="field"><span>{{ displayName(key) }}</span><input v-model="configs['/tuner-config']![key]" type="text" /></label>
              </template>
            </div>
        </details>
      </template>

      <template v-else-if="tab === 'scan' && configs['/scan-config']">
        <div class="set-card">
          <h3>チャンネルスキャン</h3>
          <div class="set-columns">
            <div><template v-for="field in present('/scan-config', scanFields.slice(0, 3))" :key="field.key">
              <label v-if="typeof values('/scan-config')[field.key] === 'boolean'" class="set-row">
                <span>{{ field.label }}</span>
                <input v-model="configs['/scan-config']![field.key]" type="checkbox" role="switch" class="set-switch" />
              </label>
              <label v-else class="set-row">
                <span>{{ field.label }}</span>
                <span class="set-number"><input type="number" step="any" :value="numberValue('/scan-config', field)" @input="setNumber('/scan-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
              </label>
            </template></div>
            <div><template v-for="field in present('/scan-config', scanFields.slice(3))" :key="field.key">
              <label v-if="typeof values('/scan-config')[field.key] === 'boolean'" class="set-row">
                <span>{{ field.label }}</span>
                <input v-model="configs['/scan-config']![field.key]" type="checkbox" role="switch" class="set-switch" />
              </label>
              <label v-else class="set-row">
                <span>{{ field.label }}</span>
                <span class="set-number"><input type="number" step="any" :value="numberValue('/scan-config', field)" @input="setNumber('/scan-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
              </label>
            </template></div>
          </div>
        </div>
        <details v-if="others('/scan-config', scanFields).length" class="set-card">
          <summary>詳しい設定</summary>
          <div class="set-grid">
              <template v-for="key in others('/scan-config', scanFields)" :key="key">
                <label v-if="typeof values('/scan-config')[key] === 'boolean'" class="check"><input v-model="configs['/scan-config']![key]" type="checkbox" />{{ displayName(key) }}</label>
                <label v-else-if="typeof values('/scan-config')[key] === 'number'" class="field"><span>{{ displayName(key) }}</span><input type="number" step="any" :value="Number(values('/scan-config')[key])" @input="setNumber('/scan-config', key, $event)" /></label>
                <label v-else class="field"><span>{{ displayName(key) }}</span><input v-model="configs['/scan-config']![key]" type="text" /></label>
              </template>
            </div>
        </details>
      </template>

      <template v-else-if="tab === 'bcas'">
        <div class="set-columns">
        <div class="set-card">
      <h3>B-CASカードリーダー</h3>
      <details>
        <summary>選び方</summary>
      <p class="muted">
        カードリーダーが複数つながっている場合は、B-CASカードを挿しているものを選んでください。
        「自動」のままだと見つかった順に接続を試すため、B-CAS以外のリーダー（銀行カード用など）が
        あると視聴開始が数十秒遅くなったり、間違ったリーダーが選ばれることがあります。
      </p>
      </details>
      <p v-if="cardReaderError" class="notice error" role="alert" v-text="cardReaderError" />
      <p v-if="cardReaderMessage" class="notice success" v-text="cardReaderMessage" />
      <p v-if="cardReaders && !cardReaders.selected_present" class="notice error" role="alert">
        選択中の「{{ cardReaders.selected }}」は現在つながっていません。
      </p>
      <p v-if="cardReaders && cardReaders.readers.length === 0" class="muted">
        カードリーダーが見つかりません。接続とPC/SCサービスの状態を確認してください。
      </p>
      <label v-else class="field"
        ><span>使用するカードリーダー</span
        ><select v-model="cardReaderChoice" :disabled="cardReaderBusy">
          <option value="">自動（見つかった順に試す）</option>
          <option v-for="name in cardReaders?.readers ?? []" :key="name" :value="name">
            {{ name }}
          </option>
        </select></label
      >
          <button class="button small secondary" type="button" :disabled="cardReaderBusy" @click="loadCardReaders">再検出</button>
        </div>
        <div class="set-card boncaslink-panel">
      <h3>BonCasLink</h3>
      <p class="muted boncaslink-intro">接続先やリーダー名を設定します。空欄で保存すると無効になります。変更は次にチューナーを起動したときから反映されます。</p>
      <p v-if="boncaslinkError" class="notice error" role="alert" v-text="boncaslinkError" />
      <p v-if="boncaslinkMessage" class="notice success" role="status" v-text="boncaslinkMessage" />
      <template v-if="boncaslink">
        <div class="boncaslink-addresses">
          <section class="boncaslink-address-card">
            <h4>B25（地デジ / BS / CS）</h4>
            <p class="boncaslink-source">現在値: {{ boncaslink.b25.value || '無効' }} · {{ sourceLabel(boncaslink.b25.source) }}</p>
            <label class="field"><span>BonCasLink サーバー host[:port]</span><input v-model="boncaslinkB25" type="text" placeholder="例: 192.168.1.20:6900" autocomplete="off" /></label>
            <div class="actions"><button class="button secondary" type="button" :disabled="boncaslinkBusy || !boncaslinkB25.trim()" @click="testBonCaslink('b25', boncaslinkB25)">接続テスト</button><span v-if="boncaslinkTestMessage.b25" class="muted" role="status">{{ boncaslinkTestMessage.b25 }}</span></div>
          </section>
        </div>
        <section class="boncaslink-network-readers">
          <h4>ネットワーク別カードリーダー</h4>
          <p class="muted">CATV など B-CAS 以外のカードを使う場合、該当する NID を別の BonCasLink ポートへ割り当てられます。</p>
          <p v-if="!boncaslinkRows.length" class="muted">個別設定はありません。</p>
          <div v-for="(row, index) in boncaslinkRows" :key="index" class="boncaslink-row">
            <span class="boncaslink-row-source">{{ sourceLabel(row.source) }}</span>
            <label class="field"><span>NID（16進数）</span><input v-model="row.nid" type="text" inputmode="text" maxlength="4" placeholder="例: 0004" autocomplete="off" /></label>
            <label class="field"><span>リーダー種別</span><select v-model="row.custom"><option :value="false">PC/SC リーダー</option><option :value="true">BonCasLink アドレス</option></select></label>
            <label v-if="!row.custom" class="field"><span>PC/SC リーダー</span><select v-model="row.reader"><option value="">選択してください</option><option v-for="reader in boncaslink.readers" :key="reader" :value="reader">{{ reader }}</option></select></label>
            <label v-else class="field"><span>host[:port]</span><input v-model="row.reader" type="text" placeholder="例: 192.168.1.20:6902" autocomplete="off" /></label>
            <button class="button secondary boncaslink-remove" type="button" :disabled="boncaslinkBusy" :aria-label="'NID ' + (row.nid || '未入力') + ' の設定を削除'" @click="boncaslinkRows.splice(index, 1)">削除</button>
          </div>
          <div class="actions"><button class="button secondary" type="button" :disabled="boncaslinkBusy" @click="addBonCaslinkRow">NID設定を追加</button></div>
        </section>
      </template>
        </div>
        </div>
      </template>

      <template v-else-if="tab === 'encode' && configs['/tsreplace-config']">
        <div class="set-card">
          <label v-if="'arguments' in values('/tsreplace-config')" class="field set-argument">
            <span>エンコーダーの引数</span>
            <textarea v-model="configs['/tsreplace-config']!['arguments'] as string" v-autosize rows="1" spellcheck="false" placeholder="指定なし"></textarea>
          </label>
          <label v-if="'preprocessor_arguments' in values('/tsreplace-config')" class="field set-argument">
            <span>前処理の引数</span>
            <textarea v-model="configs['/tsreplace-config']!['preprocessor_arguments'] as string" v-autosize rows="1" spellcheck="false" placeholder="指定なし"></textarea>
          </label>
        </div>
        <div class="set-columns">
          <div class="set-card">
            <template v-for="field in present('/tsreplace-config', encodeSwitches)" :key="field.key">
              <label v-if="typeof values('/tsreplace-config')[field.key] === 'boolean'" class="set-row">
                <span>{{ field.label }}</span>
                <input v-model="configs['/tsreplace-config']![field.key]" type="checkbox" role="switch" class="set-switch" />
              </label>
              <label v-else class="set-row">
                <span>{{ field.label }}</span>
                <span class="set-number"><input type="number" step="any" :value="numberValue('/tsreplace-config', field)" @input="setNumber('/tsreplace-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
              </label>
            </template>
          </div>
          <div class="set-card">
            <template v-for="field in present('/tsreplace-config', encodeNumbers)" :key="field.key">
              <label v-if="typeof values('/tsreplace-config')[field.key] === 'boolean'" class="set-row">
                <span>{{ field.label }}</span>
                <input v-model="configs['/tsreplace-config']![field.key]" type="checkbox" role="switch" class="set-switch" />
              </label>
              <label v-else class="set-row">
                <span>{{ field.label }}</span>
                <span class="set-number"><input type="number" step="any" :value="numberValue('/tsreplace-config', field)" @input="setNumber('/tsreplace-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
              </label>
            </template>
          </div>
        </div>
        <details v-if="others('/tsreplace-config', [...encodeSwitches, ...encodeNumbers]).length" class="set-card">
          <summary>詳しい設定</summary>
          <div class="set-grid">
              <template v-for="key in others('/tsreplace-config', [...encodeSwitches, ...encodeNumbers])" :key="key">
                <label v-if="typeof values('/tsreplace-config')[key] === 'boolean'" class="check"><input v-model="configs['/tsreplace-config']![key]" type="checkbox" />{{ displayName(key) }}</label>
                <label v-else-if="typeof values('/tsreplace-config')[key] === 'number'" class="field"><span>{{ displayName(key) }}</span><input type="number" step="any" :value="Number(values('/tsreplace-config')[key])" @input="setNumber('/tsreplace-config', key, $event)" /></label>
                <label v-else class="field"><span>{{ displayName(key) }}</span><input v-model="configs['/tsreplace-config']![key]" type="text" /></label>
              </template>
            </div>
        </details>
        <details class="set-card">
          <summary>使用しているプログラム</summary>
          <dl class="service-status">
            <template v-for="key in programKeys" :key="key">
              <template v-if="key in values('/tsreplace-config')"><dt>{{ displayName(key) }}</dt><dd>{{ values('/tsreplace-config')[key] || '指定なし' }}</dd></template>
            </template>
          </dl>
          <p class="muted">実行ファイルは安全のため画面から変更できません。recisdb-proxy.toml で設定してください。</p>
        </details>
      </template>

      <template v-else-if="tab === 'log' && configs['/log-config']">
        <div class="set-card">
          <h3>ログ</h3>
          <label class="set-row"><span>ログレベル<small>保存するとすぐに反映されます</small></span><select v-model="configs['/log-config']!.level"><option v-for="lvl in LOG_LEVELS" :key="lvl" :value="lvl" v-text="lvl" /></select></label>
          <template v-for="field in present('/log-config', logFields)" :key="field.key">
              <label v-if="typeof values('/log-config')[field.key] === 'boolean'" class="set-row">
                <span>{{ field.label }}</span>
                <input v-model="configs['/log-config']![field.key]" type="checkbox" role="switch" class="set-switch" />
              </label>
              <label v-else class="set-row">
                <span>{{ field.label }}</span>
                <span class="set-number"><input type="number" step="any" :value="numberValue('/log-config', field)" @input="setNumber('/log-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
              </label>
            </template>
          <p class="muted">現在適用中: {{ values('/log-config').effective_level ?? '—' }}<template v-if="values('/log-config').env_override">（RUST_LOG: {{ values('/log-config').env_override }}）</template>。出力先は起動オプション <code>--log-dir</code> で指定します。</p>
        </div>
      </template>

      <template v-else-if="tab === 'history' && configs['/session-history-config']">
        <div class="set-card">
          <h3>セッション履歴</h3>
          <template v-for="field in present('/session-history-config', historyFields)" :key="field.key">
            <label class="set-row">
              <span>{{ field.label }}</span>
              <span class="set-number"><input type="number" min="0" step="1" :value="numberValue('/session-history-config', field)" @input="setNumber('/session-history-config', field.key, $event, field.scale)" /><small>{{ field.unit }}</small></span>
            </label>
          </template>
          <p class="muted">0 にすると自動削除しません。終了時刻から設定日数を過ぎた履歴を定期削除します。削除中の設定変更は次の削除バッチから反映されます。</p>
        </div>
      </template>

      <div v-if="tab !== 'server'" class="set-foot">
        <span class="muted" role="status">{{ message || (dirty ? '未保存の変更があります' : '変更はありません') }}</span>
        <div class="actions">
          <button class="button secondary" type="button" @click="load">元に戻す</button>
          <button class="button" type="submit" :disabled="saving || !dirty">保存</button>
        </div>
      </div>
    </form>

    <!-- トークン入力は独自の form を持つので、外側の form に入れ子にしない。 -->
    <div v-if="tab === 'server'" class="set-columns">
      <div class="set-card">
      <h3>サーバー</h3>
      <p v-if="serviceError" class="notice error" role="alert" v-text="serviceError" />
      <dl v-if="service" class="service-status">
        <dt>サービス登録</dt>
        <dd v-if="service.service.installed">
          {{ service.service.name }}（{{
            scopeLabel[service.service.scope] ?? service.service.scope
          }}
          / {{ service.service.manager }}）— {{ service.service.running ? '稼働中' : '停止中' }}、
          自動起動{{ service.service.enabled ? '有効' : '無効' }}
        </dd>
        <dd v-else>
          未登録（セットアップウィザード、または <code>recisdb-proxy service install</code>
          で登録できます）
        </dd>
        <dt>再起動方式</dt>
        <dd v-text="restartMethodLabel[service.restart_method] ?? service.restart_method" />
      </dl>
      <p v-if="service && !service.running_under_service_manager" class="muted">
        現在サービス管理下では動作していません。再起動すると同じ引数でプロセスを起動し直します。
      </p>
      <p v-if="restartMessage" class="notice" v-text="restartMessage" />
      <button class="button secondary" type="button" :disabled="restarting" @click="restartServer">
        {{ restarting ? '再起動中…' : 'サーバーを再起動' }}
      </button>
      </div>
      <div class="set-card">
      <h3>開発版に更新</h3>
      <p class="hint">
        GitHub Actions がビルドした最新の開発版に更新します。リリース版より新しい代わりに、
        検証されていない変更が含まれます。recisdbとセットアップツールも同じビルドへ更新し、WindowsではクライアントDLLも含めます。
      </p>

      <p v-if="tokenConfigured" class="muted">GitHubトークン: 設定済み</p>
      <p v-if="!tokenConfigured" class="hint">
        <strong>GitHubトークンが必要です。</strong>
        アーティファクトのダウンロードは公開リポジトリでも認証が必要なため、リリース版の更新と違い
        トークン無しでは実行できません。fine-grained トークンなら Actions: read、 classic
        トークンなら repo スコープを付けてください。
      </p>
      <form @submit.prevent="saveGithubToken">
        <label class="field"
          ><span>GitHubトークン{{ tokenConfigured ? '（設定済み・再設定する場合のみ）' : '' }}</span
          ><input
            v-model="githubToken"
            type="password"
            autocomplete="off"
            placeholder="ghp_... / github_pat_..." /></label
        ><button class="button secondary" type="submit">保存</button>
      </form>

      <div class="actions">
        <button class="button secondary" :disabled="devBuildsLoading" @click="loadDevBuilds">
          {{ devBuildsLoading ? '取得中…' : '開発版の一覧を取得' }}
        </button>
      </div>

      <p v-if="devMessage" class="muted" v-text="devMessage" />
      <p v-if="devError" class="error" v-text="devError" />
      <p v-if="devStatus" class="muted" v-text="devStatus" />

      <p v-if="devBuilds && !devBuilds.supported" class="hint" v-text="devBuilds.reason" />

      <div v-if="devBuilds?.supported && devBuilds.builds.length" class="table-region">
        <table class="data-table">
          <thead>
            <tr>
              <th>ブランチ</th>
              <th>コミット</th>
              <th>日時</th>
              <th>サイズ</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="build in devBuilds.builds" :key="build.run_id">
              <td data-label="ブランチ" v-text="build.branch ?? '—'" />
              <td data-label="コミット" v-text="(build.sha ?? '').slice(0, 7) || '—'" />
              <td data-label="日時" v-text="formatJst(build.created_at)" />
              <td data-label="サイズ" v-text="formatSize(build.size_in_bytes)" />
              <td data-label="操作">
                <button
                  class="button small"
                  :disabled="!build.installable || !tokenConfigured || devApplying !== null"
                  @click="applyDevBuild(build)"
                >
                  {{ build.installable ? 'この版に更新' : '対象なし' }}
                </button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      </div>
    </div>
  </section>
</template>

<style scoped>
.service-status {
  display: grid;
  grid-template-columns: max-content 1fr;
  gap: 4px 16px;
  margin: 0 0 12px;
}

.service-status dt {
  font-weight: 600;
}

.service-status dd {
  margin: 0;
  overflow-wrap: anywhere;
}

.epg-status li,
.epg-reason-networks,
.epg-reason-networks span {
  overflow-wrap: anywhere;
}

.epg-status li {
  display: grid;
  gap: 3px;
}

.epg-reason-main {
  color: var(--text-color, inherit);
}

.epg-reason-networks {
  display: flex;
  flex-wrap: wrap;
  gap: 2px 8px;
  font-size: 0.9em;
}

.epg-reason-networks span:not(:last-child)::after {
  content: ',';
}

.boncaslink-addresses {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  margin-bottom: 8px;
  gap: 12px;
}

.boncaslink-address-card,
.boncaslink-network-readers {
  min-width: 0;
  padding: 12px;
  border: 1px solid var(--border);
  border-radius: 10px;
}

.boncaslink-address-card h4,
.boncaslink-network-readers h4 {
  margin: 0 0 8px;
}

.boncaslink-source {
  min-height: 1.5em;
  margin: 0;
  color: var(--muted);
  overflow-wrap: anywhere;
}

.boncaslink-row {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(8rem, 1fr));
  align-items: end;
  gap: 8px;
  padding: 8px 0;
  border-top: 1px solid var(--border);
}

.boncaslink-row-source {
  align-self: center;
  color: var(--muted);
  font-size: 0.85em;
}

.boncaslink-row .field {
  min-width: 0;
  margin: 4px 0;
}

.boncaslink-row select,
.boncaslink-row input {
  width: 100%;
  min-width: 0;
}

.boncaslink-remove {
  margin-bottom: 4px;
}

@media (max-width: 700px) {
  .boncaslink-addresses {
    grid-template-columns: minmax(0, 1fr);
  }

  .boncaslink-row {
    grid-template-columns: minmax(0, 1fr);
    gap: 0 8px;
  }

  .boncaslink-remove {
    justify-self: start;
    min-height: 44px;
  }
}


.settings-view h2 { margin: 0 0 8px; }

.set-tabs { display: flex; flex-wrap: wrap; gap: 2px; margin-bottom: 12px; border-bottom: 2px solid var(--border); }
.set-tabs button {
  min-height: 40px; margin-bottom: -2px; padding: 0 12px; border: 0; border-bottom: 3px solid transparent;
  background: none; color: var(--text); font: inherit; font-weight: 600; cursor: pointer;
}
.set-tabs button[aria-selected='true'] { border-bottom-color: var(--accent); color: var(--accent); font-weight: 800; }
.set-tab-short { display: none; }

.set-panel { display: grid; grid-template-columns: minmax(0, 1fr); gap: 10px; }
.set-columns { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 10px; align-items: start; }
.set-columns > div { min-width: 0; }
.set-card { min-width: 0; padding: 12px 14px; border: 1px solid var(--border); border-radius: 10px; background: var(--surface); }
.set-card h3 { margin: 0 0 4px; font-size: 1.02rem; }
.set-card > summary { cursor: pointer; font-weight: 700; }
.set-card[open] > summary { margin-bottom: 8px; }

.set-row { display: flex; align-items: center; justify-content: space-between; gap: 10px; min-height: 44px; border-top: 1px solid var(--border); }
.set-row:first-child, h3 + .set-row, div > .set-row:first-of-type { border-top: 0; }
.set-row > span:first-child { min-width: 0; }
.set-row small { display: block; color: var(--muted); font-size: 0.8rem; }
.set-row select { flex: 0 1 190px; min-width: 0; }
.set-number { display: flex; flex: 0 0 auto; align-items: center; gap: 6px; }
.set-number input { width: 96px; text-align: right; }
.set-number small { width: 1.8em; }

.set-row select,
.set-number input {
  min-height: 34px; box-sizing: border-box; padding: 0 8px; border: 1px solid var(--border); border-radius: 8px;
  background: var(--surface); color: var(--text); font: inherit;
}
.boncaslink-panel .muted { margin: 4px 0; }

.set-switch {
  appearance: none; position: relative; flex: 0 0 44px; width: 44px; height: 24px; margin: 0;
  border-radius: 12px; background: var(--muted); cursor: pointer;
}
.set-switch::after { content: ''; position: absolute; top: 3px; left: 3px; width: 18px; height: 18px; border-radius: 50%; background: #fff; }
.set-switch:checked { background: var(--accent); }
.set-switch:checked::after { left: 23px; }

.set-argument textarea {
  width: 100%; box-sizing: border-box; resize: none; overflow: hidden; padding: 8px 10px;
  border: 1px solid var(--border); border-radius: 8px; background: var(--surface); color: var(--text);
  font-family: ui-monospace, monospace; font-size: 0.86rem; line-height: 1.5; overflow-wrap: anywhere;
}
.set-grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(200px, 1fr)); gap: 0 12px; }

.epg-status { display: flex; flex-wrap: wrap; align-items: baseline; gap: 4px 14px; }
.epg-status details { flex: 1 0 100%; }

.set-foot {
  position: sticky; bottom: 0; z-index: 1; display: flex; align-items: center; justify-content: space-between;
  gap: 10px; padding: 8px 0; background: var(--bg);
}

@media (max-width: 700px) {
  .set-tabs { display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); gap: 4px; margin-bottom: 8px; border: 0; }
  .set-tabs button {
    min-height: 36px; margin: 0; padding: 0 2px; border: 1px solid var(--border); border-radius: 8px;
    background: var(--surface); font-size: 0.82rem;
  }
  .set-tabs button[aria-selected='true'] { border-color: var(--accent); background: var(--accent); color: #fff; }
  .set-tab-long { display: none; }
  .set-tab-short { display: inline; }
  .set-columns { grid-template-columns: minmax(0, 1fr); gap: 8px; }
  .set-card { padding: 8px 12px; }
  .set-row small:not(.set-number small) { display: none; }
  .set-card > p.muted, .set-card > div > p.muted.boncaslink-intro { display: none; }
}
</style>
