# SinClicker

Windows autoclicker (Rust + Slint). Before finishing run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`.

Releases: push a `vX.Y.Z` tag on a `main` commit that passed CI. `.github/workflows/release.yml` builds the exe and drafts the release; edit the notes, then publish. Never upload a locally built exe or run `gh release create` by hand: local builds contain the Windows user name in their build paths.
