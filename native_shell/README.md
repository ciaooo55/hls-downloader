# HLS Downloader 10.1.0 Rust Core

This crate owns task state, transfers, scheduling, persistence, and background media actions. Native Messaging lives in `native_clients`; shared protocol and client code live in `crates/`. There is one current Core build.

The native presenter depends on this crate with `default-features = false` and the `presenter-client` feature. That client surface keeps the shared v7 contract, IPC transport/client, Core/desktop spawn helpers, single-instance/profile-path helpers, tray notification/sound helpers and native window utilities available without compiling `CoreRuntime` or the transfer/database implementation into the presenter source graph.

```powershell
cargo test --manifest-path native_shell/Cargo.toml --lib
cargo build --manifest-path native_shell/Cargo.toml --bin hls-downloader-engine
cargo build --manifest-path native_shell/Cargo.toml --bin HLSDownloaderNativeHost
```

The Core owns SQLite and serves the Slint workbench, browser host and native presenter only over the v7 named-pipe contract. Only the current protocol and database schema are supported; older data is never imported automatically.
