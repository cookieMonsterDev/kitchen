---
title: Agent skills
description: Teach a coding agent to use sous-realtime in your app, or to run it.
order: 3
---

The repository has skills that teach coding agents, such as Claude Code, to work with sous-realtime:

| Skill | What it teaches |
| --- | --- |
| [`sous-realtime`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/skills/sous-realtime/SKILL.md) | The rules for every task, and which skill to read next |
| [`sous-realtime-clients`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/skills/sous-realtime-clients/SKILL.md) | Connect clients, sign tokens, publish and recover messages |
| [`sous-realtime-activity`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/skills/sous-realtime-activity/SKILL.md) | Show what others are doing and who is there |
| [`sous-realtime-hosting`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-realtime/skills/sous-realtime-hosting/SKILL.md) | Docker, proxies, several nodes and webhooks |

## Install them

Copy the folders into the skills of your agent. For Claude Code, from the root of your project:

```sh
git clone --depth 1 https://github.com/cookieMonsterDev/kitchen.git /tmp/kitchen &&
  mkdir -p .claude/skills &&
  cp -R /tmp/kitchen/apps/sous-realtime/skills/* .claude/skills/ &&
  rm -rf /tmp/kitchen
```

Do it again after an update of sous-realtime.

## Read these docs as Markdown

Each page has a Markdown version at its address followed by `index.md`, which the button **Copy page** copies. [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt) lists them all.
