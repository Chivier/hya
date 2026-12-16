# 0.66.5

## Live upgrades

- **Keep one reply running across consecutive upgrades (#553).** Paseo and other ACP clients can keep the same prompt open through two server handoffs. Hya reconnects interrupted polls and resumes reading from the last event it saw. It never automatically resends a prompt, approval or cancellation after a lost response.
- **Protect replies on older servers.** If the intermediate server lacks support for reconnecting polls, Hya waits up to 30 seconds for an inherited turn to finish. If the upgrade times out, the current server keeps running. Retry the upgrade once the reply arrives.
