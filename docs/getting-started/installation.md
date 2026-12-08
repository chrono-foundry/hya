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

By default, the installer sets up all **22 official bundles** (model providers, TUI components, subagents, `goal`/`loop`/workflows, and coding tools). If you want a lighter footprint, pass `--profile` or `--bare`:

```sh
# Lightweight coding setup (TUI presets, model providers, and file tools)
curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --profile minimal

# Minimal 8-tool core runtime only (install bundles later with `hya bundle install`)
curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --bare
```

| Profile | What gets installed |
| --- | --- |
| `default` | All 22 official first-party bundles (recommended) |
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

Before it downloads anything else, `hya update` checks the release's `SHA256SUMS` against its keyless Sigstore signature (`SHA256SUMS.sigstore.json`, made by hya's release workflow for that version's tag), then installs only an archive that matches those checksums. It refuses releases published without that signature; install one of those with the one-line installer and `--version`. A mirror set in `HYA_RELEASES_URL` is checked against its own `SHA256SUMS` only.

## Uninstall

Stop the background server first, then remove the installed binary and runtime directory:

```sh
hya server stop
rm -f  ~/.local/bin/hya
rm -rf ~/.local/lib/hya
```

Your configuration (`~/.config/hya`), session history (`~/.local/state/hya`), and installed bundles (`~/.local/share/hya`) stay untouched in case you reinstall later—delete those folders too if you want a complete wipe.

Next up: head to the **[5-Minute Quickstart](quickstart.md)** to connect a model and run your first task.
