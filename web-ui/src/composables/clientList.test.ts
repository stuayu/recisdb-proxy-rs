import assert from 'node:assert/strict'
import test from 'node:test'
import type { JsonRecord } from '../api'
import {
  clientOptions,
  filterClients,
  normalizeSearchText,
  parseClientSort,
  sortClients,
} from './clientList.ts'

const noFilter = {
  query: '',
  protocol: '',
  channel: '',
  streamClass: '',
  problemsOnly: false,
}

function textOf(row: JsonRecord): string {
  return [row.channel_name, row.channel_info, row.host, row.tuner_path].map(String).join(' ')
}

const rows: JsonRecord[] = [
  {
    session_id: 3,
    protocol: 'bndp',
    channel_name: 'ＮＨＫ総合１・福島',
    host: 'mirakurun-a',
    stream_class: 'tv',
    packets_dropped: 0,
    packets_scrambled: 0,
    packets_error: 0,
  },
  {
    session_id: 1,
    protocol: 'mirakurun',
    channel_info: 'BS朝日',
    host: 'epgstation',
    stream_class: 'bs',
    packets_dropped: 4,
    packets_scrambled: 0,
    packets_error: 0,
  },
  {
    session_id: 2,
    protocol: 'http',
    channel_name: null,
    channel_info: 'NHK総合 東京',
    host: 'preview',
    stream_class: 'tv',
    packets_dropped: 0,
    packets_scrambled: 0,
    packets_error: 2,
  },
]

test('search words must all match, case-insensitively and after NFKC', () => {
  const ids = (list: JsonRecord[]) => list.map((row) => row.session_id)
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, query: 'nhk総合1' }, textOf)), [3])
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, query: 'NHK 東京' }, textOf)), [2])
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, query: '  mirakurun-a  ' }, textOf)), [3])
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, query: 'nhk 朝日' }, textOf)), [])
  // 空白だけの検索語は条件なし。元の順序のまま全件を返す。
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, query: '   ' }, textOf)), [3, 1, 2])
})

test('search normalizes full-width spaces and digits on both sides', () => {
  assert.equal(normalizeSearchText('ＮＨＫ　総合１'), 'nhk 総合1')
  const found = filterClients(rows, { ...noFilter, query: 'ＮＨＫ　総合１' }, textOf)
  assert.deepEqual(
    found.map((row) => row.session_id),
    [3],
  )
})

test('protocol, channel and stream class filters are exact and empty means all', () => {
  const ids = (list: JsonRecord[]) => list.map((row) => row.session_id)
  assert.equal(filterClients(rows, noFilter, textOf).length, 3)
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, protocol: 'http' }, textOf)), [2])
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, protocol: 'htt' }, textOf)), [])
  // channel_name が無い行は channel_info で比べる。
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, channel: 'NHK総合 東京' }, textOf)), [2])
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, channel: 'BS朝日' }, textOf)), [1])
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, streamClass: 'tv' }, textOf)), [3, 2])
  assert.deepEqual(ids(filterClients(rows, { ...noFilter, streamClass: 'bs' }, textOf)), [1])
})

test('problemsOnly keeps rows with dropped, scrambled or error packets', () => {
  const ids = filterClients(rows, { ...noFilter, problemsOnly: true }, textOf).map(
    (row) => row.session_id,
  )
  assert.deepEqual(ids, [1, 2])
})

test('filters combine with the search query', () => {
  const found = filterClients(
    rows,
    { ...noFilter, query: 'nhk', streamClass: 'tv', problemsOnly: true },
    textOf,
  )
  assert.deepEqual(
    found.map((row) => row.session_id),
    [2],
  )
})

const numericOf = (row: JsonRecord, key: string) => {
  const value = row[key]
  return value == null ? null : Number(value)
}
const textValueOf = (row: JsonRecord, key: string) => {
  const value = row[key]
  return value == null ? null : String(value)
}

test('sortClients sorts numbers numerically and returns a new array', () => {
  const input = [
    { session_id: 10, n: 9 },
    { session_id: 11, n: 100 },
    { session_id: 12, n: 2 },
  ]
  const snapshot = [...input]
  const sorted = sortClients(input, 'n', false, numericOf)
  assert.deepEqual(
    sorted.map((row) => row.session_id),
    [12, 10, 11],
  )
  assert.deepEqual(input, snapshot)
  assert.deepEqual(
    sortClients(input, 'n', true, numericOf).map((row) => row.session_id),
    [11, 10, 12],
  )
})

test('sortClients compares strings with the Japanese numeric collator', () => {
  const list = [
    { session_id: 1, name: 'CH10' },
    { session_id: 2, name: 'CH2' },
    { session_id: 3, name: 'あ' },
  ]
  assert.deepEqual(
    sortClients(list, 'name', false, textValueOf).map((row) => row.name),
    ['CH2', 'CH10', 'あ'],
  )
})

test('null values stay last in both directions', () => {
  const list = [
    { session_id: 1, n: null },
    { session_id: 2, n: 5 },
    { session_id: 3, n: 1 },
  ]
  assert.deepEqual(
    sortClients(list, 'n', false, numericOf).map((row) => row.session_id),
    [3, 2, 1],
  )
  assert.deepEqual(
    sortClients(list, 'n', true, numericOf).map((row) => row.session_id),
    [2, 3, 1],
  )
})

test('ties are broken by session_id ascending in both directions', () => {
  const list = [
    { session_id: 30, n: 1 },
    { session_id: 4, n: 1 },
    { session_id: 12, n: 1 },
    { session_id: 9, n: null },
    { session_id: 2, n: null },
  ]
  assert.deepEqual(
    sortClients(list, 'n', false, numericOf).map((row) => row.session_id),
    [4, 12, 30, 2, 9],
  )
  assert.deepEqual(
    sortClients(list, 'n', true, numericOf).map((row) => row.session_id),
    [4, 12, 30, 2, 9],
  )
})

test('parseClientSort accepts only saved sorts with a known key and boolean direction', () => {
  const keys = ['session_id', 'signal']
  assert.deepEqual(parseClientSort('{"key":"signal","descending":true}', keys), {
    key: 'signal',
    descending: true,
  })
  assert.equal(parseClientSort(null, keys), null)
  assert.equal(parseClientSort('{broken', keys), null)
  assert.equal(parseClientSort('null', keys), null)
  assert.equal(parseClientSort('[]', keys), null)
  assert.equal(parseClientSort('{"key":"removed","descending":false}', keys), null)
  assert.equal(parseClientSort('{"key":"signal","descending":"yes"}', keys), null)
})

test('clientOptions keeps the selected value even when no row has it', () => {
  assert.deepEqual(clientOptions(['BS朝日', '', 'NHK総合', 'BS朝日'], ''), ['BS朝日', 'NHK総合'])
  assert.deepEqual(clientOptions(['NHK総合'], 'BS朝日'), ['BS朝日', 'NHK総合'])
})
