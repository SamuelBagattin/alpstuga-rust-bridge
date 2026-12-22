//! Matter device attestation, verified by the commissioner (stage R4).
//!
//! Before the bridge gives a device an operational certificate, the device proves it is
//! a certified product: it hands over its Device Attestation Certificate (DAC), the
//! certificate of the intermediate that issued it (PAI), and **AttestationElements**
//! signed with the DAC key over the elements followed by the PASE session's attestation
//! challenge. The elements carry the Certification Declaration (CD), a CMS message
//! signed by the CSA, and echo the nonce the bridge sent.
//!
//! [`verify`] refuses the device unless **all** of these hold (Matter 1.4, §6.2.3):
//!
//! - the DAC and the PAI parse as Matter certificates (rs-matter-cert checks the
//!   version, algorithms, P-256 keys, basic constraints, key usage and the VID/PID
//!   attributes);
//! - the chain links up: DAC AKID = PAI SKID, and PAI AKID names a PAA of the
//!   **production** store ([`paa_store::PAA_STORE`], the DCL snapshot);
//! - the DAC is signed by the PAI key and the PAI by the PAA key;
//! - all three certificates are valid at the given time;
//! - VID/PID agree along the chain (DAC VID = PAI VID = PAA VID when present; PAI PID,
//!   when present, = DAC PID), and the VID is not one of the test VIDs `0xFFF1..0xFFF4`;
//! - the elements decode, and their nonce is the one the bridge sent;
//! - the attestation signature verifies with the DAC key over elements ‖ challenge;
//! - the CD is signed by one of the CSA's **production** CD keys (never the test key),
//!   its certification type is not "development and test", and its content matches the
//!   device (rs-matter-cert's `validate`: vendor and product IDs from Basic Information
//!   and from the DAC, PAA authorisation list, `dac_origin` VID/PID).
//!
//! There is no "warn and continue": the result is a [`Verdict`] or a [`Refusal`].
//!
//! The checks without public-key cryptography run first ([`prepare`]); the four ECDSA
//! verifications come out as [`SigCheck`]s, so the firmware can run them one at a time
//! and yield in between (each takes tens to hundreds of milliseconds on the S3).

use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, VerifyingKey};
use rs_matter_cert::attest::cd::{CertificationElements, CertificationType, CmsSignedData, DeviceInfoForAttestation};
use rs_matter_cert::attest::cd_keys;
use rs_matter_cert::x509::cert::{DacCert, PaaCert, PaiCert};
use rs_matter_tlv::TLVElement;
use sha2::{Digest, Sha256};

pub mod der;
pub mod paa_store;

/// A trusted Product Attestation Authority certificate.
#[derive(Clone, Copy)]
pub struct Paa {
    /// Its subject key identifier.
    pub skid: [u8; 20],
    /// Its DER encoding.
    pub der: &'static [u8],
}

/// Length of the nonce the commissioner sends in AttestationRequest and CSRRequest.
pub const NONCE_LEN: usize = 32;
/// Length of the PASE/CASE session's attestation challenge.
pub const CHALLENGE_LEN: usize = 16;
/// Length of a raw P-256 ECDSA signature (r ‖ s).
pub const SIGNATURE_LEN: usize = 64;
/// Length of an uncompressed P-256 public key.
pub const PUBLIC_KEY_LEN: usize = 65;
/// The test vendor IDs of the Matter specification.
pub const TEST_VIDS: core::ops::RangeInclusive<u16> = 0xFFF1..=0xFFF4;

/// What the device sent, and what the commissioner knows about the exchange.
#[derive(Clone, Copy)]
pub struct Evidence<'a> {
    /// The DAC, DER (CertificateChainRequest, type 1).
    pub dac: &'a [u8],
    /// The PAI, DER (CertificateChainRequest, type 2).
    pub pai: &'a [u8],
    /// AttestationResponse's AttestationElements (Matter TLV).
    pub elements: &'a [u8],
    /// AttestationResponse's AttestationSignature (raw r ‖ s).
    pub signature: &'a [u8],
    /// The nonce the commissioner put in AttestationRequest.
    pub nonce: &'a [u8; NONCE_LEN],
    /// The PASE session's attestation challenge.
    pub challenge: &'a [u8; CHALLENGE_LEN],
    /// Basic Information VendorID read from the device.
    pub vendor_id: u16,
    /// Basic Information ProductID read from the device.
    pub product_id: u16,
}

/// What is trusted.
#[derive(Clone, Copy)]
pub struct Policy<'a> {
    /// The PAA trust store.
    pub paa_store: &'a [Paa],
    /// Accept test material: the CSA's test CD key, "development and test" CDs and the
    /// test VIDs. `false` in the firmware; only the host tests turn it on, to check the
    /// mechanics against connectedhomeip's published test chain.
    pub allow_test: bool,
}

impl Policy<'static> {
    /// The firmware's policy: production PAAs and CD keys only.
    pub const PRODUCTION: Policy<'static> = Policy { paa_store: paa_store::PAA_STORE, allow_test: false };
}

/// Why a device is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Refusal {
    /// The DAC does not parse as a Matter DAC.
    DacMalformed,
    /// The PAI does not parse as a Matter PAI.
    PaiMalformed,
    /// A PAA of the store does not parse (a broken store).
    PaaMalformed,
    /// The DAC was not issued by this PAI (DAC AKID ≠ PAI SKID).
    ChainBroken,
    /// The PAI's issuer is not in the PAA trust store.
    PaaNotTrusted,
    /// The DAC's signature does not verify with the PAI key.
    DacSignature,
    /// The PAI's signature does not verify with the PAA key.
    PaiSignature,
    /// A certificate is not valid at the current time.
    Expired,
    /// The vendor IDs along the chain disagree.
    VendorMismatch,
    /// The product IDs of the DAC and the PAI disagree.
    ProductMismatch,
    /// A test vendor ID, refused by the production policy.
    TestVendor,
    /// The AttestationElements do not decode.
    ElementsMalformed,
    /// The elements do not echo the nonce the commissioner sent.
    NonceMismatch,
    /// The attestation signature does not verify with the DAC key.
    AttestationSignature,
    /// The Certification Declaration does not parse.
    CdMalformed,
    /// The CD is signed by a key that is not one of the CSA's.
    CdKeyUnknown,
    /// The CD is signed by the CSA's test key.
    CdTestKey,
    /// The CD's signature does not verify.
    CdSignature,
    /// A "development and test" CD.
    CdNotCertified,
    /// The CD's content does not match the device (VID, PID, PAA, DAC origin).
    CdMismatch,
}

impl Refusal {
    /// Short name, for logs and `/health`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Refusal::DacMalformed => "dac_malformed",
            Refusal::PaiMalformed => "pai_malformed",
            Refusal::PaaMalformed => "paa_malformed",
            Refusal::ChainBroken => "chain_broken",
            Refusal::PaaNotTrusted => "paa_not_trusted",
            Refusal::DacSignature => "dac_signature",
            Refusal::PaiSignature => "pai_signature",
            Refusal::Expired => "expired",
            Refusal::VendorMismatch => "vendor_mismatch",
            Refusal::ProductMismatch => "product_mismatch",
            Refusal::TestVendor => "test_vendor",
            Refusal::ElementsMalformed => "elements_malformed",
            Refusal::NonceMismatch => "nonce_mismatch",
            Refusal::AttestationSignature => "attestation_signature",
            Refusal::CdMalformed => "cd_malformed",
            Refusal::CdKeyUnknown => "cd_key_unknown",
            Refusal::CdTestKey => "cd_test_key",
            Refusal::CdSignature => "cd_signature",
            Refusal::CdNotCertified => "cd_not_certified",
            Refusal::CdMismatch => "cd_mismatch",
        }
    }
}

/// One ECDSA-with-SHA-256 verification still to run.
#[derive(Clone, Copy)]
pub struct SigCheck<'a> {
    /// What it proves, for the logs.
    pub what: &'static str,
    /// The signer's uncompressed P-256 public key.
    pub key: &'a [u8],
    /// The signed message, as the concatenation of these parts.
    pub message: [&'a [u8]; 2],
    /// The raw signature (r ‖ s).
    pub signature: [u8; SIGNATURE_LEN],
    /// The refusal if it does not verify.
    pub refusal: Refusal,
}

impl SigCheck<'_> {
    /// Runs the verification.
    pub fn run(&self) -> Result<(), Refusal> {
        if verify_p256(self.key, &self.message, &self.signature) { Ok(()) } else { Err(self.refusal) }
    }
}

/// Verifies an ECDSA P-256 / SHA-256 signature over the concatenation of `message`.
/// Any malformed key or signature counts as a failure.
pub fn verify_p256(key: &[u8], message: &[&[u8]], signature: &[u8]) -> bool {
    let Ok(key) = VerifyingKey::from_sec1_bytes(key) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(signature) else {
        return false;
    };
    let mut h = Sha256::new();
    for part in message {
        h.update(part);
    }
    key.verify_prehash(&h.finalize(), &sig).is_ok()
}

/// What the device proved, once every check passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// Vendor ID of the DAC.
    pub vendor_id: u16,
    /// Product ID of the DAC.
    pub product_id: u16,
    /// SKID of the PAA the chain ends at.
    pub paa_skid: [u8; 20],
    /// Index of that PAA in the store.
    pub paa_index: usize,
    /// The CD's certification type (1 provisional, 2 official).
    pub certification_type: u8,
    /// The CD's certificate ID (ASCII).
    pub certificate_id: [u8; 19],
    /// The DAC's public key: the NOCSR signature is verified with it too.
    pub dac_public_key: [u8; PUBLIC_KEY_LEN],
}

/// The result of every check without public-key cryptography.
pub struct Prepared<'a> {
    verdict: Verdict,
    checks: [SigCheck<'a>; 4],
}

impl<'a> Prepared<'a> {
    /// The four ECDSA verifications still to run, in order: DAC by PAI, PAI by PAA,
    /// the CD by the CSA, the attestation signature by the DAC.
    pub fn checks(&self) -> &[SigCheck<'a>; 4] {
        &self.checks
    }

    /// The verdict, to be trusted only once every check of [`Prepared::checks`] passed.
    pub fn verdict_unchecked(&self) -> Verdict {
        self.verdict
    }

    /// Runs the four verifications and returns the verdict.
    pub fn finish(self) -> Result<Verdict, Refusal> {
        for c in &self.checks {
            c.run()?;
        }
        Ok(self.verdict)
    }
}

/// Every check, then every signature: the complete verification.
pub fn verify(ev: &Evidence<'_>, policy: &Policy<'_>, now_unix: u64) -> Result<Verdict, Refusal> {
    prepare(ev, policy, now_unix)?.finish()
}

/// Runs every check that needs no public-key cryptography, in order, and returns the
/// signature verifications left to do.
pub fn prepare<'a>(ev: &Evidence<'a>, policy: &Policy<'a>, now_unix: u64) -> Result<Prepared<'a>, Refusal> {
    // 1. Parse; rs-matter-cert checks the profile of each certificate type.
    let dac = DacCert::new(ev.dac).map_err(|_| Refusal::DacMalformed)?;
    let pai = PaiCert::new(ev.pai).map_err(|_| Refusal::PaiMalformed)?;
    let dac_parts = der::split_certificate(ev.dac).ok_or(Refusal::DacMalformed)?;
    let pai_parts = der::split_certificate(ev.pai).ok_or(Refusal::PaiMalformed)?;

    // 2. Chain linkage, then the PAA from the store.
    let dac_akid = dac.authority_key_id().map_err(|_| Refusal::DacMalformed)?;
    let pai_skid = pai.subject_key_id().map_err(|_| Refusal::PaiMalformed)?;
    if dac_akid != pai_skid {
        return Err(Refusal::ChainBroken);
    }
    let pai_akid = pai.authority_key_id().map_err(|_| Refusal::PaiMalformed)?;
    let (paa_index, paa_entry) = policy
        .paa_store
        .iter()
        .enumerate()
        .find(|(_, p)| p.skid[..] == *pai_akid)
        .ok_or(Refusal::PaaNotTrusted)?;
    let paa = PaaCert::new(paa_entry.der).map_err(|_| Refusal::PaaMalformed)?;
    if paa.subject_key_id().map_err(|_| Refusal::PaaMalformed)? != pai_akid {
        return Err(Refusal::PaaMalformed);
    }

    // 3. Vendor and product IDs along the chain.
    let dac_vid = dac.vendor_id().map_err(|_| Refusal::DacMalformed)?;
    let dac_pid = dac.product_id().map_err(|_| Refusal::DacMalformed)?;
    let pai_vid = pai.vendor_id().map_err(|_| Refusal::PaiMalformed)?;
    let pai_pid = pai.product_id().ok();
    if dac_vid != pai_vid {
        return Err(Refusal::VendorMismatch);
    }
    if let Ok(paa_vid) = paa.vendor_id()
        && paa_vid != pai_vid
    {
        return Err(Refusal::VendorMismatch);
    }
    if let Some(pid) = pai_pid
        && pid != dac_pid
    {
        return Err(Refusal::ProductMismatch);
    }
    if !policy.allow_test && (TEST_VIDS.contains(&dac_vid) || TEST_VIDS.contains(&ev.vendor_id)) {
        return Err(Refusal::TestVendor);
    }

    // 4. Validity at the current time.
    for valid in [dac.is_valid_at(now_unix), pai.is_valid_at(now_unix), paa.is_valid_at(now_unix)] {
        if !matches!(valid, Ok(true)) {
            return Err(Refusal::Expired);
        }
    }

    // 5. The attestation elements and their nonce.
    let elements = TLVElement::new(ev.elements).structure().map_err(|_| Refusal::ElementsMalformed)?;
    let cd_cms = elements.ctx(1).and_then(|e| e.str()).map_err(|_| Refusal::ElementsMalformed)?;
    let nonce = elements.ctx(2).and_then(|e| e.str()).map_err(|_| Refusal::ElementsMalformed)?;
    elements.ctx(3).and_then(|e| e.u32()).map_err(|_| Refusal::ElementsMalformed)?;
    if nonce != &ev.nonce[..] {
        return Err(Refusal::NonceMismatch);
    }
    let attestation_signature: [u8; SIGNATURE_LEN] =
        ev.signature.try_into().map_err(|_| Refusal::AttestationSignature)?;

    // 6. The Certification Declaration: envelope, key, content.
    let cms = CmsSignedData::parse(cd_cms).map_err(|_| Refusal::CdMalformed)?;
    let cd_key = cd_keys::lookup_cd_signing_key(cms.signer_key_id).ok_or(Refusal::CdKeyUnknown)?;
    let test_key = cd_keys::is_test_cd_key(cms.signer_key_id);
    if test_key && !policy.allow_test {
        return Err(Refusal::CdTestKey);
    }
    let cd = CertificationElements::decode(cms.cd_content).map_err(|_| Refusal::CdMalformed)?;
    match cd.certification_type {
        CertificationType::DevelopmentAndTest if !policy.allow_test => return Err(Refusal::CdNotCertified),
        CertificationType::Official if test_key => return Err(Refusal::CdTestKey),
        _ => {}
    }
    let mut paa_skid = [0u8; 20];
    paa_skid.copy_from_slice(&paa_entry.skid);
    let info = DeviceInfoForAttestation {
        vendor_id: ev.vendor_id,
        product_id: ev.product_id,
        dac_vendor_id: dac_vid,
        dac_product_id: dac_pid,
        pai_vendor_id: pai_vid,
        pai_product_id: pai_pid.unwrap_or(0),
        paa_skid,
    };
    cd.validate(&info).map_err(|_| Refusal::CdMismatch)?;

    // 7. The signatures still to verify.
    let dac_key = dac.public_key().map_err(|_| Refusal::DacMalformed)?;
    let pai_key = pai.public_key().map_err(|_| Refusal::PaiMalformed)?;
    let paa_key = paa.public_key().map_err(|_| Refusal::PaaMalformed)?;
    let dac_public_key: [u8; PUBLIC_KEY_LEN] = dac_key.try_into().map_err(|_| Refusal::DacMalformed)?;
    let checks = [
        SigCheck {
            what: "DAC signed by the PAI",
            key: pai_key,
            message: [dac_parts.tbs, &[]],
            signature: dac_parts.signature,
            refusal: Refusal::DacSignature,
        },
        SigCheck {
            what: "PAI signed by the PAA",
            key: paa_key,
            message: [pai_parts.tbs, &[]],
            signature: pai_parts.signature,
            refusal: Refusal::PaiSignature,
        },
        SigCheck {
            what: "CD signed by the CSA",
            key: &cd_key[..],
            message: [cms.cd_content, &[]],
            signature: cms.signature_raw,
            refusal: Refusal::CdSignature,
        },
        SigCheck {
            what: "attestation signed by the DAC",
            key: dac_key,
            message: [ev.elements, &ev.challenge[..]],
            signature: attestation_signature,
            refusal: Refusal::AttestationSignature,
        },
    ];
    Ok(Prepared {
        verdict: Verdict {
            vendor_id: dac_vid,
            product_id: dac_pid,
            paa_skid,
            paa_index,
            certification_type: cd.certification_type as u8,
            certificate_id: cd.certificate_id,
            dac_public_key,
        },
        checks,
    })
}

#[cfg(test)]
mod tests;
