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
  const sampleJson = JSON.stringify({ version: "0.24.0", platform: "macos", arch: "arm64" });
  const sampleXml = '<?xml version="1.0"?><rss version="2.0"><channel><title>Dajieguo</title></channel></rss>';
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

test("falls back to SITE when GitHub returns HTML or invalid payload", async () => {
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
  assert.equal(jsonResp.status, 200);
  assert.equal(jsonResp.headers.get("X-Release-Source"), "origin-fallback");
  assert.equal(await jsonResp.text(), '{"version":"0.23.0"}');

  const xmlResp = await handleRequest(new Request("https://dajieguo.dev/releases/appcast-arm64.xml"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(xmlResp.headers.get("X-Release-Source"), "origin-fallback");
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

test("redirects /download/<target> to GitHub Release asset when present and falls back otherwise", async () => {
  const existing = new Set([
    "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-macos-arm64.dmg",
    "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-windows-x64-setup.exe",
    "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-linux-x64.deb",
  ]);
  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url.endsWith("/releases/latest") && init?.method === "HEAD") {
      return new Response(null, {
        status: 302,
        headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.24.0" },
      });
    }
    if (existing.has(url) && init?.method === "HEAD") {
      return new Response(null, {
        status: 302,
        headers: { Location: "https://release-assets.githubusercontent.com/file" },
      });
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
  assert.equal(mac.status, 302);
  assert.equal(
    mac.headers.get("Location"),
    "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-macos-arm64.dmg",
  );
  assert.equal(mac.headers.get("X-Release-Source"), "github");

  const win = await handleRequest(new Request("https://dajieguo.dev/download/windows-x64"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(
    win.headers.get("Location"),
    "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-windows-x64-setup.exe",
  );

  const deb = await handleRequest(new Request("https://dajieguo.dev/download/linux-x64-deb"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(
    deb.headers.get("Location"),
    "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-linux-x64.deb",
  );

  const missing = await handleRequest(new Request("https://dajieguo.dev/download/linux-arm64-deb"), env, {
    fetch: mockFetch,
    cache: null,
  });
  assert.equal(missing.status, 302);
  assert.equal(missing.headers.get("X-Release-Source"), "origin-fallback");
  assert.equal(missing.headers.get("Location"), "https://download.dajieguo.dev/legacy");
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

test("handles download.dajieguo.dev versioned, latest, and R2 fallback paths", async () => {
  const mockFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.url;
    if (url.endsWith("/releases/latest") && init?.method === "HEAD") {
      return new Response(null, {
        status: 302,
        headers: { Location: "https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.24.0" },
      });
    }
    if (
      url === "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-macos-arm64.dmg" &&
      init?.method === "HEAD"
    ) {
      return new Response(null, {
        status: 302,
        headers: { Location: "https://release-assets.githubusercontent.com/dmg" },
      });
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
  assert.equal(v24.status, 302);
  assert.equal(
    v24.headers.get("Location"),
    "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-macos-arm64.dmg",
  );
  assert.equal(v24.headers.get("X-Release-Source"), "github");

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
  assert.equal(latest.status, 302);
  assert.equal(
    latest.headers.get("Location"),
    "https://github.com/dajieguo-dev/dajieguo/releases/download/v0.24.0/Dajieguo-0.24.0-macos-arm64.dmg",
  );
});

test("rejects POST requests with 405 Method Not Allowed", async () => {
  const resp1 = await handleRequest(new Request("https://dajieguo.dev/releases/macos-arm64.json", { method: "POST" }));
  assert.equal(resp1.status, 405);
  assert.equal(resp1.headers.get("Allow"), "GET, HEAD");

  const resp2 = await handleRequest(new Request("https://download.dajieguo.dev/dajieguo/0.24.0/a.dmg", { method: "POST" }));
  assert.equal(resp2.status, 405);
});
