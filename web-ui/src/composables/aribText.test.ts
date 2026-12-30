import test from 'node:test'
import assert from 'node:assert/strict'
import { aribPlainText, splitAribText } from './aribText.ts'

test('turns enclosed ARIB characters into badge labels', () => {
  assert.deepEqual(splitAribText('🈟流星の絆🈑🆞'), [
    { text: '新', badge: true },
    { text: '流星の絆', badge: false },
    { text: '字', badge: true },
    { text: '4K', badge: true },
  ])
})

test('keeps ordinary text and punctuation untouched', () => {
  assert.deepEqual(splitAribText('▼第１話★'), [{ text: '▼第１話★', badge: false }])
  assert.deepEqual(splitAribText(''), [])
})

test('builds a plain text form', () => {
  assert.equal(aribPlainText('🈞ドラマ'), '[再]ドラマ')
  assert.equal(aribPlainText('🆟🆠🆢🆧🅍ほか🈀'), '[8K][5.1][22.2][HDR][SS]ほか[ほか]')
})
