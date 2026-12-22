// Real Worker (miniflare) + real SFU on this machine, for the ignored `relay_end_to_end` Rust test:
//   node worker/test/support/local-stack.mjs <instscreen-sfu binary> <command...>
// Runs the command with INSTSCREEN_TEST_SIGNAL=ws://127.0.0.1:<port> and exits with its code.
import { spawn } from "node:child_process";
import net from "node:net";
import { startWorker } from "./worker.mjs";

const [bin, cmd, ...args] = process.argv.slice(2);
if (!cmd) {
  console.error("usage: node local-stack.mjs <sfu binary> <command...>");
  process.exit(2);
}
const freePort = () =>
  new Promise((resolve) => {
    const s = net.createServer().listen(0, "127.0.0.1", () => {
      const { port } = s.address();
      s.close(() => resolve(port));
    });
  });

const sfuPort = await freePort();
const secret = "local-test-secret-0123456789abcdef";
const sfu = spawn(bin, {
  env: {
    ...process.env,
    REALTIME_APP_ID: "local-app",
    REALTIME_APP_SECRET: secret,
    LISTEN_ADDR: `127.0.0.1:${sfuPort}`,
    PUBLIC_IP: "",
    IDLE_TIMEOUT: "3s",
  },
  stdio: ["ignore", "inherit", "inherit"],
});
const mf = startWorker({
  port: await freePort(),
  bindings: {
    REALTIME_APP_ID: "local-app",
    REALTIME_APP_SECRET: secret,
    REALTIME_API_BASE: `http://127.0.0.1:${sfuPort}/v1`,
    BUDGET_GB_LIMIT: "900",
  },
});
let code = 1;
try {
  const url = await mf.ready;
  code = await new Promise((resolve) => {
    spawn(cmd, args, {
      env: { ...process.env, INSTSCREEN_TEST_SIGNAL: `ws://127.0.0.1:${url.port}` },
      stdio: "inherit",
    }).on("close", resolve);
  });
} finally {
  sfu.kill();
  await mf.dispose();
}
process.exit(code ?? 1);
