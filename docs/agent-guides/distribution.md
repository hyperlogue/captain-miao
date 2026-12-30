# Build and distribution rules

Use for build scripts, server payloads, packaging, executable installation and
CI changes. [Crate split](../crate-split.md) owns the architecture; the
[release skill](../../.claude/skills/release/SKILL.md) owns release execution.

## Dependency updates

Allow seven full days after publication before adopting a dependency.
Run `nix develop -c cargo update` to apply the registry cooldown from
`.cargo/config.toml`. For Git dependencies and flake inputs, select revisions
from upstream history at the cutoff. Tower is exempt: take its latest `main`.
For nixpkgs, use a published `nixos-unstable` channel snapshot. Check transitive
flake inputs too.
After updating Fenix, match `rust-toolchain.toml` to the shell's `rustc --version`.
Before running the workspace tests with a new Cargo, verify its test executable
layout still invokes private roots with
`nix develop -c cargo test -p cm-core --lib --locked roots::tests::tests_run_with_private_roots -- --exact`.

## Embedded server payloads

- `CM_SERVER_PAYLOAD_MANIFEST` is the only switch for embedding servers.
  An ordinary build leaves it unset and the table empty; set but invalid is a
  hard build error. `build.rs` watches each archive, so avoid rewriting identical
  bytes and triggering a full LTO relink.
- Publish bundled dashboards: `SHIPPING_VARIANT` includes one x86-64 glibc
  server and supplies release dashboards and the four npm platform packages.
  `ALL_SERVER_VARIANT` is the extra GitHub-only download with all four servers.
  Shipping a plain build under `miao-v…` removes auto-deployment for its users;
  `no_default_variant_is_the_plain_build` pins this distinction.
- `CM_TOWER_PAYLOAD_MANIFEST` embeds one complete tar/XZ archive per target
  (`tower-cli`, `tower`, `tower-terminal-pool`). Only `dist --tower` sets it
  non-empty. Tower comes from the revision `Cargo.lock` pins for
  `tower-launcher`, using Tower's own lockfile. The nested `tower-release`
  profile keeps optimization level 3 and unwinding, with fat LTO, one codegen
  unit and stripping. Its SQLite trim preserves STAT4, JSON and hooks.
  Preset 9 shares a 64 MiB dictionary across companions; decoding happens on
  the dashboard before uploading plain binaries. The manifest names the target,
  SHA-256 of the deterministic tar, and archive path. Validate the digest and
  all three regular members before uploading any of them.
- Install executables on a fresh inode using xtask's `install`. Copying over a
  previously run file breaks macOS vnode-bound signatures and subsequent execs
  die with `SIGKILL (Code Signature Invalid)`.

```sh
cargo build --workspace
cargo build --no-default-features   # local-only dashboard
cargo xtask dist --list
cargo xtask dist                    # default: shipping variants
cargo xtask dist --variant bundle-linux-x86_64 --tower   # also carries Tower
cargo xtask prepare-servers --out dist/servers
miao --version                     # reports embedded servers
```

For a live provisioning test, designate a disposable ssh target and use the
full recipe in `src/backend/provision.rs`. `cargo xtask dist` writes one manifest
per variant; pass it via `CM_SERVER_PAYLOAD_MANIFEST` to the test build.
There is no `bundle-*` Cargo feature.

## Naming and publication

- Shipping binaries drop `captain-`; Cargo/npm packages, nix attrs and config,
  state and cache directories keep it. `xtask/src/server.rs` keeps `SERVER_PKG`
  and `SERVER_BIN` separate so a successful build can locate its output.
- Tarballs follow binary names: `miao-v…`, `miao-bundled-all-server-v…`,
  `miao-server-v…`. `scripts/stage-npm-packages.sh` must select the first by
  exact name; a loose glob can stage the daemon as the dashboard.
- Uploaded artifact names keep `captain-miao-`: the release job collects
  `pattern: captain-miao-*`.
- Bump `[workspace.package] version` and refresh `Cargo.lock` before tagging.
  The `verify` job rejects a tag that differs from that commit's version or
  lacks populated changelog notes. Tags use `v` followed by plain SemVer.
- Pass GitHub Actions expression values into shell scripts through `env:`.
  No `run:` body may interpolate a `${{ }}` expression.
- GitHub assets, npm platform packages and the launcher share one `publish`
  job and one `release` environment approval. Keep the workflow filename and
  environment name for npm Trusted Publishing. **Re-run failed jobs** checks
  for the release before downloading build artifacts, leaves published assets
  and notes untouched, and skips existing npm versions. Only a GitHub 404 permits
  creation; other lookup failures and unfinished drafts stop publication.
- npm always stages the published GitHub assets, including on the first attempt.
  Clear build tarballs before downloading them so a missing asset cannot fall
  back to rebuilt bytes. Stage once, publish platforms, wait for visibility,
  then publish the launcher. The publish job never executes release binaries.
- The launcher waits up to ten minutes for all exact platform pins to become
  visible, revalidating npm metadata on each poll. The deadline includes registry
  requests. Run `node --test scripts/release-workflow.test.mjs
  scripts/wait-for-npm-packages.test.mjs` in `nix develop` when changing
  publication; CI runs both suites with fake GitHub/npm commands.
