# 0.55.0

- **Native Code Mode.** The Rust `hya-code-mode` crate runs `code-mode__run` in-process on QuickJS-NG via `rquickjs`. Before execution, `oxc_parser` parses the JavaScript for static checks that report precise line and column numbers. The release archive drops `lib/hya/code-mode`, and Code Mode no longer starts a Bun subprocess.
- **Core judge configuration.** Set `[tools.code.judge]` in Config v3 with `endpoint`, `model`, `api_key`, `api_key_file`, and `timeout_ms`. The `api_key` field accepts a literal value, `{env:VAR}`, or `{file:path}`. When the section is unset, hya can still read legacy `code-mode/config.yml` and logs a deprecation warning. The config and profile schemas under `public/schema/v3/` include the new fields.
