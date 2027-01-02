import assert from "node:assert/strict";
import test from "node:test";
import { handleRequest } from "../src/index.ts";
import type { Env } from "../src/index.ts";

function makeSite(handler: (req: Request) => Response): NonNullable<Env["SITE"]> {
  return {
    async fetch(input) {
      const req = typeof input === "string" ? new Request(input) : input;
      return handler(req);
    },
  };
}

test("serves /releases/*.json, appcast XML, and SHA256SUMS.txt from GitHub when release exists", async () => {
  const sampleJson = JSON.stringify({
    version: "0.24.0",
    platform: "macos",
    arch: "arm64",
    packages: [{ name: "Dajieguo-0.24.0-macos-arm64.dmg", size: 10 }],
  });
  const sampleXml =
    '<?xml version="1.0"?><rss xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle" version="2.0"><channel><title>Dajieguo</title>' +
    '<item><sparkle:version>0.24.0</sparkle:version><sparkle:shortVersionString>0.24.0</sparkle:shortVersionString>' +
    '<enclosure url="https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-macos-arm64.zip" length="10" sparkle:edSignature="AAAA"/></item>' +
    '</channel></rss>';
  const sampleSums = "abc123  Dajieguo-0.24.0-macos-arm64.dmg\n";

  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url === "https://github.com/dajieguo-dev/dajieguo/releases/latest" && init?.method === "HEAD") {
      return new Response(null, {
        status: 302,
        headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.24.0" },
      });
    }
    if (url === "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/macos-arm64.json") {
      return new Response(sampleJson, { status: 200, headers: { "Content-Type": "application/octet-stream" } });
    }
    if (url === "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/appcast-arm64.xml") {
      return new Response(sampleXml, { status: 200, headers: { "Content-Type": "application/xml" } });
    }
    if (url === "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/SHA256SUMS.txt") {
      return new Response(sampleSums, { status: 200, headers: { "Content-Type": "text/plain" } });
    }
    return new Response("not found", { status: 404 });
  };

  const env: Env = { SITE: makeSite(() => new Response("site fallback", { status: 200 })) };

  const jsonResp = await handleRequest(new Request("https://dajieguo.dev/releases/macos-arm64.json"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(jsonResp.status, 200);
  assert.equal(jsonResp.headers.get("Content-Type"), "application/json; charset=utf-8");
  assert.equal(jsonResp.headers.get("X-Release-Source"), "github");
  assert.equal(jsonResp.headers.get("X-Release-Tag"), "v0.24.0");
  assert.equal(await jsonResp.text(), sampleJson);

  const headResp = await handleRequest(
    new Request("https://dajieguo.dev/releases/macos-arm64.json", { method: "HEAD" }),
    env,
    { fetch: mockFetch, cache: null },
  );
  assert.equal(headResp.status, 200);
  assert.equal(await headResp.text(), "");
  assert.equal(headResp.headers.get("X-Release-Source"), "github");

  const xmlResp = await handleRequest(new Request("https://www.dajieguo.dev/releases/appcast-arm64.xml"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(xmlResp.status, 200);
  assert.equal(xmlResp.headers.get("Content-Type"), "application/xml; charset=utf-8");
  assert.equal(xmlResp.headers.get("X-Release-Source"), "github");
  assert.equal(await xmlResp.text(), sampleXml);

  const sumsResp = await handleRequest(new Request("https://dajieguo.dev/releases/SHA256SUMS.txt"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(sumsResp.status, 200);
  assert.equal(sumsResp.headers.get("Content-Type"), "text/plain; charset=utf-8");
  assert.equal(await sumsResp.text(), sampleSums);
});

test("returns 503 instead of stale SITE payload when latest GitHub feed is missing or invalid", async () => {
  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url.endsWith("/releases/latest") && init?.method === "HEAD") {
      return new Response(null, {
        status: 302,
        headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.24.0" },
      });
    }
    return new Response("<!doctype html><html><body>Oops</body></html>", {
      status: 200,
      headers: { "Content-Type": "text/html" },
    });
  };

  const env: Env = {
    SITE: makeSite(() => new Response('{"version":"0.23.0"}', { status: 200, headers: { "Content-Type": "application/json" } })),
  };

  const jsonResp = await handleRequest(new Request("https://dajieguo.dev/releases/macos-arm64.json"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(jsonResp.status, 503);
  assert.equal(jsonResp.headers.get("X-Release-Source"), "github");
  assert.equal(jsonResp.headers.get("X-Release-Tag"), "v0.24.0");
  assert.ok(!(await jsonResp.text()).includes('"version":"0.23.0"'));

  const xmlResp = await handleRequest(new Request("https://dajieguo.dev/releases/appcast-arm64.xml"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(xmlResp.status, 503);
  assert.equal(xmlResp.headers.get("X-Release-Source"), "github");
});

test("falls back to SITE when no GitHub release exists yet", async () => {
  const mockFetch: typeof fetch = async () =>
    new Response(null, {
      status: 302,
      headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases" },
    });

  const env: Env = {
    SITE: makeSite(() => new Response('{"version":"0.12.0"}', { status: 200, headers: { "Content-Type": "application/json" } })),
  };

  const resp = await handleRequest(new Request("https://dajieguo.dev/releases/windows-x64.json"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(resp.status, 200);
  assert.equal(resp.headers.get("X-Release-Source"), "origin-fallback");
});

test("proxies /download/<target> bytes from GitHub through Cloudflare and falls back otherwise", async () => {
  const existing = new Map([
    ["https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-macos-arm64.dmg", "dmg-bytes"],
    ["https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-windows-x64-setup.exe", "exe-bytes"],
    ["https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-linux-x64.deb", "deb-bytes"],
  ]);
  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url.endsWith("/releases/latest") && init?.method === "HEAD") {
      return new Response(null, {
        status: 302,
        headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.24.0" },
      });
    }
    const signed = url.replace("https://github.com", "https://release-assets.githubusercontent.com");
    if (url.startsWith("https://github.com") && existing.has(url)) {
      if (init?.method === "HEAD") {
        return new Response(null, { status: 302, headers: { Location: signed } });
      }
      return new Response(null, { status: 302, headers: { Location: signed } });
    }
    for (const [ghUrl, body] of existing) {
      if (url === ghUrl.replace("https://github.com", "https://release-assets.githubusercontent.com")) {
        const range = new Headers(init?.headers).get("Range");
        if (range === "bytes=0-0") {
          return new Response(body.slice(0, 1), {
            status: 206,
            headers: { "Content-Type": "application/octet-stream", "Content-Range": `bytes 0-0/${body.length}` },
          });
        }
        return new Response(body, {
          status: 200,
          headers: { "Content-Type": "application/octet-stream", "Content-Length": String(body.length) },
        });
      }
    }
    return new Response(null, { status: 404 });
  };

  const env: Env = {
    SITE: makeSite(() => new Response(null, { status: 302, headers: { Location: "https://download.dajieguo.dev/legacy" } })),
  };

  const mac = await handleRequest(new Request("https://dajieguo.dev/download/macos-arm64"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(mac.status, 200);
  assert.equal(mac.headers.get("Location"), null);
  assert.equal(mac.headers.get("X-Release-Source"), "github");
  assert.equal(mac.headers.get("Content-Disposition"), 'attachment; filename="Dajieguo-0.24.0-macos-arm64.dmg"');
  assert.equal(await mac.text(), "dmg-bytes");

  const win = await handleRequest(new Request("https://dajieguo.dev/download/windows-x64"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(win.status, 200);
  assert.equal(win.headers.get("Location"), null);
  assert.equal(await win.text(), "exe-bytes");

  const ranged = await handleRequest(
    new Request("https://dajieguo.dev/download/windows-x64", { headers: { Range: "bytes=0-0" } }),
    env,
    { fetch: mockFetch, cache: null },
  );
  assert.equal(ranged.status, 206);
  assert.equal(ranged.headers.get("Content-Range"), "bytes 0-0/9");
  assert.equal(await ranged.text(), "e");

  const head = await handleRequest(
    new Request("https://dajieguo.dev/download/linux-x64-deb", { method: "HEAD" }),
    env,
    { fetch: mockFetch, cache: null },
  );
  assert.equal(head.status, 200);
  assert.equal(head.headers.get("Location"), null);
  assert.equal(await head.text(), "");

  const deb = await handleRequest(new Request("https://dajieguo.dev/download/linux-x64-deb"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(deb.status, 200);
  assert.equal(await deb.text(), "deb-bytes");

  const missing = await handleRequest(new Request("https://dajieguo.dev/download/linux-arm64-deb"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(missing.status, 503);
  assert.equal(missing.headers.get("X-Release-Source"), "github");
  assert.equal(missing.headers.get("X-Release-Tag"), "v0.24.0");
});

test("passes through /download/ and unknown /releases/* paths untouched to SITE", async () => {
  const env: Env = {
    SITE: makeSite((req) => new Response(`site:${new URL(req.url).pathname}`, { status: 200 })),
  };
  const mockFetch: typeof fetch = async () => {
    throw new Error("should not call GitHub");
  };

  const dlRoot = await handleRequest(new Request("https://dajieguo.dev/download/"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(dlRoot.status, 200);
  assert.equal(dlRoot.headers.get("X-Release-Source"), null);
  assert.equal(await dlRoot.text(), "site:/download/");

  const other = await handleRequest(new Request("https://dajieguo.dev/releases/unknown.json"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(other.status, 200);
  assert.equal(other.headers.get("X-Release-Source"), null);
  assert.equal(await other.text(), "site:/releases/unknown.json");
});

test("handles download.dajieguo.dev versioned, latest, and R2 fallback paths without GitHub redirects", async () => {
  const ghDmg = "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-macos-arm64.dmg";
  const signedDmg = "https://release-assets.githubusercontent.com/dmg";
  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url.endsWith("/releases/latest") && init?.method === "HEAD") {
      return new Response(null, {
        status: 302,
        headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.24.0" },
      });
    }
    if (url === ghDmg) {
      return new Response(null, { status: 302, headers: { Location: signedDmg } });
    }
    if (url === signedDmg) {
      return new Response("github-dmg-bytes", { status: 200, headers: { "Content-Type": "application/x-apple-diskimage" } });
    }
    if (url === "https://download.dajieguo.dev/dajieguo/0.23.0/Dajieguo-0.23.0-macos-arm64.dmg") {
      return new Response("r2-bytes", { status: 200, headers: { "Content-Type": "application/x-apple-diskimage" } });
    }
    return new Response(null, { status: 404 });
  };

  const v24 = await handleRequest(
    new Request("https://download.dajieguo.dev/dajieguo/0.24.0/Dajieguo-0.24.0-macos-arm64.dmg"),
    {},
    { fetch: mockFetch, cache: null },
  );
  assert.equal(v24.status, 200);
  assert.equal(v24.headers.get("Location"), null);
  assert.equal(v24.headers.get("X-Release-Source"), "github");
  assert.equal(await v24.text(), "github-dmg-bytes");

  const v23 = await handleRequest(
    new Request("https://download.dajieguo.dev/dajieguo/0.23.0/Dajieguo-0.23.0-macos-arm64.dmg"),
    {},
    { fetch: mockFetch, cache: null },
  );
  assert.equal(v23.status, 200);
  assert.equal(v23.headers.get("X-Release-Source"), "r2-fallback");
  assert.equal(await v23.text(), "r2-bytes");

  const latest = await handleRequest(
    new Request("https://download.dajieguo.dev/latest/Dajieguo-0.24.0-macos-arm64.dmg"),
    {},
    { fetch: mockFetch, cache: null },
  );
  assert.equal(latest.status, 200);
  assert.equal(latest.headers.get("Location"), null);
  assert.equal(await latest.text(), "github-dmg-bytes");

  const root = await handleRequest(new Request("https://download.dajieguo.dev/"), {}, { fetch: mockFetch, cache: null });
  assert.equal(root.status, 302);
  assert.equal(root.headers.get("Location"), "https://dajieguo.dev/download");

  const missingLatest = await handleRequest(
    new Request("https://download.dajieguo.dev/latest/Dajieguo-0.24.0-windows-x64.zip"),
    {},
    { fetch: mockFetch, cache: null },
  );
  assert.equal(missingLatest.status, 404);
});

test("rejects POST requests with 405 Method Not Allowed", async () => {
  const resp1 = await handleRequest(new Request("https://dajieguo.dev/releases/macos-arm64.json", { method: "POST" }));
  assert.equal(resp1.status, 405);
  assert.equal(resp1.headers.get("Allow"), "GET, HEAD");

  const resp2 = await handleRequest(new Request("https://download.dajieguo.dev/dajieguo/0.24.0/a.dmg", { method: "POST" }));
  assert.equal(resp2.status, 405);
});

test("all 5 JSON feeds, 2 appcasts and 7 download entries come from one GitHub latest tag", async () => {
  const tag = "v0.25.9";
  const ver = "0.25.9";
  const jsonTargets = ["macos-arm64", "macos-x64", "windows-x64", "linux-x64", "linux-arm64"];
  const downloadFiles: Record<string, string> = {
    "macos-arm64": `Dajieguo-${ver}-macos-arm64.dmg`,
    "macos-x64": `Dajieguo-${ver}-macos-x64.dmg`,
    "windows-x64": `Dajieguo-${ver}-windows-x64-setup.exe`,
    "linux-x64": `Dajieguo-${ver}-linux-x64.tar.gz`,
    "linux-arm64": `Dajieguo-${ver}-linux-arm64.tar.gz`,
    "linux-x64-deb": `Dajieguo-${ver}-linux-x64.deb`,
    "linux-arm64-deb": `Dajieguo-${ver}-linux-arm64.deb`,
  };
  const existingAssets = new Set(Object.values(downloadFiles).map((f) => `https://github.com/dajieguo-dev/dajieguo/releases/download/${tag}/${f}`));

  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url === "https://github.com/dajieguo-dev/dajieguo/releases/latest" && init?.method === "HEAD") {
      return new Response(null, { status: 302, headers: { Location: `https://github.com/dajieguo-dev/dajieguo/releases/tag/${tag}` } });
    }
    if (existingAssets.has(url)) return new Response("package", { status: 200 });
    for (const t of jsonTargets) {
      if (url === `https://github.com/dajieguo-dev/dajieguo/releases/download/${tag}/${t}.json`) {
        return new Response(JSON.stringify({ version: ver, packages: [{ name: downloadFiles[t] }] }), { status: 200 });
      }
    }
    const m = url.match(/\/releases\/download\/v0\.25\.9\/appcast-(arm64|x64)\.xml$/);
    if (m) {
      const xml =
        `<?xml version="1.0"?><rss xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle" version="2.0"><channel><title>Dajieguo</title>` +
        `<item><sparkle:version>${ver}</sparkle:version><sparkle:shortVersionString>${ver}</sparkle:shortVersionString>` +
        `<enclosure url="https://github.com/dajieguo-dev/dajieguo/releases/download/${tag}/Dajieguo-${ver}-macos-${m[1]}.zip" length="123" sparkle:edSignature="SIG"/></item></channel></rss>`;
      return new Response(xml, { status: 200, headers: { "Content-Type": "application/xml" } });
    }
    return new Response("not found", { status: 404 });
  };

  // 故意让 SITE 能返回旧版 0.23.0，用来确认它绝不会被混进来
  const env: Env = { SITE: makeSite(() => new Response('{"version":"0.23.0"}', { status: 200 })) };

  for (const t of jsonTargets) {
    const resp = await handleRequest(new Request(`https://dajieguo.dev/releases/${t}.json`), env, { fetch: mockFetch, cache: null });
    assert.equal(resp.status, 200);
    assert.equal(resp.headers.get("X-Release-Tag"), tag);
    assert.equal(resp.headers.get("X-Release-Source"), "github");
    assert.equal(JSON.parse(await resp.text()).version, ver);
  }
  for (const arch of ["arm64", "x64"]) {
    const resp = await handleRequest(new Request(`https://dajieguo.dev/releases/appcast-${arch}.xml`), env, { fetch: mockFetch, cache: null });
    assert.equal(resp.status, 200);
    assert.equal(resp.headers.get("X-Release-Tag"), tag);
    assert.ok((await resp.text()).includes(`<sparkle:version>${ver}</sparkle:version>`));
  }
  for (const [entry, file] of Object.entries(downloadFiles)) {
    const resp = await handleRequest(new Request(`https://dajieguo.dev/download/${entry}`), env, { fetch: mockFetch, cache: null });
    assert.equal(resp.status, 200);
    assert.equal(resp.headers.get("X-Release-Tag"), tag);
    assert.equal(resp.headers.get("Content-Disposition"), `attachment; filename="${file}"`);
    assert.equal(resp.headers.get("Location"), null);
  }
});

test("rejects cross-version JSON/appcast from GitHub instead of serving them or stale SITE content", async () => {
  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url.endsWith("/releases/latest") && init?.method === "HEAD") {
      return new Response(null, { status: 302, headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.25.9" } });
    }
    if (url.endsWith("/macos-arm64.json")) {
      return new Response(JSON.stringify({ version: "0.23.0", packages: [{}] }), { status: 200 });
    }
    if (url.endsWith("/appcast-arm64.xml")) {
      return new Response(
        '<?xml version="1.0"?><rss xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle"><channel>' +
          '<item><sparkle:version>0.23.0</sparkle:version><sparkle:shortVersionString>0.23.0</sparkle:shortVersionString>' +
          '<enclosure length="1" sparkle:edSignature="SIG"/></item></channel></rss>',
        { status: 200 },
      );
    }
    return new Response("missing", { status: 404 });
  };
  const env: Env = {
    SITE: makeSite(() => new Response('{"version":"0.23.0"}', { status: 200 })),
  };
  for (const path of ["/releases/macos-arm64.json", "/releases/appcast-arm64.xml", "/releases/linux-x64.json"]) {
    const resp = await handleRequest(new Request(`https://dajieguo.dev${path}`), env, { fetch: mockFetch, cache: null });
    assert.equal(resp.status, 503, path);
    assert.equal(resp.headers.get("X-Release-Source"), "github");
    assert.equal(resp.headers.get("X-Release-Tag"), "v0.25.9");
  }
});

test("prerelease manual builds never become /releases/latest source for feeds or downloads", async () => {
  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url.endsWith("/releases/latest") && init?.method === "HEAD") {
      // GitHub /releases/latest 忽略 prerelease 与 draft，仍返回正式版 v0.25.8
      return new Response(null, { status: 302, headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.25.8" } });
    }
    if (url.includes("/releases/download/v0.25.8/")) {
      if (init?.method === "HEAD") {
        return new Response(null, { status: 302, headers: { Location: "https://release-assets.githubusercontent.com/formal" } });
      }
      if (url.endsWith("macos-arm64.json")) {
        return new Response(JSON.stringify({ version: "0.25.8", packages: [{ name: "a" }] }), { status: 200 });
      }
      return new Response("formal package", { status: 200 });
    }
    return new Response("not found", { status: 404 });
  };
  const env: Env = { SITE: makeSite(() => new Response("site", { status: 200 })) };
  const json = await handleRequest(new Request("https://dajieguo.dev/releases/macos-arm64.json"), env, { fetch: mockFetch, cache: null });
  assert.equal(json.status, 200);
  assert.equal(json.headers.get("X-Release-Tag"), "v0.25.8");
  const dl = await handleRequest(new Request("https://dajieguo.dev/download/macos-arm64"), env, { fetch: mockFetch, cache: null });
  assert.equal(dl.status, 200);
  assert.equal(dl.headers.get("X-Release-Tag"), "v0.25.8");
  assert.equal(dl.headers.get("Location"), null);
});
