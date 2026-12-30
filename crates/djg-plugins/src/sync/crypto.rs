//! 同步加密与编码：随机字节、PKCE S256、Argon2id 密钥派生与 XChaCha20-Poly1305 信封加密。

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use serde_json::{Value, json};
use zeroize::{Zeroize, Zeroizing};

const VALUE_SCHEME: &str = "xchacha20-v1";
const ARGON_M_COST_KIB: u32 = 65_536;
const ARGON_T_COST: u32 = 3;
const ARGON_P_COST: u32 = 1;

fn dek_wrap_aad(user_id: &str) -> String {
    format!("djg-dek-wrap-v2:{user_id}")
}

/// 用操作系统 CSPRNG（getrandom）填充任意长度数组。
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).expect("OS CSPRNG failed");
    out
}

pub fn b64_encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn b64_decode(text: &str) -> Result<Vec<u8>, String> {
    STANDARD.decode(text.trim()).map_err(|_| ::djg_l10n::t!("加密数据格式不正确").to_string())
}

pub fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn sha256_hex(data: &[u8]) -> String {
    djg_core::sha256_hex(data)
}

pub fn pkce_verifier() -> String {
    b64url_encode(&random_bytes::<32>())
}

pub fn pkce_challenge(verifier: &str) -> String {
    b64url_encode(&djg_core::sha256_digest(verifier.as_bytes()))
}

pub fn generate_salt() -> [u8; 16] {
    random_bytes()
}

pub fn generate_dek() -> [u8; 32] {
    random_bytes()
}

/// Argon2id 是 CPU 密集运算，放到 tokio 阻塞线程池里跑，避免卡住运行时或界面。
pub async fn derive_kek(passphrase: String, salt: [u8; 16]) -> Result<Zeroizing<[u8; 32]>, String> {
    let passphrase = Zeroizing::new(passphrase);
    if passphrase.chars().count() < 8 {
        return Err(::djg_l10n::t!("同步口令至少需要 8 个字符").to_string());
    }
    tokio::task::spawn_blocking(move || derive_kek_sync(&passphrase, &salt))
        .await
        .map_err(|e| format!("key derivation task failed: {e}"))?
}

fn derive_kek_sync(passphrase: &str, salt: &[u8; 16]) -> Result<Zeroizing<[u8; 32]>, String> {
    let params = Params::new(ARGON_M_COST_KIB, ARGON_T_COST, ARGON_P_COST, Some(32))
        .map_err(|e| format!("argon2 params: {e}"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = Zeroizing::new([0u8; 32]);
    argon.hash_password_into(passphrase.as_bytes(), salt, &mut *out).map_err(|e| format!("argon2 failed: {e}"))?;
    Ok(out)
}

/// 返回 base64(nonce || ciphertext)。
fn seal(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> String {
    let cipher = XChaCha20Poly1305::new_from_slice(key).expect("32-byte key is valid");
    let nonce = random_bytes::<24>();
    let ct = cipher
        .encrypt(&XNonce::from(nonce), Payload { msg: plain, aad })
        .expect("encryption of bounded in-memory payload succeeds");
    let mut packed = Vec::with_capacity(24 + ct.len());
    packed.extend_from_slice(&nonce);
    packed.extend_from_slice(&ct);
    b64_encode(&packed)
}

fn open(key: &[u8; 32], aad: &[u8], packed_b64: &str) -> Option<Vec<u8>> {
    let packed = STANDARD.decode(packed_b64.trim()).ok()?;
    if packed.len() < 24 + 16 {
        return None;
    }
    let (nonce, ct) = packed.split_at(24);
    let nonce: [u8; 24] = nonce.try_into().ok()?;
    let cipher = XChaCha20Poly1305::new_from_slice(key).ok()?;
    cipher.decrypt(&XNonce::from(nonce), Payload { msg: ct, aad }).ok()
}

pub fn wrap_dek(kek: &[u8; 32], dek: &[u8; 32], user_id: &str) -> String {
    seal(kek, dek_wrap_aad(user_id).as_bytes(), dek)
}

pub fn unwrap_dek(kek: &[u8; 32], wrapped_b64: &str, user_id: &str) -> Result<Zeroizing<[u8; 32]>, String> {
    let mut plain = open(kek, dek_wrap_aad(user_id).as_bytes(), wrapped_b64)
        .ok_or_else(|| ::djg_l10n::t!("同步口令不正确，或云端密钥包已损坏").to_string())?;
    let arr: [u8; 32] = match plain.as_slice().try_into() {
        Ok(a) => a,
        Err(_) => {
            plain.zeroize();
            return Err(::djg_l10n::t!("云端密钥包长度不正确").to_string());
        }
    };
    plain.zeroize();
    Ok(Zeroizing::new(arr))
}

/// 加密单条凭据值；AAD 绑定用户与条目 key，防止把密文挪到别的条目或账号下解密。
pub fn encrypt_secret_value(dek: &[u8; 32], aad: &str, plaintext: &str) -> Value {
    json!({ "enc": VALUE_SCHEME, "data": seal(dek, aad.as_bytes(), plaintext.as_bytes()) })
}

pub fn decrypt_secret_value(dek: &[u8; 32], aad: &str, value: &Value) -> Result<String, String> {
    if value.get("enc").and_then(|v| v.as_str()) != Some(VALUE_SCHEME) {
        return Err(::djg_l10n::t!("不认识的密钥加密格式").to_string());
    }
    let data =
        value.get("data").and_then(|v| v.as_str()).ok_or_else(|| ::djg_l10n::t!("密钥密文缺少内容").to_string())?;
    let bytes = open(dek, aad.as_bytes(), data)
        .ok_or_else(|| ::djg_l10n::t!("密钥解密失败（密钥包不匹配或密文损坏）").to_string())?;
    String::from_utf8(bytes).map_err(|_| ::djg_l10n::t!("密钥内容编码无效").to_string())
}

pub fn dek_to_stored(dek: &[u8; 32]) -> String {
    b64_encode(dek)
}

pub fn dek_from_stored(text: &str) -> Option<[u8; 32]> {
    STANDARD.decode(text.trim()).ok()?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn 口令包裹解包与密文_aad_绑定() {
        let salt = generate_salt();
        let kek = derive_kek("correct horse battery".into(), salt).await.unwrap();
        let kek2 = derive_kek("wrong horse battery!!".into(), salt).await.unwrap();
        let dek = generate_dek();
        let wrapped = wrap_dek(&kek, &dek, "user1");
        assert_eq!(*unwrap_dek(&kek, &wrapped, "user1").unwrap(), dek);
        assert!(unwrap_dek(&kek2, &wrapped, "user1").is_err());
        assert!(unwrap_dek(&kek, &wrapped, "user2").is_err(), "换账号 AAD 不能解开密钥包");

        let v = encrypt_secret_value(&dek, "user1:secret:cred:deepseek", "sk-secret-123");
        assert!(!v.to_string().contains("sk-secret-123"), "密文里不能出现明文密钥");
        assert_eq!(decrypt_secret_value(&dek, "user1:secret:cred:deepseek", &v).unwrap(), "sk-secret-123");
        assert!(decrypt_secret_value(&dek, "user2:secret:cred:deepseek", &v).is_err(), "换用户 AAD 不能解");
        assert!(decrypt_secret_value(&dek, "user1:secret:cred:other", &v).is_err(), "换条目 AAD 不能解");

        assert_eq!(dek_from_stored(&dek_to_stored(&dek)).unwrap(), dek);
        let chal = pkce_challenge(&pkce_verifier());
        assert!(URL_SAFE_NO_PAD.decode(chal).is_ok());
    }
}
