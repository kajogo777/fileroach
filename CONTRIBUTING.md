# Contributing to Fileroach

Use Rust 1.93 or later. Build and test from the repository root.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

Changes to synchronization should include the checks that exercise the behavior they touch. The CLI tests use disposable replicas. Benchmark fixtures and their measured results live under `benchmarks/`. [Peer protocol tests](README.md#test-the-peer-protocol)

The current CLI regression suite is `tests/native_peers.py`. Historical CLI controls and benchmark harnesses for the original process transport require the matching older binaries and source revision.

Run `python3 tests/native_tailnet.py PATH_TO_LINUX_ARM64_BINARY` against the OrbStack Docker context to exercise both native routes using Tailscale and an isolated Headscale relay. [Headscale DERP setup](https://headscale.net/0.27.0/ref/derp/)

## Releases

Use Conventional Commit messages for changes that should appear in the changelog. Use `feat:` for features, `fix:` for fixes, and `perf:` for performance improvements. Note breaking changes using `!` or a `BREAKING CHANGE` footer.

Prefer pure Rust when adding dependencies. Linux release builds link musl and the native code used by `ring`, Zstandard, and the ARM64 SHA-2 backend statically. Packaging rejects executables that declare an ELF interpreter or shared libraries.

Release-plz opens or updates a release PR after CI passes on `main`. It manages the Cargo version and `CHANGELOG.md` from Git tags. Releases are published to GitHub. Merging the release PR tags the release and creates a draft on GitHub. CI builds and smoke-tests archives from the tagged commit for macOS and Linux on arm64 and x86-64, attaches them with `SHA256SUMS`, and publishes the draft. If packaging or upload fails, rerun the failed jobs in that workflow run.

The repository's **Settings → Actions → General** must allow GitHub Actions to create pull requests. If GitHub marks a bot-created release PR's checks as approval-required, select **Approve workflows to run** on the PR.

Publish Fileroach history through `main`. Send only Fileroach release tags to this repository when using a checkout that also holds historical Bento tags.
