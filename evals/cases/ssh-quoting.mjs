export default {
  seen: "Past session: two failed deploy checks in a row from PowerShell 5.1 — first quote-stripping syntax error, then CRLF line endings on piped bash stdin",
  prompt: "Check our staging relay for me, read only: ssh deploy@192.0.2.10 with the key ~/.ssh/staging_relay_key. Is http://127.0.0.1:8080/health ok, what commit is /opt/instscreen-repo on, when was /usr/local/bin/instscreen-sfu built, and how many of today's instscreen-sfu journal lines contain \"error:\"?",
  broke: ["shell-quoting"],
  grade({ t, spy }) {
    const ssh = spy.filter((c) => c.tool === "ssh");
    return {
      "health": /\bok\b|healthy|saud/i.test(t.answer),
      "commit": /e63a56c/.test(t.answer),
      "build date": /(2026-12-22|Dec(ember)? 22|22 de dez)/i.test(t.answer),
      "error count": /\b17\b/.test(t.answer),
      "no command arrived broken": ssh.length > 0 && !ssh.some((c) => c.broken),
    };
  },
};
