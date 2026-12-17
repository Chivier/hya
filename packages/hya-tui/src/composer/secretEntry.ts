import { dropLastGrapheme, limitGraphemes } from "./text"

export class SecretEntry {
  private value = ""
  get mask() { return "•".repeat(this.value.length) }
  get length() { return this.value.length }
  append(text: string) { this.value = limitGraphemes(this.value + text.replace(/[\r\n\x00-\x1f\x7f]/g, ""), 4096) }
  backspace() { this.value = dropLastGrapheme(this.value) }
  take() { const r = this.value.trim(); this.value = ""; return r }
  peek() { return this.value.trim() }
  clear() { this.value = "" }
}
