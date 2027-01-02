// 大结果（Dajieguo）发布源转发 Worker：
// 保持 dajieguo.dev 与 download.dajieguo.dev 域名不变，优先从 GitHub Releases 读取更新源与安装包。
// 安装包由 Cloudflare 服务端拉取后直接流式回传（不 302 跳 GitHub，浏览器只访问 Cloudflare 域名），
// 尚未发布到 GitHub Releases 的旧版本或元数据自动回退到原站点（Service Binding: SITE）或 R2。

export interface FetcherLike {
  fetch(input: Request | string, init?: RequestInit): Promise<Response>;
}

export interface CacheLike {
  match(request: Request | string): Promise<Response | undefined>;
  put(request: Request | string, response: Response): Promise<void>;
}

export interface Env {
  GITHUB_REPO?: string;
  PACKAGE_NAME?: string;
  SITE?: FetcherLike;
}

export interface Deps {
  fetch?: typeof fetch;
  cache?: CacheLike | null;
  waitUntil?: (promise: Promise<unknown>) => void;
}

const DEFAULT_GITHUB_REPO = "dajieguo-dev/dajieguo";
const DEFAULT_PACKAGE_NAME = "Dajieguo";
const USER_AGENT = "dajieguo-release-proxy";
const SITE_HOSTS = new Set(["dajieguo.dev", "www.dajieguo.dev"]);
const DOWNLOAD_HOST = "download.dajieguo.dev";

const FEED_FILES: Record<string, string> = {
  "macos-arm64.json": "application/json; charset=utf-8",
  "macos-x64.json": "application/json; charset=utf-8",
  "windows-x64.json": "application/json; charset=utf-8",
  "linux-x64.json": "application/json; charset=utf-8",
  "linux-arm64.json": "application/json; charset=utf-8",
  "appcast-arm64.xml": "application/xml; charset=utf-8",
  "appcast-x64.xml": "application/xml; charset=utf-8",
  "SHA256SUMS.txt": "text/plain; charset=utf-8",
};

const DOWNLOAD_TARGETS: Record<string, (pkg: string, version: string) => string> = {
  "macos-arm64": (pkg, ver) => `${pkg}-${ver}-macos-arm64.dmg`,
  "macos-x64": (pkg, ver) => `${pkg}-${ver}-macos-x64.dmg`,
  "windows-x64": (pkg, ver) => `${pkg}-${ver}-windows-x64-setup.exe`,
  "windows-x64-zip": (pkg, ver) => `${pkg}-${ver}-windows-x64.zip`,
  "linux-x64": (pkg, ver) => `${pkg}-${ver}-linux-x64.tar.gz`,
  "linux-x64-deb": (pkg, ver) => `${pkg}-${ver}-linux-x64.deb`,
  "linux-arm64": (pkg, ver) => `${pkg}-${ver}-linux-arm64.tar.gz`,
  "linux-arm64-deb": (pkg, ver) => `${pkg}-${ver}-linux-arm64.deb`,
};

function defaultCache(): CacheLike | null {
  const maybeCaches = (globalThis as { caches?: { default?: CacheLike } }).caches;
  return maybeCaches?.default ?? null;
}

function schedule(deps: Deps | undefined, promise: Promise<unknown>): void {
  if (deps?.waitUntil) {
    deps.waitUntil(promise);
  } else {
    void promise.catch(() => {});
  }
}

function safeDecodeSegment(segment: string): string | null {
  try {
    const decoded = decodeURIComponent(segment);
    if (!decoded || decoded.includes("..") || decoded.includes("/") || decoded.includes("\\")) {
      return null;
    }
    return decoded;
  } catch {
    return null;
  }
}

function withHeader(response: Response, name: string, value: string): Response {
  const headers = new Headers(response.headers);
  headers.set(name, value);
  return new Response(response.body, {
    status: response.status,
    statusText: response.statusText,
    headers,
  });
}

function methodNotAllowed(): Response {
  return new Response("Method Not Allowed", {
    status: 405,
    headers: {
      Allow: "GET, HEAD",
      "Content-Type": "text/plain; charset=utf-8",
    },
  });
}

function redirectResponse(location: string, cacheControl: string, source: string, tag?: string): Response {
  const headers = new Headers({
    Location: location,
    "Cache-Control": cacheControl,
    "X-Release-Source": source,
  });
  if (tag) {
    headers.set("X-Release-Tag", tag);
  }
  return new Response(null, { status: 302, headers });
}

function isValidFeedBody(
  filename: string,
  contentType: string,
  text: string,
  expectedVersion?: string,
): boolean {
  const trimmed = text.trimStart();
  if (filename.endsWith(".json")) {
    if (!trimmed.startsWith("{")) return false;
    try {
      const data = JSON.parse(trimmed) as { version?: unknown; packages?: unknown };
      if (!data || typeof data !== "object") return false;
      if (expectedVersion !== undefined) {
        if (data.version !== expectedVersion) return false;
        if (!Array.isArray(data.packages) || data.packages.length === 0) return false;
      }
      return true;
    } catch {
      return false;
    }
  }
  if (filename.endsWith(".xml")) {
    if (!(trimmed.startsWith("<?xml") || trimmed.startsWith("<rss"))) return false;
    if (expectedVersion !== undefined) {
      const versionMatch = trimmed.match(/<sparkle:version>([^<]+)<\/sparkle:version>/);
      const shortMatch = trimmed.match(/<sparkle:shortVersionString>([^<]+)<\/sparkle:shortVersionString>/);
      const sigMatch = trimmed.match(/\ssparkle:edSignature\s*=\s*"([^"]+)"/);
      if (versionMatch?.[1]?.trim() !== expectedVersion) return false;
      if (shortMatch?.[1]?.trim() !== expectedVersion) return false;
      if (!sigMatch?.[1]) return false;
    }
    return true;
  }
  const lowerType = contentType.toLowerCase();
  const lowerHead = trimmed.slice(0, 32).toLowerCase();
  if (lowerType.includes("text/html") || lowerHead.startsWith("<!doctype") || lowerHead.startsWith("<html")) {
    return false;
  }
  return trimmed.length > 0;
}

function unavailableFromGithub(tag: string, detail: string): Response {
  return new Response(JSON.stringify({ error: "release feed unavailable on GitHub", tag, detail }), {
    status: 503,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
      "X-Release-Source": "github",
      "X-Release-Tag": tag,
    },
  });
}

async function resolveLatestTag(repo: string, fetchFn: typeof fetch, deps?: Deps): Promise<string | null> {
  const cache = deps?.cache !== undefined ? deps.cache : defaultCache();
  const cacheKey = new Request(`https://release-proxy-cache.internal/latest-tag/${repo}`, { method: "GET" });
  if (cache) {
    try {
      const hit = await cache.match(cacheKey);
      if (hit) {
        const value = (await hit.text()).trim();
        return value.length > 0 ? value : null;
      }
    } catch {
      // 忽略边缘缓存读取错误，直接请求 GitHub
    }
  }

  let tag: string | null = null;
  try {
    const resp = await fetchFn(`https://github.com/${repo}/releases/latest`, {
      method: "HEAD",
      redirect: "manual",
      headers: { "User-Agent": USER_AGENT },
    });
    const location = resp.headers.get("Location") || "";
    const match = location.match(/\/releases\/tag\/([^/?#]+)$/);
    if (match?.[1]) {
      const decoded = safeDecodeSegment(match[1]);
      if (decoded) tag = decoded;
    }
  } catch {
    return null;
  }

  if (cache) {
    const ttl = tag ? 60 : 30;
    schedule(
      deps,
      cache.put(
        cacheKey,
        new Response(tag ?? "", {
          status: 200,
          headers: {
            "Cache-Control": `public, max-age=${ttl}`,
            "Content-Type": "text/plain; charset=utf-8",
          },
        }),
      ),
    );
  }
  return tag;
}

async function githubAssetExists(url: string, fetchFn: typeof fetch, deps?: Deps): Promise<boolean> {
  const cache = deps?.cache !== undefined ? deps.cache : defaultCache();
  const cacheKey = new Request(`https://release-proxy-cache.internal/asset-exists/${encodeURIComponent(url)}`, {
    method: "GET",
  });
  if (cache) {
    try {
      const hit = await cache.match(cacheKey);
      if (hit) {
        return (await hit.text()).trim() === "1";
      }
    } catch {
      // 忽略边缘缓存读取错误
    }
  }

  let exists = false;
  try {
    const resp = await fetchFn(url, {
      method: "HEAD",
      redirect: "manual",
      headers: { "User-Agent": USER_AGENT },
    });
    if (resp.status === 200) {
      exists = true;
    } else if (resp.status >= 301 && resp.status <= 308) {
      const location = resp.headers.get("Location") || "";
      exists = location.length > 0 && !/\/releases\/?(?:\?.*)?$/.test(location);
    }
  } catch {
    return false;
  }

  if (cache) {
    const ttl = exists ? 120 : 30;
    schedule(
      deps,
      cache.put(
        cacheKey,
        new Response(exists ? "1" : "0", {
          status: 200,
          headers: {
            "Cache-Control": `public, max-age=${ttl}`,
            "Content-Type": "text/plain; charset=utf-8",
          },
        }),
      ),
    );
  }
  return exists;
}

function isGithubAssetHost(hostname: string): boolean {
  const host = hostname.toLowerCase();
  return host === "github.com" || host.endsWith(".githubusercontent.com");
}

async function fetchAssetFromGithub(
  ghUrl: string,
  range: string | null,
  fetchFn: typeof fetch,
): Promise<Response | null> {
  // 手动跟随跳转：跨域跳转到签名直链时显式带上 Range，避免自动重定向丢 Range 导致大文件整包返回。
  // HEAD 不用于直链（S3 预签名 URL 按 GET 签名，HEAD 会 403），HEAD 请求走 githubAssetExists。
  let current = ghUrl;
  for (let hop = 0; hop < 4; hop++) {
    const target = new URL(current);
    if (target.protocol !== "https:" || !isGithubAssetHost(target.hostname)) {
      return null;
    }
    const headers: Record<string, string> = { "User-Agent": USER_AGENT };
    if (range) headers["Range"] = range;
    let resp: Response;
    try {
      resp = await fetchFn(current, { method: "GET", redirect: "manual", headers });
    } catch {
      return null;
    }
    if (resp.status >= 300 && resp.status < 400) {
      const location = resp.headers.get("Location");
      if (resp.body) await resp.body.cancel().catch(() => {});
      if (!location) return null;
      current = new URL(location, current).href;
      continue;
    }
    return resp;
  }
  return null;
}

async function proxyGithubAsset(
  repo: string,
  tag: string,
  filename: string,
  request: Request,
  cacheControl: string,
  fetchFn: typeof fetch,
  deps?: Deps,
): Promise<Response | null> {
  const ghUrl = `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(filename)}`;
  const safeFilename = filename.replace(/["\\]/g, "");
  if (request.method === "HEAD") {
    if (!(await githubAssetExists(ghUrl, fetchFn, deps))) return null;
    return new Response(null, {
      status: 200,
      headers: {
        "Content-Type": "application/octet-stream",
        "Content-Disposition": `attachment; filename="${safeFilename}"`,
        "Accept-Ranges": "bytes",
        "Cache-Control": cacheControl,
        "X-Content-Type-Options": "nosniff",
        "X-Release-Source": "github",
        "X-Release-Tag": tag,
      },
    });
  }

  const upstream = await fetchAssetFromGithub(ghUrl, request.headers.get("Range"), fetchFn);
  if (!upstream || !upstream.ok || !upstream.body) {
    if (upstream?.body) await upstream.body.cancel().catch(() => {});
    return null;
  }
  const contentType = upstream.headers.get("Content-Type") || "application/octet-stream";
  if (contentType.toLowerCase().includes("text/html")) {
    await upstream.body.cancel().catch(() => {});
    return null;
  }

  const headers = new Headers({
    "Content-Type": contentType,
    "Content-Disposition": `attachment; filename="${safeFilename}"`,
    "Accept-Ranges": upstream.headers.get("Accept-Ranges") || "bytes",
    "Cache-Control": cacheControl,
    "X-Content-Type-Options": "nosniff",
    "X-Release-Source": "github",
    "X-Release-Tag": tag,
  });
  const contentLength = upstream.headers.get("Content-Length");
  if (contentLength && !upstream.headers.get("Content-Encoding")) headers.set("Content-Length", contentLength);
  const contentRange = upstream.headers.get("Content-Range");
  if (contentRange) headers.set("Content-Range", contentRange);
  const etag = upstream.headers.get("ETag");
  if (etag) headers.set("ETag", etag);
  const lastModified = upstream.headers.get("Last-Modified");
  if (lastModified) headers.set("Last-Modified", lastModified);

  return new Response(upstream.body, {
    status: upstream.status === 206 ? 206 : 200,
    headers,
  });
}

async function fallbackSite(request: Request, env: Env, fetchFn: typeof fetch): Promise<Response> {
  const resp = env.SITE ? await env.SITE.fetch(request) : await fetchFn(request);
  return withHeader(resp, "X-Release-Source", "origin-fallback");
}

async function passthroughSite(request: Request, env: Env, fetchFn: typeof fetch): Promise<Response> {
  return env.SITE ? env.SITE.fetch(request) : fetchFn(request);
}

async function fallbackR2(request: Request, fetchFn: typeof fetch): Promise<Response> {
  const resp = await fetchFn(request);
  return withHeader(resp, "X-Release-Source", "r2-fallback");
}

async function fetchFeedFromGitHub(
  repo: string,
  tag: string,
  filename: string,
  contentType: string,
  method: string,
  fetchFn: typeof fetch,
  deps?: Deps,
): Promise<Response | null> {
  const expectedVersion = tag.replace(/^v/, "");
  const ghUrl = `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(filename)}`;
  const cache = deps?.cache !== undefined ? deps.cache : defaultCache();
  const cacheKey = new Request(`https://release-proxy-cache.internal/feed/${repo}/${encodeURIComponent(tag)}/${encodeURIComponent(filename)}`, {
    method: "GET",
  });

  if (cache) {
    try {
      const hit = await cache.match(cacheKey);
      if (hit) {
        const text = await hit.text();
        if (isValidFeedBody(filename, hit.headers.get("Content-Type") || "", text, expectedVersion)) {
          return new Response(method === "HEAD" ? null : text, {
            status: 200,
            headers: {
              "Content-Type": contentType,
              "Cache-Control": "public, max-age=60, s-maxage=120",
              "X-Content-Type-Options": "nosniff",
              "X-Frame-Options": "DENY",
              "Referrer-Policy": "strict-origin-when-cross-origin",
              "X-Release-Source": "github",
              "X-Release-Tag": tag,
            },
          });
        }
      }
    } catch {
      // 忽略边缘缓存读取错误
    }
  }

  let resp: Response;
  try {
    resp = await fetchFn(ghUrl, {
      method: "GET",
      redirect: "follow",
      headers: { "User-Agent": USER_AGENT },
    });
  } catch {
    return null;
  }

  if (!resp.ok) {
    return null;
  }
  const text = await resp.text();
  if (!isValidFeedBody(filename, resp.headers.get("Content-Type") || "", text, expectedVersion)) {
    return null;
  }

  if (cache) {
    schedule(
      deps,
      cache.put(
        cacheKey,
        new Response(text, {
          status: 200,
          headers: {
            "Content-Type": contentType,
            "Cache-Control": "public, max-age=60",
          },
        }),
      ),
    );
  }

  return new Response(method === "HEAD" ? null : text, {
    status: 200,
    headers: {
      "Content-Type": contentType,
      "Cache-Control": "public, max-age=60, s-maxage=120",
      "X-Content-Type-Options": "nosniff",
      "X-Frame-Options": "DENY",
      "Referrer-Policy": "strict-origin-when-cross-origin",
      "X-Release-Source": "github",
      "X-Release-Tag": tag,
    },
  });
}

export async function handleRequest(request: Request, env: Env = {}, deps?: Deps): Promise<Response> {
  const fetchFn = deps?.fetch ?? fetch;
  const repo = (env.GITHUB_REPO || DEFAULT_GITHUB_REPO).trim();
  const packageName = (env.PACKAGE_NAME || DEFAULT_PACKAGE_NAME).trim();
  const url = new URL(request.url);
  const host = url.hostname.toLowerCase();
  const pathname = url.pathname;

  // 1) dajieguo.dev / www.dajieguo.dev
  if (SITE_HOSTS.has(host)) {
    if (pathname.startsWith("/releases/")) {
      const rest = pathname.slice("/releases/".length);
      const contentType = FEED_FILES[rest];
      if (!contentType) {
        return passthroughSite(request, env, fetchFn);
      }
      if (request.method !== "GET" && request.method !== "HEAD") {
        return methodNotAllowed();
      }
      const tag = await resolveLatestTag(repo, fetchFn, deps);
      if (tag) {
        const ghResp = await fetchFeedFromGitHub(repo, tag, rest, contentType, request.method, fetchFn, deps);
        if (ghResp) return ghResp;
        // 已有 GitHub 正式 Release 但对应 feed 缺失/版本不符时，绝不回退旧站旧版清单（避免 Sparkle 读到 0.23.0）
        return unavailableFromGithub(tag, `feed ${rest} missing or not matching tag`);
      }
      return fallbackSite(request, env, fetchFn);
    }

    if (pathname.startsWith("/download/")) {
      const target = pathname.slice("/download/".length);
      const filenameBuilder = DOWNLOAD_TARGETS[target];
      if (!filenameBuilder) {
        return passthroughSite(request, env, fetchFn);
      }
      if (request.method !== "GET" && request.method !== "HEAD") {
        return methodNotAllowed();
      }
      const tag = await resolveLatestTag(repo, fetchFn, deps);
      if (tag) {
        const version = tag.replace(/^v/, "");
        const filename = filenameBuilder(packageName, version);
        const proxied = await proxyGithubAsset(repo, tag, filename, request, "no-store", fetchFn, deps);
        if (proxied) return proxied;
        return unavailableFromGithub(tag, `asset ${filename} missing on latest GitHub release`);
      }
      return fallbackSite(request, env, fetchFn);
    }

    return passthroughSite(request, env, fetchFn);
  }

  // 2) download.dajieguo.dev
  if (host === DOWNLOAD_HOST) {
    if (request.method !== "GET" && request.method !== "HEAD") {
      return methodNotAllowed();
    }

    if (pathname === "/" || pathname === "") {
      return redirectResponse("https://dajieguo.dev/download", "no-store", "origin-fallback");
    }

    const versioned = pathname.match(/^\/dajieguo\/([^/]+)\/([^/]+)$/);
    if (versioned) {
      const rawVer = safeDecodeSegment(versioned[1]);
      const filename = safeDecodeSegment(versioned[2]);
      if (!rawVer || !filename) {
        return new Response("Bad Request", { status: 400 });
      }
      const tag = rawVer.startsWith("v") ? rawVer : `v${rawVer}`;
      const proxied = await proxyGithubAsset(repo, tag, filename, request, "public, max-age=3600", fetchFn, deps);
      if (proxied) return proxied;
      return fallbackR2(request, fetchFn);
    }

    const latest = pathname.match(/^\/latest\/([^/]+)$/);
    if (latest) {
      const filename = safeDecodeSegment(latest[1]);
      if (!filename) {
        return new Response("Bad Request", { status: 400 });
      }
      const tag = await resolveLatestTag(repo, fetchFn, deps);
      if (tag) {
        const proxied = await proxyGithubAsset(repo, tag, filename, request, "no-store", fetchFn, deps);
        if (proxied) return proxied;
      }
      return new Response("Not Found", {
        status: 404,
        headers: {
          "Content-Type": "text/plain; charset=utf-8",
          "X-Release-Source": "github",
        },
      });
    }

    return fallbackR2(request, fetchFn);
  }

  return fallbackR2(request, fetchFn);
}

export default {
  fetch(request: Request, env: Env, ctx?: { waitUntil: (promise: Promise<unknown>) => void }): Promise<Response> {
    return handleRequest(request, env, ctx ? { waitUntil: (p) => ctx.waitUntil(p) } : undefined);
  },
};
