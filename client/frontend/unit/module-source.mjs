import { readFileSync, readdirSync } from "node:fs";

// moduleSource returns a split module as one text: src/<name>.js followed by
// its src/<name>-*.js parts. Tests that check source text read through it, so
// a check keeps covering code that moved into a part.
export function moduleSource(name) {
    const dir = new URL("../src/", import.meta.url);
    const parts = readdirSync(dir).filter(file => file.startsWith(`${name}-`) && file.endsWith(".js")).sort();
    return [`${name}.js`, ...parts].map(file => readFileSync(new URL(file, dir), "utf8")).join("\n");
}
