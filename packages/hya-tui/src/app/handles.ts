import type { KeyEvent, PasteEvent } from "@opentui/core"
import type { InputHistory } from "../composer/input"
import type { Rect } from "../state/panes"

export interface PaneInputHandle { onKey(event: KeyEvent): void; onPaste?(event: PasteEvent): void }
export interface CommandPaneHandle { active(): boolean; open(text?: string): void; key(event: KeyEvent): boolean; paste(text: string): void }
export interface TranscriptScroller { page(direction: -1 | 1): void; top(): void; bottom(): void }
export interface DiffScroller { line(direction: -1 | 1): void; page(direction: -1 | 1): void; top(): void; bottom(): void }
export interface UiHandles { workspaceInput?: { onKey(e: KeyEvent): void; onPaste(e: PasteEvent): void }; paneInputs?: Map<string, PaneInputHandle>; paneBounds?: Map<string, () => Rect>; invalidateLayout?: () => void; transcript?: TranscriptScroller; pageApprovalDetails?: (d: -1 | 1) => boolean; panes?: Map<string, DiffScroller>; viewers?: Map<string, TranscriptScroller>; diff?: DiffScroller; command?: CommandPaneHandle; composerHistory?: InputHistory; commandHistory?: InputHistory; composerHeight?: () => number; expandChip?: (i?: number) => boolean; pasteClipboard?: (raw: boolean) => Promise<boolean>; composerInput?: { text: string; cursor: number }; commandInput?: { text: string; active: boolean; originSidebar: boolean } }
