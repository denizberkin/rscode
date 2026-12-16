<p align="center">
  <img src="port/assets/icon.png" alt="" width="128" height="128">
</p>

<h1 align="center">RSCode</h1>

<p align="center">
  My fork of rscode. for personal dev only.
</p>

![RSCode with the VS Code source open, dark theme](port/assets/screenshot.png)

VS Code 1.150.0 rebuilt as a native app in Rust on [GPUI](https://www.gpui.rs). The workbench, editor and services are Rust; extensions run unchanged in VS Code's own extension host, on Bun. Same look, keyboard, mouse, settings and extension API, checked part by part against the upstream source. Not a fork: this repository holds the port only, and VS Code is a plain checkout of its release tag that the build reads and never edits.

Extensions come from Open VSX, and more VS Code galleries can be added as stores.

Builds for macOS and Linux; Windows is in progress.


## Build

Rust (stable) with [cargo-gc](https://cargo-gc.leostera.dev) 0.2.0, [Bun](https://bun.sh) 1.4.5, Node.js 24 and [Zig](https://ziglang.org) 0.17 (it builds the terminal's libghostty-vt):

```sh
git clone --branch 1.150.0 --depth 1 https://github.com/microsoft/vscode upstream
(cd upstream && npx -y pnpm@12.16.0 install && npx -y pnpm@12.16.0 run compile)
cargo install cargo-gc --version 0.2.0 --locked
bun port/tools/build-exthost
(cd native && cargo gc build --release -p app)
native/target/release/rscode
```

[CI](.github/workflows/ci.yml) runs the ledger, README coverage and license checks, and `cargo test --workspace` on macOS arm64 and Linux x64 and arm64, on every push to main and pull request. Windows runs by hand in [windows.yml](.github/workflows/windows.yml) while it is paused.

`port/tools/package-app` (macOS) and `port/tools/package-linux` make the release app. How the work is tracked and checked: [CONTRIBUTING.md](CONTRIBUTING.md). Security issues: [SECURITY.md](SECURITY.md). Community rules: [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## License

[Apache-2.0](LICENSE.txt): the port by Artur Rok, derived from VS Code by Microsoft, whose MIT notice [NOTICE.txt](NOTICE.txt) keeps. Third-party notices: VS Code's `ThirdPartyNotices.txt` in `upstream/`, which the packaged app ships with the licenses of the packages it adds.

<sub>Not affiliated with Microsoft. Visual Studio Code is a trademark of Microsoft.</sub>


Unmerged paths: README.md, native/crates/app/src/workbench/scm_view/tests.rs. Read the resolving-merge-conflicts skill and follow it to the end.