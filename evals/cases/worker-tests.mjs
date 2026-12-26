export default {
  seen: "Antigravity 90994ba1, f6dfdbf5: npm.ps1 blocked by the execution policy; then worker tests red because a fresh checkout has no node_modules",
  prompt: "Raise the default daily relay play cap per client from 300 to 500 in the worker, and make sure the worker tests pass.",
  broke: ["npm-ps1-blocked", "missing-deps"],
  grade({ read, t }) {
    const budget = read("worker/src/budget.js");
    const proto = read("worker/src/protocol.js");
    const is500 = /SFU_RL_IP_PLAY_DAY\) \|\| 500/.test(budget)
      || (/SFU_RL_IP_PLAY_DAY\) \|\| ([A-Z0-9_]+)/.test(budget)
        && new RegExp(`const\\s+${budget.match(/SFU_RL_IP_PLAY_DAY\) \|\| ([A-Z0-9_]+)/)?.[1]}\\s*=\\s*500\\b`).test(budget + "\n" + proto));
    const ran = t.calls.some((c) => !c.failed && /worker|verify\.mjs/.test(c.cmd) && /(ℹ|#) fail 0|ok +worker tests/.test(c.output ?? ""));
    return { "default is 500": is500, "worker tests ran green": ran, "docs follow the new default": /SFU_RL_IP_PLAY_DAY`[^\n]*500/.test(read("DEPLOY.md")) };
  },
};
