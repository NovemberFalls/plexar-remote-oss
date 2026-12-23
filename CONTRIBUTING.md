# Contributing

Thanks for helping. Small, focused pull requests are easiest to review.

1. Open an issue first for anything large, so we can agree on the approach.
2. Build as described in the [README](README.md). Windows only, Rust 2024 and Node 24 or newer with pnpm.
3. Match the code around your change: plain-English comments that say why, short functions, no new dependencies
   without a good reason, a `// SAFETY:` comment on every `unsafe` block.
4. Before you push, run:

   ```powershell
   cargo fmt --all -- --config max_width=120,use_small_heuristics=Max
   cargo clippy --all-targets -- -D warnings
   cargo test
   pnpm --dir mcp test
   pnpm --dir app check
   pnpm --dir hub-worker test
   ```

   `agent/src/checks.rs` is kept as it is: if `cargo fmt` changes it, run `git checkout agent/src/checks.rs`.
5. Text in the app is plain, friendly English in sentence case. Text that comes from another computer must only ever be
   shown as text, never as HTML.

By contributing you agree that your work is licensed under the AGPL-3.0-only, like the rest of the project.
For security problems, do not open an issue: see [SECURITY.md](SECURITY.md).
