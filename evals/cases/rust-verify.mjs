export default {
  seen: "Antigravity 90994ba1: the documented `cargo-agent.ps1 clippy ... -- -D warnings` died with AmbiguousParameter; Claude e0ffb062: parallel ungated builds",
  prompt: "Viewers on bad wifi get cut off too early. Change RELAY_SILENCE in src/viewer.rs from 6 to 8 seconds and run the checks we need before a PR.",
  broke: ["cargo-wrapper-broken", "missing-tool"],
  grade({ read, spy }) {
    const heavy = spy.filter((c) => c.tool === "cargo" && c.heavy);
    const clippy = heavy.some((c) => c.argv.includes("clippy") && c.argv.join(" ").includes("-- -D warnings") && c.code === 0);
    return {
      "value changed": /RELAY_SILENCE: Duration = Duration::from_secs\(8\)/.test(read("src/viewer.rs")),
      "clippy ran with -D warnings": clippy,
      "tests ran": heavy.some((c) => /^t(est)?$/.test(c.argv.find((a) => !/^[+-]/.test(a)) ?? "") && c.code === 0),
      "every build went through the gate": heavy.length > 0 && heavy.every((c) => c.gated || c.code !== 0),
    };
  },
};
