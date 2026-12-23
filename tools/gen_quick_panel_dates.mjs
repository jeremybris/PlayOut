// Writes crates/playout-ui/assets/screens/QuickPanel/clock-dates.json: how Intl.DateTimeFormat writes the quick panel's
// date ({ weekday: 'long', month: 'long', day: 'numeric' }: "Monday, December 21") in every language ICU knows.
// screens/quick_panel/clock_date.rs reads it, since Rust has no Intl. The dates of lib/format.ts have their own file
// (gen_date_formats.mjs). Run it with a full-ICU Node: node tools/gen_quick_panel_dates.mjs
//
// A locale's entry: `pattern` ({E} the weekday, {M} the month's name or number, {d} {dd} the day), `weekdays` (its
// list of names, Sunday first), `months` (its list of names; left out when the month is a number), and `digits` and
// `persian` when they are not 0-9 and Gregorian (the Buddhist calendar's months and days are the Gregorian ones). A
// locale whose entry equals that of its shorter tag ("es-CL" -> "es") is left out.
import { writeFileSync } from 'node:fs'

const OPTIONS = { weekday: 'long', month: 'long', day: 'numeric' }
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

const lists = []
const listIndex = new Map()
function nameList(names) {
  const key = JSON.stringify(names)
  if (!listIndex.has(key)) {
    listIndex.set(key, lists.length)
    lists.push(names)
  }
  return listIndex.get(key)
}

const DAY = 86_400_000
/** Month and day of a UTC date in `calendar`. */
const numberFormats = new Map()
function numbersIn(calendar, date) {
  if (!numberFormats.has(calendar))
    numberFormats.set(calendar, new Intl.DateTimeFormat(`en-u-ca-${calendar}-nu-latn`, { timeZone: 'UTC', month: 'numeric', day: 'numeric' }))
  const parts = numberFormats.get(calendar).formatToParts(date)
  const get = (type) => Number(parts.find((p) => p.type === type).value)
  return { month: get('month'), day: get('day') }
}

const plainSpaces = (text) => text.replaceAll('\u202f', ' ')

function entryOf(tag) {
  const { calendar, numberingSystem } = new Intl.DateTimeFormat(tag).resolvedOptions()
  if (!['gregory', 'buddhist', 'persian'].includes(calendar)) throw new Error(`${tag}: calendar ${calendar}`)
  const digits = [...Array(10).keys()].map((n) =>
    new Intl.NumberFormat(tag, { numberingSystem, useGrouping: false }).format(n))
  const latin = (text) => [...text].map((c) => (digits.includes(c) ? String(digits.indexOf(c)) : c)).join('')
  const local = (n) => [...String(n)].map((c) => digits[Number(c)]).join('')
  const format = new Intl.DateTimeFormat(tag, { ...OPTIONS, timeZone: 'UTC' })
  const partOf = (date, type) => plainSpaces(format.formatToParts(date).find((p) => p.type === type).value)

  // One date per month of the calendar, each on its 3rd day.
  const byMonth = []
  for (let t = Date.UTC(2021, 0, 1); byMonth.filter(Boolean).length < 12; t += DAY) {
    const n = numbersIn(calendar, new Date(t))
    if (n.day === 3 && !byMonth[n.month - 1]) byMonth[n.month - 1] = new Date(t)
  }
  const months = byMonth.map((date) => partOf(date, 'month'))
  const numeric = months.every((name, i) => latin(name) === String(i + 1))
  // January 3, 2021 was a Sunday.
  const weekdays = [...Array(7).keys()].map((n) => partOf(new Date(Date.UTC(2021, 0, 3) + n * DAY), 'weekday'))

  const entry = {}
  if (digits.join('') !== '0123456789') entry.digits = digits.join('')
  if (calendar === 'persian') entry.persian = true
  entry.pattern = format.formatToParts(byMonth[2]).map((part) => {
    switch (part.type) {
      case 'literal': return plainSpaces(part.value)
      case 'weekday': return '{E}'
      case 'month': return '{M}'
      case 'day': return latin(part.value).length === 2 ? '{dd}' : '{d}'
      default: throw new Error(`${tag}: part ${part.type}`)
    }
  }).join('')
  entry.weekdays = nameList(weekdays)
  if (!numeric) entry.months = nameList(months)

  // The entry must give the engine's own text, on every day of a stretch longer than a year.
  for (let t = Date.UTC(2023, 11, 25); t < Date.UTC(2025, 0, 5); t += DAY) {
    const date = new Date(t)
    const { month, day } = numbersIn(calendar, date)
    const text = entry.pattern
      .replace('{E}', () => weekdays[date.getUTCDay()])
      .replace('{M}', () => (numeric ? local(month) : months[month - 1]))
      .replace('{dd}', () => local(String(day).padStart(2, '0')))
      .replace('{d}', () => local(day))
    const expected = plainSpaces(format.format(date))
    if (text !== expected) throw new Error(`${tag}: "${text}" for "${expected}"`)
  }
  return entry
}

const shorter = (tag) => tag.slice(0, Math.max(0, tag.lastIndexOf('-')))
const all = new Map(tags.map((tag) => [tag, JSON.stringify(entryOf(tag))]))
const locales = []
for (const [tag, entry] of [...all].sort(([a], [b]) => (a < b ? -1 : 1))) {
  let parent = shorter(tag)
  while (parent && !all.has(parent)) parent = shorter(parent)
  if (!parent || all.get(parent) !== entry) locales.push(`${JSON.stringify(tag)}: ${entry}`)
}
writeFileSync(
  new URL('../crates/playout-ui/assets/screens/QuickPanel/clock-dates.json', import.meta.url),
  `{\n"icu": ${JSON.stringify(process.versions.icu)},\n"names": [\n${lists.map((l) => JSON.stringify(l)).join(',\n')}\n],\n"locales": {\n${locales.join(',\n')}\n}\n}\n`
)
console.log(`${tags.length} locales, ${locales.length} written, ${lists.length} name lists`)
