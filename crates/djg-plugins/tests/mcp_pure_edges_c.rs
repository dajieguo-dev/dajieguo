use djg_plugins::mcp::oauth::{PkceChallenge, build_authorize_url, parse_www_authenticate_metadata};
use djg_plugins::mcp::settings::{
    DEFAULT_CALL_BUDGET, DEFAULT_TIMEOUT_SECS, RULE_ALLOW, RULE_DENY, TRANSPORT_HTTP, TRANSPORT_STDIO, env_key,
    token_key,
};
use djg_plugins::mcp::wire::{
    ERR_HEADER_MISMATCH, ERR_METHOD_NOT_FOUND, ERR_MISSING_CAPABILITY, ERR_UNSUPPORTED_VERSION, HeaderParam, Incoming,
    LEGACY, MODERN, McpError, RpcError, canonical, digest_of, encode_header_value, ensure_complete, error_response,
    header_params, id_number, mirrored_headers, modern_meta, notification, parse_call_result, parse_incoming,
    parse_tool_page, request, result_type, short_digest, supported_versions, valid_tool_name, with_modern_meta,
};
use djg_plugins::mcp::{
    MCP_CALL_NAME, MCP_TOOL_SEARCH_NAME, McpServer, McpSettings, parse_session_rule, resolve_mcp_call_alias,
    session_rule,
};
use serde_json::{Value, json};

#[test]
fn jsonrpc构造解析往返与id和异常字段边界() {
    let req = request(42, "tools/list", json!({"cursor": "x"}));
    match parse_incoming(&req.to_string()).unwrap() {
        Incoming::Request { id, method } => {
            assert_eq!(id_number(&id), Some(42));
            assert_eq!(method, "tools/list");
        }
        other => panic!("expected request, got {other:?}"),
    }

    let note = notification("notifications/tools/list_changed", json!({"a": 1}));
    assert!(note.get("id").is_none());
    match parse_incoming(&note.to_string()).unwrap() {
        Incoming::Notification { method, params } => {
            assert_eq!(method, "notifications/tools/list_changed");
            assert_eq!(params, json!({"a": 1}));
        }
        other => panic!("expected notification, got {other:?}"),
    }
    match parse_incoming(r#"{"jsonrpc":"2.0","method":"m"}"#).unwrap() {
        Incoming::Notification { params, .. } => assert_eq!(params, Value::Null),
        other => panic!("expected notification, got {other:?}"),
    }

    let err_msg = error_response(&json!("str-id"), -32001, "denied");
    match parse_incoming(&err_msg.to_string()).unwrap() {
        Incoming::Response { id, outcome: Err(e) } => {
            assert_eq!(id, json!("str-id"));
            assert_eq!((e.code, e.message.as_str(), e.data.is_none()), (-32001, "denied", true));
            assert_eq!(id_number(&id), None);
        }
        other => panic!("expected error response, got {other:?}"),
    }

    assert_eq!(id_number(&json!(0)), Some(0));
    assert_eq!(id_number(&json!(u64::MAX)), Some(u64::MAX));
    assert_eq!(id_number(&json!(-5)), None);
    assert_eq!(id_number(&json!(" 12")), None);
    assert_eq!(id_number(&json!(true)), None);
    assert_eq!(id_number(&Value::Null), None);

    match parse_incoming(r#"{"jsonrpc":"2.0","id":null,"result":{}}"#) {
        Err(_) => {}
        Ok(other) => panic!("null id response should be rejected: {other:?}"),
    }
    let with_both =
        parse_incoming(r#"{"jsonrpc":"2.0","id":1,"error":{"message":"only msg"},"result":{"ok":true}}"#).unwrap();
    match with_both {
        Incoming::Response { outcome: Err(e), .. } => assert_eq!((e.code, e.message.as_str()), (-32603, "only msg")),
        other => panic!("error takes precedence: {other:?}"),
    }
    assert!(parse_incoming(r#"{"jsonrpc":"1.0","id":1,"result":{}}"#).is_err());
    assert!(parse_incoming(r#"{"jsonrpc":"2.0","id":"x","method":5}"#).is_err());
}

#[test]
fn 新版元数据结果类型与版本兼容常量() {
    assert_eq!(MODERN, "2026-07-28");
    assert_eq!(LEGACY.len(), 4);
    assert_eq!(with_modern_meta(json!([1, 2]))["_meta"], modern_meta());
    assert_eq!(with_modern_meta(json!("s"))["_meta"], modern_meta());
    let replaced = with_modern_meta(json!({"_meta": {"custom": 1}, "keep": true}));
    assert_eq!(replaced["keep"], true);
    assert!(replaced["_meta"].get("custom").is_none());

    assert_eq!(result_type(&json!({})), "complete");
    assert_eq!(result_type(&json!({"resultType": 7})), "complete");
    assert_eq!(result_type(&json!({"resultType": "task"})), "task");

    let dup_methods = json!({
        "resultType": "input_required",
        "inputRequests": {"b": {"method": "z/m"}, "a": {"method": "a/m"}, "c": {"method": "z/m"}}
    });
    let err = ensure_complete(&dup_methods).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("a/m") && text.contains("z/m"));
    assert_eq!(text.matches("z/m").count(), 1, "方法列表去重");

    let empty_req = ensure_complete(&json!({"resultType": "input_required"})).unwrap_err().to_string();
    assert!(empty_req.contains('?'));

    let rpc_err =
        RpcError { code: ERR_UNSUPPORTED_VERSION, message: "v".into(), data: Some(json!({"supported": "bad"})) };
    assert!(supported_versions(&rpc_err).is_empty());
    assert_eq!(ERR_HEADER_MISMATCH, -32020);
    assert_eq!(ERR_MISSING_CAPABILITY, -32021);
    assert_ne!(ERR_METHOD_NOT_FOUND, ERR_HEADER_MISMATCH);
}

#[test]
fn canonical与摘要数组顺序敏感键序无关及工具名边界() {
    let a = json!({"z": [{"b": 2, "a": 1}, 3], "y": "s"});
    let b = json!({"y": "s", "z": [{"a": 1, "b": 2}, 3]});
    assert_eq!(canonical(&a), canonical(&b));
    assert_eq!(digest_of(&a), digest_of(&b));
    assert_ne!(digest_of(&json!([1, 2])), digest_of(&json!([2, 1])));
    assert_eq!(canonical(&Value::Null), Value::Null);
    assert_eq!(short_digest("abc"), "abc");
    assert_eq!(short_digest("1234567890"), "12345678");

    assert!(valid_tool_name("a.b-c_d"));
    assert!(valid_tool_name("."));
    assert!(valid_tool_name(&"x".repeat(128)));
    assert!(!valid_tool_name(&"x".repeat(129)));
    assert!(!valid_tool_name("含中文"));
    assert!(!valid_tool_name(""));
}

#[test]
fn 工具页ttl空游标非对象项与宽松头剥离及摘要保持原样() {
    let zero_ttl = parse_tool_page(&json!({"tools": [null, 5], "ttlMs": 0, "nextCursor": 123}), false).unwrap();
    assert_eq!(zero_ttl.ttl, Some(std::time::Duration::ZERO));
    assert_eq!(zero_ttl.next_cursor, None);
    assert_eq!(zero_ttl.skipped.len(), 2);
    assert!(zero_ttl.skipped.iter().all(|s| s.starts_with("?:")), "{:?}", zero_ttl.skipped);
    let neg_ttl = parse_tool_page(&json!({"tools": [], "ttlMs": -1}), false).unwrap();
    assert_eq!(neg_ttl.ttl, None);

    let schema_with_bad_header = json!({
        "type": "object",
        "properties": {"q": {"type": "string", "x-mcp-header": 99}}
    });
    let raw_tool = json!({
        "name": "t",
        "description": "desc",
        "inputSchema": schema_with_bad_header
    });
    let page = parse_tool_page(&json!({"tools": [raw_tool]}), false).unwrap();
    assert_eq!(page.tools.len(), 1, "非新版 HTTP 忽略不合规 x-mcp-header 保留工具");
    assert!(page.skipped.is_empty());
    let t = &page.tools[0];
    assert!(t.header_params.is_empty());
    assert!(t.input_schema.to_string().find("x-mcp-header").is_none(), "发给模型的 schema 已剥掉注解");
    let expected_digest = digest_of(&json!({
        "name": "t", "description": "desc", "inputSchema": schema_with_bad_header,
        "outputSchema": null, "annotations": null
    }));
    assert_eq!(t.digest, expected_digest, "摘要仍按服务原始定义算");

    let strict = parse_tool_page(&json!({"tools": [raw_tool]}), true).unwrap();
    assert!(strict.tools.is_empty() && strict.skipped.len() == 1);
}

#[test]
fn x_mcp_header隐蔽位置逃逸与tchar字符集边界() {
    assert!(
        header_params(&json!({
            "type": "object",
            "additionalProperties": {"type": "string", "x-mcp-header": "Hidden"}
        }))
        .is_err()
    );

    for bad_name in [" ", "X-Has Space", "X-Colon:a", "X-中文"] {
        let s = json!({"type": "object", "properties": {"p": {"type": "string", "x-mcp-header": bad_name}}});
        assert!(header_params(&s).is_err(), "非法头名 {bad_name:?}");
    }
    for good_name in ["X-Custom_Header.v1~", "a!#$%&'*+^`|~"] {
        let s = json!({"type": "object", "properties": {"p": {"type": "boolean", "x-mcp-header": good_name}}});
        assert_eq!(header_params(&s).unwrap().len(), 1, "合法 tchar {good_name}");
    }
}

#[test]
fn 头值编码与镜像整数负数与边界空白() {
    assert_eq!(encode_header_value("a\tb"), "a\tb");
    assert!(encode_header_value("\tlead").starts_with("=?base64?"));
    assert!(encode_header_value("trail\t").starts_with("=?base64?"));
    assert!(encode_header_value("del\x7f").starts_with("=?base64?"));
    assert_eq!(encode_header_value("=?base64?only-prefix"), "=?base64?only-prefix");

    let params = vec![
        HeaderParam { path: vec!["neg".into()], name: "Neg".into() },
        HeaderParam { path: vec!["float".into()], name: "Float".into() },
        HeaderParam { path: vec!["max".into()], name: "Max".into() },
        HeaderParam { path: vec!["str".into(), "sub".into()], name: "Sub".into() },
    ];
    let args = json!({"neg": -3, "float": 2.0, "max": u64::MAX, "str": "not-an-object"});
    let got = mirrored_headers(&params, &args);
    assert_eq!(
        got,
        vec![("Mcp-Param-Neg".to_string(), "-3".to_string()), ("Mcp-Param-Max".to_string(), u64::MAX.to_string()),]
    );
}

#[test]
fn 调用结果空结构与非布尔出错标记及错误显示() {
    let r = parse_call_result(&json!({"content": null, "structuredContent": null, "isError": "yes"})).unwrap();
    assert!(r.content.is_empty() && r.structured.is_none() && !r.is_error);

    for e in [
        McpError::Rpc(RpcError { code: -32601, message: "no method".into(), data: None }),
        McpError::Transport("io err".into()),
        McpError::Closed("eof".into()),
        McpError::Cancelled,
        McpError::Protocol("bad".into()),
        McpError::TooLarge,
        McpError::Http { status: 404, body: "  \n".into() },
        McpError::Http { status: 503, body: "  service down  ".into() },
    ] {
        let s = e.to_string();
        assert!(!s.is_empty());
    }
    assert!(McpError::TooLarge.to_string().contains("16"));
    assert!(McpError::Http { status: 503, body: "  service down  ".into() }.to_string().contains("service down"));
}

#[test]
fn 服务配置校验超时上下限地址边界与id尾字符与别名映射() {
    let base = McpServer {
        server_id: "a-b_".into(),
        name: "n".into(),
        command: "cmd".into(),
        timeout_secs: DEFAULT_TIMEOUT_SECS,
        ..McpServer::default()
    };
    assert!(base.validate().is_ok(), "结尾 - 或 _ 合法");
    assert_eq!(base.call_budget, DEFAULT_CALL_BUDGET);

    for (secs, ok) in [(4u32, false), (5, true), (3600, true), (3601, false)] {
        let mut s = base.clone();
        s.timeout_secs = secs;
        assert_eq!(s.validate().is_ok(), ok, "timeout {secs}");
    }
    assert!(base.clone().validate().is_ok());
    let mut s21 = base.clone();
    s21.server_id = "a".repeat(20);
    assert!(s21.validate().is_ok());
    s21.server_id = "a".repeat(21);
    assert!(s21.validate().is_err());

    let http = |url: &str| McpServer {
        server_id: "h".into(),
        name: "h".into(),
        transport: TRANSPORT_HTTP.into(),
        url: url.into(),
        ..McpServer::default()
    };
    assert!(http("http://[::1]:8080/mcp").validate().is_ok());
    assert!(http("http://localhost").validate().is_ok());
    assert!(http("http://127.0.0.2/mcp").validate().is_err());
    assert!(http("http://localhost.evil.com/mcp").validate().is_err());
    assert!(http("https://user@example.com/mcp").validate().is_err());
    assert!(http("ws://localhost:8080/mcp").validate().is_err());

    let mut settings = McpSettings { enabled: false, defer_threshold: Some(0), servers: vec![base.clone()] };
    assert_eq!(settings.fresh_id("!!!"), "server");
    settings.servers.push(McpServer { server_id: "server".into(), ..base });
    assert_eq!(settings.fresh_id("???"), "server-2");
    assert_ne!(token_key("a"), env_key("a", "TOKEN"));
    assert_eq!(TRANSPORT_STDIO, "stdio");
    assert_eq!(RULE_ALLOW, "allow");
    assert_eq!(RULE_DENY, "deny");
}

#[test]
fn mcp会话规则与延迟调用别名解析边界() {
    for (s, t, d) in [("srv_1", "read.file", "abc123"), ("s", "ns/tool@ver", "d-e-f")] {
        let rule = session_rule(s, t, d);
        assert_eq!(parse_session_rule(&rule), Some((s, t, d)));
    }
    assert_eq!(parse_session_rule("mcp:s/t@d1@d2"), Some(("s", "t@d1", "d2")));
    for bad in ["mcp:s/t", "mcp:/t@d", "mcp:s/@d", "mcp:s/t@", "http:s/t@d", "s/t@d", "mcp:s"] {
        assert!(parse_session_rule(bad).is_none(), "{bad}");
    }

    assert_eq!(MCP_CALL_NAME, "mcp_call");
    assert_eq!(MCP_TOOL_SEARCH_NAME, "mcp_tool_search");
    assert_eq!(resolve_mcp_call_alias(&json!({"tool": "  mcp__s__t  "})), Some("mcp__s__t".to_string()));
    assert_eq!(
        resolve_mcp_call_alias(&json!({"tool": "mcp__direct", "server_id": "s", "tool_name": "other"})),
        Some("mcp__direct".to_string())
    );
    assert_eq!(
        resolve_mcp_call_alias(&json!({"tool": "short", "server_id": " s "})),
        Some("mcp__s__short".to_string())
    );
    assert_eq!(
        resolve_mcp_call_alias(&json!({"tool": "ignored", "tool_name": "chosen", "server_id": "s"})),
        Some("mcp__s__chosen".to_string())
    );
    let dotted_expected = format!("mcp__s__a_b-{}", &djg_core::sha256_hex(b"a.b")[..8]);
    assert_eq!(resolve_mcp_call_alias(&json!({"server_id": "s", "tool_name": "a.b"})), Some(dotted_expected));
    for none_args in [
        json!({"tool": "short"}),
        json!({"server_id": "s"}),
        json!({"tool": "  ", "server_id": "s"}),
        json!({"tool": 123, "server_id": "s"}),
        json!({}),
    ] {
        assert_eq!(resolve_mcp_call_alias(&none_args), None, "{none_args}");
    }
}

#[test]
fn oauth元数据参数边界非引号值与pkce授权地址参数保留() {
    assert_eq!(
        parse_www_authenticate_metadata("Bearer REALM=\"x\",RESOURCE_METADATA=https://m.example.com/rm, foo=bar")
            .as_deref(),
        Some("https://m.example.com/rm")
    );
    assert!(parse_www_authenticate_metadata("Bearer xresource_metadata=\"https://evil\"").is_none());
    assert!(parse_www_authenticate_metadata("Bearer resource_metadata=\"unclosed").is_none());
    assert!(parse_www_authenticate_metadata("Bearer resource_metadata=").is_none());
    assert_eq!(
        parse_www_authenticate_metadata(
            "Bearer\txresource_metadata=\"https://bad\"\tresource_metadata=\" https://ok/rm \""
        )
        .as_deref(),
        Some("https://ok/rm")
    );

    let p1 = PkceChallenge::generate();
    let p2 = PkceChallenge::generate();
    assert_ne!(p1.verifier, p2.verifier);

    let url = build_authorize_url(
        "https://auth.example.com/authorize?tenant=t1",
        "cli id&=1",
        "http://127.0.0.1:4321/cb?x=1",
        Some("  a b:c  "),
        "st+ate",
        &p1,
    )
    .unwrap();
    let pairs: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    assert!(pairs.contains(&("tenant".to_string(), "t1".to_string())));
    assert!(pairs.contains(&("client_id".to_string(), "cli id&=1".to_string())));
    assert!(pairs.contains(&("redirect_uri".to_string(), "http://127.0.0.1:4321/cb?x=1".to_string())));
    assert!(pairs.contains(&("scope".to_string(), "a b:c".to_string())));
    assert!(pairs.contains(&("state".to_string(), "st+ate".to_string())));
    assert!(pairs.contains(&("code_challenge".to_string(), p1.challenge.clone())));

    let no_scope =
        build_authorize_url("https://auth.example.com/authorize", "c", "https://cb", Some("   "), "s", &p1).unwrap();
    assert!(no_scope.query_pairs().all(|(k, _)| k != "scope"));
    assert!(build_authorize_url("not a url", "c", "r", None, "s", &p1).is_err());
}

#[test]
fn pkce_challenge应符合rfc7636原始摘要编码() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let p = PkceChallenge::generate();
    assert_eq!(p.challenge.len(), 43, "S256 challenge 应为 32 字节摘要的无填充 base64url");
    assert_eq!(URL_SAFE_NO_PAD.encode(djg_core::sha256_digest(p.verifier.as_bytes())), p.challenge);
}

#[test]
fn short_digest_utf8输入不应panic() {
    let s = short_digest("abcdef中x");
    assert!(s.len() <= 8 && s.chars().count() >= 6);
}

#[test]
fn mcp_server_fingerprint不受env插入顺序影响() {
    let mut a = McpServer::default();
    a.env.insert("B_VAR".into(), "2".into());
    a.env.insert("A_VAR".into(), "1".into());
    let mut b = McpServer::default();
    b.env.insert("A_VAR".into(), "1".into());
    b.env.insert("B_VAR".into(), "2".into());
    assert_eq!(a, b);
    assert_eq!(a.fingerprint(), b.fingerprint(), "相同 env 键值集合应有相同确认指纹");
    assert!(a.same_identity(&b));
}
