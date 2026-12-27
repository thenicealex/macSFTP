# Vendored `russh` 0.62.2

Source: [`russh` 0.62.2](https://crates.io/crates/russh/0.62.2), upstream
commit `c4be19f1915c8682f4615c3fd50008512b474491`. The workspace overrides
crates.io through the root `[patch.crates-io]` entry.

## Why this override exists

Upstream ties RSA host-signature verification to its full `rsa` feature. That
feature also compiles RustCrypto RSA private-key operations affected by
RUSTSEC-2023-0071. macSFTP needs to connect to password-authenticated legacy
gateways that expose only RSA host keys without enabling RSA client signing.

## Local changes

- add `rsa-sha2-host-key`, backed only by the existing AWS-LC backend;
- verify RSA-SHA2-256/512 server signatures using public modulus/exponent data;
- accept RSA host keys down to 1024 bits, matching the macOS OpenSSH default,
  while leaving SHA-1 `ssh-rsa` out of macSFTP's negotiation list;
- keep the upstream verifier for Ed25519/ECDSA and other supported algorithms;
- cover valid and tampered RSA-1024/SHA-512 signatures with a fixed test vector;
- silence one no-RSA unused-value warning exposed by this feature split.
- omit upstream examples from the vendored build input; one example logs a
  password and is intentionally excluded by macSFTP's sensitive-log gate.
- zeroize keyboard-interactive responses after the client session encodes
  them, including channel-send failure paths;
- remove agent-client debug output containing identity blobs, public keys,
  signed payloads, or signature responses;
- relax `p256`/`p384`/`p521` from `=0.14.0-rc.15` to `0.14` / `0.14.1` so the
  workspace resolves `p521 >= 0.14.1` (RUSTSEC-2026-0662) alongside `ecdsa >= 0.17.1`
  (RUSTSEC-2026-0675);
- require `curve25519-dalek` 5.1.0 instead of `=5.0.0-rc.1` (RUSTSEC-2026-0620);
- backport from 0.63.0: reject Curve25519 server points that are not 32 bytes or
  are low-order, use clamped scalars, and encode an all-zero mpint. Each of
  these let a peer panic the session before host-key verification;
- backport from 0.63.1: reject a packet length shorter than the first cipher
  block, which panicked the read path;
- backport from 0.63.1 (RUSTSEC-2026-0492): ignore channel messages for channels
  that are not open and confirmed. Unlike upstream, a `CLOSE` answering a local
  close still releases the local channel handle;
- backport from 0.65.0: bound certificate nesting in key blobs. A nested host
  key overflowed the stack and aborted the process before authentication.

The complete RustCrypto RSA client-private-key feature remains disabled in
`crates/sftp/Cargo.toml`. macSFTP implements client RSA-SHA2 signing separately
with AWS-LC, so this vendored patch still contains no RSA private operations.

## Advisory checks do not cover this crate

`cargo deny` matches advisories against registry packages, so it reports nothing
for this path override. Compare the version above with the `russh` advisories in
the RustSec database, and with fixes in newer upstream releases, by hand for
every release. Last reviewed on 2026-12-27 against 0.67.1, by searching the
upstream diffs for client-side fixes rather than reading them line by line:

- RUSTSEC-2024-0450, 2026-0154, 2026-0493, 2026-0494, 2026-0496: fixed before
  0.62.2;
- RUSTSEC-2026-0492: backported, see above;
- RUSTSEC-2026-0495: agent server only, which macSFTP does not use;
- not backported: 0.65.0 also caps messages queued during a stalled rekey and the
  number of `EXT_INFO` messages. A malicious server can still use these to grow
  client memory;
- not backported: 0.67.1 compares the host key again on every rekey. Here only
  the initial exchange calls `check_server_key`; a rekey is protected by the
  session keys the verified server already holds.

## Updating or removing the override

1. Check whether upstream has split public RSA host verification from private
   RSA signing, preferably using a constant-time maintained backend.
2. Prefer removing this override when an audited upstream release provides the
   same boundary.
3. Otherwise start from the exact published crate, reapply the changes above,
   and review the full vendored diff.
4. Run the commands below and update this file in the same change.

## Verify

```bash
cargo test --no-default-features \
  --manifest-path crates/vendor-russh/Cargo.toml \
  --features aws-lc-rs,flate2,rsa-sha2-host-key \
  verifies_legacy_rsa1024_sha512_host_signature_with_aws_lc
bash scripts/check.sh
cargo deny check advisories
bash scripts/build_app.sh
```

The target-gateway smoke test must confirm that the SSH handshake reaches host
trust and authentication without using a real credential.
