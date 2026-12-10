# DEB to RPM Converter

A small program that turns a Debian/Ubuntu package (`.deb`) into one for Fedora Linux (`.rpm`). It doesn't need `rpmbuild` or `alien`.

- Copies the files, permissions and links from the `.deb` to the `.rpm`.
- Examines the programs inside and asks Fedora for the libraries they need.
- Checks the `.rpm`'s checksums at the end.

## Build

You need [Rust](https://rustup.rs).

```sh
cargo build --release
```

## Use

With a window:

```sh
./target/release/deb2rpm
```

Without one:

```sh
./target/release/deb2rpm --convert package.deb output-folder
```

Install the result on Fedora:

```sh
sudo dnf install ./package.rpm
```

## Limits

- It works with most programs that come as a `.deb`. Pieces of Debian/Ubuntu itself (the kernel, the system library) are refused.
- The `.deb`'s install scripts are left out, with a warning. `--scripts` includes the shell ones; they run as administrator, so only use it with packages you trust.
- Libraries are asked for exactly. Other packages the `.deb` wants may have another name on Fedora, and the converter says so.
- The `.rpm` isn't signed.
- Installing hasn't been tested on a real Fedora machine yet.

Only convert programs you have the right to use. This repository doesn't include any.
