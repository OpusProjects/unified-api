import { defineConfig, devices } from "@playwright/test";

// The app against a mocked API: every /api and /metrics call is answered in
// the browser from fixtures/ (invented data), so the suite needs no backend
// and never touches a real system. It runs on the build, what the service
// ships: the dev server sends every file on its own, and a page can take
// longer than a test waits on a busy machine.
const PORT = 18292;

// Pointed nowhere on purpose: a call the fixtures miss fails loudly instead
// of reaching whatever service happens to run on this machine.
const NOWHERE = "http://127.0.0.1:9";

export default defineConfig({
  testDir: ".",
  outputDir: "../test-results",
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 1 : 0,
  reporter: process.env.CI ? "github" : "list",
  use: {
    ...devices["Desktop Chrome"],
    baseURL: `http://127.0.0.1:${PORT}`,
    trace: "retain-on-failure",
  },
  webServer: {
    command: `npm run build && npx vite preview --host 127.0.0.1 --port ${PORT} --strictPort`,
    cwd: "..",
    url: `http://127.0.0.1:${PORT}`,
    reuseExistingServer: !process.env.CI,
    env: { UNIFIED_API_URL: NOWHERE },
  },
});
