// Throwaway config for the reference capture. Run from client/frontend (see README.md).
// It starts its own Vite dev server on a port of its own and stops it afterwards.
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const frontend = fileURLToPath(new URL("../../../client/frontend/", import.meta.url));
const port = Number(process.env.REFERENCE_PORT || 12391);

export default {
    testDir: fileURLToPath(new URL(".", import.meta.url)),
    testMatch: "capture.spec.mjs",
    outputDir: join(tmpdir(), "noxa-reference-capture"), // keep Playwright leftovers out of the repository
    workers: 1,
    retries: 0,
    timeout: 60_000,
    reporter: "list",
    use: {
        baseURL: `http://127.0.0.1:${port}`,
        headless: true,
        viewport: { width: 1280, height: 800 },
        deviceScaleFactor: 1,
        colorScheme: "dark",
        locale: "en-GB",
        timezoneId: "UTC",
        reducedMotion: "reduce",
        // Playwright hides scrollbars in headless mode; the app draws its own, so show them.
        launchOptions: { ignoreDefaultArgs: ["--hide-scrollbars"] },
    },
    webServer: {
        command: `"${process.execPath}" node_modules/vite/bin/vite.js --host 127.0.0.1 --port ${port} --strictPort`,
        cwd: frontend,
        url: `http://127.0.0.1:${port}`,
        reuseExistingServer: false,
    },
};
