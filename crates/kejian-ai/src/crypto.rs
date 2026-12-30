//! API Key 本地加密包裹与脱敏回显（SPEC §4.9）。
//!
//! ## 算法说明（零新增依赖，透明记录）
//! 当前 workspace `Cargo.toml` 尚未引入 `aes-gcm` / `chacha20poly1305` 与
//! `rand`（仅 `kejian-core` 有 `rand`）。为在零新增依赖前提下提供真实的
//! **Encrypt-then-MAC** 认证加密信封，本模块实现 `v1:` 格式：
//! - 信封：`v1:<base64_standard(nonce[16] || ciphertext[n] || tag[20])>`
//! - 子密钥派生（域分离）：
//!   - `enc_key = HMAC-SHA1(master_key, "sjgl-ai:api-key:enc:v1")`
//!   - `mac_key = HMAC-SHA1(master_key, "sjgl-ai:api-key:mac:v1")`
//! - 随机数 `nonce`：来自 `uuid::Uuid::new_v4().as_bytes()`（OS CSPRNG 驱动，
//!   含 122 位随机熵）。
//! - 流加密（HMAC-SHA1-CTR）：`block_i = HMAC-SHA1(enc_key, "ctr" || nonce || i_be32)`
//!   与明文逐字节异或。
//! - 认证标签：`tag = HMAC-SHA1(mac_key, "v1" || nonce || len_be64 || ciphertext)`，
//!   解密前以常数时间比对校验（防篡改、截断与填充 oracle）。
//!
//! **安全建议**：生产服务端后续若需合规 AEAD（如 FIPS / 256-bit 密钥强度），
//! 建议在根 `Cargo.toml` 引入 `chacha20poly1305`（或 `aes-gcm`）+ `rand` 并新增
//! `v2:` 信封格式；读取侧可按版本前缀无缝兼容 `v1:` 存量数据。

use std::sync::{Once, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use kejian_core::error::{KejianError, KejianResult};
use uuid::Uuid;

const ENVELOPE_PREFIX: &str = "v1:";
const NONCE_LEN: usize = 16;
const TAG_LEN: usize = 20;
const BLOCK_LEN: usize = 20;
const MAX_KEY_BYTES: usize = 16 * 1024;
// 领域分离常量：保持 v1 密文兼容，严禁更改！
const ENC_DOMAIN: &[u8] = b"sjgl-ai:api-key:enc:v1";
const MAC_DOMAIN: &[u8] = b"sjgl-ai:api-key:mac:v1";

static WARN_FALLBACK: Once = Once::new();

fn hmac_sha1(key: &[u8], parts: &[&[u8]]) -> [u8; TAG_LEN] {
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    let out = mac.finalize().into_bytes();
    let mut bytes = [0u8; TAG_LEN];
    bytes.copy_from_slice(&out);
    bytes
}

fn derive_subkeys(master_key: &[u8]) -> ([u8; TAG_LEN], [u8; TAG_LEN]) {
    let enc_key = hmac_sha1(master_key, &[ENC_DOMAIN]);
    let mac_key = hmac_sha1(master_key, &[MAC_DOMAIN]);
    (enc_key, mac_key)
}

fn xor_keystream(enc_key: &[u8; TAG_LEN], nonce: &[u8], input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    for (idx, chunk) in input.chunks(BLOCK_LEN).enumerate() {
        let ctr = (idx as u32).to_be_bytes();
        let pad = hmac_sha1(enc_key, &[b"ctr", nonce, &ctr]);
        for (b, k) in chunk.iter().zip(pad.iter()) {
            out.push(b ^ k);
        }
    }
    out
}

fn compute_tag(mac_key: &[u8; TAG_LEN], nonce: &[u8], ciphertext: &[u8]) -> [u8; TAG_LEN] {
    let len_be = (ciphertext.len() as u64).to_be_bytes();
    hmac_sha1(mac_key, &[b"v1", nonce, &len_be, ciphertext])
}

/// 常数时间字节比对（异或累计，无短路）。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 初始化进程级随机临时主密钥（供集成测试与沙盒环境调用，绝不触碰真实 `~`）。
pub fn init_ephemeral_master_key() {
    let _ = PROCESS_OVERRIDE_KEY.get_or_init(|| generate_random_key_32().to_vec());
}

static PROCESS_OVERRIDE_KEY: OnceLock<Vec<u8>> = OnceLock::new();
static FILE_MASTER_KEY: OnceLock<Vec<u8>> = OnceLock::new();

/// 安全读取或原子创建主密钥文件（`O_EXCL` 防并发竞态，文件损坏/过短拒绝覆盖）。
pub fn load_or_create_key_file(path: &std::path::Path) -> KejianResult<Vec<u8>> {
    use std::io::{ErrorKind, Write};
    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() < 16 {
            return Err(KejianError::Internal(
                "master key file is corrupted or truncated (<16 bytes); refusing to overwrite"
                    .into(),
            ));
        }
        return Ok(bytes);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| KejianError::Internal(format!("failed to create master key dir: {e}")))?;
    }
    let generated = generate_random_key_32();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(path) {
        Ok(mut f) => {
            f.write_all(&generated)
                .map_err(|e| KejianError::Internal(format!("failed to write master key: {e}")))?;
            f.sync_all()
                .map_err(|e| KejianError::Internal(format!("failed to sync master key: {e}")))?;
            Ok(generated.to_vec())
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let bytes = std::fs::read(path).map_err(|re| {
                KejianError::Internal(format!("failed to re-read master key after race: {re}"))
            })?;
            if bytes.len() < 16 {
                return Err(KejianError::Internal(
                    "master key file is corrupted or truncated (<16 bytes); refusing to overwrite"
                        .into(),
                ));
            }
            Ok(bytes)
        }
        Err(e) => Err(KejianError::Internal(format!(
            "failed to create master key file: {e}"
        ))),
    }
}

/// 解析运行时主密钥（显式返回错误，绝不静默覆盖损坏密钥文件）：
/// 1. 优先 `KEJIAN_MASTER_KEY`（兼容回落 `SJGL_MASTER_KEY`）环境变量（非空）；
/// 2. 已调用 [`init_ephemeral_master_key`] 的进程使用内存随机密钥；
/// 3. `cfg!(test)` 单元测试绝不触碰真实 `~`；
/// 4. 若设置 `KEJIAN_MASTER_KEY_FILE`（兼容回落 `SJGL_MASTER_KEY_FILE`），从该路径安全加载/原子创建（不入默认缓存）；
/// 5. 否则缓存加载 `<data_dir>/master.key`。
pub fn try_resolve_master_key() -> KejianResult<Vec<u8>> {
    if let Ok(key) = std::env::var("KEJIAN_MASTER_KEY").or_else(|_| std::env::var("SJGL_MASTER_KEY"))
        && !key.trim().is_empty()
    {
        return Ok(key.into_bytes());
    }
    if let Some(k) = PROCESS_OVERRIDE_KEY.get() {
        return Ok(k.clone());
    }
    if cfg!(test) {
        return Ok(PROCESS_OVERRIDE_KEY
            .get_or_init(|| generate_random_key_32().to_vec())
            .clone());
    }
    if let Some(path) = std::env::var_os("KEJIAN_MASTER_KEY_FILE")
        .or_else(|| std::env::var_os("SJGL_MASTER_KEY_FILE"))
    {
        return load_or_create_key_file(std::path::Path::new(&path));
    }
    if let Some(cached) = FILE_MASTER_KEY.get() {
        return Ok(cached.clone());
    }
    let key_path = kejian_core::config::data_dir().join("master.key");
    let loaded = load_or_create_key_file(&key_path)?;
    let _ = FILE_MASTER_KEY.set(loaded.clone());
    Ok(loaded)
}

/// 兼容旧签名（建议新代码直接调用 [`try_resolve_master_key`]）。
pub fn resolve_master_key() -> Vec<u8> {
    match try_resolve_master_key() {
        Ok(k) => k,
        Err(err) => {
            WARN_FALLBACK.call_once(|| {
                tracing::error!(error = %err, "master key resolution failed");
            });
            Vec::new()
        }
    }
}

fn generate_random_key_32() -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    out[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    out
}

/// 使用指定主密钥加密 API Key（纯函数，便于确定性测试）。
pub fn seal_api_key_with(master_key: &[u8], plaintext: &str) -> KejianResult<String> {
    if master_key.is_empty() {
        return Err(KejianError::Internal("API key master key must not be empty".into()));
    }
    let pt = plaintext.as_bytes();
    if pt.len() > MAX_KEY_BYTES {
        return Err(KejianError::BadRequest("API key length exceeds 16 KiB limit".into()));
    }
    let (enc_key, mac_key) = derive_subkeys(master_key);
    let nonce = *Uuid::new_v4().as_bytes();
    let ciphertext = xor_keystream(&enc_key, &nonce, pt);
    let tag = compute_tag(&mac_key, &nonce, &ciphertext);

    let mut raw = Vec::with_capacity(NONCE_LEN + ciphertext.len() + TAG_LEN);
    raw.extend_from_slice(&nonce);
    raw.extend_from_slice(&ciphertext);
    raw.extend_from_slice(&tag);
    Ok(format!("{ENVELOPE_PREFIX}{}", BASE64.encode(raw)))
}

/// 使用指定主密钥解密 API Key 并做常数时间 MAC 校验（错误信息绝不回显密文或明文）。
pub fn open_api_key_with(master_key: &[u8], sealed: &str) -> KejianResult<String> {
    if master_key.is_empty() {
        return Err(KejianError::Internal("API key master key must not be empty".into()));
    }
    let body = sealed
        .strip_prefix(ENVELOPE_PREFIX)
        .ok_or_else(|| KejianError::Internal("unsupported encrypted API key format".into()))?;
    let raw = BASE64
        .decode(body)
        .map_err(|_| KejianError::Internal("corrupted encrypted API key encoding".into()))?;
    if raw.len() < NONCE_LEN + TAG_LEN {
        return Err(KejianError::Internal("truncated encrypted API key envelope".into()));
    }
    let ct_end = raw.len() - TAG_LEN;
    let nonce = &raw[..NONCE_LEN];
    let ciphertext = &raw[NONCE_LEN..ct_end];
    let tag = &raw[ct_end..];
    if ciphertext.len() > MAX_KEY_BYTES {
        return Err(KejianError::Internal("encrypted API key payload too large".into()));
    }

    let (enc_key, mac_key) = derive_subkeys(master_key);
    let expected = compute_tag(&mac_key, nonce, ciphertext);
    if !constant_time_eq(tag, &expected) {
        return Err(KejianError::Internal("encrypted API key authentication failed".into()));
    }
    let plaintext = xor_keystream(&enc_key, nonce, ciphertext);
    String::from_utf8(plaintext)
        .map_err(|_| KejianError::Internal("decrypted API key is not valid UTF-8".into()))
}

/// 使用运行时主密钥加密 API Key。
pub fn seal_api_key(plaintext: &str) -> KejianResult<String> {
    let key = try_resolve_master_key()?;
    seal_api_key_with(&key, plaintext)
}

/// 使用运行时主密钥解密 API Key。
pub fn open_api_key(sealed: &str) -> KejianResult<String> {
    let key = try_resolve_master_key()?;
    open_api_key_with(&key, sealed)
}

/// 生成脱敏回显（例如 `"sk-1234567890abcdef"` -> `"sk-…cdef"`）。
/// 永不暴露超过 4 个后缀字符，也绝不返回完整密钥。
pub fn make_hint(api_key: &str) -> String {
    let trimmed = api_key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 4 {
        return "••••".to_string();
    }
    if chars.len() <= 8 {
        let suffix: String = chars[chars.len() - 2..].iter().collect();
        return format!("…{suffix}");
    }
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    if trimmed.starts_with("sk-") {
        format!("sk-…{suffix}")
    } else {
        format!("…{suffix}")
    }
}
