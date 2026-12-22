import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";

const SRC = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../src");
// The entry point goes first; miniflare 5 wants every module listed.
const files = ["index.js", ...fs.readdirSync(SRC).filter((f) => f.endsWith(".js") && f !== "index.js")];

/** The real Worker with its two Durable Objects. */
export function startWorker({ bindings, outboundService, port }) {
  return new Miniflare(
    convertV4MiniflareOptions({
      modules: files.map((f) => ({ type: "ESModule", path: path.join(SRC, f) })),
      modulesRoot: SRC,
      compatibilityDate: "2025-09-20",
      durableObjects: {
        ROOM: { className: "Room", useSQLite: true },
        BUDGET: { className: "Budget", useSQLite: true },
      },
      bindings,
      ...(outboundService ? { outboundService } : {}),
      ...(port ? { host: "127.0.0.1", port } : {}),
    }),
  );
}
