import { describe, expect, it } from 'vitest'
import { forCloud, safeParseMetadataEdit } from './schema'

describe('review score sources', () => {
  it("accepts Game Mag Ratings' source locally and leaves it out of what the cloud gets", () => {
    const edit = safeParseMetadataEdit({ reviewScore: { score: 96, source: 'gmr' } })
    expect(edit).toEqual({ reviewScore: { score: 96, source: 'gmr' } })
    expect(forCloud(edit!)).toEqual({ reviewScore: { score: 96 } })
    expect(forCloud({ reviewScore: { source: 'gmr' }, genres: ['RPG'] })).toEqual({
      genres: ['RPG']
    })
    const steam = { reviewScore: { score: 90, source: 'steam' as const } }
    expect(forCloud(steam)).toBe(steam)
  })
})
