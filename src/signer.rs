//! 请求签名：复刻协议的 mcloud-sign 算法。

use md5::{Digest, Md5};

/// 复刻 JS encodeURIComponent：保留 A-Za-z0-9-_.~ 与 !'()*，其余字节转 %XX。
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || "-_.~!'()*".contains(ch) {
            out.push(ch);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

/// 生成 16 位随机字母数字串（用系统时间 + 计数器做种子，无需额外依赖）。
pub fn generate_nonce(len: usize) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let seed = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64
        ^ (std::process::id() as u64)
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E3779B97F4A7C15);
    let mut state = seed;
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ALPHABET[((state >> 33) as usize) % ALPHABET.len()] as char
        })
        .collect()
}

/// 本地时间 YYYY-MM-DD HH:mm:ss。
pub fn local_timestamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn md5_hex(value: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(value.as_bytes());
    hex::encode(hasher.finalize())
}

/// 计算签名：MD5(MD5(base64(sort(encode(body)))) + MD5(ts:nonce))，大写 hex。
pub fn calculate_sign(body: &str, timestamp: &str, nonce: &str) -> String {
    let encoded = encode_uri_component(body);
    let mut chars: Vec<char> = encoded.chars().collect();
    chars.sort_unstable();
    let sorted: String = chars.into_iter().collect();
    let body_base64 = BASE64.encode(sorted.as_bytes());
    let hash1 = md5_hex(&body_base64);
    let hash2 = md5_hex(&format!("{timestamp}:{nonce}"));
    md5_hex(&format!("{hash1}{hash2}")).to_uppercase()
}

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

/// 生成 mcloud-sign 头值。
pub fn build_sign_header(body: &str) -> String {
    let timestamp = local_timestamp();
    let nonce = generate_nonce(16);
    let sign = calculate_sign(body, &timestamp, &nonce);
    format!("{timestamp},{nonce},{sign}")
}
