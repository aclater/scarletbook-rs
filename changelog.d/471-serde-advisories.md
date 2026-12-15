Security
- Dependencies: serde 1.0.230 and serde_json 1.0.157 in `Cargo.lock`, for RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659 and the yanked serde 1.0.229. Only development and conformance-test dependencies use serde_json; no published crate's dependencies change (#471, #472).
