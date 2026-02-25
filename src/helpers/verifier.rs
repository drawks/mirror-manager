use std::io;

use anyhow::{Error, bail};
use proxmox_human_byte::HumanByte;
use sequoia_openpgp::cert::CertParser;
use sequoia_openpgp::parse::stream::{
    DetachedVerifierBuilder, MessageLayer, MessageStructure, VerificationError, VerificationHelper,
    VerifierBuilder,
};
use sequoia_openpgp::parse::{PacketParser, PacketParserResult, Parse};
use sequoia_openpgp::policy::StandardPolicy;
use sequoia_openpgp::types::HashAlgorithm;
use sequoia_openpgp::{Cert, KeyHandle};

use crate::config::WeakCryptoConfig;

struct Helper<'a> {
    certs: &'a [Cert],
}

impl VerificationHelper for Helper<'_> {
    fn get_certs(&mut self, _ids: &[KeyHandle]) -> sequoia_openpgp::Result<Vec<Cert>> {
        // All of them: the verifier picks the one matching each signature by itself.
        Ok(self.certs.to_vec())
    }

    fn check(&mut self, structure: MessageStructure) -> sequoia_openpgp::Result<()> {
        // In this function, we implement our signature verification policy.

        let mut good = false;

        // we don't want compression and/or encryption
        let layers: Vec<_> = structure.iter().collect();
        if layers.len() > 1 || layers.is_empty() {
            bail!(
                "unexpected GPG message structure - expected plain signed data, got {} layers!",
                layers.len()
            );
        }
        let layer = &layers[0];
        let mut errors = Vec::new();
        match layer {
            MessageLayer::SignatureGroup { results } => {
                // We possibly have multiple signatures, but not all keys, so `or` all the individual results.
                for result in results {
                    match result {
                        Ok(_) => good = true,
                        Err(e) => errors.push(e),
                    }
                }
            }
            _ => return Err(anyhow::anyhow!("Unexpected message structure")),
        }

        if good {
            Ok(()) // Good signature.
        } else {
            if errors.len() > 1 {
                eprintln!("\nEncountered {} errors:", errors.len());
            }

            for (n, err) in errors.iter().enumerate() {
                if errors.len() > 1 {
                    eprintln!("\nSignature #{n}: {err}");
                } else {
                    eprintln!("\n{err}");
                }
                match err {
                    VerificationError::MalformedSignature { error, .. }
                    | VerificationError::UnboundKey { error, .. }
                    | VerificationError::BadKey { error, .. }
                    | VerificationError::BadSignature { error, .. } => {
                        let mut cause = error.chain();
                        if cause.len() > 1 {
                            cause.next(); // already included in `err` above
                            eprintln!("Caused by:");
                            for (n, e) in cause.enumerate() {
                                eprintln!("\t{n}: {e}");
                            }
                        }
                    }
                    VerificationError::MissingKey { .. }
                    | VerificationError::UnknownSignature { .. } => {} // doesn't contain a cause
                    _ => {} // we already print the error above in full
                };
            }
            eprintln!();
            Err(anyhow::anyhow!("No valid signature found."))
        }
    }
}

/// Verifies GPG-signed `msg` was signed by `key`, returning the verified data without signature.
pub(crate) fn verify_signature(
    msg: &[u8],
    key: &[u8],
    detached_sig: Option<&[u8]>,
    weak_crypto: &WeakCryptoConfig,
) -> Result<Vec<u8>, Error> {
    let mut policy = StandardPolicy::new();
    if weak_crypto.allow_sha1 {
        policy.accept_hash(HashAlgorithm::SHA1);
    }
    if let Some(min_dsa) = weak_crypto.min_dsa_key_size
        && min_dsa <= 1024
    {
        policy.accept_asymmetric_algo(sequoia_openpgp::policy::AsymmetricAlgorithm::DSA1024);
    }
    if let Some(min_rsa) = weak_crypto.min_rsa_key_size
        && min_rsa <= 1024
    {
        policy.accept_asymmetric_algo(sequoia_openpgp::policy::AsymmetricAlgorithm::RSA1024);
    }

    // Verified against all certificates of a keyring at once, rather than one after the other:
    // every certificate that did not make a signature would otherwise report its missing keys,
    // even when the next one verifies the message, and bury a success under a list of errors.
    let certs = parse_certs(key)?;
    let helper = Helper { certs: &certs };

    if let Some(sig) = detached_sig {
        let mut verifier =
            DetachedVerifierBuilder::from_bytes(sig)?.with_policy(&policy, None, helper)?;
        verifier.verify_bytes(msg)?;
        Ok(msg.to_vec())
    } else {
        let mut verified = Vec::new();
        let mut verifier = VerifierBuilder::from_bytes(msg)?.with_policy(&policy, None, helper)?;
        let bytes = io::copy(&mut verifier, &mut verified)?;
        println!("{} verified", HumanByte::from(bytes));
        if !verifier.message_processed() {
            bail!("Failed to verify message!");
        }
        Ok(verified)
    }
}

/// The certificates in `key`, a single certificate or a keyring.
fn parse_certs(key: &[u8]) -> Result<Vec<Cert>, Error> {
    let mut packet_parser = PacketParser::from_bytes(key)?;

    // parse all packets to see whether this is a simple certificate or a keyring
    while let PacketParserResult::Some(pp) = packet_parser {
        packet_parser = pp.recurse()?.1;
    }

    if let PacketParserResult::EOF(eof) = packet_parser {
        if eof.is_cert().is_ok() {
            return Ok(vec![Cert::from_bytes(key)?]);
        } else if eof.is_keyring().is_ok() {
            // packets that are not part of a certificate are ignored
            let certs: Vec<Cert> = CertParser::from(PacketParser::from_bytes(key)?)
                .flatten()
                .collect();
            if certs.is_empty() {
                bail!("'key-path' contains a keyring without any certificate, aborting!");
            }
            return Ok(certs);
        }
    }

    // neither a keyring nor a certificate was detected, so we abort here
    bail!("'key-path' contains neither a keyring nor a certificate, aborting!");
}
