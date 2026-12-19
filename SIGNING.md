# Verifying release downloads

Releases published by this repository's release workflow ship a detached
SSH signature `SHA256SUMS.sig` over the release's `SHA256SUMS` file, made
with the project release-signing key (Ed25519,
fingerprint `SHA256:KnVpPAtUh/sGCXqg83mrDFUvM7WQrNrgtSBrAz7JHH4`).

The public key is pinned in [`allowed_signers`](allowed_signers) in this
repository. To verify a download:

```sh
# in the directory containing the downloaded assets:
curl -LO https://raw.githubusercontent.com/auritype/libauri/main/allowed_signers
ssh-keygen -Y verify -f allowed_signers \
  -I release-signing@auritype.org -n auritype-releases \
  -s SHA256SUMS.sig < SHA256SUMS
sha256sum -c SHA256SUMS
```

A successful verification prints `Good "auritype-releases" signature`.

## Build provenance (attestation)

Assets built by GitHub Actions workflows also carry a signed provenance
attestation. Verify with the GitHub CLI:

```sh
gh attestation verify <asset-file> --repo auritype/libauri
```

This proves the asset was produced by this repository's workflow from the
tagged commit. It complements, and does not replace, the `SHA256SUMS`
signature above.

## Notes

- `libauri-sbom.spdx.json` (SPDX JSON) catalogues the source-level
  dependencies from the locked dependency files at release time.
- Signing keys rotate only on compromise; any rotation will be announced
  in the release notes.
