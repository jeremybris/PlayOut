// Writes crates/playout-shared/assets/lib/clock-formats.json: how `toLocaleTimeString(locale, { hour: 'numeric',
// minute: '2-digit' })` writes a clock time in every language ICU knows ("1:12 AM", "13:12"). The clock_time of
// playout-shared's metadata_cloud.rs reads it, since Rust has no Intl. Run it with a full-ICU Node:
// node tools/gen_clock_formats.mjs
//
// In a pattern {H} {HH} is the hour 0-23, {h} {hh} the hour 1-12, {K} {KK} the hour 0-11, {mm} the minutes and {a} the
// part of the day (`periods`: morning and afternoon, or one for each hour). `digits` is only there when they are not
// 0-9. A locale whose entry equals that of its shorter tag ("es-CL" -> "es") is left out. As
// tools/gen_date_formats.mjs, which writes the UI's dates.
import { writeFileSync } from 'node:fs'

const OPTIONS = { hour: 'numeric', minute: '2-digit', timeZone: 'UTC' }
const utc = (h, min) => new Date(Date.UTC(2020, 2, 3, h, min))
const letters = 'abcdefghijklmnopqrstuvwxyz'.split('')
const known = (tag) => {
  try {
    if (new Intl.NumberFormat(tag).resolvedOptions().locale !== tag) return false
    return new Intl.DateTimeFormat(tag).resolvedOptions().locale === tag
  } catch {
    return false
  }
}

const languages = []
for (const a of letters)
  for (const b of letters) {
    if (known(a + b)) languages.push(a + b)
    for (const c of letters) if (known(a + b + c)) languages.push(a + b + c)
  }
const regions = ['001', '150', '419']
for (const a of letters) for (const b of letters) regions.push((a + b).toUpperCase())
const scripts = ['Adlm', 'Arab', 'Beng', 'Cyrl', 'Deva', 'Guru', 'Hans', 'Hant', 'Latn', 'Mtei', 'Nkoo', 'Olck', 'Orya', 'Rohg', 'Telu', 'Tfng', 'Vaii', 'Cans', 'Shaw']
const tags = []
for (const language of languages) {
  tags.push(language)
  for (const region of regions) if (known(`${language}-${region}`)) tags.push(`${language}-${region}`)
  for (const script of scripts) {
    const tag = `${language}-${script}`
    if (!known(tag)) continue
    tags.push(tag)
    for (const region of regions) if (known(`${tag}-${region}`)) tags.push(`${tag}-${region}`)
  }
}

// format() writes a plain space for the narrow no-break one that formatToParts gives.
const plainSpaces = (text) => text.replaceAll('\u202f', ' ')

function entryOf(tag) {
  const format = new Intl.DateTimeFormat(tag, OPTIONS)
  const { numberingSystem } = format.resolvedOptions()
  const digits = [...Array(10).keys()].map((n) =>
    new Intl.NumberFormat(tag, { numberingSystem, useGrouping: false }).format(n))
  const latin = (text) => [...text].map((c) => (digits.includes(c) ? String(digits.indexOf(c)) : c)).join('')
  const partOf = (h, type) => format.formatToParts(utc(h, 5)).find((p) => p.type === type)?.value
  const hour = (h) => latin(partOf(h, 'hour'))
  const letter = Number(hour(13)) === 13 ? 'H' : Number(hour(12)) === 0 ? 'K' : 'h'
  const field = hour(3).length === 2 ? `{${letter}${letter}}` : `{${letter}}`
  const pattern = plainSpaces(format.formatToParts(utc(3, 5)).map((part) => {
    switch (part.type) {
      case 'literal': return part.value
      case 'hour': return field
      case 'minute': return '{mm}'
      case 'dayPeriod': return '{a}'
      default: throw new Error(`${tag}: part ${part.type}`)
    }
  }).join(''))
  const entry = {}
  if (digits.join('') !== '0123456789') entry.digits = digits.join('')
  entry.pattern = pattern
  if (pattern.includes('{a}')) {
    const byHour = [...Array(24).keys()].map((h) => plainSpaces(partOf(h, 'dayPeriod') ?? ''))
    entry.periods = byHour.every((p, h) => p === byHour[h < 12 ? 0 : 12]) ? [byHour[0], byHour[12]] : byHour
  }
  check(tag, format, entry)
  return entry
}

/** Every hour written from the entry has to be the text Intl gives. */
function check(tag, format, entry) {
  const digits = [...(entry.digits ?? '0123456789')]
  const number = (n, width) => [...String(n).padStart(width, '0')].map((c) => digits[c]).join('')
  for (let h = 0; h < 24; h++)
    for (const min of [0, 5, 42]) {
      const text = entry.pattern.replace(/\{(\w+)\}/g, (_, f) => {
        if (f === 'mm') return number(min, 2)
        if (f === 'a') return entry.periods[entry.periods.length === 24 ? h : h < 12 ? 0 : 1]
        return number(f[0] === 'H' ? h : f[0] === 'K' ? h % 12 : h % 12 || 12, f.length)
      })
      const wanted = plainSpaces(format.format(utc(h, min)))
      if (text !== wanted) throw new Error(`${tag} ${h}:${min}: ${JSON.stringify(text)}, not ${JSON.stringify(wanted)}`)
    }
}

const shorter = (tag) => tag.slice(0, Math.max(0, tag.lastIndexOf('-')))
const all = new Map(tags.map((tag) => [tag, JSON.stringify(entryOf(tag))]))
const lines = []
for (const [tag, entry] of [...all].sort(([a], [b]) => (a < b ? -1 : 1))) {
  let parent = shorter(tag)
  while (parent && !all.has(parent)) parent = shorter(parent)
  if (!parent || all.get(parent) !== entry) lines.push(`${JSON.stringify(tag)}: ${entry}`)
}
writeFileSync(
  new URL('../crates/playout-shared/assets/lib/clock-formats.json', import.meta.url),
  `{\n${lines.join(',\n')}\n}\n`
)
console.log(`${tags.length} locales, ${lines.length} written`)
