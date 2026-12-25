<p align="center">
  <img src="apps/sous-docs/public/logos/kitchen.svg" alt="" width="96" height="96">
</p>

<h1 align="center">kitchen</h1>

<p align="center">
  Small Rust apps to host yourself.<br>
  Each one does a single job, as one binary.
</p>

<p align="center">
  <a href="https://github.com/cookieMonsterDev/kitchen/actions/workflows/ci.yml"><img src="https://github.com/cookieMonsterDev/kitchen/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://cookiemonsterdev.github.io/kitchen/"><img src="https://img.shields.io/badge/docs-kitchen-c4532b.svg" alt="Documentation"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
</p>

## Apps

| App | What it is | Status |
| --- | --- | --- |
| [`sous-files`](apps/sous-files) | Confirms, verifies and processes uploads to your bucket | Complete, not yet used in production |
| [`sous-realtime`](apps/sous-realtime) | Delivers messages to the connected clients of your app in real time | In development |
| [`sous-docs`](apps/sous-docs) | The [documentation site](https://cookiemonsterdev.github.io/kitchen/) of the apps | Published from `master` |

## Quick start

Install [rustup](https://rustup.rs). It picks up the toolchain and components from [`rust-toolchain.toml`](rust-toolchain.toml).

```sh
git clone https://github.com/cookieMonsterDev/kitchen.git
cd kitchen
cargo test
```

To run an app, follow its documentation, such as [Getting started with sous-files](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/getting-started/).

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) has the commands, the rules for branches and commits, and how to add an app. Report security problems [privately](SECURITY.md).

## License

[MIT](LICENSE) © Mykhailo Toporkov
