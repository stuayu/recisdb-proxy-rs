<script setup lang="ts">
import { computed, reactive, ref } from 'vue'
import { api, type JsonRecord } from '../api'
import { vAutosize } from '../composables/autosize'
import { bondError, buildBondPath, emptyBond, isBondPath, parseBondPath } from '../composables/bondPath'
import PhysicalTunerEpgSettings from './PhysicalTunerEpgSettings.vue'

/** `driver` が null なら新規登録。`bonded` は BS8K 合成の新規登録。 */
const props = defineProps<{ driver: JsonRecord | null; bonded: boolean }>()
const emit = defineEmits<{ saved: []; deleted: [] }>()

const source = props.driver ?? {}
const id = props.driver ? Number(props.driver.id) : null
const bonded = props.bonded || isBondPath(String(source.dll_path ?? ''))
const form = reactive({
  dll_path: String(source.dll_path ?? ''),
  driver_name: String(source.driver_name ?? ''),
  group_name: String(source.group_name ?? ''),
  max_instances: Number(source.max_instances ?? 1),
  stream_format: String(source.stream_format ?? 'ts'),
  disable_b25: Boolean(source.disable_b25),
  auto_scan_enabled: Boolean(source.auto_scan_enabled),
  scan_interval_hours: Number(source.scan_interval_hours ?? 24),
  scan_priority: Number(source.scan_priority ?? 0),
  passive_scan_enabled: Boolean(source.passive_scan_enabled),
})
const bond = reactive(bonded && props.driver ? parseBondPath(form.dll_path) : emptyBond())
const busy = ref(false)
const error = ref('')
const message = ref('')
const epgOpen = ref(false)

const scanSummary = computed(() =>
  form.auto_scan_enabled ? `${form.scan_interval_hours}時間ごとに自動スキャン` : '自動スキャンなし',
)
const nameSummary = computed(
  () => `${form.driver_name || '名前なし'}・グループ ${form.group_name || 'なし'}・同時に ${form.max_instances}`,
)

async function run(task: () => Promise<void>) {
  busy.value = true
  error.value = ''
  message.value = ''
  try {
    await task()
  } catch (e) {
    error.value = e instanceof Error ? e.message : String(e)
  } finally {
    busy.value = false
  }
}

function save() {
  return run(async () => {
    const payload = { ...form }
    if (bonded) {
      const problem = bondError(bond)
      if (problem) throw new Error(problem)
      payload.dll_path = buildBondPath(bond)
      payload.stream_format = 'mmttlv'
      payload.disable_b25 = true
    } else {
      payload.dll_path = payload.dll_path.trim()
      // MMT/TLV は B25 を使わない。
      if (payload.stream_format === 'mmttlv') payload.disable_b25 = true
    }
    await api(id ? `/bondriver/${id}` : '/bondriver', { method: 'POST', body: JSON.stringify(payload) })
    emit('saved')
  })
}

function setFormat(format: 'ts' | 'mmttlv') {
  if (form.stream_format === 'mmttlv' && format === 'ts') form.disable_b25 = false
  form.stream_format = format
}

function scan() {
  return run(async () => {
    await api(`/bondriver/${id}/scan`, { method: 'POST' })
    message.value = 'スキャンを予約しました'
  })
}

function remove() {
  if (!confirm('BonDriverを削除しますか？')) return
  return run(async () => {
    await api(`/bondriver/${id}`, { method: 'DELETE' })
    emit('deleted')
  })
}
</script>

<template>
  <div class="driver-editor">
    <form @submit.prevent="save">
      <template v-if="bonded">
        <label class="field driver-space"><span>チューナー空間</span><input v-model="bond.space" inputmode="numeric" /></label>
        <div v-for="(carrier, index) in bond.carriers" :key="index" class="driver-carrier">
          <strong>搬送波 {{ index + 1 }}</strong>
          <label class="field driver-carrier-channel"><span>チャンネル</span><input v-model="carrier.channel" inputmode="numeric" /></label>
          <label class="field driver-carrier-path"><span>DLLパス</span><textarea v-model="carrier.path" v-autosize rows="1" @keydown.enter.prevent></textarea></label>
        </div>
      </template>
      <label v-else class="field"><span>DLLパス</span><textarea v-model="form.dll_path" v-autosize rows="1" required @keydown.enter.prevent></textarea></label>

      <component :is="bonded ? 'details' : 'div'" class="driver-section">
        <summary v-if="bonded">名前と同時数<span class="muted">{{ nameSummary }}</span></summary>
        <div class="driver-grid">
          <label class="field"><span>表示名</span><input v-model="form.driver_name" /></label>
          <label class="field"><span>グループ名</span><input v-model="form.group_name" /></label>
          <label class="field"><span>同時に使う数</span><input v-model.number="form.max_instances" type="number" min="1" /></label>
        </div>
      </component>

      <div v-if="!bonded" class="driver-format" role="group" aria-label="放送の形式">
        <span>放送の形式</span>
        <div class="driver-segment">
          <button type="button" :aria-pressed="form.stream_format !== 'mmttlv'" @click="setFormat('ts')">通常（TS）</button>
          <button type="button" :aria-pressed="form.stream_format === 'mmttlv'" @click="setFormat('mmttlv')">4K（TLV）</button>
        </div>
      </div>

      <details class="driver-section">
        <summary>スキャンの設定<span class="muted">{{ scanSummary }}</span></summary>
        <label class="check"><input v-model="form.auto_scan_enabled" type="checkbox" />自動スキャン</label>
        <label class="check"><input v-model="form.passive_scan_enabled" type="checkbox" />パッシブスキャン</label>
        <div class="driver-grid">
          <label class="field"><span>間隔（時間）</span><input v-model.number="form.scan_interval_hours" type="number" min="1" max="720" /></label>
          <label class="field"><span>優先度</span><input v-model.number="form.scan_priority" type="number" min="0" max="100" /></label>
        </div>
        <label v-if="!bonded && form.stream_format !== 'mmttlv'" class="check">
          <input v-model="form.disable_b25" type="checkbox" />B25（スクランブル解除）を使わない
        </label>
      </details>

      <p v-if="error" class="notice error" role="alert" v-text="error" />
      <p v-if="message" class="notice success" role="status" v-text="message" />
      <div class="driver-buttons">
        <div class="actions">
          <button class="button" type="submit" :disabled="busy">保存</button>
          <button v-if="id" class="button secondary" type="button" :disabled="busy" @click="scan">スキャン</button>
        </div>
        <button v-if="id" class="button danger" type="button" :disabled="busy" @click="remove">削除</button>
      </div>
    </form>
    <!-- 番組表の設定は別の保存先を持つので、form の外に置く。 -->
    <details v-if="id" class="driver-section" @toggle="epgOpen = ($event.target as HTMLDetailsElement).open">
      <summary>番組表の自動取得</summary>
      <PhysicalTunerEpgSettings v-if="epgOpen" :tuner-id="id" :tuner-name="form.driver_name || 'このチューナー'" />
    </details>
  </div>
</template>
