# Contributing

Issues, test reports and pull requests are welcome. The most useful thing right now is a **test report**
from a PC that is not ours ([how to test](docs/testing.md)).

## Build

Windows, the MSVC build tools (Visual Studio 2022 with the C++ workload) and
[rustup](https://rustup.rs); the Rust version is the one in `rust-toolchain.toml`.

```
cargo build --release --locked -p victory
START.cmd
```

`cargo build --profile diag -p victory --features diagnostics` is the build with the measuring lines.
On Windows 10 the program needs Microsoft's newer Direct3D 12 runtime beside it; the first start
offers to fetch it (`victory.exe get-d3d12`).

## Where things are

| What | Where |
| --- | --- |
| the near settings: every changed byte, what it is checked against, tests | `crates/victory-game/src/near.rs` |
| the F1 menu | `crates/victory-gpu/src/host/menu.rs` |
| the settings a start uses | `apps/victory/src/play.rs` (`scripts/play-foxhound.ps1` has the same: change both) |
| the water's surface left out | `crates/victory-gpu/src/pipeline/make.rs` |
| the SSD cache and `cache-fill` | `crates/victory-hle/src/modules/block_cache.rs` |
| the rest, from upstream | [docs/architecture.md](docs/architecture.md) |

## Before a pull request

```
cargo test --workspace --exclude victory-gpu --exclude victory-shader --locked
cargo test -p victory-gpu --lib --locked host::menu
cargo run -p xtask -- policy
```

The other tests of `victory-gpu` and `victory-shader` run shaders and need Shader Model 6.6. Run them when you change
those crates; on Windows 10 they stop with its own runtime (ours did).

- **Nothing from the title goes in here**: no files, no dumps, no disassembly
  ([the policy](docs/asset-policy.md)). Title files, saves and logs stay on your PC.
- A change to the title's code names the bytes it replaces and checks them, as `near.rs` does, so that another version
  runs unchanged. Say how you found the place and what you saw in the game.
- Numbers: say the card, the RAM, the disk, what you set, and that the shaders were made
  ([why](docs/testing.md#getting-the-same-result)). "Not tested" is a fine answer; a guess written as a number is not.
- Fixes that are not about the near settings are better sent to
  [VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA), where everybody gets them.

Licence of what you send: GPL-3.0-or-later, as the rest.
