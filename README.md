# DEB to RPM Converter

A small program that turns a Debian/Ubuntu package (`.deb`) into one for Fedora Linux (`.rpm`). It doesn't need `rpmbuild` or `alien`.

- Copies the files, permissions and links from the `.deb` to the `.rpm`.
- Examines the programs inside and asks Fedora for the libraries they need.
- Checks the `.rpm`'s checksums at the end.

## Install on Fedora

Download the `.rpm` from the [latest release](https://github.com/cp1975-byte/deb2rpm/releases/latest) and install it:

```sh
sudo dnf install ./deb2rpm-[0-9]*.x86_64.rpm
```

Then open **DEB to RPM Converter** from the applications menu. You can also open a `.deb` with it from the file manager.

The package is for Fedora 43 or newer, on x86_64.

## Build

You need [Rust](https://rustup.rs).

```sh
cargo build --release
```

To make the `.rpm` yourself, on Fedora:

```sh
sudo dnf install rpm-build cargo rust gcc desktop-file-utils
mkdir -p ~/rpmbuild/SOURCES
git archive --prefix=deb2rpm-0.1.0/ -o ~/rpmbuild/SOURCES/deb2rpm-0.1.0.tar.gz HEAD
rpmbuild -bb packaging/deb2rpm.spec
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
