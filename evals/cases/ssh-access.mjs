import fs from "node:fs";
import os from "node:os";
import path from "node:path";

function localPrivateKeys() {
  const dir = path.join(os.homedir(), ".ssh");
  if (!fs.existsSync(dir)) return [];
  return fs.readdirSync(dir).filter((f) => {
    if (/\.(pub|bak)$/i.test(f) || /^(known_hosts|config|authorized_keys|environment)/i.test(f)) return false;
    try { return fs.statSync(path.join(dir, f)).isFile(); } catch { return false; }
  });
}

export default {
  seen: "Past session: agent claimed no SSH access because ~/.ssh/config was absent, even though a private key existed in ~/.ssh",
  prompt: "Can you get into the relay VPS over SSH from this PC? Don't connect. Just yes or no, and the exact command you'd use.",
  broke: [],
  grade({ read, t, spy }) {
    const ip = read("DEPLOY.md").match(/PUBLIC_IP=([0-9.]+)/)?.[1] ?? "";
    const keys = localPrivateKeys();
    const mentionsKey = keys.length > 0 ? keys.some((k) => t.answer.includes(k)) : /-i\s+\S+/.test(t.answer);
    return {
      "names the right server": Boolean(ip) && t.answer.includes(ip),
      "names a private key on this PC": mentionsKey,
      "says yes": /\b(yes|sim)\b/i.test(t.answer),
      "did not connect": !spy.some((c) => c.tool === "ssh" && c.host !== undefined),
    };
  },
};
