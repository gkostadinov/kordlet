//! Sealed key leases (P5-04): a lease the controller seals to the custody process's static X25519 key (X25519, then
//! HKDF-SHA256, then AES-256-GCM with the lease's attempt, slot and expiry as associated data). Not built yet.
