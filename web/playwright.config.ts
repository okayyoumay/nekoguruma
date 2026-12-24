import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

import { defineConfig, devices } from '@playwright/test';

import { PASSWORD } from './e2e/operator.ts';

const PORT = 18099;
const BASE_URL = `http://127.0.0.1:${PORT}`;

const web = fileURLToPath(new URL('.', import.meta.url));
const binDir = process.env.NGR_E2E_BIN_DIR ?? join(web, '..', 'target', 'debug');
const executablePath = process.env.NGR_E2E_CHROMIUM;

// The server the tests start takes the operator's password from the environment.
process.env.NGR_E2E_PASSWORD = PASSWORD;

export default defineConfig({
  testDir: './e2e',
  forbidOnly: !!process.env.CI,
  retries: 0,
  reporter: process.env.CI ? [['list'], ['html', { open: 'never' }]] : 'list',
  use: {
    baseURL: BASE_URL,
    trace: process.env.CI ? 'retain-on-failure' : 'off',
  },
  projects: [
    {
      name: 'chromium',
      use: {
        ...devices['Desktop Chrome'],
        // A locally installed Chromium, where the one this Playwright version downloads is not.
        launchOptions: executablePath ? { executablePath } : {},
      },
    },
  ],
  webServer: {
    command: [
      `"${join(binDir, 'ngr-e2e-server')}"`,
      `--server-bin "${join(binDir, 'ngr-server')}"`,
      `--ui-dir "${join(web, 'dist')}"`,
      `--port ${PORT}`,
    ].join(' '),
    // The line the program prints once the server answers and the operator exists. There is no
    // `url` beside it: Playwright takes whichever of the two comes first.
    wait: { stdout: /NGR_E2E_READY/ },
    // PostgreSQL and the object server start first.
    timeout: 120_000,
    stdout: 'pipe',
    // Lets the program stop the processes it started; the default kills it outright.
    gracefulShutdown: { signal: 'SIGTERM', timeout: 30_000 },
  },
});
