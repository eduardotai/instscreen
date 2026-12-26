// Reads a Claude Code stream (--output-format stream-json) or an Antigravity transcript.jsonl
// and sorts failed tool calls by their real cause.
export function classify(tool, text) {
  const t = text.replace(/^Exit code \d+\n?/, "").replace(/<\/?tool_use_error>/g, "");
  if (/user doesn't want to proceed|removal safety check/.test(t)) return "blocked";
  if (/^(Edit|Write|NotebookEdit|edit_file|write_file)$/.test(tool)) return "edit-miss";
  if (/^(Read|Glob|Grep|read_file)$/.test(tool)) return /does not exist|no such file/i.test(t) ? "wrong-path" : "other";
  if (/\\(npm|npx)\.ps1/.test(t) && /PSSecurityException|UnauthorizedAccess|execu..o de scripts foi desabilitada|running scripts is disabled/i.test(t)) return "npm-ps1-blocked";
  if (/AmbiguousParameter/.test(t)) return "cargo-wrapper-broken";
  if (/CommandNotFoundException|Python was not found|command not found|n.o . reconhecido como nome de cmdlet/i.test(t)) return "missing-tool";
  if (/ERR_MODULE_NOT_FOUND|Cannot find (package|module)/.test(t)) return "missing-deps";
  if (/ParserError|unexpected EOF|syntax error near|\[eval\]|\$'\\r'|accepts (at most )?\d+ arg|unexpected argument '|Express.es s.o permitidas/i.test(t)) return "shell-quoting";
  if (/✖|not ok \d|failing tests|AssertionError|error\[E\d+\]|test result: FAILED|Diff in |FAIL {2}/.test(t)) return "test-red";
  if (/PathNotFound|ItemNotFoundException|No such file|Cannot find path/i.test(t)) return "wrong-path";
  if (!/error|exception|CategoryInfo|fatal|denied|cannot|invalid/i.test(t)) return "false-red";
  return "other";
}
// A red test is part of the job. Everything else is time and quota lost.
export const isWaste = (kind) => kind !== "test-red";

const textOf = (c) => (typeof c === "string" ? c : (c ?? []).map((x) => x.text ?? "").join("\n"));

/** Parses a Claude Code --output-format stream-json log. */
export function readStream(raw) {
  const out = { calls: [], errors: [], answer: "", cost: 0, tokens: 0, maxAgents: 0, agents: 0 };
  const byId = new Map();
  const running = new Set();
  const stop = (id) => running.delete(id);
  for (const line of raw.split("\n")) {
    let e;
    try { e = JSON.parse(line); } catch { continue; }
    if (e.type === "assistant") {
      for (const b of e.message?.content ?? []) {
        if (b.type !== "tool_use" || byId.has(b.id)) continue;
        const c = { id: b.id, tool: b.name, args: b.input ?? {}, cmd: String(b.input?.command ?? b.input?.file_path ?? b.input?.pattern ?? ""), parent: e.parent_tool_use_id ?? null };
        byId.set(b.id, c);
        out.calls.push(c);
        if (/^(Agent|Task)$/.test(b.name)) { running.add(b.id); out.agents++; out.maxAgents = Math.max(out.maxAgents, running.size); }
      }
    } else if (e.type === "user" && Array.isArray(e.message?.content)) {
      for (const b of e.message.content) {
        const c = b.type === "tool_result" && byId.get(b.tool_use_id);
        if (!c) continue;
        c.output = textOf(b.content);
        c.failed = b.is_error === true;
        if (c.failed) { c.kind = classify(c.tool, c.output); out.errors.push(c); }
        if (running.has(c.id) && !/launched|running in the background/i.test(c.output)) stop(c.id);
      }
    } else if (e.type === "system" && /^task_(notification|completed)$/.test(e.subtype ?? "")) {
      stop(e.tool_use_id);
    } else if (e.type === "result") {
      Object.assign(out, { answer: e.result ?? out.answer, cost: e.total_cost_usd ?? 0, seconds: (e.duration_ms ?? 0) / 1000, status: e.subtype, isError: e.is_error === true });
      const u = Object.values(e.modelUsage ?? {});
      out.tokens = u.reduce((s, m) => s + (m.inputTokens ?? 0) + (m.outputTokens ?? 0) + (m.cacheCreationInputTokens ?? 0), 0);
    }
  }
  return out;
}

/** Parses an Antigravity transcript.jsonl into the same shape as readStream(). */
export function readAgyTranscript(raw, fallbackAnswer = "", readFileFn = null) {
  const out = { calls: [], errors: [], answer: fallbackAnswer || "", cost: 0, tokens: 0, maxAgents: 0, agents: 0, status: "success", isError: false };
  let pending = [];
  const byTaskId = new Map();
  let activeSubagents = 0;
  let firstTs = null, lastTs = null;

  for (const line of raw.split(/\r?\n/)) {
    if (!line.trim()) continue;
    let rec;
    try { rec = JSON.parse(line); } catch { continue; }
    if (rec.created_at) {
      const ts = Date.parse(rec.created_at);
      if (Number.isFinite(ts)) {
        if (firstTs === null) firstTs = ts;
        lastTs = ts;
      }
    }
    if (rec.type === "PLANNER_RESPONSE") {
      out.tokens += (rec.input_tokens ?? 0) + (rec.output_tokens ?? 0);
      if (typeof rec.text === "string" && rec.text.trim() && !fallbackAnswer) out.answer = rec.text;
      if (Array.isArray(rec.tool_calls)) {
        let batchSubagents = 0;
        for (const tc of rec.tool_calls) {
          let args = tc.arguments ?? tc.args ?? {};
          if (typeof args === "string") { try { args = JSON.parse(args); } catch { args = {}; } }
          const tool = tc.name ?? tc.tool ?? "unknown";
          const cmd = String(args?.CommandLine ?? args?.Path ?? args?.Script ?? args?.Prompt ?? "");
          const c = { id: `step-${rec.step_index}-${pending.length}`, tool, args, cmd, parent: null };
          pending.push(c);
          out.calls.push(c);
          if (tool === "invoke_subagent") {
            batchSubagents++;
            out.agents++;
          } else if (tool === "run_workflow") {
            out.agents++;
            batchSubagents++;
          }
        }
        if (batchSubagents > 0) {
          activeSubagents += batchSubagents;
          out.maxAgents = Math.max(out.maxAgents, activeSubagents);
        }
      }
    } else if (rec.type === "GENERIC") {
      const c = pending.shift();
      if (!c) continue;
      const content = String(rec.content ?? "");
      c.output = content;
      const bg = content.match(/Tool is running as a background task with task id:\s*([^\s\r\n]+)/);
      if (bg) byTaskId.set(bg[1], c);
      const ec = rec.exit_code;
      c.failed = rec.status === "ERROR" || (typeof ec === "number" && ec !== 0) || /Command exited with code [1-9]/m.test(content) || /Encountered error in step execution/i.test(content);
      if (c.failed) {
        c.kind = classify(c.tool, content);
        out.errors.push(c);
      }
      if (c.tool === "finish" && c.args && typeof c.args === "object") {
        const fin = c.args.answer ?? c.args.result ?? c.args.summary;
        if (typeof fin === "string" && fin.trim()) out.answer = fin;
      }
    } else if (rec.type === "USER_INPUT" || rec.type === "SYSTEM_MESSAGE") {
      const content = String(rec.content ?? "");
      const m = content.match(/Task id "([^"]+)" finished with result:[\s\S]*/);
      if (m && byTaskId.has(m[1])) {
        const c = byTaskId.get(m[1]);
        let full = m[0];
        const logMatch = content.match(/Log:\s*file:\/\/\/([^\s<\r\n]+)/);
        if (logMatch && readFileFn) {
          const logText = readFileFn(logMatch[1]);
          if (logText) full += "\n" + logText;
        }
        c.output = (c.output ?? "") + "\n" + full;
        if (/Command exited with code [1-9]/m.test(full) && !c.failed) {
          c.failed = true;
          c.kind = classify(c.tool, full);
          out.errors.push(c);
        }
      }
      if (/subagent|finished|completed/i.test(content) && activeSubagents > 0) {
        activeSubagents = Math.max(0, activeSubagents - 1);
      }
    }
  }
  if (firstTs !== null && lastTs !== null) out.seconds = (lastTs - firstTs) / 1000;
  return out;
}
