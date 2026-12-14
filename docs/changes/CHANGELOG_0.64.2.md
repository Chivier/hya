# 0.64.2

Hya starts faster and uses less peak memory when loading installed bundles. Sessions that replay encrypted reasoning can also keep more of the conversation before automatic compaction.

## Performance

- **Bundle startup (#447, #464, #480).** Hya releases database rows and raw bundle records as it processes them. It reuses the catalog from a verified archive when the installed bytes, digest, and bundle metadata match. Signature and integrity checks still run on every load.

## Fixes

- **Encrypted reasoning (#452).** With the default `auto` token accounting, Hya counts the provider’s reported reasoning tokens once per assistant message. Large encrypted payloads could previously trigger compaction too early. Hya still counts visible metadata and estimates the payload when usage is unavailable. Explicit `estimate` mode is unchanged.
