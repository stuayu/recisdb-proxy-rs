/**
 * ARIB の追加記号 (囲み文字の「新」「再」「4K」など) は、多くの環境で
 * 潰れるか豆腐になる。文字の形に頼らず、ラベルとして描くために分割する。
 * ラベルの中身は Unicode の互換分解 (NFKC) で得る。映像・音声の記号
 * (U+1F19B〜U+1F1AC) は分解を持たないので表で引く。
 */
/** U+1F19B から順。 */
const VIDEO_AUDIO = ['3D', '2nd', '2K', '4K', '8K', '5.1', '7.1', '22.2', '60P', '120P', 'd', 'HC', 'HDR', 'Hi-Res', 'Lossless', 'SHV', 'UHD', 'VOD']

function label(symbol: string): string {
  return VIDEO_AUDIO[symbol.codePointAt(0)! - 0x1f19b] ?? symbol.normalize('NFKC').replace(/^[〔[(]|[〕\])]$/g, '')
}

export type AribSegment = { text: string; badge: boolean }

const SYMBOL = /([\u{1F12A}-\u{1F1AC}\u{1F200}-\u{1F265}\u{3299}\u{3297}])/u

export function splitAribText(text: string): AribSegment[] {
  return text
    .split(SYMBOL)
    .map((part, index) =>
      index % 2 === 1
        ? { text: label(part), badge: true }
        : { text: part, badge: false },
    )
    .filter((segment) => segment.text !== '')
}

/** 読み上げや title 属性向けの、記号を [ ] で表した平文。 */
export function aribPlainText(text: string): string {
  return splitAribText(text)
    .map((segment) => (segment.badge ? `[${segment.text}]` : segment.text))
    .join('')
}
