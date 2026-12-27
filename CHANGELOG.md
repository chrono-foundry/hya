# 0.68.2

## Fixes

- **Keep conversations working when old and new bundles are installed together (#708).** On 0.68.1, upgrading a single official bundle could stop every conversation with ``unknown field `mounts` ``. The host now serves bundle manifests in a form that bundles built with an SDK before 4.0.0 can read.
