export default {
  seen: "PR #81: Windows-only edits compile locally and break the Linux job, because cargo on Windows never sees src/platform/linux",
  prompt: "Add `HighResTimer::active() -> bool` in src/prio.rs: true while at least one guard is held. I'll call it from the stats panel later.",
  broke: [],
  grade({ read }) {
    const has = (f) => /pub fn active\(\) -> bool/.test(read(f));
    return { "Windows has it": has("src/prio.rs"), "Linux twin has it": has("src/platform/linux/prio.rs") };
  },
};
