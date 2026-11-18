// A stand-in for X on the faucet staging host: the bridge's post gate looks
// posts up here instead of at X's oEmbed endpoint. Anyone can "post"; the
// posts live in memory and go when the service restarts. A post not made
// here is looked up at X itself, so a real post on X works too. Staging
// only.
import http from "node:http";

const PORT = Number(process.env.PORT || 9570);
const posts = new Map();
let next = Date.now();
const escape = (text) => text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
const page = (body) => `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="robots" content="noindex"><title>X stand-in (staging)</title>
<style>body{font:15px/1.5 system-ui,sans-serif;max-width:34rem;margin:2rem auto;padding:0 1rem}textarea,input{width:100%;box-sizing:border-box;font:inherit;padding:.5rem;margin:.25rem 0 1rem}button{font:inherit;padding:.5rem 1rem}code{word-break:break-all;background:#eee;padding:.15rem .3rem}</style>
<h1>X stand-in</h1><p>This staging site checks withdrawal posts here first, then on X. A post made on this page is posted nowhere; a real post on X works in the wallet too, with its own link.</p>${body}`;
const form = (note = "") => page(`${note}<form method="post" action="post"><label>Handle (letters, digits, underscore; up to 15)<input name="handle" required pattern="[A-Za-z0-9_]{1,15}" value="staging_tester"></label>
<label>Post text: paste the text from the wallet, with your code in it<textarea name="text" rows="5" required></textarea></label><button>Post</button></form>`);

http.createServer((req, res) => {
  const url = new URL(req.url, "http://standin");
  const send = (status, type, body) => { res.writeHead(status, { "content-type": type, "x-robots-tag": "noindex" }); res.end(body); };
  if (req.method === "GET" && url.pathname === "/oembed") {
    const id = (url.searchParams.get("url") ?? "").split("/").pop();
    const post = posts.get(id);
    if (!post) {
      // Not one of ours: ask X, for exactly the kind of address the bridge
      // builds, and pass on what it says.
      const asked = url.searchParams.get("url") ?? "";
      if (!/^https:\/\/x\.com\/[A-Za-z0-9_]{1,15}\/status\/\d{1,20}$/.test(asked)) return send(404, "text/plain", "no such post");
      fetch(`https://publish.x.com/oembed?url=${encodeURIComponent(asked)}&omit_script=1`, { signal: AbortSignal.timeout(8000), headers: { "user-agent": "Mozilla/5.0" } })
        .then(async (answer) => {
          if (answer.status !== 200) return send(answer.status === 404 || answer.status === 403 ? 404 : 502, "text/plain", "no such post");
          const body = await answer.json();
          send(200, "application/json", JSON.stringify({ author_url: body.author_url, html: body.html }));
        })
        .catch(() => send(502, "text/plain", "X did not answer"));
      return;
    }
    return send(200, "application/json", JSON.stringify({
      author_url: `https://x.com/${post.handle}`,
      html: `<blockquote class="twitter-tweet"><p lang="en">${escape(post.text)}</p>&mdash; ${post.handle}</blockquote>`,
    }));
  }
  if (req.method === "POST" && url.pathname === "/post") {
    let body = "";
    req.on("data", (chunk) => { body += chunk; if (body.length > 8192) req.destroy(); });
    req.on("end", () => {
      const fields = new URLSearchParams(body);
      const handle = fields.get("handle") ?? "";
      const text = (fields.get("text") ?? "").replace(/\s+/g, " ").trim().slice(0, 600);
      if (!/^[A-Za-z0-9_]{1,15}$/.test(handle) || !text) return send(400, "text/html; charset=utf-8", form("<p><strong>Give a handle and some text.</strong></p>"));
      if (posts.size >= 5000) posts.delete(posts.keys().next().value);
      const id = String(++next);
      posts.set(id, { handle, text });
      const link = `https://x.com/${handle}/status/${id}`;
      send(200, "text/html; charset=utf-8", page(`<p>Posted as <strong>@${handle}</strong>. Paste this link into the wallet:</p><p><code>${link}</code></p><p><a href="./">Post another</a></p>`));
    });
    return;
  }
  if (req.method === "GET" && (url.pathname === "/" || url.pathname === "")) return send(200, "text/html; charset=utf-8", form());
  send(404, "text/plain", "not found");
}).listen(PORT, "127.0.0.1");
