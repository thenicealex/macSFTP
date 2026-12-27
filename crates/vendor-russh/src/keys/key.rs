use rand::rng;
// Copyright 2016 Pierre-Étienne Meunier
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
use ssh_encoding::Decode;
use ssh_key::public::KeyData;
use ssh_key::{Algorithm, EcdsaCurve, PublicKey};

use crate::keys::Error;

pub trait PublicKeyExt {
    fn decode(bytes: &[u8]) -> Result<PublicKey, Error>;
}

impl PublicKeyExt for PublicKey {
    fn decode(mut bytes: &[u8]) -> Result<PublicKey, Error> {
        check_certificate_nesting(bytes)?;
        let key = KeyData::decode(&mut bytes)?;
        Ok(PublicKey::new(key, ""))
    }
}

#[doc(hidden)]
pub trait Verify {
    fn verify_client_auth(&self, buffer: &[u8], sig: &[u8]) -> bool;
    fn verify_server_auth(&self, buffer: &[u8], sig: &[u8]) -> bool;
}

/// Upper bound on certificate nesting in a key blob.
const MAX_CERTIFICATE_NESTING: usize = 8;

/// Reject key blobs whose certificates are nested deeply enough to overflow the
/// stack.
///
/// `ssh-key` decodes a certificate's CA key with `KeyData::decode`, which
/// recurses into another certificate without a depth limit, and a stack
/// overflow aborts the whole process. Every level carries its own
/// `*-cert-v01@*` algorithm name, so counting that marker bounds the depth. A
/// legitimate certificate has one: its CA key is a plain key.
pub(crate) fn check_certificate_nesting(blob: &[u8]) -> Result<(), ssh_key::Error> {
    const MARKER: &[u8] = b"-cert-v01@";
    let nesting = blob
        .windows(MARKER.len())
        .filter(|window| *window == MARKER)
        .count();
    if nesting > MAX_CERTIFICATE_NESTING {
        return Err(ssh_key::Error::CertificateFieldInvalid(
            ssh_key::certificate::Field::SignatureKey,
        ));
    }
    Ok(())
}

/// Parse a public key from a byte slice.
pub fn parse_public_key(mut p: &[u8]) -> Result<PublicKey, Error> {
    check_certificate_nesting(p)?;
    Ok(ssh_key::public::KeyData::decode(&mut p)?.into())
}

/// Obtain a cryptographic-safe random number generator.
pub fn safe_rng() -> impl rand::CryptoRng {
    rng()
}

mod private_key_with_hash_alg {
    use std::ops::Deref;
    use std::sync::Arc;

    use ssh_key::Algorithm;

    use crate::helpers::AlgorithmExt;

    /// Helper structure to correlate a key and (in case of RSA) a hash algorithm.
    /// Only used for authentication, not key storage as RSA keys do not inherently
    /// have a hash algorithm associated with them.
    #[derive(Clone, Debug)]
    pub struct PrivateKeyWithHashAlg {
        key: Arc<crate::keys::PrivateKey>,
        hash_alg: Option<crate::keys::HashAlg>,
    }

    impl PrivateKeyWithHashAlg {
        /// Direct constructor.
        ///
        /// For RSA, passing `None` is mapped to the legacy `sha-rsa` (SHA-1).
        /// For other keys, `hash_alg` is ignored.
        pub fn new(
            key: Arc<crate::keys::PrivateKey>,
            mut hash_alg: Option<crate::keys::HashAlg>,
        ) -> Self {
            if !key.algorithm().is_rsa() {
                hash_alg = None;
            }
            Self { key, hash_alg }
        }

        pub fn algorithm(&self) -> Algorithm {
            self.key.algorithm().with_hash_alg(self.hash_alg)
        }

        pub fn hash_alg(&self) -> Option<crate::keys::HashAlg> {
            self.hash_alg
        }
    }

    impl Deref for PrivateKeyWithHashAlg {
        type Target = crate::keys::PrivateKey;

        fn deref(&self) -> &Self::Target {
            &self.key
        }
    }
}

pub use private_key_with_hash_alg::PrivateKeyWithHashAlg;

pub const ALL_KEY_TYPES: &[Algorithm] = &[
    Algorithm::Dsa,
    Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP256,
    },
    Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP384,
    },
    Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP521,
    },
    Algorithm::Ed25519,
    #[cfg(feature = "rsa")]
    Algorithm::Rsa { hash: None },
    #[cfg(feature = "rsa")]
    Algorithm::Rsa {
        hash: Some(ssh_key::HashAlg::Sha256),
    },
    #[cfg(feature = "rsa")]
    Algorithm::Rsa {
        hash: Some(ssh_key::HashAlg::Sha512),
    },
    Algorithm::SkEcdsaSha2NistP256,
    Algorithm::SkEd25519,
];

#[cfg(test)]
mod tests {
    use super::parse_public_key;

    fn push_string(output: &mut Vec<u8>, value: &[u8]) {
        output.extend((value.len() as u32).to_be_bytes());
        output.extend(value);
    }

    /// Smallest certificate chain in which every CA key is another certificate.
    fn nested_certificate(depth: usize) -> Vec<u8> {
        let mut inner = Vec::new();
        push_string(&mut inner, b"a@b");
        push_string(&mut inner, b"");
        for _ in 0..depth {
            let mut certificate = Vec::new();
            push_string(&mut certificate, b"a-cert-v01@x");
            push_string(&mut certificate, b""); // nonce
            push_string(&mut certificate, b""); // opaque public key
            certificate.extend(0u64.to_be_bytes()); // serial
            certificate.extend(1u32.to_be_bytes()); // user certificate
            push_string(&mut certificate, b""); // key id
            push_string(&mut certificate, b""); // principals
            certificate.extend(0u64.to_be_bytes()); // valid after
            certificate.extend(u64::MAX.to_be_bytes()); // valid before
            push_string(&mut certificate, b""); // critical options
            push_string(&mut certificate, b""); // extensions
            push_string(&mut certificate, b""); // reserved
            push_string(&mut certificate, &inner); // signature key
            let mut signature = Vec::new();
            push_string(&mut signature, b"a@b");
            push_string(&mut signature, b"x");
            push_string(&mut certificate, &signature);
            inner = certificate;
        }
        inner
    }

    /// The host key blob is parsed before its signature is checked, and it fits
    /// in one packet at this depth. Unbounded recursion aborts the process.
    #[test]
    fn deeply_nested_certificate_is_rejected() {
        assert!(parse_public_key(&nested_certificate(2)).is_ok());
        assert!(parse_public_key(&nested_certificate(1400)).is_err());
    }
}
