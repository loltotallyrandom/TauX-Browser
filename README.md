# TauX

A desktop web browser built with Tauri v2 and Rust, using Chromium (CEF) as the engine.

## Status

Early alpha. It is used daily by its developer, but expect rough edges and bugs. Maintained by one person, so issue replies may be slow.

## Building from source

You need Rust, the Tauri v2 CLI (`cargo install tauri-cli --version "^2"`), and the usual Linux build dependencies for Tauri.

```
cd src-tauri
cargo build --release
```

The first build downloads CEF and compiles all dependencies, so it takes a while and needs several GB of free disk space.

Chromium's sandbox needs its helper to be root-owned. After each build:

```
sudo chown root:root src-tauri/target/release/chrome-sandbox
sudo chmod 4755 src-tauri/target/release/chrome-sandbox
```

Do not use `--no-sandbox` as a workaround.

Then run `src-tauri/target/release/taux`.

## AI chat (optional)

The AI chat needs your own OpenRouter API key. Copy `src-tauri/.env.example` to `src-tauri/.env` and fill it in. Without a key, the rest of the browser works as normal.

## Memory profiles

The default profile keeps site isolation on. The "lite" profile uses less memory but disables the sandbox and site isolation, so it is less secure.

## Known issues

- Windows support is newer and less tested than Linux.
- Some sites that only offer H.264 video may not play.
- Ad blocking is sometimes detected by YouTube.

## License

MIT. See LICENSE. This project bundles or depends on Chromium Embedded Framework and other third-party software under their own licenses.
