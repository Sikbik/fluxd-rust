//! Integration with deterministic vault and FluxNode identities.
pub use fluxd_wallet::hd_wallet::*;

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::params::Network;
    use fluxd_primitives::address::script_pubkey_to_address;
    use fluxd_primitives::hash::{hash160, hex_encode as hex_lower};
    use secp256k1::{PublicKey, SecretKey};
    #[test]
    fn unified_hd_seed_derives_deterministic_flux_bip44_sapling_pq_and_ssp() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";
        let hd = HdMasterSeed::from_mnemonic(mnemonic, "").expect("hd seed");
        let hd_pass = HdMasterSeed::from_mnemonic(mnemonic, "extra-25th-word").expect("hd pass");
        assert_ne!(
            hd.fingerprint, hd_pass.fingerprint,
            "25th word must derive an independent wallet tree and fingerprint"
        );
        assert_eq!(hd.mnemonic_words().unwrap().as_str(), mnemonic);

        // Deterministic Flux BIP-44 receive address m/44'/19167'/0'/0/0
        let (sk0, idx0) = hd.derive_transparent_key(false, 0).expect("recv 0");
        assert_eq!(idx0, 0);
        let sk0_key = SecretKey::from_slice(&*sk0).expect("valid sk");
        let pk0 =
            PublicKey::from_secret_key(crate::crypto_rng::randomized_secp(), &sk0_key).serialize();
        let kh0 = hash160(&pk0);
        let mut spk0 = Vec::with_capacity(25);
        spk0.extend_from_slice(&[0x76, 0xa9, 0x14]);
        spk0.extend_from_slice(&kh0);
        spk0.extend_from_slice(&[0x88, 0xac]);
        let addr0 = script_pubkey_to_address(&spk0, Network::Mainnet).expect("mainnet addr");
        assert_eq!(
            addr0, "t1bGe398K9Yk6BneuQ6hg4wBP6tLrTqEYkN",
            "Flux BIP-44 m/44'/19167'/0'/0/0 must match cross-wallet vector"
        );

        // Re-deriving yields bit-for-bit identical Flux address and Sapling key.
        let hd_again = HdMasterSeed::from_mnemonic(mnemonic, "").expect("hd again");
        let (sk0_b, _) = hd_again.derive_transparent_key(false, 0).expect("recv 0 b");
        assert_eq!(*sk0, *sk0_b);
        let (chg0, _) = hd.derive_transparent_key(true, 0).expect("change 0");
        assert_ne!(*sk0, *chg0);

        let sap0 = hd.derive_sapling_extsk(0).expect("sapling 0");
        let sap0_b = hd_again.derive_sapling_extsk(0).expect("sapling 0 b");
        assert_eq!(*sap0, *sap0_b);
        let sap1 = hd.derive_sapling_extsk(1).expect("sapling 1");
        assert_ne!(*sap0, *sap1);

        // Domain-separated PQ master seed is distinct from raw BIP-39 seed & BIP-44 keys.
        let pq_seed = hd.derive_pq_master_seed();
        assert_eq!(
            hex_lower(&*pq_seed),
            "83285e4720350148e111c219c8483193d3d39ace9da28c3e784d1432387b4ac4"
        );
        assert_ne!(&pq_seed[..], &hd.seed[..32]);
        assert_ne!(&pq_seed[..], &sk0[..]);
        let (pq_spec, _) = crate::pq_vault::derive_pq_single_vault(&*pq_seed, 0, Network::Mainnet)
            .expect("pq single");
        assert!(pq_spec.address.starts_with("t3"));

        // M6: SSP BIP-48 co-signer derives from a one-way domain-separated 32-byte sub-seed,
        // distinct from both the raw BIP-39 master seed and the PQ vault sub-seed.
        let ssp_seed = hd.derive_ssp_seed();
        assert_eq!(
            hex_lower(&*ssp_seed),
            "aff364d5ac57699036431aacad75f784d3515e80544fd57a0fc4048adaf8ea0b"
        );
        assert_eq!(
            hex_lower(&*hd.derive_fluxnode_identity_key(&[0; 32], 0).unwrap()),
            "08eaab7173d7d3799bfb5ce688c87fbe0bb52898dbb382d1e68a0ddbfbdc5262"
        );
        assert_ne!(&ssp_seed[..], &hd.seed[..32]);
        assert_ne!(&ssp_seed[..], &pq_seed[..]);
        let ssp = crate::ssp::SspVaultState::from_seed(&*ssp_seed, None).expect("ssp from hd");
        assert!(ssp.wallet_btc_xpub.starts_with("xpub"));
        assert!(ssp.wallet_flux_xpub.starts_with("xpub"));

        // M3 / L4 / Info guards:
        assert!(hd.derive_transparent_key(false, 0x8000_0000).is_err());
        assert!(validate_bip39_passphrase("line\nbreak").is_err());
        assert!(hd.verify_entropy_consistency().is_ok());
    }
}
