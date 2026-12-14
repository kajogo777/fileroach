# Contributing to Fileroach

The Cargo workspace has three crates. [fileroach-core](crates/fileroach-core) owns reconciliation, protocol, journal and filesystem operations. [fileroach](crates/fileroach) exposes the SDK and manages authenticated sessions. [fileroach-cli](crates/fileroach-cli) builds the `fileroach` executable and owns command parsing, bootstrap and updates.

Use Rust 1.93 or later. Build and test from the repository root.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo test --locked -p fileroach
```

Changes to synchronization should include the checks that exercise the behavior they touch. The CLI tests use disposable replicas. Benchmark fixtures and their measured results live under `benchmarks/`. [Peer protocol tests](docs/cli.md#test-the-peer-protocol)

The current CLI regression suite is `tests/native_peers.py`. Historical CLI controls and benchmark harnesses for the original process transport require the matching older binaries and source revision.

Run `python3 tests/native_tailnet.py PATH_TO_LINUX_ARM64_BINARY` against the OrbStack Docker context to exercise both native routes using Tailscale and an isolated Headscale relay. [Headscale DERP setup](https://headscale.net/0.27.0/ref/derp/)

## Releases

Use Conventional Commit messages for changes that should appear in the changelog. Use `feat:` for features, `fix:` for fixes, and `perf:` for performance improvements. Note breaking changes using `!` or a `BREAKING CHANGE` footer.

Prefer pure Rust when adding dependencies. Linux release builds link musl and the native code used by `ring`, Zstandard, and the ARM64 SHA-2 backend statically. Packaging rejects executables that declare an ELF interpreter or shared libraries.

The three crates inherit one version from the root workspace. Release-plz manages the Cargo version and `CHANGELOG.md` and opens or updates a release PR after CI passes on `main`. Merging the release PR creates a tag and a GitHub draft. CI checks that the tag matches the tested source tree, builds and smoke-tests four archives, signs `SHA256SUMS`, and verifies the signature and all archive digests before publishing. If a step fails, rerun the failed jobs in that workflow run.

The signing job uses the `FILEROACH_RELEASE_SIGNING_KEY` secret. Its public key must match `crates/fileroach-cli/src/release-signing-key.der` and the key embedded in `docs/site/install.sh`. Keep a secure recovery copy outside GitHub.

The repository's **Settings → Actions → General** must allow GitHub Actions to create pull requests. If GitHub marks a bot-created release PR's checks as approval-required, select **Approve workflows to run** on the PR.

Publish Fileroach history through `main`. Send only Fileroach release tags to this repository when using a checkout that also holds historical Bento tags.
