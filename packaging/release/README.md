# Releases

A release is built, attested, signed and published in four separate places, so no single machine that runs agent
sessions can put a binary on every worker.

1. **Build.** On a clean checkout of a commit on `main` whose `cargo xtask ci` passed on that machine:

   ```sh
   cargo xtask dist --targets all --channel fleet --version 2.1.0 --sequence 7 --builder build-host
   ```

   It builds the five targets reproducibly (`SOURCE_DATE_EPOCH` from the commit, remapped paths, no incremental
   build), refuses a binary that holds the `test-clock` marker, code-signs macOS artifacts when
   `KORDLET_CODESIGN_IDENTITY` names the stable identity, and writes `SHA256SUMS`, the unsigned `release.json` and
   `attestation.json`. It reads no key.

2. **Rebuild.** The same command on a second, independent machine, with another `--builder`. Its
   `attestation.json` must hold the same hashes.

3. **Sign.** On the controller host, `kordlet admin sign-release --manifest release.json --build attestation.json
   --rebuild rebuild/attestation.json --artifact <triple>=<path> ...` sends the request to the controller, which signs
   in custody only when custody isolation is `isolated`, both attestations agree with the manifest, and the owner
   approved the release (or build mode is on while the compat window is open). The first run without an approval
   asks the owner for a tier 3 `release_sign` approval bound to the manifest and stops; after the owner accepts it
   with a passkey, the same command signs within 15 minutes. The controller's custody process (`kordlet fx`) signs
   the manifest with the fleet key, on a permit for exactly that manifest; the key never leaves it.

4. **Publish.** The signed manifest and the binaries are served at `/api/v2/release/`. Workers verify the signature
   with the key they pinned at enrollment (`[release] public_key` in `worker.toml`).

**The fleet key.** Made once, on the controller host, inside its custody process, with the controller's
`[custody] fx_socket` configured and custody isolation `isolated`:

```sh
kordlet admin custody permit-key init --config kordlet.toml
kordlet admin custody fleet-key init --config kordlet.toml
```

Each prints the key's public half and fingerprint only, and refuses when the key exists already. `kordlet admin
custody status` shows custody isolation, both keys and whether the custody process's `epoch` matches the
controller's (a permit names the controller's epoch, so the two must agree). Workers pin the fleet key's public half
as `[release] public_key`; `GET /api/v2/release/key` serves it with its fingerprint to compare.

A staging release skips custody: `kordlet admin sign-release --channel staging --staging-key <file>` signs it with
the staging key, which only the staging controller and the canary worker trust.

`kordlet-release.pub.example` shows the form of a pinned public key.
