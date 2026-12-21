# Vendored Crates & Local Patches

This directory vendors two MIT-licensed crates frozen at upstream release versions so Teabloom can use a single `gpui = "=0.3.0"` dependency (matching `gpui-kit = "1.0.0"`) with zero duplicate GPUI versions in `Cargo.lock`.

**Zero Rust source files are modified** in either crate. Only `Cargo.toml` manifests are patched as listed below.

## Crates

| Crate | Upstream Version | License | Upstream Repository |
| --- | --- | --- | --- |
| `zorite-editor` | `0.11.17` | MIT (`vendor/zorite-editor/LICENSE`) | https://github.com/packetThrower/zorite-editor |
| `gpui-bidi` | `0.1.3` | MIT (`vendor/gpui-bidi/LICENSE`) | https://github.com/packetThrower/gpui-bidi |

## Manifest Patches (2 `Cargo.toml` files)

1. **`vendor/gpui-bidi/Cargo.toml`**
   - Replaced `gpui = { package = "gpui-pre", version = "0.3.16" }` with `gpui = { version = "=0.3.0", default-features = false }`.
2. **`vendor/zorite-editor/Cargo.toml`**
   - Replaced `gpui = { package = "gpui-pre", version = "0.3.16" }` with `gpui = { version = "=0.3.0", default-features = false }`.
   - Pointed `gpui-bidi` to `{ path = "../gpui-bidi", version = "0.1.3" }`.
   - Replaced `[dev-dependencies.gpui]` `gpui-pre` with `gpui = { version = "=0.3.0", features = ["test-support"] }` and removed unused `examples/demo.rs` (`gpui-pre-platform`, `os-spellcheck`) dev-dependencies.

## Upgrade Note

When `gpui-kit` upgrades to a newer `gpui` release that matches upstream `zorite-editor`, re-check whether upstream `zorite-editor` can be consumed directly from crates.io or re-vendor the new upstream release with the same `Cargo.toml`-only patch.
