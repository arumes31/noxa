// Prints one line per captured exchange; SDPs are reduced to
// mid:kind:direction:msid-track[:port0]. Usage: node summarize-capture.mjs <file.jsonl> [--full-sdp N]
import { readFileSync } from "node:fs";
const sdpSummary = sdp => sdp.split(/\r\nm=/).slice(1).map(s => {
    const kind = s.split(" ")[0], port = s.split(" ")[1];
    const mid = /a=mid:(\S+)/.exec(s)?.[1], dir = /a=(sendrecv|sendonly|recvonly|inactive)/.exec(s)?.[1];
    const msid = /a=msid:(\S+) ?(\S*)/.exec(s);
    const pts = s.split("\r\n")[0].split(" ").slice(3).join(",");
    return `${mid}:${kind[0]}:${dir}:${msid ? msid[2] || msid[1] : "-"}${port === "0" ? ":port0" : ""}[${pts}]`;
}).join(" ");
for (const line of readFileSync(process.argv[2], "utf8").split("\n").filter(Boolean)) {
    const e = JSON.parse(line);
    let req = {}; try { req = JSON.parse(e.req || "{}"); } catch {}
    let res; try { res = JSON.parse(e.res); } catch { res = e.res; }
    const id = req.ID || new URL("http://x" + e.path).searchParams.get("id") || "";
    const p = e.path.split("?")[0];
    if (p === "/events") {
        for (const ev of res) {
            if (ev.type === "offer") console.log(e.done, id, "<- OFFER", sdpSummary(ev.sdp));
            else if (ev.type === "candidate") console.log(e.done, id, "<- candidate", JSON.stringify(ev));
            else if (ev.type === "roster") console.log(e.done, id, "<- roster", (ev.clients || []).map(c => c.client_id).join(","));
            else console.log(e.done, id, "<- control from", ev.senderDevice, "epoch", ev.body?.epoch);
        }
    } else if (p === "/offer") {
        console.log(e.t, id, "POST /offer gen", req.PeerGeneration, JSON.stringify(req.Slots), sdpSummary(req.SDP));
        console.log(e.done, id, "  ->", e.status, typeof res === "object" ? "ANSWER " + sdpSummary(res.sdp) : res);
    } else if (p === "/answer") {
        console.log(e.t, id, "POST /answer", sdpSummary(req.SDP), "->", e.status, JSON.stringify(res));
    } else if (p === "/control") {
        console.log(e.t, id, "POST /control to", req.To, "epoch", req.Body?.epoch, "->", JSON.stringify(res));
    } else {
        const { SDP, ...rest } = req;
        console.log(e.t, id, e.method, p, JSON.stringify(rest), "->", e.status, JSON.stringify(res)?.slice(0, 300));
    }
}
