# 0.64.3

Hya now tells you when an installed official bundle has been retired, without interrupting installation or updates.

## Bundle updates

- **Retirement notices (#498).** Re-running the release installer, `hya update`, and `hya bundle upgrade` disable newly retired official bundles without deleting them. Run `hya bundle enable <BUNDLE_ID>` to keep using one in your profile. Later updates respect that choice.
- **CLI alias (#498).** `hya bundle update` is an alias for `hya bundle upgrade`. Both accept a bundle ID or `--all`.
