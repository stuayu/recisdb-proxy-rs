import test from 'node:test'
import assert from 'node:assert/strict'
import { formatMetric, metricRange, niceMax } from './metricFormat.ts'

test('values are shown in a unit that fits their size', () => {
  assert.equal(formatMetric(37226017.2, 'bps'), '37.2 Mbps')
  assert.equal(formatMetric(196700, 'bps'), '196.7 Kbps')
  assert.equal(formatMetric(0.4, 'Mbps'), '400 Kbps')
  assert.equal(formatMetric(731_700_000, 'bytes'), '697.8 MB')
  assert.equal(formatMetric(6.94, '%'), '6.9%')
  assert.equal(formatMetric(23.45, 'dB'), '23.5 dB')
})

test('the axis ends on a round value and rates start at zero', () => {
  assert.equal(niceMax(37_226_017, 'bps'), 50_000_000)
  assert.equal(niceMax(63, '%'), 100)
  assert.deepEqual(metricRange([0, 0], 'bps'), [0, 1000])
  const [low, high] = metricRange([100, 200], 'bytes')
  assert.ok(low > 0 && low < 100 && high > 200)
})
