import type { KeyLike } from "../keyBindings"

const graphemes = new Intl.Segmenter(undefined, { granularity: "grapheme" })

export function printable(key: KeyLike) {
  const text = key.sequence
  return !key.ctrl && !key.meta && !/[\p{Cc}\p{Cs}]/u.test(text) &&
    graphemes.segment(text).containing(0)?.segment === text
}

// The editor stores UTF-16 indices. Motions and deletion must land between
// graphemes even for surrogate pairs, combining marks and ZWJ sequences.
export function graphemeSteps(text: string) {
  const segments = graphemes.segment(text)
  // Bun 1.4.2 can include the preceding grapheme when queried on a high
  // surrogate. Both units belong to the same grapheme, so query the low one.
  const containing = (at: number) => segments.containing((text.codePointAt(at) ?? 0) > 0xffff ? at + 1 : at)
  const previous = (at: number) => containing(at - 1)?.index ?? 0
  const start = (at: number) => containing(at)?.index ?? text.length
  const next = (at: number) => {
    const part = containing(at)
    return part ? part.index + part.segment.length : text.length
  }
  return { previous, start, next }
}
export function moveGraphemes(text: string, at: number, count: number) {
  if (!/[^\x00-\x7f]/.test(text)) return Math.max(0, Math.min(text.length, at + count))
  const { next, previous } = graphemeSteps(text)
  for (let i = 0; i < Math.abs(count); i++) {
    const target = count < 0 ? previous(at) : next(at)
    if (target === at) break
    at = target
  }
  return at
}
export const dropLastGrapheme = (text: string) => text.slice(0, moveGraphemes(text, text.length, -1))
export function limitGraphemes(text: string, maxUnits: number) {
  if (text.length <= maxUnits) return text
  return text.slice(0, graphemeSteps(text).start(maxUnits))
}
