//! LS-011：纯安全 Rust minisign 验签（同时支持 `Ed` 纯 Ed25519 与 `ED` Blake2b-512 预哈希 + trusted comment 验签）。
//! 复用 Cargo.lock 已有 `ring` 的 Ed25519 与纯安全 RFC 7693 Blake2b-512 实现，零新外部依赖、零 unsafe。

use base64::Engine;
use ring::signature::{UnparsedPublicKey, ED25519};

const SIG_ALG_PURE: [u8; 2] = *b"Ed";
const SIG_ALG_PREHASH: [u8; 2] = *b"ED";

/// RFC 7693 无密钥 Blake2b-512（64 字节摘要），用于 minisign `ED` 预哈希模式。
pub(crate) fn blake2b_512(input: &[u8]) -> [u8; 64] {
    const IV: [u64; 8] = [
        0x6a09e667f3bcc908,
        0xbb67ae8584caa73b,
        0x3c6ef372fe94f82b,
        0xa54ff53a5f1d36f1,
        0x510e527fade682d1,
        0x9b05688c2b3e6c1f,
        0x1f83d9abfb41bd6b,
        0x5be0cd19137e2179,
    ];
    const SIGMA: [[usize; 16]; 12] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
        [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
        [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
        [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
        [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
        [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
        [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
        [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
        [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    ];

    fn g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
        v[d] = (v[d] ^ v[a]).rotate_right(32);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(24);
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
        v[d] = (v[d] ^ v[a]).rotate_right(16);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(63);
    }

    fn compress(h: &mut [u64; 8], block: &[u8; 128], t0: u64, t1: u64, is_last: bool) {
        let mut m = [0u64; 16];
        for (idx, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
            m[idx] = u64::from_le_bytes(*chunk);
        }
        let mut v = [0u64; 16];
        v[..8].copy_from_slice(h);
        v[8..].copy_from_slice(&IV);
        v[12] ^= t0;
        v[13] ^= t1;
        if is_last {
            v[14] = !v[14];
        }
        for s in &SIGMA {
            g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
            g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
            g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
            g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
            g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
            g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
            g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
            g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
        }
        for i in 0..8 {
            h[i] ^= v[i] ^ v[i + 8];
        }
    }

    let mut h = IV;
    h[0] ^= 0x0101_0040; // fanout=1, depth=1, key_len=0, digest_len=64
    let mut t0 = 0u64;
    let mut t1 = 0u64;
    let mut offset = 0usize;
    while input.len().saturating_sub(offset) > 128 {
        let block: [u8; 128] = input[offset..offset + 128].try_into().expect("128 bytes");
        let (nt0, carry) = t0.overflowing_add(128);
        t0 = nt0;
        if carry {
            t1 = t1.wrapping_add(1);
        }
        compress(&mut h, &block, t0, t1, false);
        offset += 128;
    }
    let rem = &input[offset..];
    let mut last = [0u8; 128];
    last[..rem.len()].copy_from_slice(rem);
    let (nt0, carry) = t0.overflowing_add(rem.len() as u64);
    t0 = nt0;
    if carry {
        t1 = t1.wrapping_add(1);
    }
    compress(&mut h, &last, t0, t1, true);

    let mut out = [0u8; 64];
    for (i, word) in h.iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_le_bytes());
    }
    out
}

struct ParsedPublicKey {
    key_id: [u8; 8],
    public_key: [u8; 32],
}

fn parse_public_key(raw: &str) -> Result<ParsedPublicKey, String> {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let b64 = match lines.as_slice() {
        [single] => *single,
        [comment, key] if comment.starts_with("untrusted comment:") => *key,
        _ => return Err("minisign 公钥格式无效".into()),
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| "minisign 公钥 Base64 解码失败".to_string())?;
    if decoded.len() != 42 {
        return Err("minisign 公钥长度无效".into());
    }
    if decoded[0..2] != SIG_ALG_PURE {
        return Err("不支持的 minisign 公钥算法标识".into());
    }
    let mut key_id = [0u8; 8];
    key_id.copy_from_slice(&decoded[2..10]);
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&decoded[10..42]);
    Ok(ParsedPublicKey { key_id, public_key })
}

/// 校验标准 4 行 `.minisig` 签名（兼容 `Ed` 纯 Ed25519 与 `ED` Blake2b-512 预哈希），
/// 成功返回经过全局签名验证的 `trusted comment` 正文。
pub(crate) fn verify_minisig(
    pubkey_text: &str,
    sig_text: &str,
    message: &[u8],
) -> Result<String, String> {
    let pk = parse_public_key(pubkey_text)?;
    let lines: Vec<&str> = sig_text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 4 {
        return Err("minisig 签名文件行数不足（需要标准 4 行格式）".into());
    }
    if !lines[0].starts_with("untrusted comment:") {
        return Err("minisig 缺少 untrusted comment 头".into());
    }
    let sig_blob = base64::engine::general_purpose::STANDARD
        .decode(lines[1].trim())
        .map_err(|_| "minisig 正文签名 Base64 解码失败".to_string())?;
    if sig_blob.len() != 74 {
        return Err("minisig 正文签名长度无效".into());
    }
    let alg = [sig_blob[0], sig_blob[1]];
    if alg != SIG_ALG_PURE && alg != SIG_ALG_PREHASH {
        return Err("不支持的 minisig 签名算法（仅支持 Ed/ED）".into());
    }
    let sig_key_id = &sig_blob[2..10];
    if pk.key_id != [0u8; 8] && sig_key_id != pk.key_id {
        return Err("minisig key_id 与配置的公钥不匹配".into());
    }
    let sig_bytes = &sig_blob[10..74];
    let Some(trusted_comment) = lines[2].strip_prefix("trusted comment: ") else {
        return Err("minisig 缺少 trusted comment 行".into());
    };
    let global_sig = base64::engine::general_purpose::STANDARD
        .decode(lines[3].trim())
        .map_err(|_| "minisig 全局签名 Base64 解码失败".to_string())?;
    if global_sig.len() != 64 {
        return Err("minisig 全局签名长度无效".into());
    }

    let verifier = UnparsedPublicKey::new(&ED25519, &pk.public_key);
    if alg == SIG_ALG_PREHASH {
        let digest = blake2b_512(message);
        verifier
            .verify(&digest, sig_bytes)
            .map_err(|_| "minisig 正文预哈希签名校验失败".to_string())?;
    } else {
        verifier
            .verify(message, sig_bytes)
            .map_err(|_| "minisig 正文签名校验失败".to_string())?;
    }

    let mut global_msg = Vec::with_capacity(sig_bytes.len() + trusted_comment.len());
    global_msg.extend_from_slice(sig_bytes);
    global_msg.extend_from_slice(trusted_comment.as_bytes());
    verifier
        .verify(&global_msg, &global_sig)
        .map_err(|_| "minisig trusted comment 全局签名校验失败".to_string())?;

    Ok(trusted_comment.to_string())
}

#[cfg(test)]
pub(crate) fn sign_for_test(
    keypair: &ring::signature::Ed25519KeyPair,
    key_id: [u8; 8],
    message: &[u8],
    trusted_comment: &str,
    prehash: bool,
) -> (String, String) {
    use ring::signature::KeyPair;
    let mut pub_blob = Vec::with_capacity(42);
    pub_blob.extend_from_slice(&SIG_ALG_PURE);
    pub_blob.extend_from_slice(&key_id);
    pub_blob.extend_from_slice(keypair.public_key().as_ref());
    let pub_b64 = base64::engine::general_purpose::STANDARD.encode(&pub_blob);
    let pub_text = format!("untrusted comment: test pubkey\n{pub_b64}\n");

    let sig = if prehash {
        let digest = blake2b_512(message);
        keypair.sign(&digest)
    } else {
        keypair.sign(message)
    };
    let mut sig_blob = Vec::with_capacity(74);
    sig_blob.extend_from_slice(if prehash {
        &SIG_ALG_PREHASH
    } else {
        &SIG_ALG_PURE
    });
    sig_blob.extend_from_slice(&key_id);
    sig_blob.extend_from_slice(sig.as_ref());

    let mut global_msg = Vec::with_capacity(64 + trusted_comment.len());
    global_msg.extend_from_slice(sig.as_ref());
    global_msg.extend_from_slice(trusted_comment.as_bytes());
    let global_sig = keypair.sign(&global_msg);

    let sig_text = format!(
        "untrusted comment: signature from test\n{}\ntrusted comment: {trusted_comment}\n{}\n",
        base64::engine::general_purpose::STANDARD.encode(&sig_blob),
        base64::engine::general_purpose::STANDARD.encode(global_sig.as_ref()),
    );
    (pub_text, sig_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::Ed25519KeyPair;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn blake2b_512_matches_rfc7693_vectors() {
        assert_eq!(
            hex(&blake2b_512(b"")),
            "786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce"
        );
        assert_eq!(
            hex(&blake2b_512(b"abc")),
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
        );
    }

    #[test]
    fn minisig_verifies_ed_and_prehash_and_rejects_tampering() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let key_id = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let payload = br#"{"version":"1.0.0","channel":"stable"}"#;
        let comment = "timestamp:1765936000\tfile:latest.json";

        for prehash in [false, true] {
            let (pub_txt, sig_txt) = sign_for_test(&kp, key_id, payload, comment, prehash);
            let verified_comment = verify_minisig(&pub_txt, &sig_txt, payload).unwrap();
            assert_eq!(verified_comment, comment);

            // 单行公钥格式也应通过
            let single_line_pub = pub_txt.lines().nth(1).unwrap();
            assert!(verify_minisig(single_line_pub, &sig_txt, payload).is_ok());

            // 篡改正文必被拒绝
            let tampered = br#"{"version":"9.9.9","channel":"stable"}"#;
            assert!(verify_minisig(&pub_txt, &sig_txt, tampered).is_err());

            // 篡改 trusted comment 必被拒绝
            let tampered_comment_sig = sig_txt.replace(comment, "timestamp:0\tfile:evil.json");
            assert!(verify_minisig(&pub_txt, &tampered_comment_sig, payload).is_err());
        }

        // key_id 不匹配必被拒绝
        let (pub_txt, _) = sign_for_test(&kp, key_id, payload, comment, true);
        let (_, other_id_sig) = sign_for_test(&kp, [0x99; 8], payload, comment, true);
        assert!(verify_minisig(&pub_txt, &other_id_sig, payload).is_err());
    }
}
