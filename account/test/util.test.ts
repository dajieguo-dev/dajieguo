import { test } from "node:test";
import assert from "node:assert/strict";
import {
  b64UrlToBytes,
  bytesToB64Url,
  decryptSecretText,
  encryptSecretText,
  escapeHtml,
  htmlResponse,
  jsonResponse,
  pkceChallengeS256,
  randomBytes,
  randomToken,
  safeEqual,
  sha256Hex,
  signJwt,
  verifyJwt,
} from "../src/util.ts";

test("base64url 编解码：RFC 向量、无填充 URL 安全字符、二进制与多字节文本往返", () => {
  assert.equal(bytesToB64Url(new TextEncoder().encode("")), "");
  assert.equal(bytesToB64Url(new TextEncoder().encode("f")), "Zg");
  assert.equal(bytesToB64Url(new TextEncoder().encode("fo")), "Zm8");
  assert.equal(bytesToB64Url(new TextEncoder().encode("foo")), "Zm9v");
  assert.equal(b64UrlToBytes("Zg").length, 1);
  assert.equal(new TextDecoder().decode(b64UrlToBytes("Zm9v")), "foo");

  const allBytes = Uint8Array.from({ length: 256 }, (_, i) => i);
  const encoded = bytesToB64Url(allBytes);
  assert.match(encoded, /^[A-Za-z0-9_-]+$/);
  assert.ok(!encoded.includes("=") && !encoded.includes("+") && !encoded.includes("/"));
  assert.deepEqual(b64UrlToBytes(encoded), allBytes);

  for (const text of ["", "a", "ab", "abc", "大结果 🔐 登录", "\u0000\u0001\u0002", "x".repeat(10000)]) {
    assert.equal(new TextDecoder().decode(b64UrlToBytes(bytesToB64Url(new TextEncoder().encode(text)))), text);
  }
});

test("randomBytes / randomToken：长度、字符集与不重复", () => {
  assert.equal(randomBytes(0).length, 0);
  assert.equal(randomBytes(17).length, 17);
  const a = randomToken(32);
  const b = randomToken(32);
  assert.match(a, /^[A-Za-z0-9_-]{43}$/);
  assert.notEqual(a, b);
  assert.equal(randomToken(18).length, 24);
});

test("sha256Hex 与 PKCE S256：已知 RFC 向量与 UTF-8 输入", async () => {
  assert.equal(await sha256Hex(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
  assert.equal(await sha256Hex("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
  assert.match(await sha256Hex("密码"), /^[0-9a-f]{64}$/);
  assert.equal(await pkceChallengeS256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
});

test("safeEqual：相等、内容不同、长度不同与 Unicode 字符串", () => {
  assert.equal(safeEqual("", ""), true);
  assert.equal(safeEqual("abc", "abc"), true);
  assert.equal(safeEqual("abc", "abd"), false);
  assert.equal(safeEqual("abc", "abcd"), false);
  assert.equal(safeEqual("abc", "ab"), false);
  assert.equal(safeEqual("大结果", "大结果"), true);
  assert.equal(safeEqual("大结果", "大结杲"), false);
});

test("JWT HS256：签发与校验往返、密钥/载荷篡改、段数与过期校验", async () => {
  const secret = "s".repeat(32);
  const future = Math.floor(Date.now() / 1000) + 600;
  const token = await signJwt({ sub: "u1", sid: "s1", exp: future }, secret);
  assert.equal(token.split(".").length, 3);
  const header = JSON.parse(new TextDecoder().decode(b64UrlToBytes(token.split(".")[0])));
  assert.deepEqual(header, { alg: "HS256", typ: "JWT" });
  const payload = await verifyJwt(token, secret);
  assert.equal(payload?.sub, "u1");
  assert.equal(payload?.sid, "s1");

  assert.equal(await verifyJwt(token, "x".repeat(32)), null, "错误密钥必须拒绝");
  const [h, p, s] = token.split(".");
  const forgedPayload = bytesToB64Url(new TextEncoder().encode(JSON.stringify({ sub: "admin", sid: "s1", exp: future })));
  assert.equal(await verifyJwt(`${h}.${forgedPayload}.${s}`, secret), null, "载荷篡改必须拒绝");
  const tamperedSig = `${s.startsWith("A") ? "B" : "A"}${s.slice(1)}`;
  assert.equal(await verifyJwt(`${h}.${p}.${tamperedSig}`, secret), null, "签名篡改必须拒绝");
  assert.equal(await verifyJwt(`${h}.${p}`, secret), null);
  assert.equal(await verifyJwt(`${h}.${p}.${s}.extra`, secret), null);
  assert.equal(await verifyJwt("", secret), null);
  assert.equal(await verifyJwt("..", secret), null);
  assert.equal(await verifyJwt(`${h}.${p}.%%%invalid`, secret), null);

  const nowSec = Math.floor(Date.now() / 1000);
  assert.equal(await verifyJwt(await signJwt({ sub: "u", exp: nowSec - 1 }, secret), secret), null, "已过期 exp 必须拒绝");
  assert.equal(await verifyJwt(await signJwt({ sub: "u", exp: nowSec }, secret), secret), null, "exp 等于当前秒也必须拒绝");
  assert.ok(await verifyJwt(await signJwt({ sub: "u", exp: nowSec + 60 }, secret), secret));
  assert.equal(await verifyJwt(await signJwt({ sub: "u" }, secret), secret), null, "缺少 exp 视为 0 必须拒绝");
  assert.equal(await verifyJwt(await signJwt({ sub: "u", exp: "9999999999" as unknown as number }, secret), secret), null, "非数字 exp 必须拒绝");
});

test("verifyJwt：对签名有效但 JSON 非对象或非法的载荷安全返回 null", async () => {
  const secret = "k".repeat(32);
  const head = bytesToB64Url(new TextEncoder().encode(JSON.stringify({ alg: "HS256", typ: "JWT" })));
  const makeSigned = async (rawJson: string) => {
    const body = bytesToB64Url(new TextEncoder().encode(rawJson));
    const { createHmac } = await import("node:crypto");
    const sig = createHmac("sha256", secret).update(`${head}.${body}`).digest();
    return `${head}.${body}.${bytesToB64Url(new Uint8Array(sig))}`;
  };
  assert.equal(await verifyJwt(await makeSigned("null"), secret), null);
  assert.equal(await verifyJwt(await makeSigned("123"), secret), null);
  assert.equal(await verifyJwt(await makeSigned('"str"'), secret), null);
  assert.equal(await verifyJwt(await makeSigned("{bad json"), secret), null);
  assert.ok(await verifyJwt(await makeSigned(`{"exp":${Math.floor(Date.now() / 1000) + 60}}`), secret));
});

test("AES-GCM 密文：往返、随机 IV、错误密钥/篡改/过短输入均返回 null", async () => {
  const secret = "refresh-secret-key-material";
  const plain = "刷新令牌-🔑-" + "x".repeat(500);
  const c1 = await encryptSecretText(plain, secret);
  const c2 = await encryptSecretText(plain, secret);
  assert.notEqual(c1, c2, "随机 IV 使相同明文密文不同");
  assert.match(c1, /^[A-Za-z0-9_-]+$/);
  assert.equal(await decryptSecretText(c1, secret), plain);
  assert.equal(await decryptSecretText(await encryptSecretText("", secret), secret), "");

  assert.equal(await decryptSecretText(c1, "wrong-secret"), null);
  assert.equal(await decryptSecretText("abc", secret), null, "少于 13 字节（IV 12 + 至少 1 字节）必须拒绝");
  assert.equal(await decryptSecretText("!!!!not-base64!!!!", secret), null);

  const raw = b64UrlToBytes(c1);
  raw[raw.length - 1] ^= 0xff;
  assert.equal(await decryptSecretText(bytesToB64Url(raw), secret), null, "密文末尾篡改必须触发 GCM 认证失败");
});

test("jsonResponse / htmlResponse：默认安全头、状态码与自定义响应头", async () => {
  const jr = jsonResponse({ ok: true, n: 1 }, 201, { "x-extra": "yes" });
  assert.equal(jr.status, 201);
  assert.equal(jr.headers.get("content-type"), "application/json; charset=utf-8");
  assert.equal(jr.headers.get("cache-control"), "no-store");
  assert.equal(jr.headers.get("x-content-type-options"), "nosniff");
  assert.equal(jr.headers.get("x-extra"), "yes");
  assert.deepEqual(await jr.json(), { ok: true, n: 1 });

  const hr = htmlResponse("<p>hi</p>", 400);
  assert.equal(hr.status, 400);
  assert.equal(hr.headers.get("content-type"), "text/html; charset=utf-8");
  assert.equal(hr.headers.get("x-frame-options"), "DENY");
  assert.match(hr.headers.get("content-security-policy") || "", /default-src 'none'/);
  assert.match(hr.headers.get("content-security-policy") || "", /frame-ancestors 'none'/);
  assert.equal(hr.headers.get("referrer-policy"), "no-referrer");
  assert.equal(await hr.text(), "<p>hi</p>");
});

test("escapeHtml：转义全部五种危险字符并保留普通文本", () => {
  assert.equal(escapeHtml(`<script>alert("x")</script>&'`), "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;&amp;&#39;");
  assert.equal(escapeHtml("普通文字 123"), "普通文字 123");
});
