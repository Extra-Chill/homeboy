# Cross-Compilation Guide

Homeboy can orchestrate releases for any platform, but **building native binaries** requires access to that platform's toolchain.

## What Works Anywhere

| Task | Platform Required |
|------|-------------------|
| Version management | Any |
| Changelog operations | Any |
| Git operations (commit, tag, push) | Any |
| Deploy to servers via SSH | Any |
| Publish Homebrew formula | Any |
| Build Linux x86_64 binaries | Linux |

## What Requires Platform Access

| Task | Platform Required |
|------|-------------------|
| Build the Homeboy CLI for Apple Silicon | Linux (see below) |
| Build other macOS binaries | macOS or an appropriate cross-toolchain |
| Build Windows binaries | Windows or cross-toolchain |
| Build Linux ARM binaries | Linux ARM or cross |

## Why?

Native binaries require platform-specific system libraries. Homeboy's macOS CLI links against Apple frameworks using minimal link stubs on Linux; it loads the actual frameworks from macOS at runtime.

## Options for Cross-Platform Releases

### Option 1: Hybrid (Recommended)

Use Homeboy for orchestration and GitHub Actions for cross-platform builds. In Homeboy's own release pipeline, GitHub Actions builds and uploads the release, verifies it, and then publishes its formula to the tap.

cargo-dist plans the release assets, builds the Linux binaries, and generates the Homebrew formula using the checksums from all platform builds.

### Option 2: Platform-Specific Build Servers

Run homeboy on each platform:
- macOS server builds macOS binaries
- Windows server builds Windows binaries  
- Linux server builds Linux binaries

Coordinate via post-release hooks.

### Option 3: osxcross (Linux → macOS)

Install osxcross to cross-compile for macOS from Linux:

```bash
# Install dependencies
apt-get install clang cmake libssl-dev libxml2-dev

# Clone and build osxcross (requires macOS SDK)
git clone https://github.com/tpoechtrager/osxcross
cd osxcross
# Download Xcode and extract SDK (see osxcross docs)
./build.sh

# Configure Rust
rustup target add x86_64-apple-darwin aarch64-apple-darwin
```

**Note:** The macOS SDK is ~1GB and Apple's license restricts redistribution. Many open-source projects use osxcross, but be aware of the legal gray area.

## Building Homeboy for Apple Silicon on Linux

From the source checkout on x86_64 Linux, with `rustup` and Python 3 with `venv` available:

```bash
.github/build-macos-on-linux.sh target/distrib
```

The script raises its soft open-file limit to 65536 before setting up the toolchain. If the hard limit is lower, raise it before running the script. It installs pinned Rust, cargo-zigbuild, and Zig versions and verifies both PyPI wheel hashes against `.github/build-macos-on-linux.requirements.txt`.

It builds the locked `dist` profile for `aarch64-apple-darwin` with a macOS 11.0 deployment target, and rejects binaries that aren't signed Mach-O arm64 executables or that link to non-system libraries. It writes the same archive layout and `.sha256` sidecar as cargo-dist, plus a local manifest that cargo-dist merges when building global assets. Release builds (including rebuilds of older tags) use the same script as the dispatchable macOS candidate workflow. Pull requests touching the build inputs run the cross-link in that workflow.

No Apple SDK is required. Zig provides the `libSystem` stubs; the checked-in `.tbd` files under `.github/macos-cross/sdk/` declare the additional Apple framework and library exports. If a dependency adds an undefined Apple symbol, confirm its owning framework and availability on macOS 11.0, add the exact underscored symbol to the matching `symbols` list, and rerun the build. Do not enable dynamic symbol lookup or copy in a full SDK.

The desktop app and action integration tests still use macOS runners.

## Publishing Homeboy's Formula

After verifying the published GitHub Release, the `publish-homebrew` job downloads its `homeboy.rb` asset and publishes it to `Extra-Chill/homebrew-tap`. If an overlapping or recovered release is older than the formula already in the tap, it leaves the newer formula in place.

## Recommended Setup

For Rust CLI projects distributing via Homebrew:

1. **cargo-dist** in GitHub Actions for cross-platform builds
2. **homeboy** for release orchestration (bump, changelog, deploy)
3. A **tap publishing step** after verifying the release

This separates concerns:
- GitHub provides runners for the build toolchains
- Homeboy handles release orchestration
