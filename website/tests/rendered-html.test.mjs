import assert from "node:assert/strict";
import test from "node:test";

async function render() {
  const workerUrl = new URL("../dist/server/index.js", import.meta.url);
  workerUrl.searchParams.set("test", `${process.pid}-${Date.now()}`);
  const { default: worker } = await import(workerUrl.href);

  return worker.fetch(
    new Request("http://localhost/", {
      headers: { accept: "text/html" },
    }),
    {
      ASSETS: {
        fetch: async () => new Response("Not found", { status: 404 }),
      },
    },
    {
      waitUntil() {},
      passThroughOnException() {},
    },
  );
}

test("server-renders the macSFTP showcase", async () => {
  const response = await render();
  assert.equal(response.status, 200);
  assert.match(response.headers.get("content-type") ?? "", /^text\/html\b/i);

  const html = await response.text();
  assert.match(html, /<title>macSFTP — Your files, across the wire<\/title>/i);
  assert.match(html, /A focused SFTP client for macOS/);
  assert.match(html, /Interactive macSFTP workspace preview/);
  assert.match(html, /Build from source/);
  assert.match(html, /⇧⌘ P/);
  assert.doesNotMatch(html, /starter|loading skeleton|codex-preview/i);
});

test("uses the trusted production origin for social metadata", async () => {
  const response = await render();
  const html = await response.text();

  assert.match(
    html,
    /https:\/\/macsftp-native-client\.pushparaj46352616\.chatgpt\.site\/og\.png/,
  );
  assert.doesNotMatch(html, /http:\/\/localhost:3000\/og\.png/);
});
