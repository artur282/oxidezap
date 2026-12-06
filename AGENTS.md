# OxideZap agent notes

This file holds project-specific build rules. See `README.md` for product
features.

## Build and verification

- `cargo test` is the final word. Run it after every code change.
- On hosts without GTK/WebKit development packages, the -sys build scripts
  only need `pkg-config` metadata. Use:
  `PKG_CONFIG_PATH=/tmp/opencode/pkgconfig/ RUST_FONTCONFIG_DLOPEN=1 cargo test`
  (the stub `.pc` files and library symlinks live in `/tmp/opencode/pkgconfig`
  and `/tmp/opencode/stublib` for this workspace).
- Commits and pushes are allowed. Every commit and push must be based on a feature; do not commit unrelated changes together.
- Push authorization is required only for projects under `/home/arthur/Documentos/Desarrollo/trabajo`.
- For projects under `/home/arthur/Documentos/Desarrollo/personal`, every committed and pushed feature must be linked to an issue. Create the issue first if it does not exist.

## Git workflow

- **Work only on `main`.** No feature branches: features land as commits on
  `main`.
- **One feature, many commits.** Split each feature into a series of commits so
  every step is a separate checkpoint that can be inspected or reverted on its
  own. Keep each commit a coherent, buildable step; never mix unrelated changes
  in one commit.
- **Open the issue before starting, close it when done.** A feature starts by
  creating its issue, and that issue is closed once the feature is finished.
- **Release after the session's issues are closed.** When every issue opened in
  the session is closed, run the release.

### Release

The release workflow (`.github/workflows/release.yml`) runs on any `v*` tag
push and publishes the archive plus the Flatpak and AppImage bundles. The steps
are:

1. Bump `version` in `Cargo.toml` and refresh `Cargo.lock`.
2. Update the release notes in `packaging/oxidezap.metainfo.xml`, the version
   references in `README.md`, and add the `vX.Y.Z` entry to the roadmap list
   at the end of `README.md`.
3. Commit as `chore(release): bump version to X.Y.Z`.
4. Tag `vX.Y.Z` and push the tag.

## Fast Rust iteration with Blaze

Blaze (<https://github.com/indexable-inc/blaze>) replaces cargo/rustc for the
edit loop. It is installed from `https://ix.dev/blaze` into `~/.cargo/bin` and
this repository pins the last x86-64 release that published a binary,
`0.20261122.0` (`blaze version` prints `nightly-2026-10-27`).

Use the wrapper so the pkg-config environment above is preserved:

```sh
./scripts/blaze.sh check      # type check, no code produced
./scripts/blaze.sh test       # run tests
./scripts/blaze.sh build      # JIT-on-call executable
```

Rules:

- Blaze is **not** wired into plain `cargo build` (`blaze` is the only way in)
  and does not touch C/C++, so it does not speed up the WebKitGTK build.
- It uses its own pinned nightly, ignoring `rust-toolchain` and rustup.
  Keep `cargo test` and CI as the final authority; if blaze and cargo disagree,
  cargo wins and the difference is a blaze bug.
- Blaze needs a toolchain shelf under `~/.blaze/v2/toolchain/`. The installed
  x86-64 release has no `toolchain fetch` subcommand and the shelf was not
  published with it, so `blaze check` currently fails with "the toolchain
  manifest ... not there" on this host. When that happens, use
  `cargo check`/`cargo test`; on a host with a working shelf (or a newer
  x86-64 release with `toolchain fetch`) the wrapper above is the fast path.
- Reinstalling with `curl -fsSL https://ix.dev/blaze | sh` follows the stable
  channel; a pinned version needs `--version 0.YYYYMMDD.N`. Check release
  assets for an `x86_64-unknown-linux-gnu` build before upgrading.

## GUI QA

For desktop-app testing on this Linux machine, always use the
`computer-use-linux` MCP instead of screenshots or blind clicks.

Workflow:

1. `get_app_state({ app_name_or_bundle_identifier, include_screenshot: false, max_tree_bytes: 0 })` → snapshot_id.
2. `get_tree_page({ snapshot_id, query })` to locate controls by name or role.
3. `list_windows` / `activate_window` before targeted keyboard input.
4. Act with `element_index` + `snapshot_id`: click, type_text, perform_action, set_value. Use `press_key` for Enter/Escape.
5. Verify with a fresh `get_app_state`; check the resulting tree node, not just `ok`.
6. Screenshots only for canvas, games, or other accessibility-free surfaces.
