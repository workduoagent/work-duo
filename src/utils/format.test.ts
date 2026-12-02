import { describe, expect, it } from 'vitest'
import { formatDuration } from './format'

/**
 * 运行墙钟格式化。
 *
 * 立这组断言的起因是真机走查：`45720ms` 被显示成「4.6s」——
 * 旧实现在「整秒 < 60」分支里把秒数又除了 10，1 分钟以内的耗时全部小 10 倍，
 * 而超过 1 分钟的分支是对的，所以列表里一半对一半错，肉眼很难发现。
 * 台账上的数字错比没数字更坏，故逐个量级钉死。
 */
describe('formatDuration', () => {
  it.each([
    [0, '0ms'],
    [820, '820ms'],
    [2025, '2.0s'],
    [7233, '7.2s'],
    [9990, '10.0s'],
    [10_020, '10s'],
    [45_720, '46s'],
    [59_400, '59s'],
    [60_000, '1m00s'],
    [73_579, '1m14s'],
    [3_600_000, '1h00m'],
    [3_854_000, '1h04m'],
  ] as Array<[number, string]>)('%i ms → %s', (ms, expected) => {
    expect(formatDuration(ms)).toBe(expected)
  })

  it('负数与非有限值不给假数字', () => {
    expect(formatDuration(-1)).toBe('—')
    expect(formatDuration(Number.NaN)).toBe('—')
    expect(formatDuration(Number.POSITIVE_INFINITY)).toBe('—')
  })

  it('10 秒档不得出现 10 倍缩水', () => {
    // 回归锚：45.7 秒曾被显示成 4.6 秒
    expect(formatDuration(45_720)).not.toBe('4.6s')
    expect(formatDuration(2_025)).not.toBe('0.2s')
  })
})
