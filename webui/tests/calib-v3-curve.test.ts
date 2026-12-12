/**
 * 目标曲线画板的纯逻辑测试：网格覆盖、增益夹取、键盘步进、指针换算、请求体构造、输入解析。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  BOARD_MAX_DB,
  BOARD_MIN_DB,
  CURVE_GRID_HZ,
  KEY_SHIFT_STEP_DB,
  KEY_STEP_DB,
  buildCurveWriteRequest,
  buildLogGrid,
  createFlatCurve,
  dbToY,
  formatDb,
  hzToX,
  keyboardDbDelta,
  normalizeProject,
  parseChannelsText,
  parseLevelText,
  polylinePoints,
  roundDb,
  setPointDb,
  yToDb
} from '../src/components/calibration/calibV3Curve.ts'

test('default grid covers 20 Hz to 20 kHz with strictly increasing frequencies', () => {
  assert.equal(CURVE_GRID_HZ.length, 17)
  assert.equal(CURVE_GRID_HZ[0], 20)
  assert.equal(CURVE_GRID_HZ[CURVE_GRID_HZ.length - 1], 20000)
  for (let index = 1; index < CURVE_GRID_HZ.length; index += 1) {
    assert.ok(CURVE_GRID_HZ[index] > CURVE_GRID_HZ[index - 1], 'grid must be strictly increasing')
  }
  assert.equal(createFlatCurve().length, CURVE_GRID_HZ.length)
  assert.ok(createFlatCurve().every((point) => point.db === 0))
  assert.throws(() => buildLogGrid(0, 20000))
  assert.throws(() => buildLogGrid(20, 20))
})

test('setPointDb clamps to board range, rounds to 0.01 dB and keeps frequencies', () => {
  const points = createFlatCurve()
  const boosted = setPointDb(points, 3, 40)
  assert.equal(boosted[3].db, BOARD_MAX_DB)
  assert.equal(boosted[3].hz, points[3].hz)
  const cut = setPointDb(points, 3, -40)
  assert.equal(cut[3].db, BOARD_MIN_DB)
  const nudged = setPointDb(points, 4, 1.23456)
  assert.equal(nudged[4].db, 1.23)
  assert.equal(points[4].db, 0, 'input array must not be mutated')
  assert.equal(roundDb(-0.004), -0)
})

test('keyboardDbDelta maps arrows/pages and modifiers to dB steps', () => {
  assert.equal(keyboardDbDelta('ArrowUp'), KEY_STEP_DB)
  assert.equal(keyboardDbDelta('ArrowRight'), KEY_STEP_DB)
  assert.equal(keyboardDbDelta('ArrowDown'), -KEY_STEP_DB)
  assert.equal(keyboardDbDelta('ArrowLeft'), -KEY_STEP_DB)
  assert.equal(keyboardDbDelta('ArrowUp', true), KEY_SHIFT_STEP_DB)
  assert.equal(keyboardDbDelta('PageUp'), 2)
  assert.equal(keyboardDbDelta('PageDown'), -2)
  assert.equal(keyboardDbDelta('Tab'), null)
  assert.equal(keyboardDbDelta('Enter'), null)
})

test('pointer y mapping is the inverse of dbToY inside the plot area', () => {
  for (const db of [BOARD_MIN_DB, -6, 0, 6, BOARD_MAX_DB]) {
    assert.ok(Math.abs(yToDb(dbToY(db)) - db) < 0.011, 'roundtrip db=' + db)
  }
  assert.equal(yToDb(-1000), BOARD_MAX_DB)
  assert.equal(yToDb(100000), BOARD_MIN_DB)
})

test('frequency mapping is logarithmic and clamped to the grid endpoints', () => {
  const x20 = hzToX(20)
  const x20k = hzToX(20000)
  const x1k = hzToX(1000)
  assert.ok(x1k > x20 && x1k < x20k)
  assert.ok(Math.abs(x20 - 52) < 0.001)
  assert.ok(Math.abs(x20k - 620) < 0.001)
  assert.equal(hzToX(1), x20)
  assert.equal(hzToX(100000), x20k)
  const polyline = polylinePoints(createFlatCurve())
  assert.equal(polyline.split(' ').length, CURVE_GRID_HZ.length)
  assert.equal(formatDb(1.234), '1.2')
})

test('project/channels/level parsing rejects illegal input instead of guessing', () => {
  assert.equal(normalizeProject(''), null)
  assert.equal(normalizeProject(' default '), 'default')
  assert.equal(normalizeProject('living-room_1'), 'living-room_1')
  assert.equal(normalizeProject('bad/project'), null)
  assert.equal(normalizeProject('x'.repeat(65)), null)

  assert.deepEqual(parseChannelsText(''), { channels: undefined })
  assert.deepEqual(parseChannelsText('0, 1,1,2'), { channels: [0, 1, 2] })
  assert.deepEqual(parseChannelsText('0 1 2'), { channels: [0, 1, 2] })
  assert.equal(parseChannelsText('0,-1').channels, null)
  assert.equal(parseChannelsText('a,b').channels, null)

  assert.equal(parseLevelText(''), undefined)
  assert.equal(parseLevelText('-24'), -24)
  assert.equal(parseLevelText('-60'), -60)
  assert.equal(parseLevelText('-1'), -1)
  assert.equal(parseLevelText('0'), null)
  assert.equal(parseLevelText('-61'), null)
  assert.equal(parseLevelText('abc'), null)
})

test('buildCurveWriteRequest omits empty optional fields and clamps max boost', () => {
  const request = buildCurveWriteRequest({
    project: 'default',
    group: 'front',
    points: [{ hz: 20, db: 0 }, { hz: 20000, db: -1.234 }],
    name: '  ',
    note: '',
    maxBoostDb: 99
  })
  assert.deepEqual(request, {
    project: 'default',
    group: 'front',
    points: [{ hz: 20, db: 0 }, { hz: 20000, db: -1.23 }],
    max_boost_db: 18
  })
  const unnamed = buildCurveWriteRequest({ project: null, group: 'sub', points: [], name: 'night', note: 'note', maxBoostDb: 3 })
  assert.equal(unnamed.project, undefined)
  assert.equal(unnamed.name, 'night')
  assert.equal(unnamed.note, 'note')
  assert.equal(unnamed.max_boost_db, 3)
})
