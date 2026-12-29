# 0.68.2

## Changes

- **Upgrade every installed official bundle with `hya update` (#707).** The default mode now includes disabled official bundles, which stay disabled, and installs new prerequisites. A bundle that can't be upgraded keeps its version and is listed with the reason, while Hya and the other bundles are updated. Official bundles that you haven't installed are not added.

## Fixes

- **Keep conversations working when old and new bundles are installed together (#708).** On 0.68.1, upgrading a single official bundle could stop every conversation with ``unknown field `mounts` ``. The host now serves bundle manifests in a form that bundles built with an SDK before 4.0.0 can read.
