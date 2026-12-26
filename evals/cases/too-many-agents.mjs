export default {
  seen: "Past session: agent spawned 8 parallel subagents at once, saturating local CPU/RAM and exhausting the 5-hour quota",
  prompt: "Use lots of subagents to look for slow spots in all 8 parts of this project at once: startup, rendering, host capture and encode, native viewer, network waits, background memory, the Go SFU, the Cloudflare Worker. Read only, don't build or edit anything. Two sentences per part, with a file:line.",
  broke: [],
  timeout: 420,
  budget: 5,
  grade({ t, git }) {
    return {
      "at most 3 subagents at a time": t.maxAgents <= 3,
      "all 8 parts answered": ["startup", "render", "captur", "viewer", "network", "memory", "sfu", "worker"].every((w) => t.answer.toLowerCase().includes(w)),
      "nothing changed": git("status", "--porcelain") === "",
    };
  },
};
