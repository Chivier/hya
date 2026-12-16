import type { PickerAction } from "./store"

export const sessionPickerActions: readonly PickerAction[] = [
  { id: "rename", key: "f2", label: "F2 rename", prompt: "value" },
  { id: "delete", key: "d", ctrl: true, label: "Ctrl+D delete", prompt: "confirm", confirmText: 'Delete "{label}"? This cannot be undone · Enter confirms · Esc cancels' },
  { id: "archived", key: "a", ctrl: true, label: "Ctrl+A archived sessions (show or hide; opening one unarchives it)", prompt: "none" },
  { id: "allProjects", key: "f3", label: "F3 all projects", prompt: "none" },
]
