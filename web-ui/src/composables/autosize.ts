/** 入力内容は切らずに全文を見せる。内容に合わせて textarea の高さを伸ばす。 */
function fit(el: HTMLTextAreaElement) {
  el.style.height = 'auto'
  if (el.scrollHeight) el.style.height = `${el.scrollHeight + 2}px`
}
export const vAutosize = { mounted: fit, updated: fit }
