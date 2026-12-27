//! Minecraft's login key exchange: both peers derive the stream keys, the client's proof and the ID Mojang knows the
//! session by from an X25519 secret and everything they negotiated.

use std::io;

use openssl::{
    derive::Deriver,
    md::Md,
    pkey::{HasPrivate, Id, PKey},
    pkey_ctx::PkeyCtx,
};
use zeroize::Zeroizing;

use super::super::transport::{StreamKey, invalid_data};

const HKDF_SALT: [i64; 3] = [3_195_254_534_265_565_831, 8_302_438_179_253_405_948, 6_794_457_759_077_931_664];
const BASE32_HEX: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";

/// What the peers negotiated in the clear. Keys are X.509 encoded.
pub(super) struct Exchange<'a> {
    pub protocol: i32,
    pub salt: i64,
    pub authenticate: bool,
    pub server_name: &'a str,
    pub server_key: &'a [u8],
    pub client_name: &'a str,
    pub client_key: &'a [u8],
}

pub(super) struct SessionKeys {
    pub to_client: StreamKey,
    pub to_server: StreamKey,
    /// Proves the client derived the same keys from the same exchange.
    pub signature: [u8; 32],
    /// The server ID the client joins, and the gateway verifies, with Mojang.
    pub server_id: String,
}

impl SessionKeys {
    /// Derives the session's keys from one peer's `private` key and the other's encoded `peer` key.
    pub fn derive<T: HasPrivate>(private: &PKey<T>, peer: &[u8], exchange: &Exchange<'_>) -> io::Result<Self> {
        let peer = PKey::public_key_from_der(peer)?;
        if peer.id() != Id::X25519 {
            return Err(invalid_data("the peer's key isn't X25519"));
        }
        let mut deriver = Deriver::new(private)?;
        deriver.set_peer(&peer)?;
        let secret = Zeroizing::new(deriver.derive_to_vec()?);

        let Exchange { protocol, salt, authenticate, server_name, server_key, client_name, client_key } = *exchange;
        let mut hkdf_salt = salt.to_be_bytes().to_vec();
        hkdf_salt.extend(HKDF_SALT.iter().flat_map(|part| part.to_be_bytes()));
        let peers = format!("a={server_name};b={client_name}");
        let to_client = expand(&secret, &hkdf_salt, &format!("a_to_b;{peers};protocol={protocol}"))?;
        let to_server = expand(&secret, &hkdf_salt, &format!("b_to_a;{peers};protocol={protocol}"))?;
        let authentication = expand::<32>(&secret, &hkdf_salt, &format!("authenticate;{peers}"))?;
        let integrity = expand::<32>(&secret, &hkdf_salt, &format!("verify;{peers}"))?;

        let signature = hmac(
            &integrity,
            &[
                &protocol.to_be_bytes(),
                &salt.to_be_bytes(),
                &[if authenticate { 1 } else { 2 }],
                server_name.as_bytes(),
                server_key,
                client_name.as_bytes(),
                client_key,
            ],
        )?;
        let digest = hmac(&authentication, &[server_key, client_key])?;
        let mut random = JavaRandom::new(java_hash(&signature));
        Ok(Self {
            to_client: StreamKey { key: to_client, iv: random.bytes() },
            to_server: StreamKey { key: to_server, iv: random.bytes() },
            signature,
            server_id: server_id(&digest),
        })
    }
}

/// HKDF-SHA256.
fn expand<const N: usize>(secret: &[u8], salt: &[u8], info: &str) -> io::Result<Zeroizing<[u8; N]>> {
    let mut context = PkeyCtx::new_id(Id::HKDF)?;
    context.derive_init()?;
    context.set_hkdf_md(Md::sha256())?;
    context.set_hkdf_salt(salt)?;
    context.set_hkdf_key(secret)?;
    context.add_hkdf_info(info.as_bytes())?;
    let mut output = Zeroizing::new([0; N]);
    context.derive(Some(&mut output[..]))?;
    Ok(output)
}

/// HMAC-SHA256 of `parts` joined by `+`.
fn hmac(key: &[u8; 32], parts: &[&[u8]]) -> io::Result<[u8; 32]> {
    let key = PKey::hmac(key)?;
    let mut signer = openssl::sign::Signer::new(openssl::hash::MessageDigest::sha256(), &key)?;
    let mut output = [0; 32];
    signer.sign_oneshot(&mut output, &parts.join(&b'+'))?;
    Ok(output)
}

/// The digest's first 25 bytes in base 32 with the extended hex alphabet.
fn server_id(digest: &[u8; 32]) -> String {
    digest[..25]
        .as_chunks::<5>()
        .0
        .iter()
        .flat_map(|&[a, b, c, d, e]| {
            let group = u64::from_be_bytes([0, 0, 0, a, b, c, d, e]);
            (0..8)
                .rev()
                .map(move |index| char::from(BASE32_HEX[usize::from((group >> (index * 5)).to_be_bytes()[7] & 31)]))
        })
        .collect()
}

/// `java.util.Arrays.hashCode(byte[])`.
fn java_hash(bytes: &[u8]) -> i32 {
    bytes.iter().fold(1, |hash: i32, byte| hash.wrapping_mul(31).wrapping_add(i32::from(byte.cast_signed())))
}

/// `java.util.Random`, which both peers seed from the signature to agree on initialization vectors.
struct JavaRandom(u64);

impl JavaRandom {
    const MULTIPLIER: u64 = 0x5_DEEC_E66D;
    const MASK: u64 = (1 << 48) - 1;

    fn new(seed: i32) -> Self {
        Self((i64::from(seed).cast_unsigned() ^ Self::MULTIPLIER) & Self::MASK)
    }

    /// `nextBytes`, for a whole number of `nextInt`s.
    fn bytes(&mut self) -> [u8; 16] {
        let mut output = [0; 16];
        for word in output.as_chunks_mut::<4>().0 {
            self.0 = (self.0.wrapping_mul(Self::MULTIPLIER).wrapping_add(0xB)) & Self::MASK;
            let [.., a, b, c, d, _, _] = self.0.to_be_bytes();
            *word = [d, c, b, a];
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::transport::{apply, cfb8};

    fn hex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    /// An exchange whose client side vanilla 26.4.1's own classes computed.
    #[test]
    fn derives_the_keys_a_vanilla_client_does() {
        let private =
            "302e020100300506032b656e042204203acdbd3f2298eae382e3614f5b22940c47fea6e90c82b64d0ca8f90887997bd5";
        let private = PKey::private_key_from_der(&hex(private)).unwrap();
        let client_key =
            hex("302a300506032b656e032100abf552efb1a28f082f0375e023ff7b98d0b2d0eb06c4532fc8d8c3b514a89819");
        let exchange = Exchange {
            protocol: 779,
            salt: -1_139_827_037_906_693_083,
            authenticate: true,
            server_name: "server",
            server_key: &private.public_key_to_der().unwrap(),
            client_name: "Alex",
            client_key: &client_key,
        };
        let keys = SessionKeys::derive(&private, &client_key, &exchange).unwrap();
        assert_eq!(keys.signature.to_vec(), hex("ebfe7e1ff53e6f7ce549995e8ef0a234b6064034b92b5973bd2c6369ecd11c63"));
        assert_eq!(keys.server_id, "MR6BUP6CHBAGN23TAQN74ALITDGRHSOH6286LM06");
        for (key, plaintext, ciphertext) in [
            (&keys.to_client, b"to client", "7e2332bfe869e26a5d"),
            (&keys.to_server, b"to server", "c25b5c8d25fd0b82e6"),
        ] {
            let mut payload = plaintext.to_vec();
            apply(&mut cfb8(key, true).unwrap(), &mut payload).unwrap();
            assert_eq!(payload, hex(ciphertext));
        }
    }

    #[test]
    fn refuses_a_peer_key_of_another_kind_or_without_a_secret() {
        let private = PKey::generate_x25519().unwrap();
        let own = private.public_key_to_der().unwrap();
        // The all-zero point yields the all-zero secret, whoever the peer is.
        let mut zero = own.clone();
        zero[12..].fill(0);
        for peer in [PKey::generate_ed25519().unwrap().public_key_to_der().unwrap(), zero, vec![0x30, 0]] {
            let exchange = Exchange {
                protocol: 779,
                salt: 0,
                authenticate: true,
                server_name: "",
                server_key: &own,
                client_name: "Alex",
                client_key: &peer,
            };
            assert!(SessionKeys::derive(&private, &peer, &exchange).is_err());
        }
    }
}
