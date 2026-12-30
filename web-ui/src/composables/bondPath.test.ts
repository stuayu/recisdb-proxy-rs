import test from 'node:test'
import assert from 'node:assert/strict'
import { bondError, buildBondPath, emptyBond, parseBondPath } from './bondPath.ts'

const path = 'tsmfbond:3/452,453,454|C:\\a.dll|C:\\a.dll|C:\\b.dll'

test('a bond path round-trips through the form', () => {
  const form = parseBondPath(path)
  assert.equal(form.space, '3')
  assert.deepEqual(form.carriers[2], { channel: '454', path: 'C:\\b.dll' })
  assert.equal(bondError(form), null)
  assert.equal(buildBondPath(form), path)
})

test('incomplete input is reported', () => {
  const form = emptyBond()
  assert.match(bondError(form)!, /搬送波 1 のDLLパス/)
  form.carriers = form.carriers.map(() => ({ channel: 'x', path: 'a.dll' }))
  assert.match(bondError(form)!, /チャンネル番号/)
})
