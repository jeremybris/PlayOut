// Writes crates/playout-ui/assets/lib/date-formats.json: how Intl.DateTimeFormat writes the few kinds of dates and
// times PlayOut shows (lib/format.ts), in every language ICU knows. lib/format/intl.rs reads it, since Rust has no
// Intl. Run it with a full-ICU Node: node tools/gen_date_formats.mjs
//
// A locale's entry holds a pattern per kind. In a pattern {y} {yy} is the year, {Y} the year of the ISO week, {M} {MM} the month in digits, {N3}
// the month's name from list 3 of `months`, {d} {dd} the day, {H} {HH} the hour 0-23, {h} {hh} the hour 1-12,
// {K} {KK} the hour 0-11, {mm} the minutes, {a} the part of the day (`periods`). `digits` and `calendar` are only
// there when they are not 0-9 and Gregorian. A locale whose entry equals that of its shorter tag ("es-CL" -> "es")
// is left out. `mediumText` stands apart: its patterns by tag, only where one is not the `medium` that the same walk
// to shorter tags finds.
import { writeFileSync } from 'node:fs'

const KINDS = {
  short: { month: 'numeric', day: 'numeric', year: 'numeric' },
  medium: { dateStyle: 'medium' },
  long: { dateStyle: 'long' },
  monthShort: { month: 'numeric', year: 'numeric' },
  monthLong: { month: 'short', year: 'numeric' },
  mediumText: { day: 'numeric', month: 'short', year: 'numeric' },
  clock24: { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' },
  clock12: { hour: 'numeric', minute: '2-digit', hour12: true }
}
const utc = (y, m, d, h = 0, min = 0) => new Date(Date.UTC(y, m - 1, d, h, min))
const letters = 'abcdefghijklmnopqrstuvwxyz'.split('')
const known = (tag) => {
  try {
    // NumberFormat knows every tag DateTimeFormat does and is far cheaper to ask.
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

const months = []
const monthIndex = new Map()
function monthList(list) {
  const key = JSON.stringify(list)
  if (!monthIndex.has(key)) {
    monthIndex.set(key, months.length)
    months.push(list)
  }
  return monthIndex.get(key)
}

const CALENDARS = { gregory: undefined, buddhist: 'buddhist', persian: 'persian' }

/** The month number, day and year of a UTC date in `calendar`, in Latin digits. */
function numbersIn(calendar, date) {
  const parts = new Intl.DateTimeFormat(`en-u-ca-${calendar}-nu-latn`, {
    timeZone: 'UTC', year: 'numeric', month: 'numeric', day: 'numeric'
  }).formatToParts(date)
  const get = (type) => Number(parts.find((p) => p.type === type).value)
  return { month: get('month'), day: get('day'), year: get('year') }
}

/** Whether the year `format` writes is the week's: January 3, 2021 and December 31, 2025 are in other years' weeks. */
const usesWeekYear = (format, latin) =>
  !latin(format.format(utc(2021, 1, 3))).includes('21') ||
  !latin(format.format(utc(2025, 12, 31))).includes('25')

function entryOf(tag) {
  const resolved = new Intl.DateTimeFormat(tag).resolvedOptions()
  if (!(resolved.calendar in CALENDARS)) throw new Error(`${tag}: calendar ${resolved.calendar}`)
  const digits = [...Array(10).keys()].map((n) =>
    new Intl.NumberFormat(tag, { numberingSystem: resolved.numberingSystem, useGrouping: false }).format(n))
  const latin = (text) => [...text].map((c) => (digits.includes(c) ? String(digits.indexOf(c)) : c)).join('')
  const entry = {}
  if (digits.join('') !== '0123456789') entry.digits = digits.join('')
  if (CALENDARS[resolved.calendar]) entry.calendar = CALENDARS[resolved.calendar]

  // One date per month of the calendar, each on its 3rd day.
  const byMonth = []
  for (let t = Date.UTC(2021, 0, 1); byMonth.filter(Boolean).length < 12; t += 86_400_000) {
    const n = numbersIn(resolved.calendar, new Date(t))
    if (n.day === 3 && !byMonth[n.month - 1]) byMonth[n.month - 1] = { date: new Date(t), ...n }
  }
  const kindOf = (kind) => new Intl.DateTimeFormat(tag, { ...KINDS[kind], timeZone: 'UTC' })
  for (const kind of ['short', 'medium', 'long', 'monthShort', 'monthLong', 'mediumText']) {
    const format = kindOf(kind)
    const sample = byMonth[2]
    if (resolved.calendar === 'gregory' && usesWeekYear(format, latin)) {
      // formatToParts crashes V8 on a week-based year (Scottish Gaelic's and Kölsch's
      // month and year), so its text is taken apart.
      const texts = byMonth.map((m) => latin(format.format(m.date)))
      const at = /\d{4}/.exec(texts[2])
      if (!at || at[0] !== '2021') throw new Error(`${tag} ${kind}: ${texts[2]}`)
      const before = texts[2].slice(0, at.index)
      const after = texts[2].slice(at.index + 4)
      const month = (text) => {
        const [, left, value, right] = /^([\s./-]*)(.*?)([\s./-]*)$/.exec(text)
        if (!value) return text
        if (value === '3' || value === '03') return left + (value === '3' ? '{M}' : '{MM}') + right
        const names = texts.map((t) => t.replace(/\d{4}/, '').replace(/^[\s./-]+|[\s./-]+$/g, ''))
        return `${left}{N${monthList(names)}}${right}`
      }
      entry[kind] = `${month(before)}{Y}${month(after)}`
      continue
    }
    const names = byMonth.map((m) => format.formatToParts(m.date).find((p) => p.type === 'month').value)
    entry[kind] = format.formatToParts(sample.date).map((part) => {
      const text = latin(part.value)
      switch (part.type) {
        case 'literal': return part.value
        // One era for every date PlayOut can show.
        case 'era': return part.value
        case 'day': return text.length === 2 ? '{dd}' : '{d}'
        case 'month':
          if (text === '3') return '{M}'
          if (text === '03') return '{MM}'
          return `{N${monthList(names)}}`
        case 'year':
          if (text === String(sample.year)) return '{y}'
          if (text === String(sample.year % 100).padStart(2, '0')) return '{yy}'
          throw new Error(`${tag} ${kind}: year ${text}`)
        default: throw new Error(`${tag} ${kind}: part ${part.type}`)
      }
    }).join('')
  }
  const at = (kind, hour) => kindOf(kind).formatToParts(utc(2020, 3, 3, hour, 5))
  const partOf = (parts, type) => parts.find((p) => p.type === type)?.value
  for (const kind of ['clock24', 'clock12']) {
    const padded = latin(partOf(at(kind, 3), 'hour')).length === 2
    const noon = Number(latin(partOf(at(kind, 12), 'hour')))
    const letter = kind === 'clock24' ? 'H' : noon === 0 ? 'K' : 'h'
    entry[kind] = at(kind, 3).map((part) => {
      switch (part.type) {
        case 'literal': return part.value
        case 'hour': return padded ? `{${letter}${letter}}` : `{${letter}}`
        case 'minute':
          if (latin(part.value) !== '05') throw new Error(`${tag}: minute ${part.value}`)
          return '{mm}'
        case 'dayPeriod': return '{a}'
        default: throw new Error(`${tag} ${kind}: part ${part.type}`)
      }
    }).join('')
  }
  const byHour = [...Array(24).keys()].map((h) => partOf(at('clock12', h), 'dayPeriod') ?? '')
  const halves = byHour.every((p, h) => p === byHour[h < 12 ? 0 : 12])
  entry.periods = halves ? [byHour[0], byHour[12]] : byHour
  return entry
}

// format() writes a plain space for the narrow no-break one that formatToParts gives.
const plainSpaces = (text) => text.replaceAll('\u202f', ' ')
const shorter = (tag) => tag.slice(0, Math.max(0, tag.lastIndexOf('-')))
const mediumTexts = new Map()
const all = new Map(tags.map((tag) => {
  const { mediumText, ...entry } = JSON.parse(plainSpaces(JSON.stringify(entryOf(tag))))
  mediumTexts.set(tag, mediumText)
  return [tag, JSON.stringify(entry)]
}))
const locales = {}
for (const [tag, entry] of [...all].sort(([a], [b]) => (a < b ? -1 : 1))) {
  let parent = shorter(tag)
  while (parent && !all.has(parent)) parent = shorter(parent)
  if (!parent || all.get(parent) !== entry) locales[tag] = JSON.parse(entry)
}
const mediumText = {}
/** The `mediumText` pattern intl.rs finds for `tag` so far. */
const mediumTextOf = (tag) => {
  for (; tag; tag = shorter(tag)) {
    if (mediumText[tag]) return mediumText[tag]
    if (locales[tag]) return locales[tag].medium
  }
}
for (const [tag, pattern] of [...mediumTexts].sort(([a], [b]) => (a < b ? -1 : 1)))
  if (mediumTextOf(tag) !== pattern) mediumText[tag] = pattern
const lines = (list) => list.join(',\n')
writeFileSync(
  new URL('../crates/playout-ui/assets/lib/date-formats.json', import.meta.url),
  `{\n"icu": ${JSON.stringify(process.versions.icu)},\n"mediumText": {\n${lines(
    Object.entries(mediumText).map(([tag, pattern]) => `${JSON.stringify(tag)}: ${JSON.stringify(pattern)}`)
  )}\n},\n"months": [\n${lines(months.map((m) => plainSpaces(JSON.stringify(m))))}\n],\n"locales": {\n${lines(
    Object.entries(locales).map(([tag, entry]) => `${JSON.stringify(tag)}: ${JSON.stringify(entry)}`)
  )}\n}\n}\n`
)
console.log(`${tags.length} locales, ${Object.keys(locales).length} written, ${months.length} month lists`)
