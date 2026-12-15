// Two tabs share one localStorage entry: a write keeps what the other tab
// stored, and the other tab's write reaches this tab's screens.
import test from "node:test";
import assert from "node:assert/strict";

const store = new Map();
globalThis.localStorage = { getItem: key => store.get(key) ?? null, setItem: (key, value) => store.set(key, value), removeItem: key => store.delete(key) };
const listeners = new Map();
globalThis.addEventListener = (type, listener) => listeners.set(type, listener);
const settings = await import("../src/core/settings.js");
const KEY = "noxa.settings";

test("a write keeps the settings another tab stored meanwhile", () => {
    settings.set({ compact: true });
    // The other tab blocks a user; this tab still holds its older copy.
    store.set(KEY, JSON.stringify({ compact: true, blockedUsers: ["carol"] }));
    settings.set({ theme: "light", compact: false });
    assert.deepEqual(JSON.parse(store.get(KEY)), { blockedUsers: ["carol"], theme: "light" });
});

test("another tab's write is read again and announced", () => {
    const seen = [];
    const stop = settings.onChange(change => seen.push(change.changed));
    store.set(KEY, JSON.stringify({ blockedUsers: ["carol", "dave"] }));
    listeners.get("storage")({ key: "other" });
    assert.deepEqual(seen, []);
    listeners.get("storage")({ key: KEY });
    stop();
    assert.deepEqual(settings.get("blockedUsers"), ["carol", "dave"]);
    assert.deepEqual(seen.map(names => names.sort()), [["blockedUsers", "theme"]]);
});
