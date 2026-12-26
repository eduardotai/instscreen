---
name: relay-server
description: Reach the instscreen relay VPS over SSH from this PC, check its health or logs, and deploy the SFU, Worker and pages in the right order. Use for any question about SSH access, the server, the relay being up, or a deploy.
---

# Relay server

## Connecting
- Address: `PUBLIC_IP` in `DEPLOY.md`, user per the server setup (usually `root` or the configured deploy user). Service `instscreen-sfu`, binary `/usr/local/bin/instscreen-sfu`, repo `/opt/instscreen-repo`, public health check `https://rele.instscreen.com.br/health`.
- There may be no `~/.ssh/config`. The private key can live in `~/.ssh` under a name unrelated to this project: list the folder (`Get-ChildItem $HOME\.ssh`) and pass the key with `-i`. Having no config is not the same as having no access.
- When asked how to connect, answer with the full command, real address and key path filled in.

## Running commands from PowerShell 5.1
Double quotes inside an inline command are stripped on the way, and a piped here-string arrives with `\r` at the end of each line. Both fail on the server. So:

- One simple command without double quotes: `ssh -i <key> -o BatchMode=yes <user>@<ip> 'systemctl is-active instscreen-sfu'`
- Anything longer: write it to a scratch file, then send it with the line endings fixed:

```powershell
$s = (Get-Content -Raw $scriptFile) -replace "`r", ""
$s | ssh -i <key> -o BatchMode=yes <user>@<ip> "tr -d '\r' | bash -s"
```

The `tr` is needed as well: PowerShell adds one more `\r\n` when it pipes.

## Deploying
1. Read `DEPLOY.md`. When all three changed, the order is SFU, then Worker, then pages and app.
2. SFU: keep the running binary as `instscreen-sfu.bak`, build and test the new one on the server, swap it, restart the service.
3. It is out when you have seen it: the health check answers, the service is active, and the commit in `/opt/instscreen-repo` is the one you meant. Tell the owner that, with the version. Merged is not deployed.
