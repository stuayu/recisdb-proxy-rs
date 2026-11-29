/**
 * チャンネル編集フォームの送信値を組み立てる。
 *
 * サーバーは `bon_space` / `bon_channel` を「キー省略 = 変更なし」「null = 消去」
 * として扱う。数値入力(`v-model.number`)は空欄を `''` で返すため、そのまま送ると
 * Option<u32> の受け口で 422 になる。空欄は `null`(消去)に直し、`0` は 0 のまま残す。
 */
export function optionalIntegerForSubmit(value: unknown): number | null | undefined {
  // 未定義は「送らない」(= 既存値を変えない)。一覧に値が無い行の編集で使う。
  if (value === undefined) return undefined
  if (value === null || value === '') return null
  return typeof value === 'number' ? value : Number(value)
}

/** チャンネル作成・更新の送信ボディ。数値欄だけ送信値へ正規化し、他の欄は素通しする。 */
export function channelFormPayload<T extends { bon_space?: unknown; bon_channel?: unknown }>(
  form: T,
): Omit<T, 'bon_space' | 'bon_channel'> & {
  bon_space?: number | null
  bon_channel?: number | null
} {
  return {
    ...form,
    bon_space: optionalIntegerForSubmit(form.bon_space),
    bon_channel: optionalIntegerForSubmit(form.bon_channel),
  }
}
