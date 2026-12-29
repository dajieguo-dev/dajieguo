//! MCP OAuth 2.1 发现与 PKCE 基础支持（RFC 9728 / OAuth 2.1 S256）。

use base64::Engine as _;

/// 从 `WWW-Authenticate` 响应头中解析 `resource_metadata="..."`（RFC 9728 受保护资源元数据地址）。
pub fn parse_www_authenticate_metadata(header: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let key = "resource_metadata=";
    // 必须落在参数边界上（开头、空白或逗号之后），避免匹配到 `xresource_metadata=` 这类别的参数名
    let pos = lower
        .match_indices(key)
        .map(|(i, _)| i)
        .find(|&i| i == 0 || lower.as_bytes()[i - 1].is_ascii_whitespace() || lower.as_bytes()[i - 1] == b',')?;
    let rest = header[pos + key.len()..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        let url = quoted[..end].trim();
        return (!url.is_empty()).then(|| url.to_string());
    }
    let end = rest.find([',', ' ', ';']).unwrap_or(rest.len());
    let url = rest[..end].trim();
    (!url.is_empty()).then(|| url.to_string())
}

/// OAuth 2.1 PKCE（S256）校验对。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkceChallenge {
    pub verifier: String,
    pub challenge: String,
}

impl PkceChallenge {
    pub fn generate() -> Self {
        let verifier = format!("{}{}", djg_core::new_id(), djg_core::new_id());
        let digest = djg_core::tool::content_digest(verifier.as_bytes());
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        Self { verifier, challenge }
    }
}

/// 构造带 PKCE 参数的 OAuth 2.1 授权地址。
pub fn build_authorize_url(
    auth_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: Option<&str>,
    state: &str,
    pkce: &PkceChallenge,
) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(auth_endpoint).map_err(|e| e.to_string())?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("response_type", "code");
        q.append_pair("client_id", client_id);
        q.append_pair("redirect_uri", redirect_uri);
        q.append_pair("state", state);
        q.append_pair("code_challenge", &pkce.challenge);
        q.append_pair("code_challenge_method", "S256");
        if let Some(scope) = scope.filter(|s| !s.trim().is_empty()) {
            q.append_pair("scope", scope.trim());
        }
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 解析_www_authenticate_里的受保护资源元数据地址() {
        let h =
            r#"Bearer realm="mcp", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#;
        assert_eq!(
            parse_www_authenticate_metadata(h).as_deref(),
            Some("https://mcp.example.com/.well-known/oauth-protected-resource")
        );
        assert_eq!(parse_www_authenticate_metadata("Bearer realm=\"x\""), None);
    }

    #[test]
    fn 生成_pkce_并拼接授权地址() {
        let pkce = PkceChallenge::generate();
        assert!(!pkce.verifier.is_empty());
        assert!(!pkce.challenge.is_empty());
        let url = build_authorize_url(
            "https://auth.example.com/authorize",
            "dajieguo-cli",
            "http://127.0.0.1:43210/callback",
            Some("mcp:tools"),
            "st-1",
            &pkce,
        )
        .unwrap();
        let s = url.as_str();
        assert!(s.contains("code_challenge_method=S256"));
        assert!(s.contains("response_type=code"));
        assert!(s.contains("scope=mcp%3Atools"));
    }
}
