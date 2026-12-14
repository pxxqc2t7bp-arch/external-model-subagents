# Contributing to External Model Subagents

## Development Setup
Requires Rust stable (`edition = "2021"`) and `git`.

```bash
cargo clippy --all-targets -- -D warnings
cargo test
cargo test --release -- --ignored
```

Run `./scripts/build-release.sh` to build the same binary as the installer and the 1 MiB CI check. The script prints the executable path and uses rustup to install the pinned nightly and Rust sources if missing. It builds the standard library with size optimizations. The compact x86-64 GNU/Linux and Windows builds use `panic=abort` to fit the size limit. Stable Rust remains the default for development and tests.

## Publishing a release

1. Update the version in `Cargo.toml`, `Cargo.lock`, `plugin.json` and the embedded Subagents app. Add a matching `## [X.Y.Z]` section in `CHANGELOG.md`.
2. Merge the tested change to `main`. Pull requests and main builds produce a `verified-release` artifact after all three native installers pass their smoke tests.
3. From the intended main commit, create an annotated `vX.Y.Z` tag and push that tag to `origin`. The tag workflow verifies the version and main ancestry, regenerates the archives, writes `SHA256SUMS`, and publishes the matching changelog entry and generated GitHub notes with the assets.
4. Check the published release and verify downloads with `sha256sum --check SHA256SUMS` or `shasum -a 256 -c SHA256SUMS`. Use a new patch version to replace a published build.

## Engineering & Anti-Bloat Rules
Please read [AGENTS.md](./AGENTS.md) before opening a pull request:
1. **Keep `Cargo.toml` Pure `std`**: Do not add async runtimes (`tokio`), HTTP stacks (`reqwest`), or utility crates (`dashmap`, `regex`).
2. **Avoid Over-Defensive Coding**: Validate inputs once at ingress (`protocol.rs`, `main.rs`, `SwarmSpec::from_args`, config loaders). Do not duplicate validation, invent per-module error enums, or leave dead shims.
3. **Respect Heap & Binary Budgets**: Every streaming path must stay `O(1)` in RAM under `EXT_MODELS_MAX_HEAP_MB=4`, and stripped release binaries must remain `< 1 MiB`.
