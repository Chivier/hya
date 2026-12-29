# 0.68.6

## Fixes

- **Keep slow context summaries connected (#737).** Hya used to close the model connection after two minutes, even when the provider was still working. This could discard the summary and its token usage or cause a gateway to end the run. Hya now waits for the provider to finish, subject to its connection and stream timeouts. With `--time-budget`, each summary still gets up to a quarter of the remaining time.
