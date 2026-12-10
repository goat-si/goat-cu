# GOAT Computer Use driver: binary releases

Prebuilt `cua-driver` binaries for [GOAT](https://github.com/goat-si/goat) computer use. The source repository
(`goat-si/goat-cu`, a fork of [trycua/cua](https://github.com/trycua/cua)) is private; this repository holds only
release archives and the files needed to check them.

## What each release contains

| File | Purpose |
|---|---|
| `cua-driver-rs-<version>-<platform>-binary.tar.gz` / `.zip` | the driver for one platform (darwin-universal, linux-x86_64, linux-arm64, windows-x86_64, windows-arm64) |
| `SHA256SUMS` | SHA-256 of every archive, written by the build that made them |
| `cua-driver-rs-<version>.intoto.jsonl` | SLSA build provenance (Sigstore bundle, public-good transparency log) naming the source commit and the goat-ci run |

## Verify

GOAT pins the SHA-256 of every archive in its own source (`crates/goat2-host-cua/src/cua/pin.rs`) and refuses
anything else. To check an archive yourself:

```sh
sha256sum -c --ignore-missing SHA256SUMS
gh attestation verify <archive> --bundle cua-driver-rs-<version>.intoto.jsonl \
  -R goat-si/goat-cu --signer-workflow goat-si/goat-cu/.github/workflows/goat-ci.yml
```

The bundle check runs offline against the public Sigstore trust root and needs no GitHub access to the private
source repository.

## License

MIT. The original copyright and permission notice of trycua/cua is kept in [LICENSE](LICENSE), and every archive
ships the same `LICENSE` and `THIRD_PARTY_NOTICES.md`. [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) lists the
third-party components compiled into the binaries.

## Source required by the licenses

[source/](source) holds, for every release tag, the files the binaries' licenses require to stay available,
taken from goat-si/goat-cu at that tag:

- `LICENSE.md`: the MIT license, keeping trycua/cua's original copyright and permission notice.
- `THIRD_PARTY_NOTICES.md`: the notices of every third-party component compiled into that release.
- `scripts/build-node-runtime.mjs` and `scripts/node-runtime/` (from `0.38.0-goat.5` on): the changes GOAT
  makes to uniffi-bindgen-react-native's MPL-2.0 N-API runtime when it builds `cua_driver_node_runtime.node`.
  This is the "modified source" the notices name: apply the script to the npm package version listed there.
  The other MPL-2.0 components are used unmodified; their source is at the crates.io and GitHub links in the
  notices.
