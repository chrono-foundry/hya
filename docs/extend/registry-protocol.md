# Open Static Registry Protocol

Hya ships the core, migration tool, and frontend runtimes in its release
archive. Bundle publishers version and distribute their own packages. A
static registry advertises releases, dependencies, named profiles, and
artifacts for each target and native ABI. The official [bundle repository]
builds and signs the 21 packages in the `default` profile. The [official
registry] is enabled automatically alongside any community registries you add.

Official releases use short-lived Fulcio certificates issued to GitHub
Actions OIDC identities. Hya verifies the exact archive bytes, certificate
policy, and Rekor material with pinned Sigstore trust roots. The publisher
needs no long-lived signing key. A `file://` mirror carries archives and
their detached verification material for air-gapped installs.

## Registry v1 deprecation and sunset

Registry Schema v1, `/.well-known/hya-registry.json`, and all `/v1/**`
routes are **deprecated in Hya 0.56.0 (HT-19.2)**. The v1 discovery and
`/v1/**` responses stay byte-compatible during the Native ABI v3 transition.
Official clients use `/.well-known/hya-registry-v2.json` and `/v2/**`.
The official v1 endpoints are scheduled for removal in **0.59.0**,
three minor releases after deprecation. During the transition,
Hya still reads v1 community and offline catalogs for portable bundles.
The bundle CLI warns on stderr when it uses a v1 catalog or URL.

Native installation requires ABI v3. Existing SQLite rows written for ABI
v1 or v2 remain visible in `hya bundle list` and can be removed or replaced.
Run `hya bundle upgrade --all -y` to select compatible releases, including a
v3 replacement at the installed version. Native v3 uses a C boundary and
batched [conduits](native-v3-conduits.md). See the [migration guide](native-abi-migration.md).

## Usage

```sh
hya bundle registry list --json
hya bundle registry add community https://packages.example.org/hya
hya bundle registry refresh community
hya bundle search --remote --registry official ''
hya bundle info --registry official hya/hashline
hya bundle install --profile default --require-official -y
hya bundle upgrade --all -y
hya abi info --json
```

- `registry add NAME URL` adds or replaces a named root. `registry remove
  NAME` removes it and can disable the implicit `official` root.
  `registry refresh [NAME]` fetches the index or revalidates its ETag.
- `search --remote QUERY` searches configured indices (optionally narrowed with
  `--registry NAME|URL`, `--installed`, `--scope`, or `--json`). An empty query
  lists a remote catalog. `info [--registry NAME|URL] ID` shows release
  metadata; omitting `--registry` inspects local scopes first and falls back to
  configured registries for qualified `publisher/name` IDs when `--scope` is not
  narrowed.
- `install ID[@VERSION]` resolves dependencies and selects an artifact by
  target and, for native bundles, ABI major and its compatibility metadata. `--profile NAME`
  installs the profile's bundle specifications. `--registry NAME` or
  `--registry URL` selects a source. A direct URL can use HTTPS, loopback HTTP
  (for example `http://127.0.0.1:8080`), or a local `file://` path.
  `--require-official` verifies official Sigstore provenance for every
  archive in the dependency closure. The registry release must list every
  prerequisite declared inside the archive. Installs from the built-in `official`
  registry enforce the same policy automatically. `-y` accepts prompts.
- `install --from-source` permits a pinned source build when no prebuilt
  archive matches. `--auto-toolchain` permits installing the exact Rust
  compiler through rustup. The confirmation shows the exact Git commit,
  required `rustc -V` output, and ABI SDK URL or local path before the SDK
  is downloaded or extracted. The resulting build has `local` trust.
- `upgrade ID` or `upgrade --all` selects compatible releases for
  installed user bundles, including a switch of native ABI major at the installed version.
  The staged `hya update` executable checks installed native bundles and can
  synchronize matching archives (accepting
  `--from-source` and `--auto-toolchain` when a pinned source rebuild is
  needed). Both commands require a verified official replacement for any
  installed official bundle. Run `hya server restart` to activate native
  library or provider changes.
- The release installer uses the `default` profile. Choose one with
  `scripts/hya-install.sh --profile NAME --registry URL`. Use
  `scripts/hya-install.sh --bare` to install Hya and its runtimes alone.

To mirror the profile, run this on a connected machine with the destination
host's ABI. Use `--abi-digest HEX` to select another legacy digest. Mirrors
carry the selected artifact per release and use the source registry's
schema version. Mirroring a deprecated v1 profile prints a warning.

```sh
hya bundle mirror --profile default --target x86_64-unknown-linux-gnu \
  --out ./hya-mirror
```

Copy the mirror and matching Hya release to the offline machine and run:

```sh
hya bundle install --profile default --registry file:///srv/hya-mirror -y
hya bundle info --scope user hya/hashline
```

To host a community registry, serve the discovery, index, and bundle
manifests below from a static HTTPS origin. Upload each `.hyabundle` and
record its exact size and SHA-256. Relative URLs keep a registry relocatable.
Publish profiles and ABI snapshots as needed. Clients try configured
registries in order, with the implicit official root first. The registry's
name determines whether clients enforce the built-in official policy. The
manifest trust tier cannot grant installed trust. Verification determines
the installed tier.

## Artifact download cache

Hya caches verified registry downloads by SHA-256 as `<sha256>.hyabundle`
and, when supplied, `<sha256>.sigstore.json`. The cache directory is
`$HYA_HOME/cache/registry/artifacts/` when `HYA_HOME` is nonempty,
otherwise `$XDG_CACHE_HOME/hya/registry/artifacts/` when `XDG_CACHE_HOME`
is nonempty, or `$HOME/.cache/hya/registry/artifacts/` by default.

Set `HYA_REGISTRY_NO_CACHE=1` to bypass cache reads and writes. Hya trims
whitespace and lowercases ASCII letters when reading the value. An unset
variable, an empty value, `0`, `false`, or `no` leaves caching enabled.
Every other text value disables it.

`file://` mirrors and `file://` artifact URLs always bypass the download
cache. On a cache hit Hya still verifies the archive size, SHA-256, and
applicable Sigstore policy. If the cached files are missing or fail
verification, Hya fetches the artifact and any declared Sigstore sidecar
from the registry URLs.

## Interface definitions

The following object schemas describe the JSON fields. A `?` marks a field
that may be omitted or null. Other fields are required. Discovery, index,
bundle, profile, and ABI snapshot objects in deprecated Schema v1 reject
unknown fields, including fields on nested releases and artifacts. Registry
v2 clients accept additive unknown fields. `u32` and `u64` are unsigned
JSON integers. `SHA256` is a
string of 64 hex characters. Bundle IDs use `publisher/name`. Profile
entries and release prerequisites may pin a version as `id@version`.

### Discovery and index

Clients first request `GET /.well-known/hya-registry-v2.json` for
`Discovery`. If it returns 404 (or is absent from a file mirror), clients
request deprecated `/.well-known/hya-registry.json`. If that file is
also absent, clients use the default deprecated `/v1/` route templates.
An invalid v2 response or failed request surfaces as an error. URL fields accept registry-relative
paths and absolute URLs. Bundle templates use `{publisher}` and `{name}`,
or `{id}`. Profile templates use `{name}`. Clients accept and ignore the
retired ABI v2 `abi_url_template` field.

```text
Discovery = {
  protocol_version: 2, name: string, display_name?: string,
  index_url: string, bundle_url_template: string, profile_url_template?: string,
  advisories_url?: string, search_api_url?: string
}
```

`GET /v2/index.json` returns `Index` and may supply an `ETag`.

```text
Index = { schema_version: 2, generated_at: string, profiles: string[],
          bundles: IndexEntry[] }
IndexEntry = {
  id: string, publisher: string, name: string, summary: string,
  runtime_kind: string, has_tui: boolean, trust_tier: string,
  capabilities: string[], latest_version: string, tags: string[],
  supported_targets: string[], supports_source_build: boolean
}
```

### Bundles, profiles, and ABI snapshots

`GET /v2/bundles/<publisher>/<name>.json` returns `BundleManifest`.
Versions use SemVer. `hya_version_req` is a SemVer requirement on the host.
Use `any` for portable artifacts and the full Rust target triple for native
artifacts. Native artifacts require `abi_major: 3`. Official artifacts require `sigstore_bundle_url`.

```text
BundleManifest = { schema_version: 2, id: string, publisher: string,
                   trust_tier: string, homepage?: string, overview_url?: string,
                   versions: Release[] }
Release = { version: string, published_at: string, hya_version_req?: string,
            requires: string[], runtime_kind: string, artifacts: Artifact[],
            source?: SourceRecipe }
Artifact = { target: string, abi_major?: u32, abi_digest?: SHA256,
             filename: string, download_url: string, sha256: SHA256,
             size_bytes: u64, sigstore_bundle_url?: string,
             encoding?: Encoding, required_interfaces?: Requirement[],
             optional_interfaces?: Requirement[] }
SourceRecipe = { git_url: string, commit: string, subdir?: string,
                 crate_dir: string, abi_version: u32, compatible_abi_sdk?: string,
                 encoding?: Encoding, required_interfaces?: Requirement[],
                 optional_interfaces?: Requirement[] }
Encoding = "protobuf" | "protojson"
Requirement = { interface_id: u32, min_revision: u32 }
```

`GET /v2/profiles/<name>.json` returns `Profile`.

```text
Profile = { schema_version: 2, name: string, version: string,
            description: string, bundles: string[] }
```

In Registry v2, a native artifact is keyed by `target` and `abi_major`.
ABI v3 publishes the same encoding and interface declarations as `bundle.yaml`.
Both requirement lists default to empty. IDs and revisions must be positive
and an ID may appear in only one list. For example, a v3 release that
requires SessionStore revision 1 publishes `"abi_major": 3`,
`"encoding": "protobuf"` and
`"required_interfaces": [{"interface_id": 1, "min_revision": 1}]`.
If the host's revision is too old, Hya can select an older release with
compatible v3 requirements. With no compatible release, Hya reports the
missing interface and minimum revision before downloading the archive.

Publish ABI v3 source recipes with `abi_version: 3`, the source manifest's
declarations, and `compatible_abi_sdk` pointing to the Rust v3 SDK archive.
Registry source recipes pin a full Git commit.

Deprecated Schema v1 uses protocol and schema version 1, routes under
`/v1/`, and `abi_version` in place of the artifact's `abi_major`.
Publish only the legacy fields and legacy artifacts to those routes. For
migration, publish a v2 catalog alongside the existing v1 catalog and keep
the v2 and v1 discovery documents at separate paths.

A registry source recipe can use `compatible_abi_sdk` to point to an SDK
archive. The official HTTPS registry must supply a detached
`<sdk_url>.sigstore.json` proof from the Hya release workflow. The archive
cache lives under `$XDG_CACHE_HOME/hya/abi-sdk/v3/<origin_sha256_prefix>/`.
The origin key includes the registry name, registry root and SDK URL.

Packing, verification and registry installation validate native library
headers for the declared Rust target without loading the library. Linux
packages must contain a little-endian ELF64 shared object. Darwin packages
must contain a 64-bit Mach-O dylib or a universal dylib with a matching
slice. The packaged library must match its `library_sha256` metadata.

### Advisories

`GET /v2/advisories.json` returns `Advisories`. Both registry versions use
the same signed advisory feed format. The official Registry v2 serves the
signature over the exact JSON bytes at `/v2/advisories.json.sigstore.json`.
A matching bundle ID and archive digest identifies a yanked artifact.

Advisory signature and transport policy:

- **Official registries and official artifacts:** A registry selected as
  `official`, an install using `--require-official`, and any artifact declaring
  `sigstore_bundle_url` or `trust_tier: official` require discovery to declare
  `advisories_url`, and both `advisories.json` and its detached
  `advisories.json.sigstore.json` must be available. Hya verifies the signature
  against the official advisory workflow policy and saves the highest verified
  `generated_at` in
  `$XDG_CACHE_HOME/hya/registry/<registry-name>/advisories-state.json` (or under
  `~/.cache`). A feed older than that timestamp is rejected.
- **Third-party HTTPS and local mirrors:** Third-party HTTPS registries and
  local `file://` or loopback HTTP registries permit an unsigned
  `advisories.json` (or omitting `advisories_url` when no feed is hosted) unless
  `--require-official` is requested or an official Sigstore artifact is being
  installed. Unsigned advisory feeds still validate `schema_version`, RFC 3339
  `generated_at`, and SHA-256 digests.
- **No HTTPS downgrade:** HTTPS registries cannot downgrade to non-HTTPS URLs
  in resolved manifest, artifact, SDK, or advisory URLs, nor across HTTP
  redirects.
- **Freshness:** For signed feeds on HTTPS registries, `generated_at` can be at
  most 30 days old and at most 10 minutes ahead of the local clock. Set
  `HYA_ADVISORY_MAX_AGE_DAYS` to a non-negative integer to adjust the age limit.
  Offline `file://` mirrors enforce RFC 3339 and the saved timestamp without a
  wall-clock expiry.

```text
Advisories = { schema_version: 1, generated_at: RFC3339 string, advisories: Advisory[] }
Advisory = { bundle_id: string, version: string, sha256: SHA256,
             severity: string, reason: string }
```

### Client configuration

`bundle-registries.json` lives alongside `config.toml` under the Hya config
directory (see [Environment & File Paths](../reference/env-and-paths.md)). Both
top-level fields are optional and default to the values shown below. Registry
URLs accept HTTPS, loopback HTTP, and local `file://` paths. `HYA_REGISTRY_URL`
overrides the implicit official URL.

```json
{
  "official_disabled": false,
  "registries": []
}
```

Each entry is `{name: string, url: string}`.

### Sigstore verification and trust tiers

The verifier applies these six X.509 extensions to the Fulcio leaf after
cryptographic verification. The artifact policy uses the official bundle
repository’s tagged `.github/workflows/release-official-bundle.yml` and
accepts source repository claims from the bundle repository or registry. The advisory
policy uses the official registry and its tagged
`.github/workflows/release-advisories.yml`.

| X.509 OID | Claim | Required value |
| --- | --- | --- |
| `1.3.6.1.4.1.57264.1.8` | OIDC issuer v2 | `https://token.actions.githubusercontent.com` |
| `1.3.6.1.4.1.57264.1.17` | Source repository owner ID | `338064108` (Chrono Foundry) |
| `1.3.6.1.4.1.57264.1.12` | Source repository URI | Exact repository in the verification policy |
| `1.3.6.1.4.1.57264.1.9` | Build signer URI | Exact workflow path followed by `@refs/tags/<tag>` |
| `1.3.6.1.4.1.57264.1.14` | Source repository ref | `refs/tags/<tag>` |
| `1.3.6.1.4.1.57264.1.11` | Runner environment | `github-hosted` |

`official` means successful verification under the official policy. A bundle
at this tier can request `tool_plane: full`. `verified` is reserved for
downstream verification policies and uses the internal-public plane.
`local` covers unsigned packages, project sources, and local builds and
also uses the internal-public plane.

### Host and prepared native metadata

`hya abi info --json` returns the running host's ABI descriptor.
The release's `abi-manifest-<target>.json` contains the same fields with
`hya_version` omitted.

```text
AbiInfo = { hya_version: string, target: string, abi_semver: string,
            abi_major: u32, interfaces: map<string, u32>,
            revisions: map<string, u32> }
NativeArtifact = { target: string, abi_version: u32, abi_digest: string,
                   rustc: string, library_sha256: SHA256 }
```

`abi_major` is 3 and `abi_semver` is the ABI release version. Both maps are
keyed by fully qualified interface name. The optional `runtime.native_artifact`
in `.hya-prepared.json` describes the packaged library. It stores
`abi_version: 3` and an empty `abi_digest` for prepared format 5. The
registry artifact omits `abi_digest`. Hya checks the catalog declarations
against the archive during verification and negotiates with the library
when it loads.

`library_sha256` covers the library bytes. Registry artifact `sha256` covers
the complete `.hyabundle`. See [Native Runtime ABI v3](native-abi.md) for
the SDK and [hyabundle Specification](hyabundle-spec.md) for the archive.

[bundle repository]: https://github.com/chrono-foundry/hya-bundles
[official registry]: https://github.com/chrono-foundry/hya-registry
