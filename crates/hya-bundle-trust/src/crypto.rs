use ed25519_dalek::{Signature, VerifyingKey};
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use rsa::{Pkcs1v15Sign, Pss, RsaPublicKey, pkcs1::DecodeRsaPublicKey};
use sha2::{Digest, Sha256, Sha384, Sha512};
use sigstore_types::HashAlgorithm;
use sigstore_verify::crypto::error::{Error, Result};
use sigstore_verify::crypto::{
    CryptoProvider, HashContext, SigningScheme, install_default_provider, try_default_provider,
};

// Sigstore 0.17 requires an installed provider when built without AWS-LC.
pub(crate) fn ensure_provider() {
    if try_default_provider().is_none() {
        let _ = install_default_provider(&RustCrypto);
    }
}

#[derive(Debug)]
struct RustCrypto;

struct Hash<D>(D);

impl<D: Digest + Send> HashContext for Hash<D> {
    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    fn finalize(self: Box<Self>) -> Vec<u8> {
        self.0.finalize().to_vec()
    }
}

impl CryptoProvider for RustCrypto {
    fn hash(&self, algorithm: HashAlgorithm) -> Result<Box<dyn HashContext>> {
        match algorithm {
            HashAlgorithm::Sha2256 => Ok(Box::new(Hash(Sha256::new()))),
            HashAlgorithm::Sha2384 => Ok(Box::new(Hash(Sha384::new()))),
            HashAlgorithm::Sha2512 => Ok(Box::new(Hash(Sha512::new()))),
            _ => Err(unsupported(algorithm)),
        }
    }

    fn verify_raw(&self, scheme: SigningScheme, key: &[u8], data: &[u8], sig: &[u8]) -> Result<()> {
        if scheme == SigningScheme::Ed25519 {
            let key = key.try_into().map_err(invalid_key)?;
            return VerifyingKey::from_bytes(key)
                .map_err(invalid_key)?
                .verify_strict(
                    data,
                    &Signature::from_slice(sig).map_err(invalid_signature)?,
                )
                .map_err(invalid_signature);
        }
        let algorithm = scheme.hash_algorithm().ok_or_else(|| unsupported(scheme))?;
        let mut hash = self.hash(algorithm)?;
        hash.update(data);
        self.verify_prehashed(scheme, key, &hash.finalize(), sig)
    }

    fn verify_prehashed(
        &self,
        scheme: SigningScheme,
        key: &[u8],
        digest: &[u8],
        sig: &[u8],
    ) -> Result<()> {
        use SigningScheme::*;

        match scheme {
            EcdsaP256Sha256 | EcdsaP256Sha384 => p256::ecdsa::VerifyingKey::from_sec1_bytes(key)
                .map_err(invalid_key)?
                .verify_prehash(
                    digest,
                    &p256::ecdsa::Signature::from_der(sig).map_err(invalid_signature)?,
                )
                .map_err(invalid_signature),
            EcdsaP384Sha256 | EcdsaP384Sha384 => p384::ecdsa::VerifyingKey::from_sec1_bytes(key)
                .map_err(invalid_key)?
                .verify_prehash(
                    digest,
                    &p384::ecdsa::Signature::from_der(sig).map_err(invalid_signature)?,
                )
                .map_err(invalid_signature),
            RsaPkcs1Sha256 | RsaPkcs1Sha384 | RsaPkcs1Sha512 | RsaPssSha256 | RsaPssSha384
            | RsaPssSha512 => {
                let key = RsaPublicKey::from_pkcs1_der(key).map_err(invalid_key)?;
                let result = match scheme {
                    RsaPkcs1Sha256 => key.verify(Pkcs1v15Sign::new::<Sha256>(), digest, sig),
                    RsaPkcs1Sha384 => key.verify(Pkcs1v15Sign::new::<Sha384>(), digest, sig),
                    RsaPkcs1Sha512 => key.verify(Pkcs1v15Sign::new::<Sha512>(), digest, sig),
                    RsaPssSha256 => key.verify(Pss::new::<Sha256>(), digest, sig),
                    RsaPssSha384 => key.verify(Pss::new::<Sha384>(), digest, sig),
                    RsaPssSha512 => key.verify(Pss::new::<Sha512>(), digest, sig),
                    _ => return Err(unsupported(scheme)),
                };
                result.map_err(invalid_signature)
            }
            _ => Err(unsupported(scheme)),
        }
    }
}

fn invalid_key(err: impl std::fmt::Display) -> Error {
    Error::InvalidKey(err.to_string())
}

fn invalid_signature(err: impl std::fmt::Display) -> Error {
    Error::Verification(err.to_string())
}

fn unsupported(algorithm: impl std::fmt::Debug) -> Error {
    Error::UnsupportedAlgorithm(format!("{algorithm:?}"))
}
