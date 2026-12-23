# kitchen

A Cargo workspace for small Rust apps. Each app lives in its own folder under [`apps/`](apps) and builds to its own binary.

| App                     | What it is  |
| ----------------------- | ----------- |
| [`test-1`](apps/test-1) | Placeholder |
| [`test-2`](apps/test-2) | Placeholder |
| [`test-3`](apps/test-3) | Placeholder |

## Quick start

Install [rustup](https://rustup.rs). It picks up the toolchain and components from [`rust-toolchain.toml`](rust-toolchain.toml).

```sh
cargo run -p test-1
```

Commands, branch names, commits, and how to add an app are in [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE) © Mykhailo Toporkov
