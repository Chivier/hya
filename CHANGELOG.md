# 0.68.3

## Changes

- **Install official bundles from hya's own catalog by default (#711).** `hya bundle` and `hya update` now read the signed catalog that the main repository publishes with each bundle release, so a new official bundle version no longer waits for a second repository. The address of the former `hya-registry` is redirected to this catalog wherever it is configured: in saved registries, in `HYA_REGISTRY_URL` and in `--registry`. You don't need to change anything. A registry pinned to a commit and your own registries stay as they are.

## Fixes

- **Verify the catalog right after a release (#711).** A download cache could briefly pair a new catalog file with its previous signature, and verification then failed. The host now looks up the signature by the digest of the file it received.
