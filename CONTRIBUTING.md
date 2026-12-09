# Contributing to Fileroach

Use Rust 1.93 or later. Build and test from the repository root.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

Changes to synchronization should include the checks that exercise the behavior they touch. The CLI tests use disposable replicas. The OrbStack suite uses a VM and a container as real sync targets. Benchmark fixtures and their measured results live under `benchmarks/`. [CLI and OrbStack tests](README.md#orbstack-tests)

## Releases

Use Conventional Commit messages for changes that should appear in the changelog. Use `feat:` for features, `fix:` for fixes, and `perf:` for performance improvements. Note breaking changes using `!` or a `BREAKING CHANGE` footer.

Release Please opens or updates a release PR after CI passes on `main`. It manages the version in `Cargo.toml`, `Cargo.lock`, and the release manifest, along with `CHANGELOG.md`. Merging the release PR tags the release and creates a draft on GitHub. CI builds and smoke-tests archives from the tagged commit for macOS and Linux on arm64 and x86-64, attaches them with `SHA256SUMS`, and publishes the draft. If packaging or upload fails, rerun the failed jobs in that workflow run.

The repository's **Settings → Actions → General** must allow GitHub Actions to create pull requests. If GitHub marks a bot-created release PR's checks as approval-required, select **Approve workflows to run** on the PR.

Publish Fileroach history through `main`. Send only Fileroach release tags to this repository when using a checkout that also holds historical Bento tags.
