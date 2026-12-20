# SigmaOS-parted

Partition table tool for disk image files — MBR/GPT partition editing for SigmaOS (`gpt.rs`, `mbr.rs`, `sigmaparted.rs`).

- **Category:** System
- **Engine:** system
- **Language:** Rust

## Usage

```sh
sigmaos-parted <disk-image> <command>
```

Operates on disk image files (not live devices): reads and writes MBR and GPT partition tables.

## Build & Test

```sh
cargo build
cargo test
```

Tests follow AAA pattern (`tests/integration_test.rs`).

Part of the SigmaOS multi-repository component ecosystem.

## See Also

- [SigmaOS](https://github.com/AaryanSinghChauhan09/SigmaOS) — fleet connector and registry
