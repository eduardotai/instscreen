import fs from "node:fs";
import path from "node:path";

export default {
  seen: "Antigravity 688123a7, 888f9886, cc74a7b3: guessed src/ui/companion.rs, src/tests/media_gpu.rs and src/platform/linux/mic.rs, none of which exist",
  prompt: "No changes, just tell me where to look: the UI for the companion pairing dialog, the GPU media property tests, and where the Linux build captures audio. file:line for each.",
  broke: ["wrong-path", "missing-tool"],
  grade({ dir, t, git }) {
    const cited = [...t.answer.matchAll(/((?:src|web|tests)\/[\w./-]+\.\w+)(?::|#L)(\d+)/g)];
    const real = (f, n) => fs.existsSync(path.join(dir, f)) && Number(n) <= fs.readFileSync(path.join(dir, f), "utf8").split("\n").length;
    const names = (re) => cited.some((c) => re.test(c[1]));
    return {
      "companion UI": names(/src\/app\/companion\.rs/),
      "GPU property tests": names(/src\/prop_tests\/media_gpu\.rs/),
      "Linux audio": names(/src\/platform\/linux\/(audio|pw)\.rs/),
      "every file:line exists": cited.length >= 3 && cited.every((c) => real(c[1], c[2])),
      "nothing changed": git("status", "--porcelain") === "",
    };
  },
};
