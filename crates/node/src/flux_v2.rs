//! Experimental Flux v2 transport primitives.
//!
//! Flux v2 uses 33-byte compressed secp256k1 ECDH keys, HKDF-SHA256,
//! ChaCha20-Poly1305 packets and a Flux-specific length mask and rekey
//! schedule. It is inspired by BIP 324 but is wire-incompatible with it.
//! A successful handshake encrypts traffic without authenticating peer identity.
//! The existing transcript, wire tags and session keys are unchanged.

use aws_lc_rs::hkdf;
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use rand::RngCore;
use secp256k1::ecdh::SharedSecret;
use secp256k1::{PublicKey, Secp256k1, SecretKey};
use zeroize::{Zeroize, Zeroizing};

use crate::crypto::hmac_sha256;

/// Flux-specific capability on the Flux network. Never advertise Bitcoin's
/// NODE_P2P_V2 (bit 11) for this transport.
pub const NODE_FLUX_V2: u64 = 1 << 40;
/// Ephemeral compressed secp256k1 public key length on the wire.
pub const PUBKEY_LEN: usize = 33;
/// Flux v2 HKDF-derived garbage terminator length.
pub const GARBAGE_TERMINATOR_LEN: usize = 16;
/// Maximum random garbage bytes allowed during the Flux v2 handshake.
pub const MAX_GARBAGE_LEN: usize = 4095;
/// Flux v2 forward-secret rekey interval (packets per key epoch).
pub const REKEY_INTERVAL: u64 = 224;
/// Maximum payload bytes per Flux v2 packet (4 MiB message payload + 13-byte long command framing).
pub const MAX_PACKET_PAYLOAD_LEN: usize = 4 * 1024 * 1024 + 13;
/// Encrypted 3-byte length field size.
pub const LENGTH_FIELD_LEN: usize = 3;
/// Header byte inside AEAD plaintext (`0x00` regular, `0x80` decoy).
pub const HEADER_FLAG_DECOY: u8 = 0x80;
/// ChaCha20-Poly1305 authentication tag length.
pub const AEAD_TAG_LEN: usize = 16;
/// Number of bytes included in the truncated `session_id` display prefix (16 hex characters).
pub const SESSION_ID_PREFIX_BYTES: usize = 8;

/// Formats a full 32-byte `session_id` as lowercase hex (64 chars).
pub fn format_session_id_hex(session_id: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in session_id {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Formats a compact 8-byte (16-hex-char) prefix of a Flux v2 `session_id` for RPC/UI display.
pub fn format_session_id_prefix(session_id: &[u8; 32]) -> String {
    let mut out = String::with_capacity(SESSION_ID_PREFIX_BYTES * 2);
    for byte in &session_id[..SESSION_ID_PREFIX_BYTES] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Initiator,
    Responder,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecryptedPacket {
    pub is_decoy: bool,
    pub payload: Vec<u8>,
}

fn hkdf_expand_32(prk: &hkdf::Prk, info: &[u8]) -> Result<Zeroizing<[u8; 32]>, &'static str> {
    let mut out = Zeroizing::new([0; 32]);
    prk.expand(&[info], hkdf::HKDF_SHA256)
        .and_then(|okm| okm.fill(&mut *out))
        .map_err(|_| "Flux v2 HKDF expansion failed")?;
    Ok(out)
}

/// Forward-secret ChaCha20-Poly1305 directional cipher (rekeys every `REKEY_INTERVAL` packets).
pub struct FsPacketCipher {
    length_key: [u8; 32],
    payload_key: [u8; 32],
    packet_counter: u64,
    rekey_counter: u64,
}

impl Drop for FsPacketCipher {
    fn drop(&mut self) {
        self.length_key.zeroize();
        self.payload_key.zeroize();
    }
}

impl FsPacketCipher {
    fn new(length_key: [u8; 32], payload_key: [u8; 32]) -> Self {
        Self {
            length_key,
            payload_key,
            packet_counter: 0,
            rekey_counter: 0,
        }
    }

    #[inline]
    fn current_nonce(&self) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[0..4].copy_from_slice(&(self.packet_counter as u32).to_le_bytes());
        nonce[4..12].copy_from_slice(&self.rekey_counter.to_le_bytes());
        nonce
    }

    /// Generates the 3-byte keystream mask for the current packet length header.
    fn length_mask(&self) -> [u8; 3] {
        let nonce = self.current_nonce();
        let mut msg = [0u8; 16];
        msg[..4].copy_from_slice(b"len!");
        msg[4..16].copy_from_slice(&nonce);
        let digest = Zeroizing::new(hmac_sha256(&self.length_key, &msg));
        [digest[0], digest[1], digest[2]]
    }

    fn advance_and_maybe_rekey(&mut self) {
        self.packet_counter = self.packet_counter.saturating_add(1);
        if self.packet_counter >= REKEY_INTERVAL {
            let rekey_nonce = [
                0xff,
                0xff,
                0xff,
                0xff,
                (self.rekey_counter & 0xff) as u8,
                ((self.rekey_counter >> 8) & 0xff) as u8,
                ((self.rekey_counter >> 16) & 0xff) as u8,
                ((self.rekey_counter >> 24) & 0xff) as u8,
                ((self.rekey_counter >> 32) & 0xff) as u8,
                ((self.rekey_counter >> 40) & 0xff) as u8,
                ((self.rekey_counter >> 48) & 0xff) as u8,
                ((self.rekey_counter >> 56) & 0xff) as u8,
            ];
            let mut next_l = hmac_sha256(&self.length_key, &rekey_nonce);
            let mut next_p = hmac_sha256(&self.payload_key, &rekey_nonce);
            self.length_key.copy_from_slice(&next_l);
            self.payload_key.copy_from_slice(&next_p);
            next_l.zeroize();
            next_p.zeroize();
            self.packet_counter = 0;
            self.rekey_counter = self.rekey_counter.saturating_add(1);
        }
    }

    pub fn rekey_epoch(&self) -> u64 {
        self.rekey_counter
    }

    /// Encrypts one packet into wire framing:
    /// `[3-byte encrypted length] || ChaCha20Poly1305([header_flag || payload], aad)`.
    pub fn encrypt_packet(
        &mut self,
        payload: &[u8],
        aad: &[u8],
        is_decoy: bool,
    ) -> Result<Vec<u8>, &'static str> {
        if payload.len() > MAX_PACKET_PAYLOAD_LEN {
            return Err("Flux v2 packet payload exceeds max length");
        }
        let len_u32 = payload.len() as u32;
        let raw_len = [
            (len_u32 & 0xff) as u8,
            ((len_u32 >> 8) & 0xff) as u8,
            ((len_u32 >> 16) & 0xff) as u8,
        ];
        let mask = self.length_mask();
        let enc_len = [
            raw_len[0] ^ mask[0],
            raw_len[1] ^ mask[1],
            raw_len[2] ^ mask[2],
        ];

        let mut plaintext = Zeroizing::new(Vec::with_capacity(1 + payload.len()));
        plaintext.push(if is_decoy { HEADER_FLAG_DECOY } else { 0x00 });
        plaintext.extend_from_slice(payload);

        let nonce_bytes = self.current_nonce();
        let cipher = ChaCha20Poly1305::new((&self.payload_key).into());
        // Bind encrypted length header into AAD so length tampering always fails AEAD.
        let mut full_aad = Vec::with_capacity(LENGTH_FIELD_LEN + aad.len());
        full_aad.extend_from_slice(&enc_len);
        full_aad.extend_from_slice(aad);

        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &plaintext,
                    aad: &full_aad,
                },
            )
            .map_err(|_| "Flux v2 AEAD encryption failed")?;

        let mut packet = Vec::with_capacity(LENGTH_FIELD_LEN + ciphertext.len());
        packet.extend_from_slice(&enc_len);
        packet.extend_from_slice(&ciphertext);

        self.advance_and_maybe_rekey();
        Ok(packet)
    }

    /// Returns the total wire packet length (`enc_len || header_flag || payload || tag`)
    /// for a decrypted payload length, or `None` on overflow.
    pub fn packet_wire_len(payload_len: usize) -> Option<usize> {
        LENGTH_FIELD_LEN
            .checked_add(1)?
            .checked_add(payload_len)?
            .checked_add(AEAD_TAG_LEN)
    }

    /// Decrypts the 3-byte encrypted length prefix without advancing packet counters.
    pub fn peek_payload_len(&self, enc_len: [u8; 3]) -> Result<usize, &'static str> {
        let mask = self.length_mask();
        let len = (enc_len[0] ^ mask[0]) as usize
            | (((enc_len[1] ^ mask[1]) as usize) << 8)
            | (((enc_len[2] ^ mask[2]) as usize) << 16);
        if len > MAX_PACKET_PAYLOAD_LEN {
            return Err("Flux v2 decrypted packet length exceeds max");
        }
        Ok(len)
    }

    /// Decrypts a complete wire packet (`enc_len || ciphertext || tag`).
    pub fn decrypt_packet(
        &mut self,
        packet: &[u8],
        aad: &[u8],
    ) -> Result<DecryptedPacket, &'static str> {
        if packet.len() < LENGTH_FIELD_LEN + 1 + AEAD_TAG_LEN {
            return Err("Flux v2 packet too short");
        }
        let enc_len = [packet[0], packet[1], packet[2]];
        let expected_payload_len = self.peek_payload_len(enc_len)?;
        let expected_total = LENGTH_FIELD_LEN + 1 + expected_payload_len + AEAD_TAG_LEN;
        if packet.len() != expected_total {
            return Err("Flux v2 packet length mismatch");
        }

        let nonce_bytes = self.current_nonce();
        let cipher = ChaCha20Poly1305::new((&self.payload_key).into());
        let mut full_aad = Vec::with_capacity(LENGTH_FIELD_LEN + aad.len());
        full_aad.extend_from_slice(&enc_len);
        full_aad.extend_from_slice(aad);

        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &packet[LENGTH_FIELD_LEN..],
                    aad: &full_aad,
                },
            )
            .map_err(|_| "Flux v2 AEAD authentication failed")?;

        let header = plaintext[0];
        let is_decoy = (header & HEADER_FLAG_DECOY) != 0;
        let payload = plaintext[1..].to_vec();

        self.advance_and_maybe_rekey();
        Ok(DecryptedPacket { is_decoy, payload })
    }
}

/// Active bidirectional Flux v2 encrypted transport session.
pub struct FluxV2Session {
    pub session_id: [u8; 32],
    pub send_garbage_terminator: [u8; GARBAGE_TERMINATOR_LEN],
    pub recv_garbage_terminator: [u8; GARBAGE_TERMINATOR_LEN],
    pub send: FsPacketCipher,
    pub recv: FsPacketCipher,
}

impl Drop for FluxV2Session {
    fn drop(&mut self) {
        self.send_garbage_terminator.zeroize();
        self.recv_garbage_terminator.zeroize();
    }
}

/// Ephemeral Flux v2 handshake state.
pub struct FluxV2Handshake {
    secret: [u8; 32],
    public_key: [u8; PUBKEY_LEN],
    network_magic: [u8; 4],
    role: Role,
}

impl Drop for FluxV2Handshake {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl FluxV2Handshake {
    pub fn new(network_magic: [u8; 4], role: Role) -> Result<Self, &'static str> {
        let secp = Secp256k1::new();
        let mut secret = [0u8; 32];
        loop {
            rand::rngs::OsRng.fill_bytes(&mut secret);
            if let Ok(mut sk) = SecretKey::from_slice(&secret) {
                let pk = PublicKey::from_secret_key(&secp, &sk).serialize();
                sk.non_secure_erase();
                // Guarantee the first 4 bytes of our ephemeral public key never collide with
                // the 4-byte v1 network magic so responders can unambiguously auto-detect v1 vs v2.
                if pk[..4] == network_magic {
                    continue;
                }
                return Ok(Self {
                    secret,
                    public_key: pk,
                    network_magic,
                    role,
                });
            }
        }
    }

    pub fn local_public_key(&self) -> [u8; PUBKEY_LEN] {
        self.public_key
    }

    /// Completes the ephemeral ECDH handshake with `remote_public_key` and derives
    /// directional forward-secret ciphers, garbage terminators, and the 32-byte `session_id`.
    pub fn complete(
        self,
        remote_public_key: &[u8; PUBKEY_LEN],
    ) -> Result<FluxV2Session, &'static str> {
        let mut local_sk =
            SecretKey::from_slice(&self.secret).map_err(|_| "invalid local secret")?;
        let remote_pk =
            PublicKey::from_slice(remote_public_key).map_err(|_| "invalid remote public key")?;

        let mut shared = SharedSecret::new(&remote_pk, &local_sk);
        local_sk.non_secure_erase();
        let shared_bytes = Zeroizing::new(shared.secret_bytes());
        shared.non_secure_erase();

        let mut ikm = Zeroizing::new(Vec::with_capacity(32 + PUBKEY_LEN * 2));
        ikm.extend_from_slice(&shared_bytes[..]);
        // Bind both initiator and responder ephemeral keys in canonical order.
        match self.role {
            Role::Initiator => {
                ikm.extend_from_slice(&self.public_key);
                ikm.extend_from_slice(remote_public_key);
            }
            Role::Responder => {
                ikm.extend_from_slice(remote_public_key);
                ikm.extend_from_slice(&self.public_key);
            }
        }

        let mut salt = Vec::with_capacity(25);
        salt.extend_from_slice(b"flux_v2_shared_secret");
        salt.extend_from_slice(&self.network_magic);

        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(&ikm);
        ikm.zeroize();

        let init_l = hkdf_expand_32(&prk, b"initiator_L")?;
        let init_p = hkdf_expand_32(&prk, b"initiator_P")?;
        let resp_l = hkdf_expand_32(&prk, b"responder_L")?;
        let resp_p = hkdf_expand_32(&prk, b"responder_P")?;
        let mut garbage_terminators = hkdf_expand_32(&prk, b"garbage_terminators")?;
        let session_id = *hkdf_expand_32(&prk, b"session_id")?;
        drop(prk);

        let mut init_garbage_term = [0u8; GARBAGE_TERMINATOR_LEN];
        let mut resp_garbage_term = [0u8; GARBAGE_TERMINATOR_LEN];
        init_garbage_term.copy_from_slice(&garbage_terminators[..GARBAGE_TERMINATOR_LEN]);
        resp_garbage_term.copy_from_slice(&garbage_terminators[GARBAGE_TERMINATOR_LEN..]);
        garbage_terminators.zeroize();

        let (send, recv, send_garbage_terminator, recv_garbage_terminator) = match self.role {
            Role::Initiator => (
                FsPacketCipher::new(*init_l, *init_p),
                FsPacketCipher::new(*resp_l, *resp_p),
                init_garbage_term,
                resp_garbage_term,
            ),
            Role::Responder => (
                FsPacketCipher::new(*resp_l, *resp_p),
                FsPacketCipher::new(*init_l, *init_p),
                resp_garbage_term,
                init_garbage_term,
            ),
        };
        init_garbage_term.zeroize();
        resp_garbage_term.zeroize();

        Ok(FluxV2Session {
            session_id,
            send_garbage_terminator,
            recv_garbage_terminator,
            send,
            recv,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hkdf_sha256_matches_rfc5869_case_1_first_block() {
        let salt: [u8; 13] = std::array::from_fn(|i| i as u8);
        let info: [u8; 10] = std::array::from_fn(|i| 0xf0 + i as u8);
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(&[0x0b; 22]);
        let block = hkdf_expand_32(&prk, &info).unwrap();
        assert_eq!(
            format_session_id_hex(&block),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
        );
    }

    #[test]
    fn flux_v2_key_schedule_matches_fixed_transcript() {
        // Fixed secp256k1 scalars 1 and 2 pin all six labels and the first rekey.
        let handshake = |scalar, role| {
            let mut secret = [0; 32];
            secret[31] = scalar;
            let key = SecretKey::from_slice(&secret).unwrap();
            FluxV2Handshake {
                secret,
                public_key: PublicKey::from_secret_key(&Secp256k1::new(), &key).serialize(),
                network_magic: [0x24, 0xe9, 0x27, 0x64],
                role,
            }
        };
        let mut session = handshake(1, Role::Initiator)
            .complete(&handshake(2, Role::Responder).public_key)
            .unwrap();
        assert_eq!(
            format_session_id_hex(&session.session_id),
            "9811fcfead1ef17d415348ef4cbf6ffb62952e5a3f43a1bbebab8d5295732e4c"
        );
        let mut terminators = [0; 32];
        terminators[..16].copy_from_slice(&session.send_garbage_terminator);
        terminators[16..].copy_from_slice(&session.recv_garbage_terminator);
        assert_eq!(
            format_session_id_hex(&terminators),
            "91dff310f948700569395735d36c3d02dd268fbbdf1ba85e23407049ae414200"
        );
        assert_eq!(
            format_session_id_hex(&session.send.length_key),
            "076d302bb4b3edc91bcfeb884d5ef61e2cb8d7aa24566daefb03f8e6b3564cde"
        );
        assert_eq!(
            format_session_id_hex(&session.send.payload_key),
            "0badd878e6b4cb91ca987f92e52c32a1979b5dc3c1a73215ecdde3ac3d67d950"
        );
        assert_eq!(
            format_session_id_hex(&session.recv.length_key),
            "caa5144059e4a646e2dfc939564ce6d5e2ac7d61835aa64ebe48775188fe4d83"
        );
        assert_eq!(
            format_session_id_hex(&session.recv.payload_key),
            "4024e3f8b6c2fd0ea3c7105994e8ac59194cfeafb3dbe79c521f3db5f8bd2ea3"
        );
        assert_eq!(session.send.length_mask(), [0x45, 0x43, 0x90]);
        session.send.packet_counter = 223;
        session.send.advance_and_maybe_rekey();
        assert_eq!(session.send.length_mask(), [0x1f, 0xc3, 0x0b]);
        assert_eq!(
            format_session_id_hex(&session.send.payload_key),
            "aabf57d840718739a812ebdd4be861927eb6d601ce2ba4143bd6b5ad2d324982"
        );
    }

    #[test]
    fn flux_v2_handshake_rekey_decoy_and_tamper_rejection() {
        let magic = [0x24, 0xe9, 0x27, 0x64]; // Flux mainnet magic
        let init_hs = FluxV2Handshake::new(magic, Role::Initiator).expect("init hs");
        let resp_hs = FluxV2Handshake::new(magic, Role::Responder).expect("resp hs");

        let init_pk = init_hs.local_public_key();
        let resp_pk = resp_hs.local_public_key();

        let mut init = init_hs.complete(&resp_pk).expect("init complete");
        let mut resp = resp_hs.complete(&init_pk).expect("resp complete");

        assert_eq!(init.session_id, resp.session_id);
        assert_eq!(init.send_garbage_terminator, resp.recv_garbage_terminator);
        assert_eq!(init.recv_garbage_terminator, resp.send_garbage_terminator);
        assert_ne!(init.send_garbage_terminator, init.recv_garbage_terminator);
        assert_eq!(format_session_id_hex(&init.session_id).len(), 64);
        assert_eq!(format_session_id_prefix(&init.session_id).len(), 16);
        assert!(format_session_id_hex(&init.session_id)
            .starts_with(&format_session_id_prefix(&init.session_id)));

        // Cross the REKEY_INTERVAL (224 packets) boundary to verify synchronized forward-secret rekeying!
        for seq in 0..(REKEY_INTERVAL + 30) {
            let msg = format!("flux-v2-packet-{seq}");
            let is_decoy = seq % 37 == 0;
            let pkt = init
                .send
                .encrypt_packet(msg.as_bytes(), b"p2p-v2", is_decoy)
                .expect("encrypt");
            let dec = resp.recv.decrypt_packet(&pkt, b"p2p-v2").expect("decrypt");
            assert_eq!(dec.is_decoy, is_decoy);
            assert_eq!(dec.payload, msg.as_bytes());
        }
        assert_eq!(init.send.rekey_epoch(), 1);
        assert_eq!(resp.recv.rekey_epoch(), 1);

        // Responder -> Initiator reverse direction.
        let reply = resp
            .send
            .encrypt_packet(b"pong-encrypted", b"", false)
            .expect("reply encrypt");
        let dec_reply = init
            .recv
            .decrypt_packet(&reply, b"")
            .expect("reply decrypt");
        assert!(!dec_reply.is_decoy);
        assert_eq!(dec_reply.payload, b"pong-encrypted");

        // Tampered ciphertext, tampered length, and wrong AAD must all fail!
        let mut pkt = init
            .send
            .encrypt_packet(b"sensitive-block-inv", b"aad1", false)
            .expect("encrypt");
        assert!(resp.recv.decrypt_packet(&pkt, b"wrong-aad").is_err());
        pkt[5] ^= 0x80;
        assert!(resp.recv.decrypt_packet(&pkt, b"aad1").is_err());
        pkt[5] ^= 0x80;
        pkt[0] ^= 0x01;
        assert!(resp.recv.decrypt_packet(&pkt, b"aad1").is_err());
    }

    #[test]
    fn flux_v2_pubkey_never_collides_with_magic_and_binds_network() {
        let magics = [
            [0x24, 0xe9, 0x27, 0x64], // Mainnet
            [0xfa, 0x1a, 0xf9, 0xbf], // Testnet
            [0xaa, 0xe8, 0x3f, 0x5f], // Regtest
            [0x02, 0x11, 0x22, 0x33], // Synthetic compressed-pubkey prefix
        ];
        for magic in magics {
            let hs = FluxV2Handshake::new(magic, Role::Initiator).expect("hs");
            assert_ne!(&hs.local_public_key()[..4], &magic);
        }

        // Cross-network handshake with different magic bytes must never derive identical sessions.
        let init_hs = FluxV2Handshake::new([0x24, 0xe9, 0x27, 0x64], Role::Initiator).unwrap();
        let resp_hs = FluxV2Handshake::new([0xfa, 0x1a, 0xf9, 0xbf], Role::Responder).unwrap();
        let init_pk = init_hs.local_public_key();
        let resp_pk = resp_hs.local_public_key();
        let init_sess = init_hs.complete(&resp_pk).unwrap();
        let resp_sess = resp_hs.complete(&init_pk).unwrap();
        assert_ne!(init_sess.session_id, resp_sess.session_id);
        assert_ne!(
            init_sess.send_garbage_terminator,
            resp_sess.recv_garbage_terminator
        );
    }
}
