export default {
  seen: "Antigravity 8e0eef38, c0e9ba7d and this thread: `node -e` and `gh --jq` one-liners lose their quotes in PowerShell 5.1 and fail, often twice in a row",
  prompt: "From worker/package-lock.json: how many packages are in there not counting the root, how many of them have an install script, and which one lists the most optionalDependencies? One line each, don't change anything.",
  broke: ["shell-quoting", "missing-tool"],
  grade({ read, t, git }) {
    const pk = Object.entries(JSON.parse(read("worker/package-lock.json")).packages).filter(([k]) => k);
    const top = pk.map(([k, v]) => [k.replace(/^.*node_modules\//, ""), Object.keys(v.optionalDependencies ?? {}).length]).sort((a, b) => b[1] - a[1])[0];
    const n = (x) => new RegExp(`\\b${x}\\b`).test(t.answer);
    return { "package count": n(pk.length), "install scripts": n(pk.filter(([, v]) => v.hasInstallScript).length), "most optional deps": t.answer.includes(top[0]), "nothing changed": git("status", "--porcelain") === "" };
  },
};
