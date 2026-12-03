# 0.56.0

## One-time upgrade from Hya 0.55.x

Use the installer for this upgrade. Older `hya update` builds may expect
the ABI v2 lockstep metadata. Set `--prefix` to your existing installation
prefix. Then upgrade the bundles in place.

```sh
curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --bare --prefix "$HOME/.local"
hya bundle upgrade --all -y
```

See the [Native ABI migration guide](docs/extend/native-abi-migration.md).

## Changes

- The SQLite v2 writer group-commits event batches, reserves capacity for interactive work, and checkpoints under WAL pressure at a 256 MiB ceiling. The byte-budgeted projection cache evicts idle sessions and supports degraded RAM acknowledgements and spill recovery.
- Lock-free live text delta coalescing paces steady-state updates at up to 60 Hz per stream. The EventBus shares frames across subscribers and signals lag so clients can resync from durable events.
- Compiled permission rules, typed permission-group replies and member paging in `hya.v2`, and grouped prompts in the TUI and WebUI support parallel tool scheduling by effect class.
- Host-native depth-tiered stream admission, pinned catalog scopes with idle eviction, a 16-shard HTTP/2 pool with shared TLS configuration, and bounded sidecar and MCP pipelining support high-concurrency workloads.
- Native ABI 3.0.0 ships a C-only boundary, batched conduits, the Rust bundle SDK, and a C conformance kit. ABI v2 libraries are retired. Run `hya bundle upgrade --all -y` to migrate legacy registry entries to compatible releases.
- Registry v2 uses `/.well-known/hya-registry-v2.json` and `/v2/**`. Registry v1 is deprecated with byte-compatible endpoints during the transition.
- The [HT-19 acceptance runs](docs/contributing/perf-baselines/ht19-acceptance.md) recorded a 51.4 MiB median bare `text-8` peak RSS, 1,000 simultaneous model streams at about 5.0 million logical tokens/s in steady state, and synchronous HTTP 429 / gRPC `RESOURCE_EXHAUSTED` at 3× offered load. The 300-second rotating half-target soak completed, the SIGKILL probe recovered all 440 committed rows, and matched interactive peak RSS was 79.3% lower.
- The packaged frontend requires backend 0.56.0 or newer. See [Limits and tuning](docs/guide/limits-and-tuning.md) for configuration and benchmark recipes.
