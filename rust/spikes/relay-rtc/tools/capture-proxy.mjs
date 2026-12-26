// Logging proxy between browser_e2ee.mjs and a bridge. Usage:
//   node capture-proxy.mjs <script.mjs> <bridge URL>
// Writes one JSON line per HTTP exchange to $CAPTURE_OUT, then runs the
// unchanged script against the proxy and exits with the script's exit code.
import { createServer } from "node:http";
import { appendFileSync, writeFileSync } from "node:fs";
import { spawn } from "node:child_process";

const [script, bridge] = process.argv.slice(2);
const out = process.env.CAPTURE_OUT || "capture.jsonl";
writeFileSync(out, "");
const t0 = Date.now();
const server = createServer(async (req, res) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const body = Buffer.concat(chunks);
    const entry = { t: Date.now() - t0, method: req.method, path: req.url, req: body.toString() };
    try {
        const up = await fetch(bridge + req.url, { method: req.method, body: body.length ? body : undefined });
        const text = await up.text();
        entry.done = Date.now() - t0; entry.status = up.status; entry.type = up.headers.get("content-type"); entry.res = text;
        const headers = { "content-type": up.headers.get("content-type") || "text/plain" };
        for (const h of ["access-control-allow-origin", "access-control-allow-headers"]) if (up.headers.get(h)) headers[h] = up.headers.get(h);
        res.writeHead(up.status, headers); res.end(text);
    } catch (error) {
        entry.error = String(error); res.writeHead(502); res.end("bridge request failed");
    }
    if (!(req.url.startsWith("/events") && entry.res === "[]\n")) appendFileSync(out, JSON.stringify(entry) + "\n");
});
server.listen(0, "127.0.0.1", () => {
    const child = spawn(process.execPath, [script, `http://127.0.0.1:${server.address().port}`], { stdio: "inherit" });
    child.on("exit", code => process.exit(code ?? 1));
});
