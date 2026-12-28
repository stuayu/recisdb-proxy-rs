<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, type JsonRecord } from '../api'
import DataTable from './DataTable.vue'

interface Token {
  id: number
  name: string
  created_at: number
  revoked_at: number | null
  last_used_at: number | null
  last_used_address: string | null
}

const PER_PAGE = 100
const tokens = ref<Token[]>([])
const audit = ref<JsonRecord[]>([])
const name = ref('')
// 平文のトークンは画面上にだけ持ち、保存しない。
const issued = ref<{ name: string; token: string } | null>(null)
const filter = ref('')
const page = ref(1)
const error = ref('')
const message = ref('')
const busy = ref(false)

const time = (value: number | null) => (value ? new Date(value * 1000).toLocaleString() : '—')

async function run(task: () => Promise<void>) {
  busy.value = true
  try {
    await task()
    error.value = ''
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  } finally {
    busy.value = false
  }
}
async function loadTokens() {
  tokens.value = (await api<{ tokens: Token[] }>('/bndp-tokens')).tokens
}
async function loadAudit() {
  const query = new URLSearchParams({ page: String(page.value), per_page: String(PER_PAGE) })
  if (filter.value) query.set('token_id', filter.value)
  audit.value = (await api<{ entries: JsonRecord[] }>(`/channel-audit?${query}`)).entries
}
const reload = () => run(async () => Promise.all([loadTokens(), loadAudit()]).then(() => {}))
function show(next: number) {
  page.value = next
  void run(loadAudit)
}
function issue() {
  void run(async () => {
    issued.value = await api<{ name: string; token: string }>('/bndp-tokens', {
      method: 'POST',
      body: JSON.stringify({ name: name.value }),
    })
    name.value = ''
    message.value = ''
    await loadTokens()
  })
}
function copy() {
  void run(async () => {
    await navigator.clipboard.writeText(issued.value?.token ?? '')
    message.value = 'コピーしました'
  })
}
function revoke(token: Token) {
  if (!window.confirm(`「${token.name}」を失効させ、接続中のセッションも切断しますか？`)) return
  void run(async () => {
    const result = await api<{ disconnected: number }>(`/bndp-tokens/${token.id}`, {
      method: 'DELETE',
    })
    message.value = `失効しました (切断: ${result.disconnected}件)`
    await loadTokens()
  })
}
onMounted(reload)
</script>
<template>
  <section class="view">
    <div class="view-heading">
      <div>
        <h2>接続トークン</h2>
        <p>WebSocket 接続 (/bndp) を拠点・利用者ごとに許可し、選局の記録を確認します。</p>
      </div>
      <button class="button" :disabled="busy" @click="reload">更新</button>
    </div>
    <form class="toolbar" @submit.prevent="issue">
      <label class="field"
        ><span>拠点名・利用者名</span><input v-model="name" maxlength="64" required
      /></label>
      <div class="actions">
        <button class="button" type="submit" :disabled="busy">発行</button>
      </div>
    </form>
    <div v-if="issued" class="notice" role="status">
      <p>「{{ issued.name }}」のトークンです。この画面を離れると二度と表示できません。</p>
      <p><code v-text="issued.token" /></p>
      <button class="button secondary" type="button" @click="copy">コピー</button>
      <button class="button secondary" type="button" @click="issued = null">閉じる</button>
    </div>
    <p v-if="message" class="notice" role="status" v-text="message" />
    <p v-if="error" class="notice error" role="alert" v-text="error" />
    <table>
      <thead>
        <tr>
          <th>名前</th>
          <th>発行</th>
          <th>最終利用</th>
          <th>最終接続元</th>
          <th>状態</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="token in tokens" :key="token.id">
          <td v-text="token.name" />
          <td v-text="time(token.created_at)" />
          <td v-text="time(token.last_used_at)" />
          <td v-text="token.last_used_address ?? '—'" />
          <td>
            <span v-if="token.revoked_at">失効 ({{ time(token.revoked_at) }})</span>
            <button v-else class="button secondary" type="button" @click="revoke(token)">
              失効させる
            </button>
          </td>
        </tr>
        <tr v-if="!tokens.length">
          <td colspan="5">トークンはまだありません</td>
        </tr>
      </tbody>
    </table>
    <h3>選局の監査ログ</h3>
    <div class="toolbar">
      <label class="field"
        ><span>トークンで絞り込み</span
        ><select v-model="filter" @change="show(1)">
          <option value="">すべて</option>
          <option v-for="token in tokens" :key="token.id" :value="String(token.id)">
            {{ token.name }}
          </option>
        </select></label
      >
      <div class="actions">
        <button class="button secondary" :disabled="busy || page === 1" @click="show(page - 1)">
          新しい方へ
        </button>
        <button
          class="button secondary"
          :disabled="busy || audit.length < PER_PAGE"
          @click="show(page + 1)"
        >
          古い方へ
        </button>
      </div>
    </div>
    <DataTable
      :rows="audit"
      storage-key="columns:channel-audit"
      :columns="[
        'at',
        'token_name',
        'client_name',
        'client_address',
        'request',
        'success',
        'channel_name',
        'channel_info',
        'tuner_path',
      ]"
      empty="記録はありません"
    />
  </section>
</template>
