//! 双因素认证（`solidtime/rust/src/twofactor.rs` 迁入，错误面换 `KejianResult`）。
//!
//! RFC 6238 TOTP（HMAC-SHA1 + base32 密钥，Google Authenticator 兼容）。
//! PHP 存储加密的 `two_factor_secret`；本地桌面以部署级加密为前置
//!（PORT NOTE 与 solidtime 一致）。

use crate::error::{KejianError, KejianResult};

const BASE32_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn generate_secret() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..32)
        .map(|_| BASE32_ALPHABET[rng.gen_range(0..BASE32_ALPHABET.len())] as char)
        .collect()
}

fn base32_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut bits = 0u32;
    let mut value = 0u32;
    let mut output = vec![];
    for c in input.bytes() {
        let v = BASE32_ALPHABET
            .iter()
            .position(|&a| a == c.to_ascii_uppercase())
            .ok_or_else(|| "invalid base32".to_string())? as u32;
        value = (value << 5) | v;
        bits += 5;
        if bits >= 8 {
            output.push((value >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    Ok(output)
}

fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    use hmac::{Hmac, Mac};
    use sha1::Sha1;
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message);
    let out = mac.finalize().into_bytes();
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(&out);
    bytes
}

/// RFC 6238 TOTP at the given timestamp (seconds), 6 digits, 30s period.
/// 非法/空 base32 密钥返回空串（永不等于 6 位验证码）——绝不以空密钥静默
/// 计算 HMAC（损坏密钥会产出固定可预测验证码，等于绕过 2FA）。
pub fn totp(secret: &str, timestamp: u64) -> String {
    let counter = timestamp / 30;
    let key = match base32_decode(secret) {
        Ok(k) if !k.is_empty() => k,
        _ => return String::new(),
    };
    let msg = counter.to_be_bytes();
    let mac = hmac_sha1(&key, &msg);
    let offset = (mac[19] & 0x0f) as usize;
    let bin = ((mac[offset] as u32) << 24
        | (mac[offset + 1] as u32) << 16
        | (mac[offset + 2] as u32) << 8
        | (mac[offset + 3] as u32))
        & 0x7fff_ffff;
    format!("{:06}", bin % 1_000_000)
}

/// 常数时间字节比对（长度不等直接 false；内容比对走异或累计，无短路）。
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 校验验证码（±1 窗口容忍时钟漂移）。前置：密钥必须非空且为合法 base32
/// （库内密钥损坏时直接判 false，而不是退化成空密钥 HMAC）。
pub fn verify(secret: &str, code: &str) -> KejianResult<bool> {
    if secret.is_empty() || code.is_empty() {
        return Ok(false);
    }
    if base32_decode(secret).map(|k| k.is_empty()).unwrap_or(true) {
        return Ok(false);
    }
    let now = chrono::Utc::now().timestamp() as u64;
    let ok = (-1i64..=1)
        .any(|drift| constant_time_eq(&totp(secret, (now as i64 + drift * 30) as u64), code));
    Ok(ok)
}

/// 用恢复码列表校验（占位实现：逐条比对明文恢复码；`users.
/// two_factor_recovery_codes` 为 JSON 数组字符串）。
pub fn verify_recovery_code(codes_json: &str, code: &str) -> bool {
    serde_json::from_str::<Vec<String>>(codes_json)
        .unwrap_or_default()
        .iter()
        .any(|c| c == code)
}

/// 生成一批恢复码（JSON 数组字符串，可直接写列）。
pub fn generate_recovery_codes() -> KejianResult<String> {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let codes: Vec<String> = (0..10)
        .map(|_| {
            (0..10)
                .map(|_| {
                    BASE32_ALPHABET[rng.gen_range(0..BASE32_ALPHABET.len())] as char
                })
                .collect()
        })
        .collect();
    serde_json::to_string(&codes).map_err(|e| KejianError::Internal(format!("recovery codes: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_vector() {
        // RFC 6238 test vector: secret "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"
        // (base32 of "12345678901234567890"), T=59 → 94287082 (8-digit);
        // 6-digit truncation = 287082.
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(totp(secret, 59), "287082");
    }

    #[test]
    fn generate_and_verify_roundtrip() {
        let secret = generate_secret();
        assert_eq!(secret.len(), 32);
        let code = totp(&secret, chrono::Utc::now().timestamp() as u64);
        assert!(verify(&secret, &code).unwrap());
    }

    #[test]
    fn recovery_codes_roundtrip() {
        let json = generate_recovery_codes().unwrap();
        let codes: Vec<String> = serde_json::from_str(&json).unwrap();
        assert_eq!(codes.len(), 10);
        assert!(verify_recovery_code(&json, &codes[3]));
        assert!(!verify_recovery_code(&json, "ZZZZZZZZZZ"));
    }
}
