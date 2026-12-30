/**
 * BS8K 合成ドライバのパス
 * `tsmfbond:<空間>/<ch1>,<ch2>,...|<BonDriver 1>|<BonDriver 2>|...`
 * を画面の入力欄と相互変換する。保存する値はこの文字列のままで、
 * 検証の正はサーバー (`bondriver/bonded.rs::parse_path`)。
 */
export const BOND_PREFIX = 'tsmfbond:'

export type BondCarrier = { channel: string; path: string }
export type BondForm = { space: string; carriers: BondCarrier[] }

export function isBondPath(path: string): boolean {
  return path.startsWith(BOND_PREFIX)
}

export function emptyBond(): BondForm {
  return { space: '0', carriers: [0, 1, 2].map(() => ({ channel: '', path: '' })) }
}

export function parseBondPath(path: string): BondForm {
  if (!isBondPath(path)) return emptyBond()
  const [tune = '', ...members] = path.slice(BOND_PREFIX.length).split('|')
  const [space = '', channels = ''] = tune.split('/')
  const list = channels.split(',')
  const count = Math.max(list.length, members.length, 2)
  return {
    space: space.trim(),
    carriers: Array.from({ length: count }, (_, i) => ({
      channel: (list[i] ?? '').trim(),
      path: (members[i] ?? '').trim(),
    })),
  }
}

/** 入力に不足があれば理由を返す。問題なければ null。 */
export function bondError(form: BondForm): string | null {
  const whole = /^\d+$/
  if (!whole.test(String(form.space).trim())) return '空間番号を数字で入力してください'
  if (form.carriers.length < 2) return '搬送波は2本以上必要です'
  for (const [i, carrier] of form.carriers.entries()) {
    if (!carrier.path.trim()) return `搬送波 ${i + 1} のDLLパスを入力してください`
    if (carrier.path.includes('|')) return `搬送波 ${i + 1} のDLLパスに「|」は使えません`
    if (isBondPath(carrier.path.trim())) return `搬送波 ${i + 1} に合成ドライバは指定できません`
    if (!whole.test(String(carrier.channel).trim())) return `搬送波 ${i + 1} のチャンネル番号を数字で入力してください`
  }
  return null
}

export function buildBondPath(form: BondForm): string {
  const channels = form.carriers.map((c) => String(c.channel).trim()).join(',')
  const members = form.carriers.map((c) => c.path.trim()).join('|')
  return `${BOND_PREFIX}${String(form.space).trim()}/${channels}|${members}`
}
