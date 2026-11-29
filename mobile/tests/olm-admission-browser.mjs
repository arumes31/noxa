import assert from "node:assert/strict";
import { test } from "node:test";
import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import path from "node:path";
import { chromium } from "@playwright/test";
const root = path.resolve(fileURLToPath(new URL("../", import.meta.url)));
test(
  "browser durable immutable attempts and metadata-only resolution",
  { timeout: 60000 },
  async () => {
    const server = createServer(async (req, res) => {
      try {
        const url = new URL(req.url, "http://localhost").pathname;
        if (url === "/") {
          res.setHeader("Content-Type", "text/html");
          res.end("<!doctype html><title>admission</title>");
          return;
        }
        const f = path.resolve(root, "." + url);
        if (!f.startsWith(root + path.sep)) {
          res.writeHead(404).end();
          return;
        }
        res.setHeader("Content-Type", "application/javascript");
        res.end(await readFile(f));
      } catch {
        res.writeHead(404).end();
      }
    });
    await new Promise((r) => server.listen(0, "127.0.0.1", r));
    let browser;
    try {
      browser = await chromium.launch();
      const page = await browser.newPage();
      await page.goto("http://127.0.0.1:" + server.address().port);
      const outcome = await page.evaluate(async () => {
        const { openRatchetStore } = await import("/src/core/ratchet-store.js"),
          wire = await import("/src/core/olm-admission.js"),
          enc = new TextEncoder();
        const ns = {
            server: "tls-sha256:" + "a".repeat(64),
            principal: "alice",
            device: "a",
          },
          s = await openRatchetStore(ns);
        let snap = await s.read([["trust", "bob"]]);
        await s.setTrust(snap, "bob", ["verified"], false);
        const m = {
          version: wire.ADMISSION_VERSION,
          server: ns.server,
          sender: "alice",
          device: "a",
          account_epoch: 1,
          attempt_id: "1",
          logical_id: "logical",
          purpose: "chat",
          scope: "direct",
          peer: "bob",
          deadline: 1900000000,
          rosters: [
            { principal: "alice", version: 1 },
            { principal: "bob", version: 1 },
          ],
          targets: [
            {
              principal: "alice",
              device: "a",
              account_epoch: 1,
              identity: "a-key",
              local: true,
            },
            {
              principal: "bob",
              device: "b",
              account_epoch: 1,
              identity: "b-key",
            },
          ],
        };
        const envelope = {
            version: "noxa-olm-v1",
            session_id: "session",
            binding: wire.expectedBinding(m, m.targets[1]),
            message: { type: 0, body: "cipher" },
          },
          frozen = await wire.freezeAttempt(m, [
            {
              principal: "bob",
              device: "b",
              account_epoch: 1,
              session_id: "session",
              claim_id: "claim-1",
              envelope,
            },
          ]);
        snap = await s.read([
          ["trust", "bob"],
          ["session", "olm:session"],
          ["logical", "logical"],
        ]);
        const p = {
          sessionID: "olm:session",
          trustID: "bob",
          claim: { claim_id: "claim-1", claim_until: 1900000000 },
          state: enc.encode("protected"),
          envelope: wire.jsonBytes(envelope),
          context: {
            local_account_id: "local",
            local_epoch: 1,
            peer_epoch: 1,
            peer_principal: "bob",
            peer_device: "b",
            peer_identity: "b-key",
            scope: "device-pair",
            protocol: "noxa-olm-v1",
          },
        };
        const result = await s.commitAttempt(
          snap,
          frozen.manifest,
          frozen.parts,
          [p],
          enc.encode("readable secret"),
        );
        snap = await s.read([["trust", "bob"]]);
        await s.setTrust(snap, "bob", ["new verified value"], false);
        snap = await s.read();
        let retry;
        try {
          await s.retrySend(snap, "1:1");
        } catch (e) {
          retry = e.code;
        }
        const metadata = await s.attemptStatusRequest(snap, "1:1");
        const receipt = {
          state: "accepted",
          attempt_id: "1",
          digest: await wire.digestBytes(
            wire.validateManifest(frozen.manifest),
          ),
          server: ns.server,
          account_epoch: 1,
          logical_id: "logical",
          message_id: "accepted",
        };
        snap = await s.read([
          ["outbox", "1:1"],
          ["logical", "logical"],
        ]);
        const sealedBytes = (await s.usage(await s.read())).bytes;
        await s.applyAttemptResult(snap, "1:1", receipt);
        // An accepted attempt keeps its manifest and archive, not its sealed copies.
        const done = JSON.parse(new TextDecoder().decode((await s.read([["outbox", "1:1"]])).records[JSON.stringify(["outbox", "1:1"])].data)),
          accepted = { sealed: "parts" in done.attempt || "envelope" in done.packets[0], manifest: done.attempt.manifest.attempt_id,
            archive: new TextDecoder().decode(new Uint8Array(done.archive)), freed: sealedBytes - (await s.usage(await s.read())).bytes };
        const ack = await s.attemptRetirementRequest(await s.read(), "1:1");
        // Finished key controls leave nothing behind. A chat attempt stays.
        await s.noteRetired(await s.read(), "1:1");
        const control = async (n) => {
          const cm = { ...m, attempt_id: String(n), logical_id: "ctl-" + n, purpose: "control" },
            ce = { ...envelope, binding: wire.expectedBinding(cm, cm.targets[1]), message: { type: 1, body: "cipher" } },
            cf = await wire.freezeAttempt(cm, [{ principal: "bob", device: "b", account_epoch: 1, session_id: "session", envelope: ce }]),
            refs = [["outbox", "1:" + n], ["logical", cm.logical_id]];
          await s.commitAttempt(await s.read([["trust", "bob"], ["session", "olm:session"], refs[1]]), cf.manifest, cf.parts,
            [{ ...p, claim: null, envelope: wire.jsonBytes(ce) }], enc.encode("archive"));
          await s.applyAttemptResult(await s.read(refs), "1:" + n, { ...receipt, attempt_id: String(n), logical_id: cm.logical_id,
            message_id: "m" + n, digest: await wire.digestBytes(wire.validateManifest(cf.manifest)) });
          return refs;
        };
        const base = await s.usage(await s.read());
        await control(2);
        await s.noteRetired(await s.read(), "1:2");
        const afterRetire = await s.usage(await s.read());
        // An earlier version retired a control but kept its records: put the
        // raw records back after the retirement deleted them.
        const refs = await control(3),
          { openDB } = await import("/src/core/db.js"),
          db = await openDB(),
          raw = await Promise.all(refs.map((ref) => new Promise((resolve, reject) => {
            const r = db.transaction("ratchet").objectStore("ratchet").get(s.dbkey(ref));
            r.onsuccess = () => resolve(r.result);
            r.onerror = () => reject(r.error);
          })));
        const plain = await s.read(refs);
        await s.noteRetired(await s.read(), "1:3");
        // The kept records were also still counted in the budget.
        const ctlRef = ["control", "identity"],
          now = (await s.read()).records[JSON.stringify(ctlRef)],
          c = JSON.parse(new TextDecoder().decode(now.data));
        c.count += refs.length;
        for (const ref of refs) c.bytes += plain.records[JSON.stringify(ref)].data.length;
        const budget = await s.encode(db, ctlRef, now.revision, enc.encode(JSON.stringify(c)));
        await new Promise((resolve, reject) => {
          const tx = db.transaction("ratchet", "readwrite");
          refs.forEach((ref, i) => tx.objectStore("ratchet").put(raw[i], s.dbkey(ref)));
          tx.objectStore("ratchet").put(budget, s.dbkey(ctlRef));
          tx.oncomplete = resolve;
          tx.onerror = () => reject(tx.error);
        });
        const kept = (await s.pendingRefs("outbox")).map((r) => r[1]),
          freed = await s.forgetRetiredControls(await s.read()),
          left = (await s.pendingRefs("outbox")).map((r) => r[1]),
          logicalLeft = (await s.pendingRefs("logical")).map((r) => r[1]),
          afterSweep = await s.usage(await s.read());
        await s.forgetReceived(await s.read(), "never-received");
        return { retry, metadata, ack, accepted, reused: result.reused, base, afterRetire, afterSweep, kept, freed, left, logicalLeft };
      });
      assert.deepEqual(outcome.afterRetire, outcome.base, "a retired control left records behind");
      assert.deepEqual(outcome.afterSweep, outcome.base, "the sweep left budget behind");
      assert.deepEqual(outcome.kept, ["1:1", "1:3"]);
      assert.equal(outcome.freed, 1);
      assert.deepEqual(outcome.left, ["1:1"]);
      assert.deepEqual(outcome.logicalLeft, ["logical"]);
      assert.equal(outcome.retry, "conflict");
      assert.equal(outcome.reused, false);
      assert.equal(outcome.ack.attempt_id, "1");
      assert.deepEqual({ ...outcome.accepted, freed: outcome.accepted.freed > 0 }, { sealed: false, manifest: "1", archive: "readable secret", freed: true });
      assert(!JSON.stringify(outcome.metadata).includes("readable secret"));
      assert(!JSON.stringify(outcome.metadata).includes("cipher"));
    } finally {
      await browser?.close();
      await new Promise((r) => server.close(r));
    }
  },
);
