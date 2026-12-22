# Production PAA certificates

The 74 DER files here are the approved production Product Attestation Authority (PAA)
root certificates of the Connectivity Standards Alliance's Distributed Compliance
Ledger (DCL mainnet, `https://on.dcl.csa-iot.org/dcl/pki/root-certificates`), fetched
on 2026-12-21 by `tools/fetch_paa_dcl.py`. `MANIFEST.tsv` lists each file with its
subject key identifier, vendor ID, SHA-256 and end of validity, and whether the same
certificate is in connectedhomeip's `credentials/production/paa-root-certs`.

They are public data read from the ledger, which is open to anyone for reading. Each
certificate belongs to its issuer; they are **not** covered by this project's licence.
The firmware compiles them in (`core/src/attestation/paa_store.rs`, generated) to check a
device's attestation chain before commissioning it.

To refresh the snapshot, run `tools/fetch_paa_dcl.py` (see its header) and rebuild.
