/**
 * DLL パスは表の横幅を押し広げるので、一覧では短い名前にして全文は title で見せる。
 */
export function shortDriverPath(value: string): string {
  if (value.startsWith('tsmfbond:')) {
    const channels = value.slice('tsmfbond:'.length).split('|')[0].split('/')[1] ?? ''
    return `BS8K合成 (ch ${channels})`
  }
  if (value.startsWith('node:')) {
    const url = /\((https?:\/\/[^)]*)\)/.exec(value)?.[1]
    return url ? `他拠点 ${url.replace(/^https?:\/\//, '')}` : '他拠点'
  }
  if (/\.(dll|so)$/i.test(value)) return value.split(/[\\/]/).pop() ?? value
  return value
}
