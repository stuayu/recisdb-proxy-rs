import assert from 'node:assert/strict'
import test from 'node:test'
import { channelFormPayload, optionalIntegerForSubmit } from './channelForm.ts'

test('a cleared number input is sent as null, not as an empty string', () => {
  assert.equal(optionalIntegerForSubmit(''), null)
  assert.equal(optionalIntegerForSubmit(null), null)
})

test('zero is a real BonDriver space/channel and stays zero', () => {
  assert.equal(optionalIntegerForSubmit(0), 0)
  assert.equal(optionalIntegerForSubmit('0'), 0)
})

test('numbers pass through and numeric strings are converted', () => {
  assert.equal(optionalIntegerForSubmit(12), 12)
  assert.equal(optionalIntegerForSubmit('7'), 7)
})

test('an absent value is omitted from the JSON body so the stored value is kept', () => {
  const body = channelFormPayload({
    channel_name: 'テスト',
    bon_space: undefined as unknown,
    bon_channel: '' as unknown,
  })
  const json = JSON.parse(JSON.stringify(body)) as Record<string, unknown>
  assert.equal('bon_space' in json, false)
  assert.equal(json.bon_channel, null)
  assert.equal(json.channel_name, 'テスト')
})

test('the payload keeps the other form fields unchanged', () => {
  const body = channelFormPayload({
    nid: 1,
    sid: 2,
    tsid: 3,
    bon_space: 0 as unknown,
    bon_channel: 5 as unknown,
    priority: 0,
  })
  assert.deepEqual(body, { nid: 1, sid: 2, tsid: 3, bon_space: 0, bon_channel: 5, priority: 0 })
})
