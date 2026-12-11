# Installation

Install Hya with a single command on **Linux** (`x86_64` and `ARM64` glibc) and **macOS** (Apple Silicon). On **Windows**, Hya runs at full speed inside WSL 2. No local Rust, Node, or Bun installation is required.

## Install on Linux or macOS

Open a terminal and run:

```sh
curl -fsSL https://hya.ed-aisys.com/install.sh | sh
```

The installer verifies release checksums, places `hya` under `~/.local` (`~/.local/bin/hya`), and installs the official `default` bundle profile with Sigstore verification. It never asks for `sudo` or edits your shell config files automatically.

If `~/.local/bin` is not on your `PATH` yet, add it to `~/.zshrc` (macOS) or `~/.bashrc` (Linux):

```sh
export PATH="$HOME/.local/bin:$PATH"
```

Open a new terminal tab and check your installation:

```sh
hya --version
```

> **Linux prerequisites:** Prebuilt Linux binaries target standard `glibc` distributions (Ubuntu, Debian, Fedora, Arch) and use `curl`, `tar`, `xz` (`xz-utils`), and `unzip` (or `python3`).

## Choose a bundle profile

By default, the installer sets up the **21 bundles** of the `default` profile (model providers, TUI components, subagents, `goal`/`loop`/workflows, and coding tools). If you want a lighter footprint, pass `--profile` or `--bare`:

```sh
# Lightweight coding setup (TUI presets, model providers, and file tools)
curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --profile minimal

# Minimal 8-tool core runtime only (install bundles later with `hya bundle install`)
curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --bare
```

| Profile | What gets installed |
| --- | --- |
| `default` | 21 official first-party bundles; every first-party bundle except the optional `hya/hashline` (recommended) |
| `minimal` | Core coding extras, TUI presets, and Anthropic/OpenAI/Gemini/Grok providers |
| `--bare` | Core `hya` runtime only, with zero external bundles |

You can install, enable, or switch profiles anytime after installing—see [Profiles & Bundles](../advanced/profiles-and-bundles.md).

> **Air-gapped machines, custom install paths, or building from source?** See [Offline Mirrors & Source Builds](../advanced/offline-and-source.md) for `hya bundle mirror`, installer flags, and local Rust/Bun build steps.

## Install on Windows (WSL 2)

Hya runs inside **Windows Subsystem for Linux (WSL 2)** on Ubuntu or Debian, while still letting you use the Browser WebUI directly in Edge, Chrome, or Firefox on Windows.

1. **Enable WSL 2 with Ubuntu.** Open **PowerShell as Administrator** and run:

   ```powershell
   wsl --install -d Ubuntu
   ```

   Restart Windows if prompted, create your Linux username and password when Ubuntu opens, and verify WSL version `2` with `wsl -l -v`.

2. **Install Hya inside Ubuntu.** Open your Ubuntu terminal (Windows Terminal works best) and run:

   ```sh
   sudo apt update && sudo apt install -y curl tar xz-utils unzip ca-certificates
   curl -fsSL https://hya.ed-aisys.com/install.sh | sh
   echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc
   source ~/.bashrc
   hya --version
   ```

> **Tip:** Keep your projects inside your Linux home folder (such as `~/code/my-app`) rather than `/mnt/c/...` for fast file watching and Git operations. When `hya` is running, open `http://localhost:3250` in your Windows browser anytime.

## Update Hya

Upgrade to the latest verified release—with automatic rollback if anything fails—by running:

```sh
hya update
```

Need to pin a specific release or reinstall cleanly? Pass `--version <VERSION>` or `--force`:

```sh
hya update --version v1.0.0
hya update --force
```

For official releases, `hya update` verifies `SHA256SUMS` before downloading an archive. It requires the keyless Sigstore `messageSignature` (`SHA256SUMS.sigstore.json`) that hya's release workflow produces with `cosign sign-blob`. It rejects DSSE provenance attestations and releases published without the signature. To install an unsigned release, use the one-line installer with `--version`.

With no version specified, `hya update` compares the verified release tag with the running Hya version using semantic version precedence. It refuses older releases and selects only an archive for the verified tag. To downgrade intentionally to a signed release, pass `--version <VERSION>`. Mirrors set through `HYA_RELEASES_URL` or `HYA_REPO` use their own `SHA256SUMS` and are checksum-only.

## Uninstall

Stop the background server first, then remove the installed binary and runtime directory:

```sh
hya server stop
rm -f  ~/.local/bin/hya
rm -rf ~/.local/lib/hya
```

Your configuration (`~/.config/hya`), session history (`~/.local/state/hya`), and installed bundles (`~/.local/share/hya`) stay untouched in case you reinstall later—delete those folders too if you want a complete wipe.

Next up: head to the **[5-Minute Quickstart](quickstart.md)** to connect a model and run your first task.
