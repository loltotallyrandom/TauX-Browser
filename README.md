# TauX

A desktop web browser built with Tauri v2 and Rust, using Chromium (CEF) as the engine. Linux only for now.

## Status

Early alpha. So expect rough edges and bugs. Maintained by a one person, so issue replies may be slow.

## Download

Linux (x86_64, Debian/Ubuntu): get the latest `.deb` from the [Releases page](https://github.com/loltotallyrandom/TauX-browser/releases).

## Building from source

You need Rust, the Tauri v2 CLI (`cargo install tauri-cli --version "^2"`), and the usual Linux build dependencies for Tauri.

```
cd src-tauri
cargo build --release
```

The first build downloads CEF and compiles all dependencies, so it takes a while and needs several GB of free disk space.

Chromium's sandbox needs its helper to be root-owned. After each build:

```
sudo chown root:root target/release/chrome-sandbox
sudo chmod 4755 target/release/chrome-sandbox
```

Do not use `--no-sandbox` as a workaround.

Then run `./target/release/taux`. All of these commands run from the `src-tauri` folder.

For the memory trimming helper (optional), build it from the repository root and copy it next to the binary:

    gcc -shared -fPIC -O2 -o libqbtrim.so qbtrim.c -lpthread
    cp libqbtrim.so src-tauri/target/release/

Without it the browser works, and renderers just aren't trimmed.

## AI chat (optional)

The AI chat needs your own OpenRouter API key. Copy `src-tauri/.env.example` to `src-tauri/.env` and fill it in. For an installed copy, put the `.env` file next to the `taux` binary. Without a key, the rest of the browser works as normal.

## Memory profiles

The default profile keeps site isolation on. The "lite" profile uses less memory but disables the sandbox and site isolation, so it is less secure.

## Known issues

- Likely contains some UI quirks or light bugs
- Some sites that only offer H.264 video will likely not play.
- Ad blocking may be detected by YouTube.

## License

MIT. See LICENSE. Third-party software is listed in THIRD_PARTY_NOTICES.md.

## Security

To report a vulnerability, use the "Report a vulnerability" button under this repository's Security tab. Please don't open a public issue for security problems.
