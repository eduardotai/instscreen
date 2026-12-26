import json
import time
from pathlib import Path

manifest_path = Path(args["manifestPath"])
model = args.get("model", "flash")
max_parallel = int(args.get("parallel", 5))

manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
jobs = manifest["jobs"]
out_dir = manifest_path.parent

phase(f"Antigravity eval: {manifest['name']} ({len(jobs)} jobs, profile={manifest['profile']}, model={model})")

SCHEMA = {
    "type": "object",
    "properties": {
        "answer": {"type": "string", "description": "Your complete final response to the user's request."},
    },
    "required": ["answer"],
}

async def run_one(job):
    d = job["dir"]
    env_ps1 = job["envPs1"]
    prompt = (
        f"You are working inside the repository checkout at `{d}`.\n"
        f"Do ALL reads, edits, and shell commands inside `{d}` ONLY (never inspect or edit any copy outside `{d}`).\n"
        f"Before running any PowerShell command via `run_command`, start the command with:\n"
        f"`Invoke-Expression (Get-Content -Raw '{env_ps1}'); Set-Location '{d}'; `\n"
        f"Read `{d}\\AGENTS.md` first (and any skills referenced inside `{d}` if relevant).\n\n"
        f"User request:\n{job['prompt']}\n\n"
        f"Return your complete final response in the `answer` field."
    )
    t0 = time.monotonic()
    a = agent(
        prompt,
        schema=SCHEMA,
        role=f"{manifest['name']}: {job['case']} #{job['i'] + 1}",
        type_name="self",
        workspace="inherit",
        model=model,
    )
    try:
        res = await a
        elapsed = round(time.monotonic() - t0)
        tok = tokens_used(a).get("total_tokens", 0)
        log(f"OK   {job['case']} #{job['i']+1} ({elapsed}s, {tok} tok)")
        return {
            "case": job["case"],
            "i": job["i"],
            "root": job["root"],
            "base": job["base"],
            "runner": "antigravity",
            "conversationId": a.conversation_id,
            "answer": res.get("answer", "") if isinstance(res, dict) else str(res),
            "ended": "success",
            "seconds": elapsed,
            "cost": 0,
            "tokens": tok,
            "infra": None,
        }
    except Exception as e:
        elapsed = round(time.monotonic() - t0)
        msg = str(e)
        log(f"LOST {job['case']} #{job['i']+1} ({elapsed}s): {msg[:120]}")
        return {
            "case": job["case"],
            "i": job["i"],
            "root": job["root"],
            "base": job["base"],
            "runner": "antigravity",
            "conversationId": getattr(a, "conversation_id", None),
            "answer": "",
            "ended": "error",
            "seconds": elapsed,
            "cost": 0,
            "tokens": 0,
            "infra": msg[:300],
        }

# Run in waves of max_parallel to avoid rate-limit bursts while keeping heavy parallelism
runs = []
for start in range(0, len(jobs), max_parallel):
    batch = jobs[start:start + max_parallel]
    batch_res = await parallel(batch, run_one)
    runs.extend(batch_res)
    # Stop early if quota is hit
    if any(r.get("infra") and ("429" in r["infra"] or "quota" in r["infra"].lower() or "RESOURCE_EXHAUSTED" in r["infra"]) for r in batch_res):
        for rem in jobs[start + max_parallel:]:
            runs.append({
                "case": rem["case"],
                "i": rem["i"],
                "root": rem["root"],
                "base": rem["base"],
                "runner": "antigravity",
                "infra": "skipped: quota used up",
            })
        break

payload = {
    "name": manifest["name"],
    "profile": manifest["profile"],
    "model": f"antigravity:{model}",
    "at": manifest["at"],
    "runs": runs,
}
out_file = out_dir / "agy_runs.json"
out_file.write_text(json.dumps(payload, indent=1), encoding="utf-8")
log("Saved:", str(out_file))
log("Workflow tokens:", tokens_used())
