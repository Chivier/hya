# 0.66.4

## Live upgrades

- **Keep ACP conversations running through an upgrade (#551).** Paseo and other ACP clients now wait for the actual reply when an older Hya process is still running the session. Reconnecting restores pending questions and permission prompts. A delayed cancellation can no longer stop a newer turn.
- **Apply permissions in the process running the task.** Approvals and revocations now reach the active tool session. If an older process has already closed its database writer, a temporary approval covers only the current call and Hya may ask again.

## Other fixes

- **Session storage and remote access (#545, #546).** A cancelled handoff restores the event sequence and cached views. Remote clients receive deletion notices for their own projects, visitor grants can be edited offline, and relay hosts keep answering heartbeats during token rotation.
- **Providers and tools (#547, #549).** Provider requests respect account settings and can refresh authentication after a retry. Manual compaction excludes a final refused turn. MCP discovery follows pagination and preserves error details, and grep reports consistent line numbers in files with mixed line endings.
- **Terminal and installer (#548, #550).** The TUI keeps Unicode characters intact while editing and refreshes session views from complete snapshots. Releases now include the verified, signed manifest at publication time. The installer repairs incomplete shared OpenTUI files.
