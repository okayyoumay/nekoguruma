import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

import { defineConfig, devices } from '@playwright/test';

import { ECU_CONFIG } from './e2e/ecu.ts';
import { PASSWORD } from './e2e/operator.ts';

const PORT = 18099;
const BASE_URL = `http://127.0.0.1:${PORT}`;

const web = fileURLToPath(new URL('.', import.meta.url));
const binDir = process.env.NGR_E2E_BIN_DIR ?? join(web, '..', 'target', 'debug');
const executablePath = process.env.NGR_E2E_CHROMIUM;
const exe = process.platform === 'win32' ? '.exe' : '';
const simVci = { win32: 'sim_vci.dll', darwin: 'libsim_vci.dylib' }[process.platform as string];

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
      `"${join(binDir, `ngr-e2e-server${exe}`)}"`,
      `--server-bin "${join(binDir, `ngr-server${exe}`)}"`,
      `--ui-dir "${join(web, 'dist')}"`,
      `--port ${PORT}`,
      `--agent-bin "${join(binDir, `ngr-agent${exe}`)}"`,
      `--worker-bin "${join(binDir, `j2534-0404-service${exe}`)}"`,
      `--sim-vci "${join(binDir, simVci ?? 'libsim_vci.so')}"`,
      `--ecu-config "${ECU_CONFIG}"`,
    ].join(' '),
    // The line the program prints once the agent is online with the simulated VCI. There is no
    // `url` beside it: Playwright takes whichever of the two comes first.
    wait: { stdout: /NGR_E2E_READY/ },
    // PostgreSQL and the object server start first (up to 120 s), then the agent registers
    // and connects (up to 45 s more).
    timeout: 180_000,
    stdout: 'pipe',
    // Lets the program stop the processes it started; the default kills it outright.
    gracefulShutdown: { signal: 'SIGTERM', timeout: 30_000 },
  },
});
