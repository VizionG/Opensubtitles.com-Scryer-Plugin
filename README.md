# OpenSubs Community provider for Scryer

OpenSubs Community is an independent, community-maintained Scryer provider
using the OpenSubtitles REST API. It searches subtitles for movies and episodes
and downloads the selected file through the API's returned link. It does not
impose its own download-count cap; OpenSubtitles account allowances and API
rules still apply. It is not the official Scryer OpenSubtitles provider.
When a title is available, searches use it without additional hash, IMDb, or
year filters to avoid over-constraining the query; a single OpenSubtitles
search request is made per Scryer search. If no usable title is available,
the plugin uses the available exact identifiers. Portuguese searches include both
Portugal and Brazil variants while preserving the language reported by
OpenSubtitles.

## Setup

1. Create an OpenSubtitles API key using the [OpenSubtitles API portal](https://www.opensubtitles.com/en/consumers).
2. Build the plugin, then compress the WASM component with `zstd`, or download
   a release asset if one has been published.
3. In Scryer, go to **Settings → Plugins** and upload the `.wasm.zst` file.
4. In **Settings → Subtitles**, add the **OpenSubs Community** provider and
   enter your API key, OpenSubtitles username, and OpenSubtitles password.
5. Enable the provider for movies and/or series and choose the subtitle
   languages you want.

Credentials are configured in Scryer, not embedded in the plugin. The plugin
uses the API key and account credentials to obtain a short-lived bearer token,
which it caches in Scryer's plugin state. It never stores the account password
or API key in plugin state, automates account creation, rotates keys, or evades
service allowances.

The plugin emits debug diagnostics for API request status, search criteria and
result counts, session-cache use, and completed downloads. Search titles are
redacted; credentials, authorization tokens, and response bodies are not
logged. Failed operations also attach safe status, transport, or parse details
to the structured plugin error, following Scryer's built-in OpenSubtitles
provider. View Scryer's plugin logs or include diagnostics after one failed
search to troubleshoot provider behavior.

## Build in GitHub Actions

The **Build Scryer plugin** workflow runs on pushes and pull requests targeting
`main`, or on demand from the repository's **Actions** tab. It checks
formatting, runs the unit tests, builds the WASM component, and uploads a
`.wasm.zst` artifact for 30 days.

To get a build, open **Actions → Build Scryer plugin**, select a successful
run, and download the `scryer-opensubs-<commit>` artifact. Extract the
downloaded artifact ZIP to get the `.wasm.zst` file, then upload that file in
Scryer under **Settings → Plugins**. The first run starts after this workflow
is pushed to `main`.

## Build locally

Requires Rust 1.97.1 or later and the `wasm32-wasip2` target.

```powershell
rustup target add wasm32-wasip2
cargo test --locked --lib
cargo build --locked --profile plugin-release --target wasm32-wasip2
```

The component is written to
`target/wasm32-wasip2/plugin-release/scryer_opensubs.wasm`.
To produce an uploadable component file with the Zstandard CLI:

```powershell
New-Item -ItemType Directory -Force dist
zstd -19 -o dist\scryer-plugin-opensubs-0.1.0.wasm.zst target\wasm32-wasip2\plugin-release\scryer_opensubs.wasm
```
