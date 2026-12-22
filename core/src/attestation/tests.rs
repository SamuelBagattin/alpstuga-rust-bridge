//! Host tests of the attestation verifier.
//!
//! The positive path uses connectedhomeip's published **test** chain (example DAC
//! FFF1/8001, example PAI, "Matter Test PAA" FFF1, a CD signed with the CSA test key),
//! which rs-matter ships as its test device. Only the test policy accepts it; the
//! production policy must refuse it. The fuzz tests mutate and truncate every input and
//! check that the verifier refuses without panicking.

use super::*;
use p256::ecdsa::SigningKey;
use p256::ecdsa::signature::Signer;
use rs_matter_cert::attest::DeviceAttestation;
use rs_matter_node_core::test_device::{TEST_DEV_ATT, TEST_PID, TEST_VID};

const TEST_PAA_DER: &[u8] = include_bytes!("testdata/Chip-Test-PAA-FFF1-Cert.der");
const TEST_PAA_SKID: [u8; 20] = [
    0x6A, 0xFD, 0x22, 0x77, 0x1F, 0x51, 0x1F, 0xEC, 0xBF, 0x16, 0x41, 0x97, 0x67, 0x10, 0xDC, 0xDC, 0x31, 0xA1, 0x71,
    0x7E,
];
const TEST_STORE: &[Paa] = &[Paa { skid: TEST_PAA_SKID, der: TEST_PAA_DER }];
/// connectedhomeip's example DAC private key (public test material).
const TEST_DAC_KEY: [u8; 32] = [
    0xaa, 0xb6, 0x00, 0xae, 0x8a, 0xe8, 0xaa, 0xb7, 0xd7, 0x36, 0x27, 0xc2, 0x17, 0xb7, 0xc2, 0x04, 0x70, 0x9c, 0xa6,
    0x94, 0x6a, 0xf5, 0xf2, 0xf7, 0x53, 0x08, 0x33, 0xa5, 0x2b, 0x44, 0xfb, 0xff,
];
/// 2026-12-21T00:00:00Z.
const NOW: u64 = 1_797_811_200;
const NONCE: [u8; 32] = [0x5A; 32];
const CHALLENGE: [u8; 16] = [0xC3; 16];

const TEST_POLICY: Policy<'static> = Policy { paa_store: TEST_STORE, allow_test: true };

/// AttestationElements as a device writes them: { 1: CD, 2: nonce, 3: timestamp }.
fn elements(cd: &[u8], nonce: &[u8]) -> Vec<u8> {
    let mut e = vec![0x15]; // anonymous structure
    for (tag, v) in [(1u8, cd), (2u8, nonce)] {
        if v.len() < 256 {
            e.extend([0x30, tag, v.len() as u8]); // context tag, octet string, 1-byte length
        } else {
            e.extend([0x31, tag]); // 2-byte length
            e.extend((v.len() as u16).to_le_bytes());
        }
        e.extend_from_slice(v);
    }
    e.extend([0x26, 3]); // context tag 3, unsigned 32-bit
    e.extend(0x2EF6_8F00u32.to_le_bytes());
    e.push(0x18);
    e
}

fn sign(parts: &[&[u8]]) -> [u8; 64] {
    let key = SigningKey::from_slice(&TEST_DAC_KEY).unwrap();
    let msg: Vec<u8> = parts.concat();
    let sig: p256::ecdsa::Signature = key.sign(&msg);
    sig.to_bytes().into()
}

struct Case {
    dac: Vec<u8>,
    pai: Vec<u8>,
    elements: Vec<u8>,
    signature: Vec<u8>,
    nonce: [u8; 32],
    challenge: [u8; 16],
    vid: u16,
    pid: u16,
}

impl Case {
    fn good() -> Self {
        let el = elements(TEST_DEV_ATT.cert_declaration(), &NONCE);
        let signature = sign(&[&el, &CHALLENGE]).to_vec();
        Case {
            dac: TEST_DEV_ATT.dac().to_vec(),
            pai: TEST_DEV_ATT.pai().to_vec(),
            elements: el,
            signature,
            nonce: NONCE,
            challenge: CHALLENGE,
            vid: TEST_VID,
            pid: TEST_PID,
        }
    }

    fn evidence(&self) -> Evidence<'_> {
        Evidence {
            dac: &self.dac,
            pai: &self.pai,
            elements: &self.elements,
            signature: &self.signature,
            nonce: &self.nonce,
            challenge: &self.challenge,
            vendor_id: self.vid,
            product_id: self.pid,
        }
    }

    fn verify(&self, policy: &Policy<'_>) -> Result<Verdict, Refusal> {
        verify(&self.evidence(), policy, NOW)
    }
}

#[test]
fn the_test_chain_verifies_with_the_test_policy() {
    let v = Case::good().verify(&TEST_POLICY).unwrap();
    assert_eq!(v.vendor_id, TEST_VID);
    assert_eq!(v.product_id, TEST_PID);
    assert_eq!(v.paa_skid, TEST_PAA_SKID);
    assert_eq!(v.paa_index, 0);
    assert_eq!(v.dac_public_key[0], 0x04);
}

/// connectedhomeip's example CD is signed by a **production** CSA key (FE:34:3F:95…),
/// but it is a "development and test" CD for the test VID: the production policy must
/// refuse it on its content, not on its key.
#[test]
fn the_example_cd_is_csa_signed_but_not_certified() {
    let cms = CmsSignedData::parse(TEST_DEV_ATT.cert_declaration()).unwrap();
    assert!(cd_keys::lookup_cd_signing_key(cms.signer_key_id).is_some());
    assert!(!cd_keys::is_test_cd_key(cms.signer_key_id));
    let cd = CertificationElements::decode(cms.cd_content).unwrap();
    assert_eq!(cd.certification_type, CertificationType::DevelopmentAndTest);
}

#[test]
fn the_production_policy_refuses_the_test_chain() {
    // Not in the production store.
    assert_eq!(Case::good().verify(&Policy::PRODUCTION), Err(Refusal::PaaNotTrusted));
    // Even with the test PAA trusted, a test VID is refused.
    let strict = Policy { paa_store: TEST_STORE, allow_test: false };
    assert_eq!(Case::good().verify(&strict), Err(Refusal::TestVendor));
}

#[test]
fn every_signature_check_runs_and_passes_for_the_good_case() {
    let case = Case::good();
    let ev = case.evidence();
    let prepared = prepare(&ev, &TEST_POLICY, NOW).unwrap();
    let whats: Vec<&str> = prepared.checks().iter().map(|c| c.what).collect();
    assert_eq!(
        whats,
        ["DAC signed by the PAI", "PAI signed by the PAA", "CD signed by the CSA", "attestation signed by the DAC"]
    );
    for c in prepared.checks() {
        c.run().unwrap();
    }
}

#[test]
fn a_wrong_nonce_is_refused() {
    let mut c = Case::good();
    c.nonce[0] ^= 1;
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::NonceMismatch));
}

#[test]
fn a_wrong_challenge_breaks_the_attestation_signature() {
    let mut c = Case::good();
    c.challenge[15] ^= 1;
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::AttestationSignature));
}

#[test]
fn a_signature_by_another_key_is_refused() {
    let mut c = Case::good();
    let other = SigningKey::from_slice(&[7u8; 32]).unwrap();
    let msg = [&c.elements[..], &CHALLENGE].concat();
    let sig: p256::ecdsa::Signature = other.sign(&msg);
    c.signature = sig.to_bytes().to_vec();
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::AttestationSignature));
    c.signature.truncate(63);
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::AttestationSignature));
}

#[test]
fn certificates_out_of_their_validity_are_refused() {
    let c = Case::good();
    // 2000-01-01: before every notBefore.
    assert_eq!(verify(&c.evidence(), &TEST_POLICY, 946_684_800), Err(Refusal::Expired));
}

#[test]
fn a_cd_that_does_not_list_the_product_is_refused() {
    let mut c = Case::good();
    c.pid = 0x1234;
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::CdMismatch));
}

#[test]
fn a_swapped_chain_is_refused() {
    let mut c = Case::good();
    core::mem::swap(&mut c.dac, &mut c.pai);
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::DacMalformed));
    let mut c = Case::good();
    c.pai = c.dac.clone();
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::PaiMalformed));
}

#[test]
fn a_cd_signed_by_an_unknown_key_is_refused() {
    let mut c = Case::good();
    // The signer key id is the SubjectKeyIdentifier [0] in the SignerInfo: flip its
    // last byte where it appears in the CMS.
    let mut cd = TEST_DEV_ATT.cert_declaration().to_vec();
    let kid: Vec<u8> = CmsSignedData::parse(&cd).unwrap().signer_key_id.to_vec();
    let at = cd.windows(kid.len()).position(|w| w == &kid[..]).expect("signer key id in the CD");
    cd[at + kid.len() - 1] ^= 0xFF;
    c.elements = elements(&cd, &NONCE);
    c.signature = sign(&[&c.elements, &CHALLENGE]).to_vec();
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::CdKeyUnknown));
}

#[test]
fn a_tampered_cd_content_breaks_its_signature() {
    let mut c = Case::good();
    let mut cd = TEST_DEV_ATT.cert_declaration().to_vec();
    // The certificate id "CSA00000SWC00000-00" is in the signed content.
    let at = cd.windows(8).position(|w| w == b"CSA00000").expect("certificate id in the CD");
    cd[at] = b'X';
    c.elements = elements(&cd, &NONCE);
    c.signature = sign(&[&c.elements, &CHALLENGE]).to_vec();
    assert_eq!(c.verify(&TEST_POLICY), Err(Refusal::CdSignature));
}

/// A small deterministic generator for the fuzz tests.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[test]
fn fuzz_random_mutations_are_always_refused() {
    let good = Case::good();
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    let mut refused = [0usize; 4];
    for i in 0..4000 {
        let mut c = Case::good_from(&good);
        let field = i % 4;
        let target: &mut Vec<u8> = match field {
            0 => &mut c.dac,
            1 => &mut c.pai,
            2 => &mut c.elements,
            _ => &mut c.signature,
        };
        let flips = 1 + rng.below(3);
        let before = target.clone();
        for _ in 0..flips {
            let at = rng.below(target.len());
            target[at] ^= 1 << rng.below(8);
        }
        if *target == before {
            continue;
        }
        let r = c.verify(&TEST_POLICY);
        assert!(r.is_err(), "mutation #{i} of field {field} was accepted");
        refused[field] += 1;
    }
    assert!(refused.iter().all(|&n| n > 900), "{refused:?}");
}

#[test]
fn fuzz_truncations_and_garbage_never_panic() {
    let good = Case::good();
    for field in 0..4 {
        let len = match field {
            0 => good.dac.len(),
            1 => good.pai.len(),
            2 => good.elements.len(),
            _ => good.signature.len(),
        };
        for cut in 0..len {
            let mut c = Case::good_from(&good);
            match field {
                0 => c.dac.truncate(cut),
                1 => c.pai.truncate(cut),
                2 => c.elements.truncate(cut),
                _ => c.signature.truncate(cut),
            }
            assert!(c.verify(&TEST_POLICY).is_err(), "truncation of field {field} at {cut} was accepted");
        }
    }
    let mut rng = XorShift(42);
    for _ in 0..2000 {
        let n = rng.below(700);
        let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        let mut c = Case::good_from(&good);
        match rng.below(3) {
            0 => c.dac = junk,
            1 => c.pai = junk,
            _ => c.elements = junk,
        }
        assert!(c.verify(&TEST_POLICY).is_err());
    }
}

impl Case {
    fn good_from(c: &Case) -> Self {
        Case {
            dac: c.dac.clone(),
            pai: c.pai.clone(),
            elements: c.elements.clone(),
            signature: c.signature.clone(),
            nonce: c.nonce,
            challenge: c.challenge,
            vid: c.vid,
            pid: c.pid,
        }
    }
}

#[test]
fn the_production_store_is_sound() {
    assert_eq!(paa_store::PAA_STORE.len(), 74);
    for p in paa_store::PAA_STORE {
        let paa = PaaCert::new(p.der).expect("every production PAA parses");
        assert_eq!(paa.subject_key_id().unwrap(), &p.skid[..]);
        assert!(paa.is_valid_at(NOW).unwrap());
        // Self-signed: the signature verifies with its own key.
        let parts = der::split_certificate(p.der).expect("every production PAA splits");
        assert!(verify_p256(paa.public_key().unwrap(), &[parts.tbs], &parts.signature));
    }
    // The IKEA PAA of the ALPSTUGA's chain, by its fingerprint.
    let ikea = paa_store::PAA_STORE
        .iter()
        .find(|p| p.skid[..4] == [0x6B, 0x31, 0x8C, 0xFC])
        .expect("IKEA of Sweden Matter PAA G1");
    let fp: [u8; 32] = Sha256::digest(ikea.der).into();
    assert_eq!(
        fp,
        [
            0xc0, 0x82, 0x41, 0x9e, 0xc3, 0x62, 0xc0, 0x74, 0x04, 0x67, 0x63, 0xe4, 0xed, 0xa0, 0x4f, 0xda, 0xac, 0xb4,
            0x43, 0x93, 0x80, 0xb8, 0x97, 0x6d, 0x2f, 0x56, 0x1a, 0x6b, 0x7f, 0x83, 0xeb, 0xa1
        ]
    );
    assert_eq!(PaaCert::new(ikea.der).unwrap().vendor_id().unwrap(), 0x117C);
    // The test PAA is not trusted in production.
    assert!(paa_store::PAA_STORE.iter().all(|p| p.skid != TEST_PAA_SKID));
}
